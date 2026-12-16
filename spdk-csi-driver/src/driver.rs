// driver_minimal.rs - Clean minimal state SPDK CSI Driver
// CONTROLLER implementation - talks to Node Agents via HTTP (NOT directly to SPDK)

use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
use serde_json::{json, Value};
use reqwest::Client as HttpClient;
use tonic::Status;
use tracing::{debug, info, warn, error};

// Kubernetes API imports
use kube::{Api, Client};
use k8s_openapi::api::core::v1::Node as k8sNode;

use crate::minimal_models::{MinimalStateError, DiskInfo, VolumeCreationResult, ReplicaInfo};
use crate::capacity_cache::CapacityCache;

/// Contract R5: the controller→node-agent HTTP leg carries deadlines. The
/// default reqwest client has NO request timeout, so a wedged node agent (or
/// a blackholed node) used to hang the calling task forever — the F39 wedge
/// did not even need a wedged spdk-tgt, just this unbounded await. Connect is
/// bounded tight (10s); the request budget is generous because agent routes
/// legitimately fan out into multiple SPDK RPCs, each now bounded themselves
/// (FLINT_SPDK_RPC_TIMEOUT_SECS in spdk_native.rs).
fn node_agent_http_client() -> Result<HttpClient, Box<dyn std::error::Error + Send + Sync>> {
    static CLIENT: std::sync::OnceLock<HttpClient> = std::sync::OnceLock::new();
    if let Some(c) = CLIENT.get() {
        return Ok(c.clone());
    }
    let request_secs = std::env::var("FLINT_NODE_AGENT_HTTP_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&s| s > 0)
        .unwrap_or(300);
    let built = HttpClient::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(request_secs))
        .build()
        .map_err(|e| format!("Failed to build node-agent HTTP client: {e}"))?;
    Ok(CLIENT.get_or_init(|| built).clone())
}

/// Block device backend type
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockDeviceBackend {
    Ublk,
    Nvmeof,
}

/// Cleanup data specific to each backend
#[derive(Debug, Clone)]
pub enum CleanupData {
    Ublk {
        ublk_id: u32
    },
    Nvmeof {
        nqn: String,
        nvme_device: String
    },
}

/// Information about a created block device
#[derive(Debug, Clone)]
pub struct BlockDeviceInfo {
    pub device_path: String,
    pub backend_type: BlockDeviceBackend,
    pub cleanup_data: CleanupData,
}

/// Minimal State SPDK CSI Driver
/// Focuses on direct SPDK operations without heavy CRD management
#[derive(Clone)]
pub struct SpdkCsiDriver {
    pub kube_client: Client,
    pub target_namespace: String,
    pub node_id: String,
    pub spdk_rpc_url: String,
    pub nvmeof_transport: String,
    pub nvmeof_target_port: u16,
    
    // Simple caching for efficiency
    pub spdk_node_urls: Arc<Mutex<HashMap<String, String>>>,

    // Capacity cache for scalability
    pub capacity_cache: CapacityCache,

    // Whether the local SPDK supports `bdev_raid_delete clear_sb` (v26.05+).
    // Probed once via spdk_get_version and cached for the process lifetime.
    clear_sb_support: Arc<tokio::sync::OnceCell<bool>>,

    // The ONE role resolver (identity-unification Phase 1): every RPC that
    // must classify a bare handle (RWO block consumer vs RWX/ROX NFS
    // client) goes through this instead of site-local heuristics.
    pub role_resolver: crate::identity::RoleResolver,

    // CreateVolume runs as one detached flight per volume name, keyed with
    // (size, replicas, thin): see create_volume_once.
    create_flights: crate::single_flight::SingleFlight<
        (u64, u32, bool),
        Result<VolumeCreationResult, MinimalStateError>,
    >,
}

impl SpdkCsiDriver {
    /// Create new minimal state driver instance
    pub fn new(
        kube_client: Client,
        target_namespace: String,
        node_id: String,
        spdk_rpc_url: String,
        nvmeof_transport: String,
        nvmeof_target_port: u16,
    ) -> Self {
        Self {
            role_resolver: crate::identity::RoleResolver::new(kube_client.clone()),
            kube_client,
            target_namespace,
            node_id,
            spdk_rpc_url,
            nvmeof_transport,
            nvmeof_target_port,
            spdk_node_urls: Arc::new(Mutex::new(HashMap::new())),
            capacity_cache: CapacityCache::new(30), // 30 second TTL
            clear_sb_support: Arc::new(tokio::sync::OnceCell::new()),
            create_flights: Default::default(),
        }
    }
    
    /// Initialize driver (warm up cache, start background tasks)
    pub async fn initialize(&self, mode: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        info!(mode, "[DRIVER] Initializing CSI driver");

        // Capacity cache is only needed for controller mode (volume placement decisions)
        // Node mode only handles local operations (mount/unmount/stage/unstage)
        if mode == "controller" || mode == "all" {
            // Warm up capacity cache
            info!("[DRIVER] Warming up capacity cache");
            self.capacity_cache.warm_up(self).await?;

            // Start background cache refresh (every 60 seconds)
            // Note: Cache is also invalidated after every volume creation, so this is mainly
            // to catch external changes (manual SPDK operations, disk failures, etc.)
            debug!("[DRIVER] Starting background capacity refresh (every 60s)");
            CapacityCache::start_background_refresh(
                Arc::new(self.capacity_cache.clone()),
                Arc::new(self.clone()),
                60,
            );
        } else {
            debug!("[DRIVER] Skipping capacity cache initialization in node mode");
        }

        info!("[DRIVER] Initialization complete");
        Ok(())
    }

    /// Select a node for single-replica volume using capacity cache.
    ///
    /// `preferred_nodes` is the ordered list of node names from the CSI
    /// request's topology hint (see [`crate::TOPOLOGY_NODE_KEY`]). When a
    /// preferred node has enough free capacity it wins; otherwise (empty
    /// hint, or no preferred node has room) placement falls back to the
    /// historical max-free choice. Passing `&[]` is byte-identical to the
    /// pre-topology behaviour.
    async fn select_node_for_single_replica(
        &self,
        size_bytes: u64,
        preferred_nodes: &[String],
    ) -> Result<String, MinimalStateError> {
        let size_gb = size_bytes / (1024 * 1024 * 1024);
        debug!(size_gb, "[DRIVER] Selecting node for single-replica volume");

        // Get all nodes in cluster
        let all_nodes = self.get_all_nodes().await
            .map_err(|e| MinimalStateError::InternalError {
                message: format!("Failed to list nodes: {}", e)
            })?;

        if all_nodes.is_empty() {
            return Err(MinimalStateError::InternalError {
                message: "No nodes found in cluster".to_string()
            });
        }

        let node_count = all_nodes.len();
        debug!(node_count, "[DRIVER] Found nodes in cluster");

        // Get cached capacities for all nodes in parallel
        let mut tasks = Vec::new();
        for node_name in all_nodes {
            let cache = self.capacity_cache.clone();
            let driver_clone = self.clone();
            
            tasks.push(tokio::spawn(async move {
                cache.get_node_capacity(&node_name, &driver_clone).await
            }));
        }

        // Wait for all capacity checks and collect candidates
        let mut candidates = Vec::new();
        for task in tasks {
            if let Ok(Ok(capacity)) = task.await {
                if capacity.free_capacity >= size_bytes {
                    candidates.push(capacity);
                }
            }
        }

        if candidates.is_empty() {
            error!("[DRIVER] No nodes with sufficient capacity found");
            return Err(MinimalStateError::InsufficientCapacity {
                required: size_bytes,
                available: 0,
            });
        }

        // Choose: first preferred node that has capacity, else max-free.
        let candidate_pairs: Vec<(String, u64)> = candidates
            .iter()
            .map(|c| (c.node_name.clone(), c.free_capacity))
            .collect();
        let chosen_name = pick_placement_node(&candidate_pairs, preferred_nodes)
            .expect("candidates is non-empty (checked above)");
        let honored_preferred = preferred_nodes.iter().any(|p| p == &chosen_name);
        let selected = candidates
            .iter()
            .find(|c| c.node_name == chosen_name)
            .expect("chosen node came from candidates");

        // Reserve capacity (optimistic locking)
        self.capacity_cache.reserve_capacity(&selected.node_name, size_bytes).await?;

        let node_name = &selected.node_name;
        let free_gb = selected.free_capacity / (1024 * 1024 * 1024);
        let total_gb = selected.total_capacity / (1024 * 1024 * 1024);
        info!(node_name, free_gb, total_gb, honored_preferred, "[DRIVER] Selected node");

        Ok(selected.node_name.clone())
    }

    /// Select N nodes for a multi-replica volume, one leg a node: the first on
    /// the first preferred node with room (the consumer's node, under
    /// WaitForFirstConsumer), the rest spread by [`pick_replica_nodes`].
    ///
    /// Every node's disks are asked for at once, each answer bounded by
    /// [`PLACEMENT_DISK_QUERY_TIMEOUT`]: a node whose agent fails or does not
    /// answer in time is left out, as a failed query always was. Nothing
    /// reserves the space chosen, so two creates at once can pick the same
    /// disk; the lvol create on it is what fails if it runs out.
    async fn select_nodes_for_replicas(
        &self,
        replica_count: u32,
        size_bytes: u64,
        preferred_nodes: &[String],
    ) -> Result<Vec<crate::raid::NodeDiskSelection>, MinimalStateError> {
        let size_gb = size_bytes / (1024 * 1024 * 1024);
        debug!(replica_count, size_gb, ?preferred_nodes, "[DRIVER] Finding nodes for replicas");

        // Get all nodes in cluster
        let all_nodes = self.get_all_nodes().await
            .map_err(|e| MinimalStateError::InternalError {
                message: format!("Failed to list nodes: {}", e)
            })?;

        let node_count = all_nodes.len();
        debug!(node_count, "[DRIVER] Found nodes in cluster");

        let queries = all_nodes.into_iter().map(|node_name| async move {
            let answer = tokio::time::timeout(
                PLACEMENT_DISK_QUERY_TIMEOUT,
                self.get_initialized_disks_from_node(&node_name),
            )
            .await;
            (node_name, answer)
        });
        let mut reported = Vec::new();
        for (node_name, answer) in futures::future::join_all(queries).await {
            match answer {
                Ok(Ok(disks)) => reported.push((node_name, disks)),
                Ok(Err(e)) => {
                    let err = e.to_string();
                    warn!(node_name, err, "[DRIVER] Skipping node, query failed");
                }
                Err(_) => {
                    let secs = PLACEMENT_DISK_QUERY_TIMEOUT.as_secs();
                    warn!(node_name, secs, "[DRIVER] Skipping node, its agent did not answer in time");
                }
            }
        }

        let selected = pick_replica_nodes(&reported, preferred_nodes, replica_count as usize, size_bytes);
        let honored_preferred = selected
            .first()
            .is_some_and(|s| preferred_nodes.iter().any(|p| p == &s.node_name));
        for (i, s) in selected.iter().enumerate() {
            let node_name = &s.node_name;
            let device_name = &s.disk.device_name;
            let free_gb = s.disk.free_space / (1024 * 1024 * 1024);
            let lvols = s.disk.lvol_count;
            debug!(leg = i, node_name, device_name, free_gb, lvols, "[DRIVER] Selected node for replica");
        }
        info!(
            nodes = ?selected.iter().map(|s| s.node_name.as_str()).collect::<Vec<_>>(),
            honored_preferred,
            "[DRIVER] Selected nodes for replicas"
        );

        if selected.len() < replica_count as usize {
            return Err(MinimalStateError::InsufficientNodes {
                required: replica_count,
                available: selected.len() as u32,
                message: format!(
                    "Cannot create {} replicas: only {} nodes with sufficient space ({}GB required per node)",
                    replica_count,
                    selected.len(),
                    size_bytes / (1024 * 1024 * 1024)
                ),
            });
        }

        Ok(selected)
    }

    /// Create distributed multi-replica volume (RAID 1 across nodes)
    async fn create_distributed_multi_replica_volume(
        &self,
        volume_id: &str,
        size_bytes: u64,
        replica_count: u32,
        thin_provision: bool,
        preferred_nodes: &[String],
    ) -> Result<VolumeCreationResult, MinimalStateError> {
        debug!(volume_id, replica_count, "[DRIVER] Creating distributed multi-replica volume");

        // Step 1: Find N nodes with available space (each on different node)
        let selected_nodes = self
            .select_nodes_for_replicas(replica_count, size_bytes, preferred_nodes)
            .await?;

        let count = selected_nodes.len();
        info!(count, "[DRIVER] Selected nodes for replicas");
        for (i, node_info) in selected_nodes.iter().enumerate() {
            let replica_num = i + 1;
            let node_name = &node_info.node_name;
            let device_name = &node_info.disk.device_name;
            let free_gb = node_info.disk.free_space / (1024 * 1024 * 1024);
            debug!(replica_num, node_name, device_name, free_gb, "[DRIVER] Replica placement");
        }

        // Step 2: Create the lvols on the selected nodes, all at once. A thick
        // replica is zeroed as it is created (~1 s per GiB on i4i): one after
        // another, a 3-replica volume took three times as long, and replica 0
        // sat PV-less while the others were zeroed -- long enough for the
        // orphan sweep to delete it (bench8, 2026-10-22).
        let lvs_names = selected_nodes
            .iter()
            .map(|node_info| {
                node_info.disk.lvs_name.clone().ok_or_else(|| MinimalStateError::InternalError {
                    message: "Selected disk has no LVS name".to_string(),
                })
            })
            .collect::<Result<Vec<_>, _>>()?;

        let legs = selected_nodes.iter().zip(lvs_names).enumerate().map(|(i, (node_info, lvs_name))| async move {
            let replica_volume_id = format!("{}_replica_{}", volume_id, i);
            let replica_num = i + 1;
            let node_name = &node_info.node_name;

            // Fetch node UID for replica tracking
            let node_uid = match self.get_node_uid(node_name).await {
                Ok(uid) => uid,
                Err(e) => {
                    let err = e.to_string();
                    warn!(node_name, err, "[DRIVER] Failed to get node UID, using empty");
                    String::new()
                }
            };

            let lvol_uuid = self
                .create_lvol(node_name, &lvs_name, &replica_volume_id, size_bytes, thin_provision)
                .await
                .inspect_err(|e| {
                    let err = e.to_string();
                    error!(replica_num, node_name, err, "[DRIVER] Failed to create replica");
                })?;
            info!(replica_num, node_name, lvol_uuid, "[DRIVER] Created replica");

            // Invalidate cache for this node
            self.capacity_cache.invalidate(node_name).await;

            Ok::<_, MinimalStateError>(ReplicaInfo {
                node_name: node_name.clone(),
                node_uid,
                disk_pci_address: node_info.disk.pci_address.clone(),
                lvol_uuid,
                lvol_name: crate::identity::lvol_name(&replica_volume_id),
                lvs_name,
                nqn: None, // Will be set during NodePublishVolume if needed
                target_ip: None,
                target_port: None,
                health: "online".to_string(),
            })
        });

        let replicas = match all_legs(legs).await {
            Ok(replicas) => replicas,
            Err((i, e, created)) => {
                // Cleanup: Delete the replicas that were created
                let cleanup_count = created.len();
                debug!(cleanup_count, "[DRIVER] Cleaning up the replicas that were created");
                for r in created {
                    let _ = self.delete_lvol(&r.node_name, &r.lvol_uuid).await;
                }
                // A leg that already exists and does not fit is the whole
                // volume's ALREADY_EXISTS (CSI); wrapping it as INTERNAL made
                // the CO retry an answer that cannot change (csi-sanity r3).
                return Err(match e {
                    MinimalStateError::AlreadyExists { message } => MinimalStateError::AlreadyExists {
                        message: format!("replica {}: {}", i + 1, message),
                    },
                    e => MinimalStateError::InternalError {
                        message: format!("Failed to create replica {}: {}", i + 1, e),
                    },
                });
            }
        };

        let replica_count = replicas.len();
        info!(replica_count, volume_id, "[DRIVER] Created replicas for volume");

        // Step 3: Return result with replica metadata
        // This will be stored in PV annotations by CSI controller
        Ok(VolumeCreationResult {
            volume_id: volume_id.to_string(),
            size_bytes,
            replicas,
        })
    }

    /// Create single-replica volume. `preferred_nodes` steers placement
    /// toward the CSI topology hint (WaitForFirstConsumer's selected node)
    /// when it has capacity; `&[]` preserves the historical max-free pick.
    async fn create_single_replica_volume(
        &self,
        volume_id: &str,
        size_bytes: u64,
        thin_provision: bool,
        preferred_nodes: &[String],
    ) -> Result<VolumeCreationResult, MinimalStateError> {
        // Select node dynamically using capacity cache
        let node_name = match self.select_node_for_single_replica(size_bytes, preferred_nodes).await {
            Ok(node) => node,
            Err(e) => {
                let err = e.to_string();
                error!(err, "[DRIVER] Failed to select node");
                return Err(e);
            }
        };
        
        // Get disks that have been initialized with LVS on selected node
        let initialized_disks = self.get_initialized_disks_from_node(&node_name).await?;
        if initialized_disks.is_empty() {
            // Release capacity reservation
            self.capacity_cache.release_capacity(&node_name, size_bytes).await;
            return Err(MinimalStateError::InsufficientCapacity { 
                required: size_bytes, 
                available: 0 
            });
        }
        
        // Find a disk with enough free space
        let selected_disk = initialized_disks.iter()
            .find(|d| d.free_space >= size_bytes)
            .ok_or_else(|| {
                // Release capacity reservation
                let node = node_name.clone();
                let size = size_bytes;
                let cache = self.capacity_cache.clone();
                tokio::spawn(async move {
                    cache.release_capacity(&node, size).await;
                });
                MinimalStateError::InsufficientCapacity { 
                    required: size_bytes, 
                    available: initialized_disks.iter().map(|d| d.free_space).max().unwrap_or(0)
                }
            })?;
        
        let lvs_name = selected_disk.lvs_name.as_ref()
            .ok_or_else(|| MinimalStateError::InternalError { 
                message: "Selected disk has no LVS name".to_string() 
            })?;
        
        let device_name = &selected_disk.device_name;
        let free_gb = selected_disk.free_space / (1024*1024*1024);
        info!(device_name, lvs_name, free_gb, node_name, "[DRIVER] Selected disk");
        
        // Create logical volume on existing LVS
        let lvol_uuid = match self.create_lvol(&node_name, lvs_name, volume_id, size_bytes, thin_provision).await {
            Ok(uuid) => uuid,
            Err(e) => {
                // Release capacity reservation on failure
                self.capacity_cache.release_capacity(&node_name, size_bytes).await;
                return Err(e);
            }
        };
        
        // Invalidate cache entry to force refresh on next query
        // This ensures next volume creation sees accurate capacity
        // Combined with 60s background refresh, this provides:
        // - Immediate accuracy after volume creation (invalidation)
        // - External changes detected within 60s (background refresh)
        self.capacity_cache.invalidate(&node_name).await;

        // Fetch node UID for replica tracking
        let node_uid = match self.get_node_uid(&node_name).await {
            Ok(uid) => uid,
            Err(e) => {
                let err = e.to_string();
                warn!(node_name, err, "[DRIVER] Failed to get node UID, using empty");
                String::new()
            }
        };

        info!(volume_id, lvol_uuid, "[DRIVER] Volume created successfully");

        // Return full volume creation result with metadata
        Ok(VolumeCreationResult {
            volume_id: volume_id.to_string(),
            size_bytes,
            replicas: vec![ReplicaInfo {
                node_name: node_name.to_string(),
                node_uid,
                disk_pci_address: selected_disk.pci_address.clone(),
                lvol_uuid: lvol_uuid.clone(),
                lvol_name: crate::identity::lvol_name(volume_id),
                lvs_name: lvs_name.clone(),
                nqn: None,
                target_ip: None,
                target_port: None,
                health: "online".to_string(),
            }],
        })
    }

    /// CreateVolume's entry: [`Self::create_volume`] as one detached flight
    /// per volume name (crate::single_flight). The external-provisioner
    /// cancels CreateVolume at its --timeout; a thick volume is zeroed as it
    /// is created and can outlast many such deadlines. The cancelled RPC
    /// leaves the create running, and its retry joins it.
    pub async fn create_volume_once(
        &self,
        volume_id: &str,
        size_bytes: u64,
        replica_count: u32,
        thin_provision: bool,
        preferred_nodes: &[String],
    ) -> Result<VolumeCreationResult, MinimalStateError> {
        use crate::single_flight::Joined;
        let driver = self.clone();
        let (vid, nodes) = (volume_id.to_string(), preferred_nodes.to_vec());
        let work = move || async move {
            driver
                .create_volume(&vid, size_bytes, replica_count, thin_provision, &nodes)
                .await
        };
        match self
            .create_flights
            .run(volume_id, (size_bytes, replica_count, thin_provision), work)
            .await
        {
            Joined::Done(result) => result,
            Joined::ParamsDiffer => Err(MinimalStateError::AlreadyExists {
                message: format!(
                    "a create of {volume_id} with a different size, replica count or \
                     thinProvision is already running"
                ),
            }),
            Joined::Lost => Err(MinimalStateError::InternalError {
                message: format!("the create task for {volume_id} ended without a result"),
            }),
        }
    }

    /// Create volume using minimal state architecture (routing to single or multi-replica).
    ///
    /// `preferred_nodes` is the CSI topology hint (WaitForFirstConsumer's
    /// selected node). A single replica goes on the first preferred node
    /// with room; a multi-replica volume puts its first leg there, so the
    /// consumer's raid has a local base, and spreads the rest
    /// ([`pick_replica_nodes`]). Pass `&[]` for topology-unaware callers.
    pub async fn create_volume(&self, volume_id: &str, size_bytes: u64, replica_count: u32, thin_provision: bool, preferred_nodes: &[String]) -> Result<VolumeCreationResult, MinimalStateError> {
        debug!(volume_id, size_bytes, replica_count, thin_provision, "[DRIVER] Creating volume");

        // Route based on replica count
        if replica_count == 1 {
            // Single replica: Use existing path (zero changes to existing logic)
            return self.create_single_replica_volume(volume_id, size_bytes, thin_provision, preferred_nodes).await;
        }

        // Multi-replica: RAID 1 requires minimum 2 replicas
        if replica_count < 2 {
            return Err(MinimalStateError::InvalidParameter {
                message: "RAID 1 requires minimum 2 replicas".to_string()
            });
        }

        // Create distributed multi-replica volume
        let result = self.create_distributed_multi_replica_volume(
            volume_id,
            size_bytes,
            replica_count,
            thin_provision,
            preferred_nodes,
        ).await?;

        // Add replica node labels to PV for node-based discovery on restart
        // This enables nodes to find which volumes have local replicas when they come back online
        if let Err(e) = self.add_replica_node_labels(volume_id, &result.replicas).await {
            // Log but don't fail - labels are for optimization, not critical path
            let err = e.to_string();
            warn!(err, "[DRIVER] Failed to add replica node labels (non-fatal)");
        }

        Ok(result)
    }

    /// Get SPDK RPC URL for a specific node (simplified)
    pub async fn get_rpc_url_for_node(&self, node_name: &str) -> Result<String, Status> {
        // For minimal state, we'll use a simple pattern
        // In production, this would query the kubernetes API to find the pod IP
        let url = format!("http://{}:8081/api/spdk/rpc", node_name);
        
        // Cache for efficiency
        let mut cache = self.spdk_node_urls.lock().await;
        cache.insert(node_name.to_string(), url.clone());
        
        Ok(url)
    }

    /// Get node IP address (simplified)
    pub async fn get_node_ip(&self, node_name: &str) -> Result<String, Status> {
        let nodes_api: Api<k8sNode> = Api::all(self.kube_client.clone());
        let node = nodes_api.get(node_name).await
            .map_err(|e| Status::internal(format!("Failed to get node {}: {}", node_name, e)))?;

        if let Some(status) = &node.status {
            if let Some(addresses) = &status.addresses {
                // Prefer InternalIP
                for address in addresses {
                    if address.type_ == "InternalIP" {
                        return Ok(address.address.clone());
                    }
                }
                // Fallback to first address
                if let Some(addr) = addresses.first() {
                    return Ok(addr.address.clone());
                }
            }
        }

        Err(Status::not_found(format!("No IP address found for node {}", node_name)))
    }

    /// The transport of this cluster's node-to-node legs. `nvmeof_transport`
    /// is set once, in `main`, from [`crate::leg_fabric::LegTransport`], so a
    /// value that does not parse here is a construction bug, not a setting.
    pub fn leg_transport(&self) -> crate::leg_fabric::LegTransport {
        crate::leg_fabric::LegTransport::from_trtype(&self.nvmeof_transport).unwrap_or_else(|| {
            panic!("nvmeof_transport {:?} is not a leg transport", self.nvmeof_transport)
        })
    }

    /// Where `node_name`'s legs listen, and where other nodes attach to
    /// them (leg_fabric). With no `FLINT_LEG_INTERFACE` this is the node's
    /// InternalIP, as it always was. With one, the node's own agent answers
    /// with its address on that interface: only that node can read it, and
    /// nothing keeps a copy that could go stale.
    pub async fn get_leg_ip(&self, node_name: &str) -> Result<String, Status> {
        match crate::leg_fabric::leg_interface().map_err(Status::failed_precondition)? {
            None => self.get_node_ip(node_name).await,
            Some(iface) => {
                let reply = self
                    .get_node_agent(node_name, crate::leg_fabric::LEG_ADDRESS_PATH)
                    .await
                    .map_err(|e| {
                        Status::unavailable(format!(
                            "leg address of node {} (interface {}): {}",
                            node_name, iface, e
                        ))
                    })?;
                crate::leg_fabric::parse_leg_address_reply(&reply)
                    .map(|a| a.to_string())
                    .map_err(|e| Status::internal(format!("node {}: {}", node_name, e)))
            }
        }
    }

    /// Get node UID from Kubernetes API
    /// Used to create unique labels for replica tracking on PVs
    pub async fn get_node_uid(&self, node_name: &str) -> Result<String, Status> {
        let nodes_api: Api<k8sNode> = Api::all(self.kube_client.clone());
        let node = nodes_api.get(node_name).await
            .map_err(|e| Status::internal(format!("Failed to get node {}: {}", node_name, e)))?;

        node.metadata.uid
            .ok_or_else(|| Status::not_found(format!("No UID found for node {}", node_name)))
    }

    /// Add replica node labels to PV for node-based discovery on restart
    /// Labels format: disk.chert.us/replica-{node_uid}=true
    /// Also seeds the per-replica sync-state annotation (incremental-rebuild
    /// phase 1) — all replicas in_sync at creation. Best effort either way:
    /// the node agent's reconcile/monitor lazily rebuilds both.
    pub async fn add_replica_node_labels(
        &self,
        volume_id: &str,
        replicas: &[ReplicaInfo],
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let record = crate::replica_sync::VolumeSyncRecord::initial(replicas);
        self.seed_replica_record(volume_id, replicas, &record).await
    }

    /// The labels of [`Self::add_replica_node_labels`] plus a caller-built
    /// sync record — the multi-replica restore seeds its placeholder legs
    /// STALE (2026-10-27). Best effort: the PV may not exist yet (the
    /// provisioner writes it after CreateVolume returns), which is why a
    /// restore ALSO carries the seeded-stale list in volumeAttributes.
    pub async fn seed_replica_record(
        &self,
        volume_id: &str,
        replicas: &[ReplicaInfo],
        sync_record: &crate::replica_sync::VolumeSyncRecord,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use k8s_openapi::api::core::v1::PersistentVolume;
        use kube::api::{Patch, PatchParams};

        debug!(volume_id, "[DRIVER] Adding replica node labels to PV");

        let pvs: Api<PersistentVolume> = Api::all(self.kube_client.clone());

        // Build labels map with node UIDs
        let mut labels = serde_json::Map::new();
        for replica in replicas {
            if !replica.node_uid.is_empty() {
                let label_key = format!("disk.chert.us/replica-{}", replica.node_uid);
                labels.insert(label_key, serde_json::json!("true"));
                let node_name = &replica.node_name;
                let node_uid = &replica.node_uid;
                debug!(node_name, node_uid, "[DRIVER] Adding label for node");
            }
        }

        if labels.is_empty() {
            warn!("[DRIVER] No valid node UIDs found, skipping label patching");
            return Ok(());
        }

        let patch = serde_json::json!({
            "metadata": {
                "labels": labels,
                "annotations": {
                    crate::replica_sync::SYNC_STATE_ANNOTATION: sync_record.to_annotation()
                }
            }
        });

        // Retry with backoff - PV may not exist yet if external-provisioner hasn't created it
        for attempt in 1..=3 {
            match pvs.patch(volume_id, &PatchParams::default(), &Patch::Merge(&patch)).await {
                Ok(_) => {
                    let label_count = labels.len();
                    info!(volume_id, label_count, "[DRIVER] Replica node labels added to PV");
                    return Ok(());
                }
                // Absent is not transient here: the external-provisioner
                // writes the PV from CreateVolume's response, after the call
                // returns, so waiting inside a create cannot help -- the two
                // sleeps cost every replicated create ~2 s (csi-sanity r3,
                // 2026-10-28).
                Err(kube::Error::Api(ae)) if ae.code == 404 => {
                    return Err(format!("PV {volume_id} not written yet: {}", ae.message).into());
                }
                Err(e) if attempt < 3 => {
                    let err = e.to_string();
                    warn!(attempt, err, "[DRIVER] Failed to patch PV, retrying");
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
                Err(e) => {
                    let err = e.to_string();
                    error!(attempt, err, "[DRIVER] Failed to add replica labels after retries");
                    return Err(format!("Failed to add replica labels: {}", e).into());
                }
            }
        }

        Ok(())
    }

    /// Get current node IP (cached)
    pub async fn get_current_node_ip(&self) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        let node_id = &self.node_id;
        debug!(node_id, "[MINIMAL_DRIVER] Getting IP for node");
        Ok(self.get_node_ip(&self.node_id).await
            .map_err(|e| format!("Failed to get node IP: {}", e))?)
    }

    /// Call Node Agent HTTP API (CONTROLLER pattern - not direct SPDK)
    /// GET twin of [`call_node_agent`] for the agent's read-only routes
    /// (`/api/snapshots/list` is `warp::get()` — POSTing it 405s, and the
    /// callers' per-node `continue` swallowed that silently: the
    /// name-sweep delete leaked the lvol it reported deleting. Found live
    /// 2026-07-06 on runn.)
    pub async fn get_node_agent(&self, node_name: &str, endpoint: &str) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        debug!(node_name, endpoint, "[CONTROLLER_HTTP] GET node agent");
        let node_agent_url = self.get_node_agent_url(node_name).await?;
        let full_url = format!("{}{}", node_agent_url, endpoint);
        let response = node_agent_http_client()?.get(&full_url).send().await?;
        if !response.status().is_success() {
            let error_text = response.text().await?;
            return Err(format!("Node agent HTTP GET failed: {}", error_text).into());
        }
        Ok(response.json().await?)
    }

    pub async fn call_node_agent(&self, node_name: &str, endpoint: &str, payload: &Value) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        self.call_node_agent_timeout(node_name, endpoint, payload, None).await
    }

    /// [`Self::call_node_agent`] with a request timeout of its own, for a
    /// call whose node-side work scales with its arguments (a thick lvol is
    /// zeroed as it is created); None = the client's default.
    pub async fn call_node_agent_timeout(
        &self,
        node_name: &str,
        endpoint: &str,
        payload: &Value,
        timeout: Option<std::time::Duration>,
    ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        debug!(node_name, endpoint, "[CONTROLLER_HTTP] Calling node agent");
        
        // Get the node agent URL (HTTP, not direct SPDK socket)
        let node_agent_url = self.get_node_agent_url(node_name).await?;
        let full_url = format!("{}{}", node_agent_url, endpoint);
        
        let http_client = node_agent_http_client()?;

        // All endpoints use POST (RPC-style communication)
        let mut request = http_client.post(&full_url).json(payload);
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        let response = request.send().await?;

        if !response.status().is_success() {
            let error_text = response.text().await?;
            return Err(format!("Node agent HTTP call failed: {}", error_text).into());
        }

        let json_response: Value = response.json().await?;
        Ok(json_response)
    }

    /// Get node agent HTTP URL (not SPDK socket)
    async fn get_node_agent_url(&self, node_name: &str) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        // Check cache first
        {
            let cache = self.spdk_node_urls.lock().await;
            if let Some(url) = cache.get(node_name) {
                return Ok(url.clone());
            }
        }

        // Find the node agent pod IP
        let pod_ip = self.get_node_agent_pod_ip(node_name).await?;
        let node_agent_port = std::env::var("NODE_AGENT_PORT").unwrap_or("9081".to_string());
        let node_agent_url = format!("http://{}", crate::netaddr::join(&pod_ip, &node_agent_port));
        
        // Cache it
        {
            let mut cache = self.spdk_node_urls.lock().await;
            cache.insert(node_name.to_string(), node_agent_url.clone());
        }
        
        Ok(node_agent_url)
    }

    /// Find node agent pod IP via Kubernetes API
    async fn get_node_agent_pod_ip(&self, node_name: &str) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        use kube::{api::ListParams, Api};
        use k8s_openapi::api::core::v1::Pod;
        
        let pods_api: Api<Pod> = Api::namespaced(self.kube_client.clone(), &self.target_namespace);
        let list_params = ListParams::default()
            .labels("app=flint-csi-node")
            .fields(&format!("spec.nodeName={}", node_name));
            
        let pods = pods_api.list(&list_params).await?;
        
        for pod in pods.items {
            if let Some(status) = pod.status {
                if let Some(pod_ip) = status.pod_ip {
                    debug!(node_name, pod_ip, "[CONTROLLER_HTTP] Found node agent");
                    return Ok(pod_ip);
                }
            }
        }
        
        Err(format!("No node agent pod found for node {}", node_name).into())
    }

    /// Initialize blobstore on a disk (CONTROLLER calls Node Agent via HTTP)
    pub async fn initialize_blobstore(&self, node_name: &str, disk_pci_address: &str) -> Result<String, MinimalStateError> {
        debug!(node_name, disk_pci_address, "[CONTROLLER] Requesting blobstore initialization");

        let payload = json!({
            "pci_address": disk_pci_address
        });

        let response = self.call_node_agent(node_name, "/api/disks/initialize_blobstore", &payload).await
            .map_err(|e| MinimalStateError::SpdkRpcError { 
                message: format!("Failed to initialize blobstore via node agent: {}", e) 
            })?;

        let lvs_name = response["lvs_name"].as_str()
            .ok_or_else(|| MinimalStateError::SpdkRpcError { 
                message: "No LVS name in node agent response".to_string() 
            })?
            .to_string();

        info!(lvs_name, "[CONTROLLER] Blobstore initialized via node agent");
        Ok(lvs_name)
    }

    /// Create logical volume (CONTROLLER calls Node Agent via HTTP)  
    pub async fn create_lvol(&self, node_name: &str, lvs_name: &str, volume_id: &str, size_bytes: u64, thin_provision: bool) -> Result<String, MinimalStateError> {
        debug!(node_name, lvs_name, volume_id, thin_provision, "[CONTROLLER] Requesting lvol creation");
        
        let payload = json!({
            "lvs_name": lvs_name,
            "volume_id": volume_id,
            "size_bytes": size_bytes,
            "thin_provision": thin_provision
        });

        // A thick lvol is zeroed as it is created: the node's RPC deadline
        // scales with the size (spdk_native::lvol_alloc_deadline), and this
        // request outlives it by a margin for the agent's own calls.
        let timeout = (!thin_provision).then(|| {
            crate::spdk_native::lvol_alloc_deadline("bdev_lvol_create", size_bytes, false)
                + std::time::Duration::from_secs(60)
        });
        let response = match self
            .call_node_agent_timeout(node_name, "/api/volumes/create_lvol", &payload, timeout)
            .await
        {
            Ok(response) => response,
            // An lvol of this name already exists or is still being created:
            // a create that ran before -- this controller restarted mid-create,
            // or a retry's flight was lost. Never a second volume.
            Err(e) if e.to_string().contains("File exists") => {
                return self.adopt_existing_lvol(node_name, lvs_name, volume_id, size_bytes).await;
            }
            Err(e) => {
                return Err(MinimalStateError::SpdkRpcError {
                    message: format!("Failed to create lvol via node agent: {}", e)
                })
            }
        };

        let lvol_uuid = response["lvol_uuid"].as_str()
            .ok_or_else(|| MinimalStateError::SpdkRpcError { 
                message: "No lvol_uuid in node agent response".to_string() 
            })?
            .to_string();

        info!(lvol_uuid, "[CONTROLLER] Lvol created via node agent");
        Ok(lvol_uuid)
    }

    /// The lvol `volume_id` names on `lvs_name`, which a create found already
    /// there: its uuid when it is a finished lvol of at least `size_bytes`;
    /// [`MinimalStateError::InProgress`] when SPDK still holds it pending (a
    /// thick create zeroing) -- the CO retries.
    async fn adopt_existing_lvol(
        &self,
        node_name: &str,
        lvs_name: &str,
        volume_id: &str,
        size_bytes: u64,
    ) -> Result<String, MinimalStateError> {
        let alias = format!("{}/{}", lvs_name, crate::identity::lvol_name(volume_id));
        let payload = json!({ "method": "bdev_get_bdevs", "params": { "name": alias } });
        // The entry that carries this alias -- never "the first one": an
        // unfiltered answer must not adopt another volume's lvol.
        let found = self
            .call_node_agent(node_name, "/api/spdk/rpc", &payload)
            .await
            .ok()
            .and_then(|r| bdev_with_alias(&r["result"], &alias).cloned());
        match found.as_ref().and_then(existing_lvol_fits(size_bytes)) {
            Some(uuid) => {
                info!(node_name, alias, uuid, "[CONTROLLER] Lvol already created (an earlier create of this volume): adopting it");
                Ok(uuid)
            }
            None if found.is_some() => Err(MinimalStateError::AlreadyExists {
                message: format!("{alias} exists on {node_name} but is smaller than the {size_bytes} bytes requested"),
            }),
            None => Err(MinimalStateError::InProgress {
                message: format!("{alias} on {node_name} is still being created (a thick volume is zeroed as it is created); retry"),
            }),
        }
    }

    /// The lvol named `lvol_name` on any lvstore of `node_name`, or `None`
    /// when no lvstore there holds one. A restore or clone that finds its
    /// clone name taken reads back what an earlier attempt of the same create
    /// made. Only "no such device" counts as absent: any other failure is
    /// returned, never read as "not there".
    pub async fn find_lvol_by_name(
        &self,
        node_name: &str,
        lvol_name: &str,
    ) -> Result<Option<FoundLvol>, MinimalStateError> {
        let rpc_failed = |e: Box<dyn std::error::Error + Send + Sync>| MinimalStateError::SpdkRpcError {
            message: format!("looking up {lvol_name} on {node_name}: {e}"),
        };
        let stores = self
            .call_node_agent(node_name, "/api/spdk/rpc", &json!({ "method": "bdev_lvol_get_lvstores" }))
            .await
            .map_err(rpc_failed)?;
        for lvs in stores["result"].as_array().into_iter().flatten() {
            let Some(lvs_name) = lvs["name"].as_str() else { continue };
            let alias = format!("{lvs_name}/{lvol_name}");
            let payload = json!({ "method": "bdev_get_bdevs", "params": { "name": alias } });
            match self.call_node_agent(node_name, "/api/spdk/rpc", &payload).await {
                Ok(r) => {
                    if let Some(found) = found_lvol(&r["result"], lvs_name, lvol_name) {
                        return Ok(Some(found));
                    }
                }
                Err(e) if crate::guarded_destroy::probe_error_is_missing(&e.to_string()) => {}
                Err(e) => return Err(rpc_failed(e)),
            }
        }
        Ok(None)
    }

    /// Delete logical volume (CONTROLLER calls Node Agent via HTTP)
    pub async fn delete_lvol(&self, node_name: &str, lvol_uuid: &str) -> Result<(), MinimalStateError> {
        debug!(node_name, lvol_uuid, "[CONTROLLER] Requesting lvol deletion");

        let payload = json!({
            "lvol_uuid": lvol_uuid
        });

        self.call_node_agent(node_name, "/api/volumes/delete_lvol", &payload).await
            .map_err(|e| MinimalStateError::SpdkRpcError { 
                message: format!("Failed to delete lvol via node agent: {}", e) 
            })?;

        info!(lvol_uuid, "[CONTROLLER] Lvol deleted via node agent");
        Ok(())
    }

    /// Every lvol on `node_name` that belongs to `volume_id`, as
    /// `(name, uuid)`. Ownership is decided by [`identity::classify_lvol`] —
    /// the same name authority the orphan sweep trusts — so this finds a leg
    /// whose UUID changed under us (catch-up rebuild) and the
    /// `epoch-<vol>-<n>` snapshots that no record tracks at all.
    ///
    /// F51: `DeleteVolume` used to work purely from the UUIDs recorded on the
    /// PV, so a rebuilt leg read as "already gone" and epochs were never
    /// considered. Names are stable across rebuilds by construction; UUIDs
    /// are not.
    pub async fn list_volume_lvols(
        &self,
        node_name: &str,
        volume_id: &crate::identity::StorageId,
    ) -> Result<Vec<(String, String)>, MinimalStateError> {
        let payload = json!({ "method": "bdev_lvol_get_lvols", "params": {} });
        let resp = self
            .call_node_agent(node_name, "/api/spdk/rpc", &payload)
            .await
            .map_err(|e| MinimalStateError::SpdkRpcError {
                message: format!("Failed to list lvols via node agent: {}", e),
            })?;

        let mut owned = Vec::new();
        for entry in resp["result"].as_array().into_iter().flatten() {
            let (Some(name), Some(uuid)) = (entry["name"].as_str(), entry["uuid"].as_str()) else {
                continue;
            };
            if crate::identity::lvol_belongs_to(name, volume_id) {
                owned.push((name.to_string(), uuid.to_string()));
            }
        }
        Ok(owned)
    }

    /// Delete every lvol on `node_name` owned by `volume_id`. Returns
    /// `(deleted, failed)`. Never errors on a per-lvol failure — the orphan
    /// sweep is the backstop — but the caller must report the counts rather
    /// than claim unconditional success (F51).
    pub async fn sweep_volume_lvols(
        &self,
        node_name: &str,
        volume_id: &crate::identity::StorageId,
    ) -> (usize, usize) {
        let owned = match self.list_volume_lvols(node_name, volume_id).await {
            Ok(v) => v,
            Err(e) => {
                warn!(node_name, volume_id = volume_id.as_str(), error = %e,
                    "[CONTROLLER] Could not list lvols for teardown sweep — leaving them to the orphan sweep");
                return (0, 0);
            }
        };
        let (mut deleted, mut failed) = (0, 0);
        for (name, uuid) in teardown_order(volume_id, owned) {
            match self.delete_lvol(node_name, &uuid).await {
                Ok(()) => {
                    info!(node_name, lvol = %name, "[CONTROLLER] Teardown sweep deleted lvol (F51)");
                    deleted += 1;
                }
                Err(e) => {
                    warn!(node_name, lvol = %name, error = %e,
                        "[CONTROLLER] Teardown sweep could not delete lvol — orphan sweep will retry");
                    failed += 1;
                }
            }
        }
        (deleted, failed)
    }

    /// ControllerPublish's NOT_FOUND for a node that does not exist (the CSI
    /// node id is the Kubernetes node name, `spec.nodeName`); UNAVAILABLE
    /// when the API cannot say. Publishing to a made-up node id used to
    /// succeed (csi-sanity, 2026-10-28).
    pub async fn require_node(&self, node_id: &str) -> Result<(), Status> {
        let nodes: Api<k8sNode> = Api::all(self.kube_client.clone());
        match nodes.get_opt(node_id).await {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(Status::not_found(format!("node {node_id} does not exist"))),
            Err(e) => Err(Status::unavailable(format!("cannot read node {node_id}: {e}"))),
        }
    }

    /// DeleteVolume for a volume that no PV names (a successful PV list
    /// proved it): nothing records where its lvols live, so look on every
    /// node and delete what the volume owns by name, in [`teardown_order`]
    /// (never a user snapshot). A node whose lvols cannot be listed is skipped and
    /// named in the log; with the PV absent, the orphan sweep on that node
    /// reaps them (the F51 backstop). `Err` when a listed lvol could not
    /// be deleted: the volume is still on disk, so the CO must retry.
    pub async fn delete_unrecorded_volume_lvols(
        &self,
        volume_id: &crate::identity::StorageId,
    ) -> Result<usize, String> {
        let nodes = self
            .get_all_nodes()
            .await
            .map_err(|e| format!("cannot list nodes to find {volume_id}'s lvols: {e}"))?;
        let mut deleted = 0;
        let mut failed = Vec::new();
        for node in &nodes {
            let owned = match self.list_volume_lvols(node, volume_id).await {
                Ok(v) => v,
                Err(e) => {
                    warn!(node_name = %node, volume_id = volume_id.as_str(), error = %e,
                        "[CONTROLLER] Could not list lvols for a PV-less delete -- leaving them to the orphan sweep");
                    continue;
                }
            };
            for (name, uuid) in teardown_order(volume_id, owned) {
                match self.delete_lvol(node, &uuid).await {
                    Ok(()) => {
                        info!(node_name = %node, lvol = %name, "[CONTROLLER] PV-less delete removed lvol");
                        deleted += 1;
                    }
                    Err(e) => failed.push(format!("{node}/{name}: {e}")),
                }
            }
        }
        if failed.is_empty() {
            Ok(deleted)
        } else {
            Err(format!("could not delete {}", failed.join("; ")))
        }
    }

    /// Check if backing storage exists on a node (for graceful deletion)
    /// Returns Ok(true) if storage exists, Ok(false) if not found or node unreachable
    /// This is used during volume deletion to handle cases where:
    /// - Memory disk was destroyed (SPDK pod restart)
    /// - NVMe disk failed or was removed
    /// - Node is offline
    pub async fn check_backing_storage_exists(&self, node_name: &str, lvol_uuid: &str) -> Result<bool, MinimalStateError> {
        debug!(node_name, lvol_uuid, "[CONTROLLER] Checking if backing storage exists");

        let payload = json!({
            "lvol_uuid": lvol_uuid
        });

        match self.call_node_agent(node_name, "/api/volumes/check_exists", &payload).await {
            Ok(response) => {
                // Parse the response
                let exists = response["exists"].as_bool().unwrap_or(false);

                if let Some(warning) = response["warning"].as_str() {
                    warn!(warning, "[CONTROLLER] Storage check warning");
                }

                let status = if exists { "exists" } else { "not found" };
                debug!(lvol_uuid, node_name, status, "[CONTROLLER] Backing storage check result");

                Ok(exists)
            }
            Err(e) => {
                // Node agent unreachable - treat as storage gone
                // This handles the case where:
                // - Node is offline
                // - Node agent pod is down
                // - Network partition
                let err = e.to_string();
                warn!(node_name, err, "[CONTROLLER] Could not reach node to check storage");
                debug!("[CONTROLLER] Treating as storage unavailable (node unreachable)");
                Ok(false)
            }
        }
    }

    /// Check health of backing storage on a node
    /// Returns detailed health information for volume monitoring
    pub async fn check_backing_storage_health(&self, node_name: &str, lvol_uuid: &str) -> Result<BackingStorageHealth, MinimalStateError> {
        debug!(node_name, lvol_uuid, "[CONTROLLER] Checking backing storage health");

        let payload = json!({
            "lvol_uuid": lvol_uuid
        });

        match self.call_node_agent(node_name, "/api/volumes/check_health", &payload).await {
            Ok(response) => {
                let health = BackingStorageHealth {
                    exists: response["exists"].as_bool().unwrap_or(false),
                    healthy: response["healthy"].as_bool().unwrap_or(false),
                    message: response["message"].as_str().unwrap_or("Unknown").to_string(),
                    node_reachable: true,
                };

                let exists = health.exists;
                let healthy = health.healthy;
                let message = &health.message;
                if healthy {
                    debug!(exists, healthy, message, "[CONTROLLER] Storage health check result");
                } else {
                    warn!(exists, healthy, message, "[CONTROLLER] Storage health check result");
                }

                Ok(health)
            }
            Err(e) => {
                // Node agent unreachable
                let err = e.to_string();
                error!(node_name, err, "[CONTROLLER] Could not reach node for health check");
                Ok(BackingStorageHealth {
                    exists: false,
                    healthy: false,
                    message: format!("Node unreachable: {}", e),
                    node_reachable: false,
                })
            }
        }
    }

    /// Force unstage volume if it's still staged (defensive cleanup for when NodeUnstageVolume wasn't called)
    pub async fn force_unstage_volume_if_needed(&self, node_name: &str, volume_id: &str, ublk_id: u32) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        debug!(volume_id, node_name, "[DEFENSIVE] Checking if volume is still staged");
        
        // Request node agent to check and unstage if needed
        let payload = json!({
            "volume_id": volume_id,
            "ublk_id": ublk_id,
            "force": false  // Don't force if not needed
        });
        
        match self.call_node_agent(node_name, "/api/volumes/force_unstage", &payload).await {
            Ok(response) => {
                if let Some(was_staged) = response["was_staged"].as_bool() {
                    if was_staged {
                        info!("[DEFENSIVE] Volume was staged - successfully unstaged");
                    } else {
                        debug!("[DEFENSIVE] Volume was not staged - no action needed");
                    }
                }
                Ok(())
            }
            Err(e) => {
                let err = e.to_string();
                warn!(err, "[DEFENSIVE] Force unstage check failed");
                // Don't fail - this is best effort
                Ok(())
            }
        }
    }

    /// Aggressive cleanup for stuck volumes (last resort)
    pub async fn force_cleanup_volume(&self, node_name: &str, volume_id: &str, ublk_id: u32) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        debug!(volume_id, node_name, "[AGGRESSIVE] Force cleaning up volume");
        
        let payload = json!({
            "volume_id": volume_id,
            "ublk_id": ublk_id,
            "force": true  // Force cleanup even if errors
        });
        
        self.call_node_agent(node_name, "/api/volumes/force_unstage", &payload).await?;
        
        info!("[AGGRESSIVE] Force cleanup completed");
        Ok(())
    }

    // (create_nvmeof_target deleted 2026-07-28, P3 audit: dead code — zero
    // callers, and its /api/nvmeof/{create_subsystem,add_namespace,
    // add_listener} routes never existed either, so every invocation would
    // have 404ed. Its three `contains("already exists")` guards were
    // F48-class traps besides: SPDK v26.05 reports a duplicate create as
    // "-32603 Unable to create subsystem" and a duplicate listener as
    // "-32602 Invalid parameters" — no matchable text. The live export
    // path is nvmeof_export::ensure_export, which probes instead.)

    // (cleanup_nvmeof_target deleted 2026-07-22: dead code — zero callers,
    // and it POSTed /api/nvmeof/delete_subsystem, a route that never
    // existed, so every invocation would have 404ed. Historical bypass
    // fossil noted in the C1 review; removal shrinks the destruction
    // surface the guarded_destroy lint polices.)

    /// Create ublk device (simplified - keeping core functionality)
    /// Legacy public method - kept for backward compatibility
    pub async fn create_ublk_device(&self, bdev_name: &str, ublk_id: u32) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        let volume_id = format!("ublk-{}", ublk_id);  // Dummy volume ID for legacy calls
        let info = self.create_ublk_block_device(bdev_name, &volume_id, ublk_id).await?;
        Ok(info.device_path)
    }

    /// Create ublk block device (internal implementation)
    async fn create_ublk_block_device(&self, bdev_name: &str, _volume_id: &str, ublk_id: u32) -> Result<BlockDeviceInfo, Box<dyn std::error::Error + Send + Sync>> {
        debug!(bdev_name, ublk_id, "[MINIMAL_UBLK] Creating ublk device");

        // Note: ublk target is initialized by node agent on startup
        // No need to call ensure_ublk_target() here

        // Performance tuning: Use multiple queues for better parallelism
        // num_queues: Match number of CPU cores for optimal throughput
        // queue_depth: Higher depth allows more outstanding I/O operations
        let num_queues = std::env::var("UBLK_NUM_QUEUES")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(4); // Default: 4 queues for good parallelism

        let queue_depth = std::env::var("UBLK_QUEUE_DEPTH")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(256); // Default: 256 for better pipeline depth

        println!("🔧 [UBLK_PERF] Using num_queues={}, queue_depth={}", num_queues, queue_depth);

        let ublk_params = json!({
            "method": "ublk_start_disk",
            "params": {
                "bdev_name": bdev_name,
                "ublk_id": ublk_id,
                "num_queues": num_queues,
                "queue_depth": queue_depth
            }
        });

        let response = self.call_node_agent(&self.node_id, "/api/ublk/create", &ublk_params).await?;

        // The agent allocates the REAL id — the kernel bounds ADD_DEV ids
        // to ublks_max (default 64), so the hashed id above is only a
        // legacy hint. The actual id rides back in the response and is
        // what lands in the PV annotation for unstage/rehydration.
        let ublk_id = response
            .get("ublk_id")
            .and_then(|v| v.as_u64())
            .map(|v| v as u32)
            .unwrap_or(ublk_id);
        let device_path = format!("/dev/ublkb{}", ublk_id);

        // Wait for device to appear
        for attempt in 1..=30 {
            if std::path::Path::new(&device_path).exists() {
                println!("✅ [MINIMAL_UBLK] Device created: {}", device_path);
                return Ok(BlockDeviceInfo {
                    device_path,
                    backend_type: BlockDeviceBackend::Ublk,
                    cleanup_data: CleanupData::Ublk { ublk_id },
                });
            }

            if attempt % 10 == 0 {
                println!("🔧 [MINIMAL_UBLK] Waiting for device... ({}/30)", attempt);
            }

            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }

        Err(format!("Device {} did not appear after 3 seconds", device_path).into())
    }

    /// Delete ublk device (simplified)
    /// Legacy public method - kept for backward compatibility
    pub async fn delete_ublk_device(&self, ublk_id: u32) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.delete_ublk_block_device(ublk_id).await
    }

    /// Delete ublk block device (internal implementation)
    async fn delete_ublk_block_device(&self, ublk_id: u32) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        println!("🗑️ [MINIMAL_UBLK] Deleting ublk device with ID: {}", ublk_id);

        let delete_params = json!({
            "method": "ublk_stop_disk",
            "params": {
                "ublk_id": ublk_id
            }
        });

        match self.call_node_agent(&self.node_id, "/api/ublk/delete", &delete_params).await {
            Ok(_) => println!("✅ [MINIMAL_UBLK] Successfully deleted ublk device: {}", ublk_id),
            Err(e) => {
                println!("⚠️ [MINIMAL_UBLK] Failed to delete device (may not exist): {}", e);
                // Don't fail - cleanup is best effort
            }
        }

        Ok(())
    }

    /// Stop whatever ublk disk serves `bdev_name` (unstage fallback for
    /// volumes whose PV annotation is missing — F32-class stages from
    /// before the fix). The agent resolves the serving id from live SPDK
    /// state; the legacy volume-id hash is never a valid delete key (ids
    /// are agent-allocated, kernel-bounded to ublks_max).
    pub async fn delete_ublk_device_by_bdev(&self, bdev_name: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        println!("🗑️ [MINIMAL_UBLK] Deleting ublk device by backing bdev: {}", bdev_name);

        let delete_params = json!({
            "method": "ublk_stop_disk",
            "params": {
                "bdev_name": bdev_name
            }
        });

        match self.call_node_agent(&self.node_id, "/api/ublk/delete", &delete_params).await {
            Ok(_) => println!("✅ [MINIMAL_UBLK] Stopped ublk disk serving bdev: {}", bdev_name),
            Err(e) => {
                println!("⚠️ [MINIMAL_UBLK] Failed to stop disk by bdev (may not exist): {}", e);
                // Don't fail - cleanup is best effort
            }
        }

        Ok(())
    }

    /// Create NVMe-oF block device (internal implementation)
    async fn create_nvmeof_block_device(&self, bdev_name: &str, volume_id: &str) -> Result<BlockDeviceInfo, Box<dyn std::error::Error + Send + Sync>> {
        println!("🔧 [NVMEOF_BLOCK] Creating NVMe-oF block device for bdev: {}", bdev_name);

        let nqn = crate::identity::volume_nqn(volume_id);
        let target_ip = std::env::var("NVMEOF_LOCAL_TARGET_IP").unwrap_or("127.0.0.1".to_string());
        let target_port = std::env::var("NVMEOF_TARGET_PORT")
            .ok()
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(4420);

        // Call node agent to create NVMe-oF target and connect via kernel initiator
        let params = json!({
            "bdev_name": bdev_name,
            "nqn": nqn,
            "target_ip": target_ip,
            "target_port": target_port,
        });

        let response = self.call_node_agent(&self.node_id, "/api/blockdev/create_nvmeof", &params).await?;

        let device_path = response["device_path"]
            .as_str()
            .ok_or("Missing device_path in response")?
            .to_string();
        let nvme_device = response["nvme_device"]
            .as_str()
            .ok_or("Missing nvme_device in response")?
            .to_string();

        println!("✅ [NVMEOF_BLOCK] NVMe-oF device created: {}", device_path);

        Ok(BlockDeviceInfo {
            device_path,
            backend_type: BlockDeviceBackend::Nvmeof,
            cleanup_data: CleanupData::Nvmeof {
                nqn,
                nvme_device,
            },
        })
    }

    /// Delete NVMe-oF block device (internal implementation)
    async fn delete_nvmeof_block_device(&self, nqn: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        println!("🗑️ [NVMEOF_BLOCK] Deleting NVMe-oF block device with NQN: {}", nqn);

        let delete_params = json!({
            "nqn": nqn,
        });

        match self.call_node_agent(&self.node_id, "/api/blockdev/delete_nvmeof", &delete_params).await {
            Ok(_) => println!("✅ [NVMEOF_BLOCK] Successfully deleted NVMe-oF device: {}", nqn),
            Err(e) => {
                println!("⚠️ [NVMEOF_BLOCK] Failed to delete device (may not exist): {}", e);
                // Don't fail - cleanup is best effort
            }
        }

        Ok(())
    }

    /// Create block device (wrapper that dispatches based on configuration)
    pub async fn create_block_device(&self, bdev_name: &str, volume_id: &str) -> Result<BlockDeviceInfo, Box<dyn std::error::Error + Send + Sync>> {
        let backend_mode = std::env::var("BLOCK_DEVICE_BACKEND").unwrap_or("ublk".to_string());

        println!("🔧 [BLOCK_DEVICE] Creating block device using backend: {}", backend_mode);

        match backend_mode.as_str() {
            "nvmeof" => self.create_nvmeof_block_device(bdev_name, volume_id).await,
            _ => {
                // Default to ublk
                let ublk_id = self.generate_ublk_id(volume_id);
                self.create_ublk_block_device(bdev_name, volume_id, ublk_id).await
            }
        }
    }

    /// Delete block device (wrapper that dispatches based on cleanup data)
    pub async fn delete_block_device(&self, device_info: &BlockDeviceInfo) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        println!("🗑️ [BLOCK_DEVICE] Deleting block device: {}", device_info.device_path);

        match &device_info.cleanup_data {
            CleanupData::Ublk { ublk_id } => {
                self.delete_ublk_block_device(*ublk_id).await
            }
            CleanupData::Nvmeof { nqn, .. } => {
                self.delete_nvmeof_block_device(nqn).await
            }
        }
    }

    /// Store block device info in PV annotations for later cleanup
    pub async fn store_block_device_info(&self, volume_id: &str, device_info: &BlockDeviceInfo) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use k8s_openapi::api::core::v1::PersistentVolume;
        use kube::api::{Patch, PatchParams};

        let pvs: Api<PersistentVolume> = Api::all(self.kube_client.clone());

        // Annotation merge-patch instead of a full-object replace: the node
        // SA only holds the patch verb (phase 0 fix — the old replace was
        // rejected with 403, so unstage could never find the device info),
        // and patch avoids clobbering concurrent PV updates.
        let mut annotations = serde_json::Map::new();
        annotations.insert(
            "chert.us/block-device-backend".to_string(),
            json!(format!("{:?}", device_info.backend_type)),
        );
        match &device_info.cleanup_data {
            CleanupData::Ublk { ublk_id } => {
                annotations.insert("chert.us/ublk-id".to_string(), json!(ublk_id.to_string()));
            }
            CleanupData::Nvmeof { nqn, nvme_device } => {
                annotations.insert("chert.us/nvmeof-nqn".to_string(), json!(nqn));
                annotations.insert("chert.us/nvme-device".to_string(), json!(nvme_device));
            }
        }
        let patch = json!({ "metadata": { "annotations": annotations } });

        // F32: resolve the PV NAME from the handle. Backing volumes
        // (`nfs-server-…`) live on a PV named `flint-nfs-pv-…`; patching
        // by the raw handle 404'd, the error was swallowed as non-fatal,
        // and rehydration later re-minted the ublk device under the hash
        // fallback id — orphaning the nfs pod's mount (drill 3.3b).
        let pv_name = crate::identity::pv_name_of_handle(volume_id);
        pvs.patch(&pv_name, &PatchParams::default(), &Patch::Merge(&patch)).await?;

        Ok(())
    }

    /// Retrieve block device info from PV annotations
    pub async fn get_block_device_info(&self, volume_id: &str) -> Result<BlockDeviceInfo, Box<dyn std::error::Error + Send + Sync>> {
        use k8s_openapi::api::core::v1::PersistentVolume;

        let pvs: Api<PersistentVolume> = Api::all(self.kube_client.clone());
        // Same F32 name resolution as store_block_device_info: backing
        // handles must read the synthetic PV, not a PV named by the handle.
        let pv = pvs.get(&crate::identity::pv_name_of_handle(volume_id)).await?;

        let annotations = pv.metadata.annotations.as_ref()
            .ok_or("No annotations found on PV")?;

        let backend_str = annotations.get("chert.us/block-device-backend")
            .ok_or("No block-device-backend annotation")?;

        let backend_type = if backend_str.contains("Nvmeof") {
            BlockDeviceBackend::Nvmeof
        } else {
            BlockDeviceBackend::Ublk
        };

        let cleanup_data = match backend_type {
            BlockDeviceBackend::Ublk => {
                let ublk_id = annotations.get("chert.us/ublk-id")
                    .ok_or("No ublk-id annotation")?
                    .parse::<u32>()?;
                CleanupData::Ublk { ublk_id }
            }
            BlockDeviceBackend::Nvmeof => {
                let nqn = annotations.get("chert.us/nvmeof-nqn")
                    .ok_or("No nvmeof-nqn annotation")?
                    .clone();
                let nvme_device = annotations.get("chert.us/nvme-device")
                    .ok_or("No nvme-device annotation")?
                    .clone();
                CleanupData::Nvmeof { nqn, nvme_device }
            }
        };

        // Reconstruct device path (not critical, just for logging)
        let device_path = match &cleanup_data {
            CleanupData::Ublk { ublk_id } => format!("/dev/ublkb{}", ublk_id),
            CleanupData::Nvmeof { nvme_device, .. } => format!("/dev/{}n1", nvme_device),
        };

        Ok(BlockDeviceInfo {
            device_path,
            backend_type,
            cleanup_data,
        })
    }

    /// Ensure ublk target exists (simplified)
    // Note: ensure_ublk_target() removed - ublk target is initialized by node agent on startup

    /// Generate predictable UUID from NQN for namespace consistency  
    pub fn generate_namespace_uuid_from_nqn(nqn: &str) -> String {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        
        let mut hasher = DefaultHasher::new();
        nqn.hash(&mut hasher);
        let hash = hasher.finish();
        
        // Convert to UUID format
        format!(
            "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
            (hash >> 32) as u32,
            ((hash >> 16) & 0xFFFF) as u16,
            (hash & 0xFFFF) as u16,
            (hash >> 48) as u16,
            hash & 0xFFFFFFFFFFFF
        )
    }

    /// Get disks with existing LVS (initialized) from a specific node
    pub async fn get_initialized_disks_from_node(&self, node_name: &str) -> Result<Vec<DiskInfo>, MinimalStateError> {
        println!("🔍 [DRIVER] Getting initialized disks (with LVS) from node: {}", node_name);
        
        let response = self.call_node_agent(node_name, "/api/disks", &serde_json::json!({})).await
            .map_err(|e| MinimalStateError::SpdkRpcError { 
                message: format!("Failed to get disks from node agent: {}", e) 
            })?;

        let disks_array = response["disks"].as_array()
            .ok_or_else(|| MinimalStateError::InternalError { 
                message: "No disks array in response".to_string() 
            })?;

        let mut disks = Vec::new();
        for disk_json in disks_array {
            let blobstore_initialized = disk_json["blobstore_initialized"].as_bool().unwrap_or(false);
            
            // Only include disks that have LVS initialized
            if !blobstore_initialized {
                continue;
            }
            
            let disk = DiskInfo {
                node_name: node_name.to_string(),
                pci_address: disk_json["pci_address"].as_str().unwrap_or("unknown").to_string(),
                device_name: disk_json["device_name"].as_str().unwrap_or("unknown").to_string(),
                bdev_name: disk_json["bdev_name"].as_str().unwrap_or("unknown").to_string(),
                size_bytes: disk_json["size_bytes"].as_u64().unwrap_or(0),
                free_space: disk_json["free_space"].as_u64().unwrap_or(0),
                model: disk_json["model"].as_str().unwrap_or("unknown").to_string(),
                serial: disk_json["serial"].as_str().map(|s| s.to_string()),
                firmware: disk_json["firmware"].as_str().map(|s| s.to_string()),
                healthy: disk_json["healthy"].as_bool().unwrap_or(false),
                blobstore_initialized: true,
                lvs_name: disk_json["lvs_name"].as_str().map(|s| s.to_string()),
                lvol_count: disk_json["lvol_count"].as_u64().unwrap_or(0) as u32,
                is_system_disk: false, // Only initialized disks are returned, not system disks
                mounted_partitions: Vec::new(), // Not relevant for SPDK-managed disks
                driver: disk_json["driver"].as_str().unwrap_or("unknown").to_string(),
                device_type: disk_json["device_type"].as_str().unwrap_or("Unknown").to_string(),
            };
            disks.push(disk);
        }

        println!("✅ [DRIVER] Found {} initialized disks on node {}", disks.len(), node_name);
        Ok(disks)
    }

    /// Get available disks from a specific node
    pub async fn get_available_disks_from_node(&self, node_name: &str) -> Result<Vec<DiskInfo>, MinimalStateError> {
        println!("🔍 [DRIVER] Getting available disks from node: {}", node_name);
        
        let response = self.call_node_agent(node_name, "/api/disks/uninitialized", &serde_json::json!({})).await
            .map_err(|e| MinimalStateError::SpdkRpcError { 
                message: format!("Failed to get disks from node agent: {}", e) 
            })?;

        let disks_array = response["uninitialized_disks"].as_array()
            .ok_or_else(|| MinimalStateError::InternalError { 
                message: "No uninitialized_disks array in response".to_string() 
            })?;

        let mut disks = Vec::new();
        for disk_json in disks_array {
            let disk = DiskInfo {
                node_name: node_name.to_string(),
                pci_address: disk_json["pci_address"].as_str().unwrap_or("unknown").to_string(),
                device_name: disk_json["device_name"].as_str().unwrap_or("unknown").to_string(),
                bdev_name: format!("uring_{}", disk_json["device_name"].as_str().unwrap_or("unknown")),
                size_bytes: disk_json["size_bytes"].as_u64().unwrap_or(0),
                free_space: disk_json["size_bytes"].as_u64().unwrap_or(0), // Assume all free for uninitialized
                model: disk_json["model"].as_str().unwrap_or("unknown").to_string(),
                serial: Some("unknown".to_string()),
                firmware: Some("unknown".to_string()),
                healthy: disk_json["healthy"].as_bool().unwrap_or(false),
                blobstore_initialized: false, // These are uninitialized disks
                lvs_name: None,
                lvol_count: 0,
                is_system_disk: false, // Will be determined by caller/frontend
                mounted_partitions: Vec::new(),
                driver: disk_json["driver"].as_str().unwrap_or("unknown").to_string(),
                device_type: disk_json["device_type"].as_str().unwrap_or("Unknown").to_string(),
            };
            disks.push(disk);
        }

        println!("✅ [DRIVER] Found {} available disks on node {}", disks.len(), node_name);
        Ok(disks)
    }

    /// Generate consistent ublk device ID from volume ID
    pub fn generate_ublk_id(&self, volume_id: &str) -> u32 {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        
        let mut hasher = DefaultHasher::new();
        volume_id.hash(&mut hasher);
        let hash = hasher.finish();
        
        // Use 20-bit hash to stay within ublk kernel module limit
        // ublk kernel module max ID: 1,048,575 (2^20 - 1)
        // This gives us ~1 million possible IDs
        // Collision probability: 50% at ~1,200 volumes
        // The volume_id itself is stored in the lvol name (vol_{volume_id})
        // so we can always find the lvol by name, and ublk ID is just for device numbering
        // Geometry mismatch detection protects against rare collisions
        (hash & 0xFFFFF) as u32  // 20 bits = 1,048,575 max
    }

    /// Verify bdev exists (simplified)
    pub async fn verify_bdev_exists(&self, bdev_name: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        println!("🔍 [MINIMAL_DRIVER] Verifying bdev exists: {}", bdev_name);

        let bdev_params = json!({
            "method": "bdev_get_bdevs",
            "params": {
                "name": bdev_name
            }
        });

        let response = self.call_node_agent(&self.node_id, "/api/spdk/rpc", &bdev_params).await?;
        
        if let Some(result) = response.get("result") {
            if let Some(bdev_list) = result.as_array() {
                if !bdev_list.is_empty() {
                    println!("✅ [MINIMAL_DRIVER] Bdev verified: {}", bdev_name);
                    return Ok(());
                }
            }
        }

        Err(format!("Bdev '{}' not found in SPDK", bdev_name).into())
    }

    /// Get volume information from PV volumeAttributes
    /// This is the ONLY way to get volume info - no fallback to querying nodes (scalability)
    pub async fn get_volume_info(&self, volume_id: &str) -> Result<VolumeInfo, Box<dyn std::error::Error + Send + Sync>> {
        println!("🔍 [DRIVER] Getting volume info from PV metadata: {}", volume_id);
        
        // Read from PV volumeAttributes (single K8s API call)
        match self.get_volume_info_from_pv(volume_id).await {
            Ok(info) => {
                println!("✅ [DRIVER] Found volume info: node={}, lvol={}", 
                         info.node_name, info.lvol_uuid);
                return Ok(info);
            }
            Err(e) => {
                println!("❌ [DRIVER] Volume metadata not found in PV: {}", e);
                println!("💡 [DRIVER] This means either:");
                println!("   1. Volume doesn't exist");
                println!("   2. Volume was created with old driver version (before metadata storage)");
                println!("   3. PV is corrupted or missing volumeAttributes");
                return Err(format!("Volume {} metadata not found in PV: {}", volume_id, e).into());
            }
        }
    }

    /// Get replica info from PV volumeAttributes (for multi-replica volumes)
    pub async fn get_replicas_from_pv(&self, volume_id: &str) -> Result<Option<Vec<ReplicaInfo>>, Box<dyn std::error::Error + Send + Sync>> {
        use k8s_openapi::api::core::v1::PersistentVolume;
        use kube::Api;

        let pvs: Api<PersistentVolume> = Api::all(self.kube_client.clone());
        let pv_list = pvs.list(&Default::default()).await?;
        
        for pv in pv_list.items {
            if let Some(spec) = &pv.spec {
                if let Some(csi) = &spec.csi {
                    if csi.volume_handle == volume_id {
                        // Gate on the replicas attribute itself, not the
                        // count: a volume restored from a multi-replica
                        // snapshot carries ONE replica entry but must
                        // still stage through the raid path — its clone
                        // holds the source raid's superblock, so the
                        // filesystem sits at the raid data offset (§11;
                        // live-cluster regression 2026-06-12). Legacy
                        // single-replica volumes never have this field.
                        // Override-aware (U11): a re-placed identity in the
                        // annotation supersedes the immutable attribute.
                        // F40 read-through (runab 2026-07-23): for the RWX
                        // backing PV, replica re-placement writes its
                        // override on the PARENT user PV (the record home).
                        // Resolve through it so backing-chain staging sees
                        // replaced identities — otherwise the backing chain
                        // assembles from the dead pre-replacement list.
                        if let Some(parent_id) = crate::replica_sync::nfs_backing_parent(&pv) {
                            if let Ok(parent_pv) = pvs.get(crate::replica_sync::record_pv_name(&parent_id)).await {
                                if let Some(over) = parent_pv
                                    .metadata
                                    .annotations
                                    .as_ref()
                                    .and_then(|a| a.get(crate::replica_sync::REPLICAS_OVERRIDE_ANNOTATION))
                                {
                                    println!("📊 [DRIVER] Backing PV replica identities resolved through parent override ({})", parent_id);
                                    let replicas: Vec<ReplicaInfo> = serde_json::from_str(over)?;
                                    return Ok(Some(replicas));
                                }
                            }
                        }
                        if let Some(replicas_json) =
                            crate::replica_sync::raw_replicas_json(&pv)
                        {
                            let replicas: Vec<ReplicaInfo> = serde_json::from_str(replicas_json)?;
                            return Ok(Some(replicas));
                        }

                        if csi.volume_attributes.is_some() {
                            // No replicas field: legacy bare-lvol volume
                            return Ok(None);
                        }
                    }
                }
            }
        }
        
        Err(Box::new(PvNotFound(volume_id.to_string())))
    }

    /// Get volume info from PV volumeAttributes (fast path)
    /// Access modes of the PV named `pv_name` (empty when unset). Used by
    /// NodeUnstage to classify shared (RWX/ROX = NFS-consumer) volumes by
    /// the API's authority instead of sniffing mount state.
    pub async fn pv_access_modes(
        &self,
        pv_name: &str,
    ) -> Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>> {
        use k8s_openapi::api::core::v1::PersistentVolume;
        use kube::Api;
        let pvs: Api<PersistentVolume> = Api::all(self.kube_client.clone());
        let pv = pvs.get(pv_name).await?;
        Ok(pv
            .spec
            .as_ref()
            .and_then(|s| s.access_modes.clone())
            .unwrap_or_default())
    }

    /// The CSI volumeAttributes of the PV behind `volume_id`: `Ok(None)`
    /// when no such PV exists (a 404), `Err` when the API could not say
    /// (unreachable, 5xx, forbidden, timeout).
    async fn pv_volume_attributes(
        &self,
        volume_id: &str,
    ) -> Result<Option<std::collections::BTreeMap<String, String>>, String> {
        use k8s_openapi::api::core::v1::PersistentVolume;
        use kube::Api;
        let pvs: Api<PersistentVolume> = Api::all(self.kube_client.clone());
        let pv_name = pv_name_of_handle(volume_id);
        match pvs.get_opt(pv_name).await {
            Ok(pv) => Ok(pv.map(|pv| {
                pv.spec
                    .and_then(|s| s.csi)
                    .and_then(|csi| csi.volume_attributes)
                    .unwrap_or_default()
            })),
            Err(e) => Err(format!("reading PersistentVolume {pv_name}: {e}")),
        }
    }

    /// Whether the PV backing `volume_id` is a pNFS volume (tagged with
    /// pnfs.chert.us/* volumeAttributes at create time). Used by the
    /// context-free node RPCs (NodeUnstage) to classify without a
    /// volume_context. An absent PV is `Ok(false)`: the caller falls
    /// through to the block-volume path, which has its own fallbacks for a
    /// PV deleted mid-teardown. Any other failure is `Err`, never `false`:
    /// "not pNFS" sends the volume to the SPDK teardown, and an unreadable
    /// PV says nothing about the volume.
    pub async fn pv_is_pnfs(&self, volume_id: &str) -> Result<bool, String> {
        classify_pv(
            self.pv_volume_attributes(volume_id).await,
            crate::snapshot::snapshot_csi::is_pnfs_volume_attrs,
        )
    }

    /// Is the PV behind `volume_id` an nfs-only (emptyDir-backed) volume?
    /// As [`Self::pv_is_pnfs`]: absent PV ⇒ `Ok(false)`, unreadable ⇒ `Err`.
    pub async fn pv_is_nfs_emptydir(&self, volume_id: &str) -> Result<bool, String> {
        classify_pv(self.pv_volume_attributes(volume_id).await, crate::rwx_nfs::is_emptydir_backend)
    }

    /// The `pnfs.chert.us/layout` volumeAttribute of the PV whose
    /// volumeHandle is `volume_id` — `Ok(Some("block"))` for pnfs-block
    /// PVs, `Ok(None)` when the PV exists without the key (files-class).
    /// `Err` when the PV cannot be found or read, which the caller must
    /// treat as "unknown", not "not block" — the lookup goes BY HANDLE
    /// (list scan): pnfs handles carry the `~m` shard pin while PV
    /// names do not, so a name-keyed `get` would 404 on every one.
    pub async fn pnfs_layout_of_handle(&self, volume_id: &str) -> Result<Option<String>, String> {
        use k8s_openapi::api::core::v1::PersistentVolume;
        use kube::Api;
        let pvs: Api<PersistentVolume> = Api::all(self.kube_client.clone());
        let list = pvs
            .list(&Default::default())
            .await
            .map_err(|e| format!("PV list failed: {e}"))?;
        for pv in list.items {
            let Some(csi) = pv.spec.as_ref().and_then(|s| s.csi.as_ref()) else { continue };
            if csi.volume_handle != volume_id {
                continue;
            }
            return Ok(csi
                .volume_attributes
                .as_ref()
                .and_then(|attrs| attrs.get(crate::pnfs_csi::ctx_keys::LAYOUT))
                .cloned());
        }
        Err(format!("no PV with volumeHandle {volume_id}"))
    }

    async fn get_volume_info_from_pv(&self, volume_id: &str) -> Result<VolumeInfo, Box<dyn std::error::Error + Send + Sync>> {
        use k8s_openapi::api::core::v1::PersistentVolume;
        use kube::Api;

        let pvs: Api<PersistentVolume> = Api::all(self.kube_client.clone());
        let pv_list = pvs.list(&Default::default()).await?;
        
        for pv in pv_list.items {
            if let Some(spec) = &pv.spec {
                if let Some(csi) = &spec.csi {
                    if csi.volume_handle == volume_id {
                        // Found PV - read volumeAttributes
                        if let Some(attrs) = &csi.volume_attributes {
                            // Check if metadata exists
                            if let Some(node_name) = attrs.get("disk.chert.us/node-name") {
                                let lvol_uuid = attrs.get("disk.chert.us/lvol-uuid")
                                    .ok_or("Missing lvol-uuid in volumeAttributes")?;
                                let lvs_name = attrs.get("disk.chert.us/lvs-name")
                                    .ok_or("Missing lvs-name in volumeAttributes")?;
                                
                                // Get size from PV capacity
                                let size_bytes = if let Some(capacity) = &spec.capacity {
                                    if let Some(storage) = capacity.get("storage") {
                                        // Parse quantity like "1Gi", "2Gi", etc.
                                        Self::parse_quantity(&storage.0)?
                                    } else {
                                        0
                                    }
                                } else {
                                    0
                                };
                                
                                return Ok(VolumeInfo {
                                    volume_id: volume_id.to_string(),
                                    node_name: node_name.clone(),
                                    lvol_uuid: lvol_uuid.clone(),
                                    lvs_name: lvs_name.clone(),
                                    size_bytes,
                                });
                            }
                        }
                        // PV found but no metadata - fall through to query nodes
                        return Err("PV found but missing flint metadata in volumeAttributes".into());
                    }
                }
            }
        }
        
        Err(Box::new(PvNotFound(volume_id.to_string())))
    }

    /// Update PV to mark filesystem as initialized (after formatting)
    /// Uses annotations (mutable) instead of volumeAttributes (immutable)
    pub async fn update_pv_filesystem_initialized(&self, volume_id: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use k8s_openapi::api::core::v1::PersistentVolume;
        use kube::{Api, api::Patch, api::PatchParams};

        let pvs: Api<PersistentVolume> = Api::all(self.kube_client.clone());

        // Use annotations (mutable) instead of spec (immutable)
        let patch = serde_json::json!({
            "metadata": {
                "annotations": {
                    "disk.chert.us/filesystem-initialized": "true"
                }
            }
        });

        // Resolve to the storage id: the synthetic NFS backing volume's
        // handle (nfs-server-pvc-X) names no PV — annotating by handle
        // silently failed, so every RWX restage saw "never formatted" and
        // wipefs'd the live filesystem (data loss, found 2026-06-12). The
        // marker lives on the user PV, like every other volume-scoped record.
        let pv_name = crate::identity::storage_id_of_handle(volume_id);
        pvs.patch(pv_name, &PatchParams::default(), &Patch::Merge(&patch)).await?;

        Ok(())
    }

    /// Check if PV has filesystem-initialized annotation
    pub async fn check_pv_filesystem_initialized(&self, volume_id: &str) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        use k8s_openapi::api::core::v1::PersistentVolume;
        use kube::Api;

        let pvs: Api<PersistentVolume> = Api::all(self.kube_client.clone());

        match pvs.get(crate::identity::storage_id_of_handle(volume_id)).await {
            Ok(pv) => {
                let initialized = pv.metadata.annotations
                    .and_then(|annot| annot.get("disk.chert.us/filesystem-initialized").cloned())
                    .map(|v| v == "true")
                    .unwrap_or(false);
                Ok(initialized)
            }
            Err(_) => Ok(false)
        }
    }

    /// Parse Kubernetes quantity string (e.g., "1Gi", "500Mi") to bytes
    /// Kubernetes Quantity → bytes. Covers the grammar Kubernetes actually
    /// emits, not just the Ki/Mi/Gi subset (review finding 2026-07-26: the
    /// API server canonicalizes BinarySI to the LARGEST even suffix, so a
    /// 1 TiB+ PV renders as "1Ti" — the old parser errored, which silently
    /// disabled the leg-size floor for exactly the large volumes, and made
    /// replica re-placement refuse Ti volumes outright). Binary suffixes
    /// (Ki..Ei), decimal SI (k..E), decimal mantissas ("1.5Gi"), plain
    /// bytes, and exponent forms ("5e9") all parse.
    pub fn parse_quantity(quantity_str: &str) -> Result<u64, Box<dyn std::error::Error + Send + Sync>> {
        let s = quantity_str.trim();
        const BIN: &[(&str, u64)] = &[
            ("Ki", 1 << 10),
            ("Mi", 1 << 20),
            ("Gi", 1 << 30),
            ("Ti", 1 << 40),
            ("Pi", 1 << 50),
            ("Ei", 1 << 60),
        ];
        const DEC: &[(&str, u64)] = &[
            ("k", 1_000),
            ("M", 1_000_000),
            ("G", 1_000_000_000),
            ("T", 1_000_000_000_000),
            ("P", 1_000_000_000_000_000),
            ("E", 1_000_000_000_000_000_000),
        ];
        let scaled = |num: &str, mul: u64| -> Result<u64, Box<dyn std::error::Error + Send + Sync>> {
            // Integer fast path keeps big values exact; f64 covers decimal
            // mantissas (exact for integers ≤ 2^53 ≈ 9 PiB — plenty).
            if let Ok(v) = num.parse::<u64>() {
                return v
                    .checked_mul(mul)
                    .ok_or_else(|| format!("quantity overflows u64: {}", s).into());
            }
            let v: f64 = num.parse()?;
            if !v.is_finite() || v < 0.0 {
                return Err(format!("invalid quantity: {}", s).into());
            }
            Ok((v * mul as f64).round() as u64)
        };
        for (suf, mul) in BIN {
            if let Some(num) = s.strip_suffix(suf) {
                return scaled(num, *mul);
            }
        }
        for (suf, mul) in DEC {
            if let Some(num) = s.strip_suffix(suf) {
                return scaled(num, *mul);
            }
        }
        // Plain bytes, or exponent forms ("5e9") via the f64 arm.
        scaled(s, 1)
    }

    /// The volume's recorded capacity in bytes (pv.spec.capacity.storage) —
    /// the leg-size guard's FLOOR (F43 doc item #8: "the record's expected
    /// size" lives nowhere else today). None on any failure: the floor is
    /// belt-and-suspenders on top of the member comparison, so a transient
    /// PV read must degrade the check, never brick the stage.
    /// The stage's leg-size floor: PV `spec.capacity` merged with the
    /// expansion high-water annotation (`leg_size_guard::APPLIED_SIZE_KEY`)
    /// from the SAME PV read.  Capacity alone LAGS the device after a
    /// partial expand fan-out — the resizer patches it only on full
    /// success, while the device grows once every serving base grew — so
    /// a lone pre-expand leg could pass a capacity-only floor after the
    /// device already served the grown size (the volumeMode:Block silent
    /// shrink; model run FlintReplicationExpandShrinkReal found it,
    /// FlintReplicationExpand's DeviceFloor=TRUE is this fix).
    async fn pv_capacity_bytes(&self, pv_name: &str) -> Option<u64> {
        use k8s_openapi::api::core::v1::PersistentVolume;
        let pvs: kube::Api<PersistentVolume> = kube::Api::all(self.kube_client.clone());
        match pvs.get(pv_name).await {
            Ok(pv) => {
                let quantity = pv
                    .spec
                    .as_ref()
                    .and_then(|s| s.capacity.as_ref())
                    .and_then(|c| c.get("storage"))
                    .cloned();
                let capacity = match quantity {
                    Some(q) => match Self::parse_quantity(&q.0) {
                        Ok(b) => Some(b),
                        Err(e) => {
                            // Loud and distinct from "no capacity set": an
                            // absent floor silently drops the all-legs-short
                            // protection (review finding 2026-07-26).
                            println!(
                                "⚠️ [DRIVER] PV {} capacity '{}' UNPARSEABLE — leg-size floor \
                                 disabled for this stage: {}",
                                pv_name, q.0, e
                            );
                            None
                        }
                    },
                    None => None,
                };
                let applied = pv
                    .metadata
                    .annotations
                    .as_ref()
                    .and_then(|a| a.get(crate::leg_size_guard::APPLIED_SIZE_KEY))
                    .map(|s| s.as_str());
                crate::leg_size_guard::merge_floor(capacity, applied)
            }
            Err(e) => {
                println!(
                    "⚠️ [DRIVER] PV capacity read failed for {} (leg-size floor skipped): {}",
                    pv_name, e
                );
                None
            }
        }
    }

    /// Create RAID 1 bdev from replicas with mixed local/remote access
    ///
    /// This function handles graceful degradation: if some replicas are unavailable,
    /// it will create a degraded RAID with the available replicas (minimum 2 required).
    /// Unavailable replicas can be added later when their nodes recover.
    pub async fn create_raid_from_replicas(
        &self,
        volume_id: &str,
        replicas: &[ReplicaInfo],
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        self.create_raid_from_replicas_mode(volume_id, replicas, AssemblyMode::Degradable)
            .await
    }

    /// [`Self::create_raid_from_replicas`] with the caller's say on a leg
    /// that does not attach. `Degradable` is that function, unchanged.
    /// `CompleteOnly` returns an error before anything is created or
    /// written unless the assembly would hold every replica: see
    /// [`AssemblyMode`].
    pub async fn create_raid_from_replicas_mode(
        &self,
        volume_id: &str,
        replicas: &[ReplicaInfo],
        mode: AssemblyMode,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        use crate::catchup::{self, CatchupStore};
        use crate::replica_sync::SyncState;

        let current_node = &self.node_id;
        // RWX volumes stage under the synthetic "nfs-server-<vol>" handle;
        // the sync record (and epoch namespace) lives on the user PV.
        let record_volume_id = crate::identity::storage_id_of_handle(volume_id).to_string();

        println!("🔧 [DRIVER] Creating RAID 1 on node: {}", current_node);
        println!("🔧 [DRIVER] Processing {} replicas...", replicas.len());

        // Decided before anything else: it decides both the raid's create
        // and whether the assembly's record write below may fail.
        let barrier = self.membership_barrier_active().await?;

        // A leg on this node is judged only once its lvstore has loaded.
        // After an spdk-tgt restart the node agent re-creates the disk bdev
        // and examine loads the lvstore, up to a minute later, and a local
        // leg looked up before that reads as missing. Without the barrier
        // the F36c defer held such a stage back (the missing leg is the
        // writer's); with it nothing did: the raid assembled without the
        // leg, which stayed out until the next stage, and the standby
        // admission below failed on the same lookup (gate1650, 2026-12-07:
        // a 3-replica volume left on two legs after drill 2.2a). Waiting
        // only delays the assembly; an lvstore still absent at the deadline
        // leaves its leg to be judged missing, as before.
        let local_lvstores = local_lvstores_to_await(replicas, current_node);
        if !local_lvstores.is_empty() {
            // CompleteOnly looks once and declines: its caller comes back in
            // a few seconds, and an attempt that sat here for a minute would
            // hold the volume's lock across the detector's own repair.
            let budget = match mode {
                AssemblyMode::Degradable => LOCAL_LVSTORE_WAIT,
                AssemblyMode::CompleteOnly => std::time::Duration::ZERO,
            };
            let absent = self
                .wait_for_local_lvstores(volume_id, &local_lvstores, budget)
                .await;
            if mode == AssemblyMode::CompleteOnly && !absent.is_empty() {
                return Err(format!(
                    "{ASSEMBLY_INCOMPLETE}: local lvstore(s) {absent:?} not loaded yet"
                )
                .into());
            }
        }

        // Staging is sync-state-aware (incremental-rebuild phase 4). A
        // record-STALE leg is excluded whether or not the volume has epoch
        // history (2026-10-27). The epoch gate this replaced ("without
        // epochs the catch-up cannot heal an excluded replica, so attach
        // everything") lost acked writes: a leg faulted out of the raid on a
        // fresh volume before its first cut came back and was stamped
        // in_sync (formal/FlintReplication.tla, FreshStaleLoss), and a
        // restore's empty placeholders were assembled as members and the
        // node formatted the raid over the clone (dash1, RestoreLoss). The
        // catch-up now cuts a first epoch on demand for a stale leg
        // (`catchup::ensure_epoch_for_rebuild`), so an excluded leg heals —
        // while the orchestrators and the full build are enabled; with them
        // off it stays out, degraded but never wrong. Standby deferral and
        // hot-rejoin exclusion keep the epoch gate: neither state exists
        // without epochs.
        let store = catchup::KubeStore { client: self.kube_client.clone() };
        // FAIL CLOSED on a load ERROR, best-effort only on ABSENCE (2026-07-30).
        // These were collapsed to `None` together, and they are not the same
        // thing. No record is a legitimate legacy/no-epoch volume — proceed.
        // An UNREADABLE record is an API blip, and treating it as "no record"
        // empties `writer_uuids`, which empties `missing`, which returns
        // GateDecision::Proceed with no evidence consulted at all — one
        // inconsistent read silently disabling the whole F36c gate, straight
        // through to `min_required = 1` and a single-survivor direct serve.
        //
        // The neighbouring marker fetch already fails closed for exactly this
        // reason ("an API blip must not read as 'no marker'", C5); this is the
        // same hazard one read earlier, and was the only one of the pair left
        // open.
        let record = match store.load(&record_volume_id).await {
            Ok(r) => r,
            Err(e) => {
                return Err(format!(
                    "replica sync record for {record_volume_id} unreadable ({e}) — refusing to \
                     assemble rather than proceed with the freshness gate silently disabled; \
                     kubelet retries"
                )
                .into());
            }
        };
        let enforce = record.as_ref().map(|r| !r.epochs.is_empty()).unwrap_or(false);

        if mode == AssemblyMode::CompleteOnly {
            let recorded: Vec<(SyncState, bool)> = replicas
                .iter()
                .map(|r| {
                    let rec = record.as_ref().and_then(|x| x.get(&r.lvol_uuid));
                    (
                        rec.map(|x| x.sync_state).unwrap_or(SyncState::InSync),
                        rec.map(|x| x.hot_rejoin.is_some()).unwrap_or(false),
                    )
                })
                .collect();
            if let Some(why) = complete_only_blocked_by_record(&recorded) {
                return Err(format!("{ASSEMBLY_INCOMPLETE}: {why}").into());
            }
        }

        let mut base_bdevs = Vec::new();
        // Identity uuid per base_bdevs entry, same order — the leg-size
        // belt below needs to walk an exclusion back to its replica.
        let mut base_uuids: Vec<String> = Vec::new();
        let mut attached_in_sync: Vec<String> = Vec::new();
        let mut unavailable_replicas: Vec<(&ReplicaInfo, String)> = Vec::new();
        let mut deferred_standbys: Vec<&ReplicaInfo> = Vec::new();
        let mut excluded_stale: Vec<(usize, &ReplicaInfo)> = Vec::new();

        for (i, replica) in replicas.iter().enumerate() {
            let rec = record.as_ref().and_then(|r| r.get(&replica.lvol_uuid));
            let state = rec.map(|r| r.sync_state).unwrap_or(SyncState::InSync);
            // After a catch-up revert the live head has a new uuid; the
            // identity uuid in volumeAttributes addresses nothing.
            let live_uuid = rec
                .map(|r| r.live_lvol_uuid().to_string())
                .unwrap_or_else(|| replica.lvol_uuid.clone());

            // Tier-2 7b: a hot-rejoin-marked replica is revert-first at
            // reassembly — its head may be an esnap clone whose external
            // parent no longer exists; the marker-driven reconciler owns
            // it. Never admit it directly, whatever its sync_state.
            if enforce && rec.map(|r| r.hot_rejoin.is_some()).unwrap_or(false) {
                println!(
                    "   Replica {}: HOT-REJOIN in progress on {} — excluded from assembly \
                     (revert-first; the hot-rejoin reconciler resolves it)",
                    i + 1,
                    replica.node_name
                );
                excluded_stale.push((i, replica));
                continue;
            }
            if enforce && state == SyncState::Standby {
                println!(
                    "   Replica {}: STANDBY on {} — deferred to final-delta admission",
                    i + 1,
                    replica.node_name
                );
                deferred_standbys.push(replica);
                continue;
            }
            if state == SyncState::Stale {
                println!(
                    "   Replica {}: STALE on {} — excluded from assembly (missed writes, or an \
                     empty placeholder; the catch-up orchestrator heals it in the background)",
                    i + 1,
                    replica.node_name
                );
                excluded_stale.push((i, replica));
                continue;
            }

            match self.attach_replica_base(volume_id, i, replica, &live_uuid).await {
                Ok(bdev) => {
                    base_bdevs.push(bdev);
                    base_uuids.push(replica.lvol_uuid.clone());
                    attached_in_sync.push(replica.lvol_uuid.clone());
                }
                Err(reason) => {
                    println!(
                        "   ✗ Replica {} on node {} UNAVAILABLE: {}",
                        i + 1,
                        replica.node_name,
                        reason
                    );
                    unavailable_replicas.push((replica, reason));
                }
            }
        }

        // Phase 4 (§6 rejoin-at-assembly): every survivor that attached is
        // now fenced to this node — no writer exists — so standbys can run
        // the final delta and join the create as in-sync members. Deferral
        // is contained per-standby (the replica stays a chasing standby).
        let mut admitted_standbys: Vec<catchup::AdmittedStandby> = Vec::new();
        let raid_name =
            crate::identity::raid_name(&crate::identity::StagedHandle::new(volume_id));
        if !deferred_standbys.is_empty() {
            let stage_cfg = catchup::StageConfig::from_env();
            admitted_standbys = catchup::admit_standbys_at_stage(
                self,
                &store,
                &record_volume_id,
                &raid_name,
                replicas,
                current_node,
                &attached_in_sync,
                &stage_cfg,
            )
            .await;
            for a in &admitted_standbys {
                println!(
                    "✅ [DRIVER] Standby replica on {} admitted in_sync at {} — base bdev {}",
                    a.node_name, a.final_epoch, a.bdev
                );
                base_bdevs.push(a.bdev.clone());
                base_uuids.push(a.lvol_uuid.clone());
            }
        }

        // ── F43 doc item #8: the leg-size belt (silent-shrink guard) ────
        // SPDK assembles a fresh raid1 at min(leg size) with no error, so
        // a stale short leg here would shrink the device under a possibly
        // already-grown filesystem. Runs over the finalized in-sync +
        // admitted list, BEFORE the freshness gate (so the gate reasons
        // about the post-exclusion reality) and before the record stamp.
        // Excluded legs take the ordinary unavailable path — degrade,
        // don't brick; healing is catch-up / re-placement. Unreachable
        // today (legs are created equal); this is the prerequisite that
        // keeps volume expansion from ever shipping the hazard. The node
        // agent's construction boundary is the last-resort backstop.
        let mut leg_size_reference: Option<u64> = None;
        let mut size_excluded_uuids: Vec<String> = Vec::new();
        if crate::leg_size_guard::enabled() {
            // The floor must exist even when NO in-sync leg attached: the
            // forced-stale fallback below may be the only admission, and a
            // solo short stale leg takes the direct-serve path no
            // raid-create boundary ever sees (review finding 2026-07-26 —
            // the C2-B bypass shape).
            leg_size_reference = self.pv_capacity_bytes(&record_volume_id).await;
        }
        if crate::leg_size_guard::enabled() && !base_bdevs.is_empty() {
            let mut sized: Vec<(String, Option<u64>)> = Vec::new();
            for b in &base_bdevs {
                match catchup::get_bdev(self, current_node, b).await {
                    Ok(row) => {
                        sized.push((b.clone(), row.as_ref().and_then(crate::leg_size_guard::bytes_of)))
                    }
                    Err(e) => {
                        // F37: never admit writers blind — a probe failure
                        // fails the stage (kubelet retries), it does not
                        // fail open into a possibly-shrunken assembly.
                        return Err(format!(
                            "leg-size probe failed for {} on {}: {} — failing closed (retry)",
                            b, current_node, e
                        )
                        .into());
                    }
                }
            }
            let floor = leg_size_reference;
            let part = crate::leg_size_guard::partition_legs(&sized, floor);
            leg_size_reference = part.serving_bytes.or(floor);
            if let Some(reason) = part.fail_stage {
                crate::replica_sync::emit_pv_event(
                    &self.kube_client,
                    current_node,
                    &record_volume_id,
                    "Warning",
                    "LegSizeGuardRefusedStage",
                    &reason,
                )
                .await;
                return Err(format!("leg-size guard refused the stage: {}", reason).into());
            }
            for (idx, reason) in part.exclude.iter().rev() {
                let bdev = base_bdevs.remove(*idx);
                let uuid = base_uuids.remove(*idx);
                println!("⚠️ [DRIVER] LEG-SIZE EXCLUSION: {} ({})", bdev, reason);
                crate::replica_sync::emit_pv_event(
                    &self.kube_client,
                    current_node,
                    &record_volume_id,
                    "Warning",
                    "LegSizeMismatchExcluded",
                    reason,
                )
                .await;
                attached_in_sync.retain(|u| *u != uuid);
                // An admitted standby that fails the belt returns to the
                // deferred pool (its in_sync record re-converges through
                // record_assembly_sync_state below).
                admitted_standbys.retain(|a| a.lvol_uuid != uuid);
                if let Some(replica) = replicas.iter().find(|r| r.lvol_uuid == uuid) {
                    unavailable_replicas.push((replica, reason.clone()));
                }
                size_excluded_uuids.push(uuid);
            }
        }

        // ── F36c: last-writer-set freshness gate ────────────────────────
        // (docs/f36c-assembly-freshness-gate.md). For a synchronous raid1,
        // every acked write lives on every leg of the LAST serving assembly
        // — so assembling without one of those legs while it is only
        // TRANSIENTLY unavailable serves a trailing lineage: the 6-write
        // tail lost in drill 3.6 run 3. A PERMANENTLY lost writer must
        // never manufacture an outage (drill 2.4): serve the survivor and
        // surface the bounded risk. Ordering is load-bearing: the gate runs
        // BEFORE the forced-stale fallback below, which is only legal once
        // the gate has ruled the missing writers gone (or the defer
        // deadline passed).
        // CompleteOnly stops here, before the gate, the markers, the record
        // write and the raid: a leg that did not attach (or that the size
        // guard set aside) makes this a degraded assembly, and that is the
        // other mode's decision to take. Nothing has been written. Bases
        // already attached stay attached, as they do when the gate defers;
        // the next attempt reuses them.
        if mode == AssemblyMode::CompleteOnly && !unavailable_replicas.is_empty() {
            let missing: Vec<String> = unavailable_replicas
                .iter()
                .map(|(r, why)| format!("{} on {} ({})", r.lvol_uuid, r.node_name, why))
                .collect();
            return Err(format!(
                "{ASSEMBLY_INCOMPLETE}: {} of {} replica(s) did not attach — {}",
                missing.len(),
                replicas.len(),
                missing.join("; ")
            )
            .into());
        }

        let gate_cfg = crate::freshness_gate::GateConfig::from_env();
        const F36C_DEFER_KEY: &str = "chert.us/f36c-defer";
        const F36C_RISK_KEY: &str = "chert.us/acked-tail-risk";
        // F46 fix 4: assembly LIVENESS, distinct from data-lineage health.
        // Run 3's record read a perfect `2/2 in_sync` (true — both legs held
        // every acked write) while the gate refused assembly forever and the
        // volume was unmountable. Sync state must not lie about data to
        // signal liveness; this marker carries "assembly is being refused"
        // instead, set while the gate defers and cleared when it stops.
        const ASSEMBLY_BLOCKED_KEY: &str = "chert.us/assembly-blocked";
        if gate_cfg.enabled {
            use crate::freshness_gate::{self as gate, GateDecision, LegAvailability, MissingWriter};

            // Recorded writers + claim-block corroboration: a leg whose
            // attach failed claim-shaped WAS in the previous assembly
            // whatever the record says — the record write may have lost the
            // race with the node death that stranded the claim.
            let mut writer_uuids: Vec<String> = record
                .as_ref()
                .map(|r| r.writer_uuids().to_vec())
                .unwrap_or_default();
            for (r, reason) in &unavailable_replicas {
                if gate::is_claim_blocked(reason) && !writer_uuids.contains(&r.lvol_uuid) {
                    writer_uuids.push(r.lvol_uuid.clone());
                }
            }

            // DEGRADED-DIRECT CORROBORATION (2026-07-30). Same idiom, second
            // reason: this assembly is headed for the single-survivor DIRECT
            // SERVE branch below — `min_required = 1`, no raid layer at all,
            // `chert.us/degraded-direct` stamped, redundancy gone and the
            // absent leg genuinely divergent from the next write on. That is
            // the exact outcome F36c exists to prevent, so a leg whose absence
            // would CAUSE it is corroborated as a writer whatever the record
            // says. (Where spdk-tgt takes an empty raid1 slot, series 0016,
            // that stage is a raid [leg, ""] rather than a direct serve: one
            // leg all the same, and the absent leg as divergent.)
            //
            // Why the record cannot be trusted here specifically: `mark_stale`
            // prunes the leg from the writer set (replica_sync.rs), and its own
            // comment names it as the only such path besides the wholesale
            // assembly stamp. So after one loss the leg is gone from the set,
            // and the gate has nothing left to defer FOR — it proceeds with an
            // empty `missing` straight into the degrade. During a rolling
            // upgrade the second node can arrive before any re-assembly
            // re-stamps the set.
            //
            // Deliberately NOT a new deadline: this feeds the EXISTING gate, so
            // the 180s bound, the re-arm-only-on-strict-progress rule and the
            // oscillation carry are the ones already there. A second timer for
            // a question F36c owns would be the setter/reader asymmetry this
            // file congratulates itself on having eliminated.
            //
            // Predicate is the honest one: below two bases even AFTER the
            // forced-stale admission further down could rescue us (it admits
            // from `excluded_stale`). A permanently-gone leg still reaches
            // ServeWithRisk and serves — this buys a bounded wait for a
            // TRANSIENTLY absent one, and surfaces the risk either way.
            // Only legs the forced-stale fallback MAY admit can rescue the
            // floor: an empty or half-built head never will (2026-10-27).
            let rescuable_stale = {
                let now = crate::replica_sync::now_rfc3339();
                excluded_stale
                    .iter()
                    .filter(|(_, r)| {
                        crate::replica_sync::forced_stale_admissible(
                            record.as_ref().and_then(|rec| rec.get(&r.lvol_uuid)),
                            &now,
                        )
                    })
                    .count()
            };
            let headed_for_direct_serve = gate::headed_for_direct_serve(
                replicas.len(),
                base_bdevs.len(),
                rescuable_stale,
            );
            if headed_for_direct_serve {
                for (r, _) in &unavailable_replicas {
                    if !writer_uuids.contains(&r.lvol_uuid) {
                        println!(
                            "🔎 [DRIVER] F36c: corroborating {} on {} as a writer — its absence \
                             would force a single-survivor direct serve",
                            r.lvol_uuid, r.node_name
                        );
                        writer_uuids.push(r.lvol_uuid.clone());
                    }
                }
            }

            // Size-excluded legs count as PRESENT for missingness: their
            // lineage ATTACHED and supplied freshness evidence — the belt's
            // exclusion is a serving-size decision, not a missing writer.
            // Without this, a belt-excluded recorded writer on a Ready node
            // reads as transiently-unavailable: a manufactured 180s defer
            // outage plus a false AckedTailRisk marker (review finding
            // 2026-07-26). A short leg of a synchronous raid1 holds no
            // acked write the kept, larger legs lack.
            let attached_now: Vec<&str> = attached_in_sync
                .iter()
                .map(|s| s.as_str())
                .chain(admitted_standbys.iter().map(|a| a.lvol_uuid.as_str()))
                .chain(size_excluded_uuids.iter().map(|s| s.as_str()))
                .collect();
            // The membership barrier drops the defer while an in-sync leg
            // attaches (freshness_gate::defer_dropped_by_barrier): that leg
            // holds every acked write, the leg left out is marked stale by
            // the assembly write this stage must land, and catch-up heals it.
            let defer_dropped = gate::defer_dropped_by_barrier(barrier, attached_in_sync.len());
            let mut missing: Vec<MissingWriter> = Vec::new();
            for uuid in writer_uuids.iter().filter(|u| !attached_now.contains(&u.as_str())) {
                if defer_dropped {
                    println!(
                        "🔒 [DRIVER] F36c: not deferring for writer {} — under the membership \
                         barrier the attached in-sync leg(s) hold every acked write",
                        uuid
                    );
                    continue;
                }
                // C2 laundering pin: a recorded writer that is NOT in the
                // authoritative membership is still evaluated — skipping it
                // let one membership write silence the gate entirely.
                // Legitimate replacement prunes the writer set in the same
                // guarded patch (prune_writers_for_replacement), so this
                // shape only survives for drift/laundering. With no node to
                // probe it evaluates as transiently missing: defer, then the
                // bounded, evented serve-with-risk path — never silence.
                // (When the chain-intent record lands, an intent that
                // excludes a READY node's leg upgrades this to an outright
                // refusal — wave 2.)
                let Some(rep) = replicas.iter().find(|r| r.lvol_uuid == *uuid) else {
                    missing.push(MissingWriter {
                        lvol_uuid: uuid.clone(),
                        node_name: "<not-in-membership>".to_string(),
                        availability: LegAvailability::NodeNotReady { not_ready_secs: 0 },
                    });
                    continue;
                };
                let availability = match unavailable_replicas
                    .iter()
                    .find(|(r, _)| r.lvol_uuid == *uuid)
                {
                    Some((_, reason)) if gate::is_claim_blocked(reason) => {
                        LegAvailability::ClaimBlocked
                    }
                    _ => self.node_availability(&rep.node_name).await,
                };
                missing.push(MissingWriter {
                    lvol_uuid: uuid.clone(),
                    node_name: rep.node_name.clone(),
                    availability,
                });
            }

            if missing.is_empty() {
                // Full writer set attached (or gate inert on this volume, or
                // the barrier dropped the defer): clear the transient defer
                // marker. The RISK marker is NOT
                // cleared on this evidence — a ServeWithRisk assembly stamps
                // the survivor as the sole writer, so "all writers attached"
                // is true one tick after the loss was flagged (rc1's ~90s
                // amnesia, found live on runaa 3.6c). It clears only when
                // every flagged leg rejoined the writer set or left the
                // membership; the clear is evented as AckedTailResolved so
                // the loss history survives the annotation.
                let annos = self
                    .get_pv_annotations(&record_volume_id)
                    .await
                    .unwrap_or_default();
                if annos.contains_key(F36C_DEFER_KEY) {
                    self.set_pv_annotation(&record_volume_id, F36C_DEFER_KEY, None).await;
                }
                if annos.contains_key(ASSEMBLY_BLOCKED_KEY) {
                    self.set_pv_annotation(&record_volume_id, ASSEMBLY_BLOCKED_KEY, None).await;
                }
                if let Some(marker) = annos.get(F36C_RISK_KEY) {
                    let member_uuids: Vec<String> =
                        replicas.iter().map(|r| r.lvol_uuid.clone()).collect();
                    if gate::risk_marker_resolved(marker, &writer_uuids, &member_uuids) {
                        self.set_pv_annotation(&record_volume_id, F36C_RISK_KEY, None).await;
                        crate::replica_sync::emit_pv_event(
                            &self.kube_client,
                            current_node,
                            &record_volume_id,
                            "Warning",
                            "AckedTailResolved",
                            &format!(
                                "F36c: acked-tail-risk marker resolved on {} — the flagged \
                                 leg(s) rejoined the serving lineage or were replaced; any \
                                 divergent tail is now a recorded loss, not a live fork \
                                 (marker was: {})",
                                current_node, marker
                            ),
                        )
                        .await;
                    }
                }
            } else {
                let now = crate::replica_sync::now_rfc3339();
                let mut missing_uuids: Vec<String> =
                    missing.iter().map(|m| m.lvol_uuid.clone()).collect();
                missing_uuids.sort();
                // Fail CLOSED on marker-state fetch error (C5): an API
                // blip must not read as "no marker" — that re-arms the
                // defer deadline and silently stretches the loss bound.
                let annos = match self.get_pv_annotations_checked(&record_volume_id).await {
                    Ok(a) => a.unwrap_or_default(),
                    Err(e) => {
                        return Err(format!(
                            "F36c: defer-marker state unreadable ({e}) — deferring assembly                              rather than re-arming the deadline blind"
                        )
                        .into());
                    }
                };
                // Wall-clock defer bound, persisted so kubelet's retry
                // cadence can't stretch it; re-armed ONLY when the missing
                // set strictly shrinks (partial progress is new evidence).
                // Any other change keeps the running deadline: F46's
                // server ping-pong alternated the missing set {A}↔{B}
                // faster than the bound, and "changed = re-arm" turned the
                // 180s defer into a forever-wedge.
                let deadline_passed = match annos
                    .get(F36C_DEFER_KEY)
                    .and_then(|v| gate::parse_defer_marker(v))
                {
                    Some((deadline, prev)) if prev == missing_uuids => {
                        gate::deadline_passed(&deadline, &now)
                    }
                    Some((deadline, prev))
                        if !gate::change_is_progress(&prev, &missing_uuids) =>
                    {
                        // Oscillation/growth: carry the deadline, record the
                        // new set so a LATER strict shrink still re-arms.
                        self.set_pv_annotation(
                            &record_volume_id,
                            F36C_DEFER_KEY,
                            Some(&gate::encode_defer_marker(&deadline, &missing_uuids)),
                        )
                        .await;
                        gate::deadline_passed(&deadline, &now)
                    }
                    _ => {
                        let deadline = gate::deadline_from(&now, gate_cfg.defer_secs);
                        self.set_pv_annotation(
                            &record_volume_id,
                            F36C_DEFER_KEY,
                            Some(&gate::encode_defer_marker(&deadline, &missing_uuids)),
                        )
                        .await;
                        false
                    }
                };
                let detail = gate::describe_missing(&missing);
                match gate::evaluate(&missing, deadline_passed, &gate_cfg) {
                    GateDecision::Proceed => {}
                    GateDecision::Defer => {
                        println!(
                            "⏳ [DRIVER] F36C DEFER: writer-set leg(s) transiently unavailable — \
                             refusing to assemble from a possibly-trailing leg: {}",
                            detail
                        );
                        self.set_pv_annotation(
                            &record_volume_id,
                            ASSEMBLY_BLOCKED_KEY,
                            Some(&format!("{}|{}", now, detail)),
                        )
                        .await;
                        crate::replica_sync::emit_pv_event(
                            &self.kube_client,
                            current_node,
                            &record_volume_id,
                            "Warning",
                            "AssemblyDeferred",
                            &format!(
                                "F36c: deferring degraded assembly on {} — last-writer leg(s) \
                                 transiently unavailable ({}); bound {}s, then serve-with-risk",
                                current_node, detail, gate_cfg.defer_secs
                            ),
                        )
                        .await;
                        return Err(format!(
                            "F36c freshness gate: last-writer leg(s) transiently unavailable ({}); \
                             deferring assembly so the freshest leg can rejoin (bound {}s)",
                            detail, gate_cfg.defer_secs
                        )
                        .into());
                    }
                    GateDecision::ServeWithRisk => {
                        println!(
                            "⚠️ [DRIVER] F36C SERVE-WITH-RISK: writer-set leg(s) permanently \
                             unavailable (or defer bound expired) — serving reachable legs: {}",
                            detail
                        );
                        self.set_pv_annotation(
                            &record_volume_id,
                            F36C_RISK_KEY,
                            Some(&format!("{}|{}", now, missing_uuids.join(","))),
                        )
                        .await;
                        self.set_pv_annotation(&record_volume_id, F36C_DEFER_KEY, None).await;
                        if annos.contains_key(ASSEMBLY_BLOCKED_KEY) {
                            self.set_pv_annotation(&record_volume_id, ASSEMBLY_BLOCKED_KEY, None)
                                .await;
                        }
                        crate::replica_sync::emit_pv_event(
                            &self.kube_client,
                            current_node,
                            &record_volume_id,
                            "Warning",
                            "AckedTailRisk",
                            &format!(
                                "F36c: serving without last-writer leg(s) {} on {} — writes acked \
                                 after the last common point may be missing until the leg(s) \
                                 return or are replaced",
                                detail, current_node
                            ),
                        )
                        .await;
                    }
                }
            }
        }

        // Last-resort fallback: with NO leg attached, admit ONE stale
        // replica rather than brick the volume, surfaced loudly via the
        // StaleReplicaAdmitted event below. Never beside an attached leg:
        // raid1 would serve a mix of the two images, and the stage's fsck
        // writes its "repair" of that mix to both legs (the in-sync copy
        // included). See replica_sync::forced_stale_quota. This filled to
        // two bases while assembly needed two; one assembles since ea948edb.
        let mut forced_stale: Vec<String> = Vec::new();
        let forced_quota = crate::replica_sync::forced_stale_quota(base_bdevs.len());
        if forced_quota > 0 && !excluded_stale.is_empty() {
            println!(
                "⚠️ [DRIVER] No attachable in-sync leg with stale replicas excluded — \
                 forced stale admission of one leg, serving alone (missed-tail hazard, evented)"
            );
            for (i, replica) in &excluded_stale {
                if forced_stale.len() >= forced_quota {
                    break;
                }
                // Audit 2026-07-29 (the model's StaleFloor pool guards):
                // never force-admit a mid-flight hot-rejoin artifact — the
                // exclusion phase's own rule ("never admit it directly,
                // whatever its sync_state") which this loop previously
                // bypassed — or a leg under a LIVE maintenance-drain mark
                // (its tgt is about to restart; the roller owns it). And,
                // 2026-10-27, never a head that is not a crash-consistent
                // image: an empty placeholder (restore, U11 replacement) or
                // any catch-up revert in flight (full build: empty, partly
                // replayed; delta: reverted to an older epoch, copied in
                // address order). This fallback trades a missed TAIL for
                // availability; those heads are not a tail
                // (Inv_NoVirginServing: EmptyHeadRestore, EmptyHeadU11).
                // The loop now serves only the last-resort single leg.
                let rec = record.as_ref().and_then(|r| r.get(&replica.lvol_uuid));
                let now = crate::replica_sync::now_rfc3339();
                if !crate::replica_sync::forced_stale_admissible(rec, &now) {
                    println!(
                        "   ⤷ {} skipped for forced-stale admission (hot-rejoin marker, live \
                         maintenance mark, or a head that is empty or mid catch-up)",
                        replica.lvol_uuid
                    );
                    continue;
                }
                let live_uuid = record
                    .as_ref()
                    .and_then(|r| r.get(&replica.lvol_uuid))
                    .map(|r| r.live_lvol_uuid().to_string())
                    .unwrap_or_else(|| replica.lvol_uuid.clone());
                match self.attach_replica_base(volume_id, *i, replica, &live_uuid).await {
                    Ok(bdev) => {
                        // F43 doc item #8: a stale leg is admitted for
                        // availability, but never a SHORT one — the belt
                        // above already fixed the serving size, and this
                        // leg joins after it. Covers the solo-short-leg
                        // direct-serve case no raid-create boundary sees.
                        if crate::leg_size_guard::enabled() {
                            if let Some(reference) = leg_size_reference {
                                let bytes = match catchup::get_bdev(self, current_node, &bdev).await {
                                    Ok(row) => row.as_ref().and_then(crate::leg_size_guard::bytes_of),
                                    Err(e) => {
                                        return Err(format!(
                                            "leg-size probe failed for {} on {}: {} — failing \
                                             closed (retry)",
                                            bdev, current_node, e
                                        )
                                        .into())
                                    }
                                };
                                if let Some(b) = bytes {
                                    if b < reference {
                                        let reason = format!(
                                            "forced-stale leg {} is {}B but the assembly serves \
                                             {}B — a short leg shrinks the device under its \
                                             filesystem (F43 doc item #8); refused",
                                            bdev, b, reference
                                        );
                                        println!("⚠️ [DRIVER] LEG-SIZE EXCLUSION: {}", reason);
                                        crate::replica_sync::emit_pv_event(
                                            &self.kube_client,
                                            current_node,
                                            &record_volume_id,
                                            "Warning",
                                            "LegSizeMismatchExcluded",
                                            &reason,
                                        )
                                        .await;
                                        unavailable_replicas.push((replica, reason));
                                        continue;
                                    }
                                }
                            }
                        }
                        base_bdevs.push(bdev);
                        base_uuids.push(replica.lvol_uuid.clone());
                        forced_stale.push(replica.lvol_uuid.clone());
                    }
                    Err(reason) => {
                        println!(
                            "   ✗ Replica {} on node {} UNAVAILABLE: {}",
                            i + 1,
                            replica.node_name,
                            reason
                        );
                        unavailable_replicas.push((replica, reason));
                    }
                }
            }
        }

        // Degraded assembly floor. This was total.min(2), which vetoed
        // staging after a PERMANENT node loss (2u/2.4: r2 + terminated
        // node = "need minimum 2 replicas, only 1 available" forever —
        // the exact outage replicas exist to survive) while a LIVE raid
        // losing the same leg keeps serving 1/2. Staleness is policed
        // explicitly above (Stale always excluded, standbys deferred,
        // hot-rejoin markers excluded, unbuilt heads never force-admitted); a
        // merely-UNAVAILABLE replica contributes no data, so refusing to
        // serve without it protects nothing. Assemble with whatever
        // in-sync legs attached; refuse only at zero. SPDK raid1 accepts
        // a single-base create.
        let total_replicas = replicas.len();
        let available_count = base_bdevs.len();
        let unavailable_count = unavailable_replicas.len();
        let min_required = 1;

        if available_count < min_required {
            // Cannot create RAID with fewer than 2 replicas
            let unavailable_nodes: Vec<String> = unavailable_replicas
                .iter()
                .map(|(r, reason)| format!("{} ({})", r.node_name, reason))
                .collect();

            return Err(format!(
                "Cannot create RAID 1: need minimum {} replicas, only {} available \
                 ({} standby deferred, {} stale excluded). Unavailable: [{}]",
                min_required,
                available_count,
                deferred_standbys.len() - admitted_standbys.len(),
                excluded_stale.len() - forced_stale.len(),
                unavailable_nodes.join(", ")
            ).into());
        }

        // Log degraded status if applicable
        if unavailable_count > 0 {
            println!("⚠️ [DRIVER] DEGRADED MODE: {}/{} replicas available",
                     available_count, total_replicas);
            for (replica, reason) in &unavailable_replicas {
                println!("   - {} on node {}: {}",
                         replica.lvol_uuid, replica.node_name, reason);
            }
            println!("   Note: Unavailable replicas will be re-added when nodes recover");
        }

        // Replicas deliberately left out in a healable state (standby or
        // stale-with-catch-up-pending) must not be re-marked stale or
        // counted as silently-admitted by the bookkeeping below.
        let skipped: Vec<String> = deferred_standbys
            .iter()
            .map(|r| r.lvol_uuid.clone())
            .filter(|u| !admitted_standbys.iter().any(|a| a.lvol_uuid == *u))
            .chain(
                excluded_stale
                    .iter()
                    .map(|(_, r)| r.lvol_uuid.clone())
                    .filter(|u| !forced_stale.contains(u)),
            )
            .collect();

        // F36c record-before-writes: persist the new serving membership
        // (writer set + exclusion staleness) BEFORE the assembly can take a
        // write. A crash between this write and raid-online leaves a record
        // that is at worst conservative — a too-early stale mark or a
        // too-large writer set only defers a later assembly, never loses an
        // acked write.
        //
        // With the membership barrier the write must land (§12, the record
        // shape): a raid built without a leg that failed to attach records no
        // loss for it (its slot is empty, or there is none), so the barrier
        // holds none of its writes, and the record would otherwise still call
        // that leg in sync. The same goes for a single-survivor direct serve,
        // which has no raid at all.
        if let Err(e) = self
            .record_assembly_sync_state(volume_id, replicas, &unavailable_replicas, &skipped)
            .await
        {
            if barrier {
                return Err(format!(
                    "replica sync record for {record_volume_id} not written ({e}) — with the \
                     membership barrier the assembly is recorded before it serves; kubelet retries"
                )
                .into());
            }
            println!(
                "⚠️ [DRIVER] Failed to update replica sync record for {} (non-fatal): {}",
                volume_id, e
            );
        }

        // The attaches above registered new bdevs; any that carry an old raid
        // superblock will spawn a phantom raid from the asynchronous examine
        // hook. Settle examine before looking at raid state (§3 discipline).
        if let Err(e) = self.wait_for_examine().await {
            println!("⚠️ [DRIVER] bdev_wait_for_examine failed (continuing): {}", e);
        }

        // A slot for every member (series patch 0016; `raid_empty_slot`). A
        // member this stage left out (unreachable, stale, a deferred standby)
        // leaves its slot empty, in the shape a member the online raid lost
        // leaves it, so hot rejoin adds the leg to the live raid when it
        // returns (`hot_rejoin::raid_has_empty_slot`); before, it waited for
        // the next stage. An empty slot records no barrier loss: the record
        // write above is what makes the left-out leg stale, as before. A
        // 1-of-N stage is a raid [leg, ""] too, where the target takes it. A
        // target without 0016 refuses "" before it creates anything, and the
        // stage assembles as before: the legs it attached, or direct.
        let empty_slots = crate::raid_empty_slot::empty_slots(
            total_replicas,
            base_bdevs.len(),
            crate::raid_empty_slot::enabled(),
        );
        let single_survivor = base_bdevs.len() == 1 && total_replicas > 1;
        let mut assembled: Option<(String, usize)> = None;
        if !single_survivor || empty_slots > 0 {
            self.stop_stale_own_ublk_disks(volume_id, &record_volume_id, &raid_name).await?;
            println!(
                "🔧 [DRIVER] Creating RAID 1 bdev: {} with {} base bdevs and {} empty slot(s)",
                raid_name,
                base_bdevs.len(),
                empty_slots
            );
            let slots = crate::raid_empty_slot::with_empty_slots(&base_bdevs, empty_slots);
            match self.ensure_raid1_bdev(&raid_name, slots, barrier).await {
                Ok(name) => assembled = Some((name, empty_slots)),
                Err(e)
                    if empty_slots > 0
                        && crate::raid_empty_slot::is_refusal(&e.to_string()) =>
                {
                    println!(
                        "⚠️ [DRIVER] spdk-tgt on {} refuses an empty raid1 slot (no series patch \
                         0016): assembling without one, so a leg left out joins at the next \
                         stage, not live",
                        current_node
                    );
                    if !single_survivor {
                        let name =
                            self.ensure_raid1_bdev(&raid_name, base_bdevs.clone(), barrier).await?;
                        assembled = Some((name, 0));
                    }
                }
                Err(e) => return Err(e),
            }
        }

        // SPDK raid1 refuses a single-base create (EINVAL, verified live on
        // v26.05) — so where the target takes no empty slot (above), a
        // multi-replica volume down to ONE in-sync leg after a permanent node
        // loss (2u/2.4) is served DIRECT on that leg, no raid layer, exactly
        // like an r1 volume. The PV is annotated so the consumer-blindness
        // monitor doesn't strike-and-repair against the missing raid; the
        // annotation clears on the next assembly that makes a raid.
        // Annotation homing (C5, wave 2): the degraded-direct exemption is
        // written ONCE, on the volume's record-home PV (the user PV). The
        // monitor resolves the same home via storage_id_of_handle from
        // whichever PV object it examines — setter/reader asymmetry (the
        // F32 class; the F38 enabler; the rc3 dual-write) is structurally
        // gone because there is only one location to disagree about.
        let raid_bdev_name = match assembled {
            None => {
                let direct = base_bdevs[0].clone();
                println!(
                    "⚠️ [DRIVER] SINGLE-SURVIVOR DIRECT SERVE: {} on {} (no raid layer; \
                     redundancy lost until a replacement replica is provisioned)",
                    direct, current_node
                );
                self.set_pv_annotation(
                    &record_volume_id,
                    "chert.us/degraded-direct",
                    Some(current_node),
                )
                .await;
                crate::replica_sync::emit_pv_event(
                    &self.kube_client,
                    current_node,
                    &record_volume_id,
                    "Warning",
                    "DegradedDirectServe",
                    &format!(
                        "Serving the single surviving replica DIRECT on {} (1 of {} legs, no raid \
                         layer); redundancy restores via replica re-placement + catch-up",
                        current_node, total_replicas
                    ),
                )
                .await;
                direct
            }
            Some((name, left_empty)) => {
                if unavailable_count > 0 {
                    println!("⚠️ [DRIVER] RAID 1 bdev created in DEGRADED mode: {}", name);
                    crate::replica_sync::emit_pv_event(
                        &self.kube_client,
                        current_node,
                        &record_volume_id,
                        "Warning",
                        "DegradedAssembly",
                        &format!(
                            "RAID1 assembled DEGRADED on {}: {} of {} legs ({} unavailable); \
                             missing legs heal via catch-up or re-placement{}",
                            current_node,
                            available_count,
                            total_replicas,
                            unavailable_count,
                            if left_empty > 0 {
                                format!(
                                    ", and rejoin the live raid ({} empty slot(s))",
                                    left_empty
                                )
                            } else {
                                String::new()
                            }
                        ),
                    )
                    .await;
                } else {
                    println!("✅ [DRIVER] RAID 1 bdev created: {}", name);
                }
                self.set_pv_annotation(&record_volume_id, "chert.us/degraded-direct", None)
                    .await;
                // Mid-upgrade hygiene: clear any rc3-era copy on the backing PV
                // so the monitor's transition fallback can't keep exempting a
                // volume that regained its raid.
                if let Some(storage_id) = crate::identity::parse_backing_handle(volume_id) {
                    let legacy = crate::identity::backing_pv_name(storage_id);
                    self.set_pv_annotation(&legacy, "chert.us/degraded-direct", None).await;
                }
                name
            }
        };

        Ok(raid_bdev_name)
    }

    /// F43 #7 companion, before a raid create: stop this volume's own stale
    /// ublk disks over its legs (see the comment inside).
    async fn stop_stale_own_ublk_disks(
        &self,
        volume_id: &str,
        record_volume_id: &str,
        raid_name: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use crate::catchup;
        let current_node = &self.node_id;
        // ── F43 #7 pre-assembly converger (review finding 2026-07-26) ─
        // A stale direct-serve ublk disk of THIS volume's previous
        // stage attempt over a base leg would 409 the create at the
        // construction boundary with NO healer (the rehydrate reaper
        // skips multi-replica PVs). Stop our own stale disks first —
        // the guarded stop's F37 kernel-opener probe refuses a disk
        // with live openers, so a genuinely-consumed leg keeps its
        // veto and the stage fails loudly instead of corrupting.
        if crate::guarded_destroy::construction_guard_enabled() {
            match catchup::CatchupRpc::spdk_rpc(
                self,
                current_node,
                &serde_json::json!({ "method": "ublk_get_disks" }),
            )
            .await
            {
                Ok(resp) => {
                    let disks: Vec<serde_json::Value> = resp
                        .get("result")
                        .and_then(|r| r.as_array())
                        .cloned()
                        .unwrap_or_default();
                    // Identity-domain audit B1 (2026-07-27): ublk ids
                    // are minted from the INNER storage id and the
                    // `chert.us/ublk-id` annotation lives on the
                    // BACKING PV — deriving both from the staged
                    // (wrapper) id made this attribution empty on RWX
                    // server nodes, defeating the converger it feeds.
                    // Cover both domains (identical for RWO), same
                    // philosophy as per_replica_controller_prefixes.
                    let mut expected_ids = vec![
                        self.generate_ublk_id(crate::identity::storage_id_of_handle(volume_id)),
                        self.generate_ublk_id(volume_id),
                    ];
                    expected_ids.dedup();
                    for pv in [
                        crate::identity::pv_name_of_handle(volume_id),
                        record_volume_id.to_string(),
                    ] {
                        if let Some(anno) = self
                            .get_pv_annotations(&pv)
                            .await
                            .unwrap_or_default()
                            .get("chert.us/ublk-id")
                            .and_then(|v| v.parse::<u32>().ok())
                        {
                            if !expected_ids.contains(&anno) {
                                expected_ids.push(anno);
                            }
                        }
                    }
                    for (id, bdev) in crate::guarded_destroy::stale_own_ublk_disks(
                        &disks,
                        &expected_ids,
                        raid_name,
                    ) {
                        println!(
                            "🧹 [DRIVER] Stopping this volume's STALE ublk disk {} over {} \
                             before assembly (guarded; a live consumer refuses the stop)",
                            id, bdev
                        );
                        // NOT delete_ublk_block_device — that helper
                        // swallows failures as best-effort cleanup, and
                        // a REFUSED stop (live openers, the F37 veto)
                        // must fail this stage loudly.
                        self.call_node_agent(
                            current_node,
                            "/api/ublk/delete",
                            &serde_json::json!({
                                "method": crate::guarded_destroy::RPC_UBLK_STOP_DISK,
                                "params": { "ublk_id": id }
                            }),
                        )
                        .await
                        .map_err(|e| {
                            format!(
                                "stale ublk disk {} over {} could not be stopped before \
                                 assembly: {} — failing the stage rather than constructing \
                                 a second writer (F43 doc §6.4)",
                                id, bdev, e
                            )
                        })?;
                    }
                }
                Err(e) if e.to_string().contains("Method not found") => {} // no ublk support
                Err(e) => {
                    println!(
                        "⚠️ [DRIVER] ublk pre-assembly probe failed (boundary guard remains \
                         the backstop): {}",
                        e
                    );
                }
            }
        }
        Ok(())
    }

    /// Delete every flint-owned NVMe-oF subsystem on this node that exports
    /// `bdev` (see `flint_subsystems_exporting_bdev` for the match rules).
    /// Used at NodeStage before a consumer-local lvol is claimed as a raid
    /// base; live-cluster regression 2026-06-12 (stage-2 e2e on runf).
    async fn drop_stale_local_exports(
        &self,
        bdev: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let payload = serde_json::json!({"method": "nvmf_get_subsystems", "params": {}});
        let response = self.call_node_agent(&self.node_id, "/api/spdk/rpc", &payload).await?;
        let empty = serde_json::json!([]);
        let subsystems = response.get("result").unwrap_or(&empty);
        for nqn in flint_subsystems_exporting_bdev(subsystems, bdev) {
            println!("   Dropping stale local export {} of {}", nqn, bdev);
            // Through the F49 deregister-then-delete endpoint, NOT the raw
            // RPC passthrough: a raw nvmf_delete_subsystem leaves the NQN in
            // the node agent's loss-detector registry, and the 10s detector
            // then re-mints the export — re-claiming the lvol out from
            // under the bdev_raid_create this cleanup exists to unblock
            // (docs/f49-local-leg-export-squatter.md).
            let del = serde_json::json!({ "nqn": nqn });
            self.call_node_agent(&self.node_id, "/api/exports/drop_local", &del).await?;
        }
        Ok(())
    }

    /// Attach one replica as a raid base on this node: local lvols verify
    /// directly, remote ones go through the fenced NVMe-oF export + attach.
    /// `bdev_name` is the live head (the identity uuid unless a catch-up
    /// revert recorded an `active_lvol_uuid` override).
    async fn attach_replica_base(
        &self,
        volume_id: &str,
        replica_index: usize,
        replica: &ReplicaInfo,
        bdev_name: &str,
    ) -> Result<String, String> {
        if replica.node_name == self.node_id {
            println!("   Replica {}: LOCAL access (lvol: {})", replica_index + 1, bdev_name);
            // A surviving NVMe-oF export of this lvol (created while a
            // previous consumer ran on another node) holds a write-mode
            // open, so the raid module's exclusive claim of the local base
            // fails with EPERM at bdev_raid_create. This node is the
            // volume's new exclusive consumer — the fence whitelist already
            // admits only us — so any subsystem exporting the lvol is
            // stale; drop it before claiming.
            if let Err(e) = self.drop_stale_local_exports(bdev_name).await {
                println!("   ⚠ Stale local export cleanup failed (continuing): {}", e);
            }
            match self.verify_local_lvol_exists(bdev_name).await {
                Ok(bdev) => {
                    println!("   ✓ Local replica verified: {}", bdev);
                    Ok(bdev)
                }
                Err(e) => Err(format!("Local lvol not found: {}", e)),
            }
        } else {
            println!(
                "   Replica {}: REMOTE access (node: {}, setting up NVMe-oF...)",
                replica_index + 1,
                replica.node_name
            );
            match self
                .try_attach_remote_replica(volume_id, replica, replica_index, bdev_name)
                .await
            {
                Ok(nvme_bdev) => {
                    println!("   ✓ Attached remote replica as: {}", nvme_bdev);
                    Ok(nvme_bdev)
                }
                Err(e) => Err(format!("NVMe-oF connection failed: {}", e)),
            }
        }
    }

    /// Persist the membership outcome of a raid assembly on the PV
    /// (incremental-rebuild phase 1, §9-1). Called BEFORE the assembly is
    /// created (F36c record-before-writes): a replica excluded here stops
    /// receiving writes the moment the degraded raid goes online — that is
    /// the in_sync → stale transition — and the included legs become the
    /// volume's writer set, stamped before they can take a write. A stale
    /// replica that was force-admitted (phase-4 below-minimum fallback) is
    /// surfaced as a StaleReplicaAdmitted event. `skipped` are replicas
    /// deliberately left out in a healable state (deferred standbys,
    /// excluded stale): they are neither re-marked stale (a standby must
    /// keep chasing) nor counted as admitted. Err when the write failed: the
    /// caller decides (best effort without the membership barrier, where the
    /// node agent's health monitor converges the record; fatal with it).
    async fn record_assembly_sync_state(
        &self,
        volume_id: &str,
        replicas: &[ReplicaInfo],
        unavailable_replicas: &[(&ReplicaInfo, String)],
        skipped: &[String],
    ) -> Result<(), String> {
        use crate::replica_sync::{self, SyncState};

        let excluded: Vec<(String, String)> = unavailable_replicas
            .iter()
            .map(|(r, reason)| (r.lvol_uuid.clone(), reason.clone()))
            .collect();
        let included: Vec<String> = replicas
            .iter()
            .map(|r| r.lvol_uuid.clone())
            .filter(|uuid| !excluded.iter().any(|(e, _)| e == uuid))
            .filter(|uuid| !skipped.contains(uuid))
            .collect();

        let now = replica_sync::now_rfc3339();
        let current_node = self.node_id.clone();
        let mut newly_stale: Vec<String> = Vec::new();
        let mut admitted_stale: Vec<String> = Vec::new();
        let result = replica_sync::update_sync_record(&self.kube_client, volume_id, |record| {
            // The closure may run more than once on write conflicts.
            newly_stale.clear();
            admitted_stale.clear();
            admitted_stale.extend(
                included
                    .iter()
                    .filter(|uuid| {
                        record
                            .get(uuid)
                            .map(|r| r.sync_state != SyncState::InSync)
                            .unwrap_or(false)
                    })
                    .cloned(),
            );
            for (uuid, reason) in &excluded {
                let why = format!(
                    "excluded from raid assembly on {}: {}",
                    current_node, reason
                );
                if record.mark_stale(uuid, &why, &now) {
                    newly_stale.push(uuid.clone());
                }
            }
            // F36c: `included` is exactly the membership of the assembly
            // about to be created (in-sync attachers, stage-admitted
            // standbys, forced-stale admissions) — stamp it as the writer
            // set before it can take a write.
            record.set_writer_set(&included, &now);
        })
        .await;

        match result {
            Ok(Some(_)) => {
                for uuid in &newly_stale {
                    let node = replicas
                        .iter()
                        .find(|r| r.lvol_uuid == *uuid)
                        .map(|r| r.node_name.as_str())
                        .unwrap_or("unknown");
                    replica_sync::emit_pv_event(
                        &self.kube_client,
                        &self.node_id,
                        volume_id,
                        "Warning",
                        "ReplicaStale",
                        &format!(
                            "Replica {} on node {} excluded from raid assembly on {} — it is no longer receiving writes",
                            uuid, node, self.node_id
                        ),
                    )
                    .await;
                }
                for uuid in &admitted_stale {
                    let node = replicas
                        .iter()
                        .find(|r| r.lvol_uuid == *uuid)
                        .map(|r| r.node_name.as_str())
                        .unwrap_or("unknown");
                    println!(
                        "⚠️ [DRIVER] STALE replica {} (node {}) admitted to raid for {} without catch-up — \
                         reads may return stale data for writes it missed (incremental rebuild lands in phase 3/4)",
                        uuid, node, volume_id
                    );
                    replica_sync::emit_pv_event(
                        &self.kube_client,
                        &self.node_id,
                        volume_id,
                        "Warning",
                        "StaleReplicaAdmitted",
                        &format!(
                            "Stale replica {} on node {} was admitted to the raid on {} without catch-up; \
                             it may serve stale reads for the writes it missed",
                            uuid, node, self.node_id
                        ),
                    )
                    .await;
                }
                Ok(())
            }
            Ok(None) => Ok(()), // single-replica volume: no sync record applies
            Err(e) => Err(e.to_string()),
        }
    }

    /// Try to attach a remote replica via NVMe-oF
    /// Returns Ok(bdev_name) on success, Err on failure (node down, connection refused, etc.)
    /// `bdev_name` is the bdev to export — the replica's live head uuid
    /// (post-revert override aware, incremental-rebuild phase 4).
    async fn try_attach_remote_replica(
        &self,
        volume_id: &str,
        replica: &ReplicaInfo,
        replica_index: usize,
        bdev_name: &str,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        // Create NVMe-oF target on remote node. F46: this is a LEG export —
        // minted in the inner domain no matter which handle we staged under.
        // The old wrapper-derived mint (`volume_nqn("<staged>_<i>")`) is what
        // left every RWX leg with dual-domain subsystems: catch-up had
        // already exported the head under the inner shape, so the wrapper
        // add_ns failed claim-shaped and the freshness gate read its own
        // residue as "claim-blocked" forever.
        let conn_info = self.setup_replica_export_on_node(
            &replica.node_name,
            bdev_name,
            volume_id,
            replica_index,
            &self.node_id,
        ).await?;

        // Attach NVMe-oF target from current node
        let nvme_bdev = self.connect_to_nvmeof_target(&conn_info).await?;
        Ok(nvme_bdev)
    }

    /// Verify that a local lvol exists and return its bdev name
    async fn verify_local_lvol_exists(
        &self,
        lvol_uuid: &str,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        // Query SPDK to verify the lvol exists
        let payload = serde_json::json!({
            "method": "bdev_get_bdevs",
            "params": {
                "name": lvol_uuid
            }
        });

        match self.call_node_agent(&self.node_id, "/api/spdk/rpc", &payload).await {
            Ok(response) => {
                // Check if response contains the bdev
                if let Some(result) = response.get("result") {
                    if let Some(bdevs) = result.as_array() {
                        if !bdevs.is_empty() {
                            // Return the bdev name (could be UUID or lvs/name format)
                            if let Some(name) = bdevs[0].get("name").and_then(|n| n.as_str()) {
                                return Ok(name.to_string());
                            }
                            return Ok(lvol_uuid.to_string());
                        }
                    }
                }
                Err(format!("Lvol {} not found in SPDK", lvol_uuid).into())
            }
            Err(e) => Err(format!("Failed to query lvol {}: {}", lvol_uuid, e).into())
        }
    }

    /// Whether this stage's raid gets the membership barrier (§12, the record
    /// shape): on unless `FLINT_MEMBERSHIP_BARRIER=disabled`, and only where
    /// the node-local spdk-tgt has it (series patch 0014 adds
    /// `bdev_raid_confirm_membership`; the version string cannot tell a
    /// patched v26.09 from a plain one). Asked at every assembly, not cached,
    /// so an spdk-tgt replaced under a running driver is asked again. A failed
    /// probe fails the stage (kubelet retries) rather than create a raid
    /// without the barrier for its whole life.
    async fn membership_barrier_active(&self) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        if !crate::membership_barrier::enabled() {
            return Ok(false);
        }
        let payload = json!({ "method": "rpc_get_methods" });
        let resp = self
            .call_node_agent(&self.node_id, "/api/spdk/rpc", &payload)
            .await
            .map_err(|e| {
                format!(
                    "rpc_get_methods on {} failed ({}): the membership barrier cannot be decided; \
                     kubelet retries",
                    self.node_id, e
                )
            })?;
        let active = crate::membership_barrier::methods_have_barrier(&resp);
        if !active {
            println!(
                "⚠️ [DRIVER] spdk-tgt on {} has no membership barrier (series patch 0014): the raid \
                 is created without it",
                self.node_id
            );
        }
        Ok(active)
    }

    /// NodeUnstage's barrier pass, before the unmount (§12, the record
    /// shape): a raid still holding writes for an unrecorded loss would let
    /// the unmount's flush wait on them, and `bdev_raid_delete` would then
    /// fail them, which the filesystem sees as EIO on writeback. Runs the node
    /// agent's step for the volume's raid until nothing is pending, for up to
    /// ten seconds; Err asks kubelet to retry the unstage. A raid without the
    /// barrier, an absent raid or an unreadable one passes: the teardown that
    /// follows has its own errors. So does a raid whose held writes were
    /// already failed for a consumer the volume has left
    /// (`membership_barrier::unstage_may_proceed`).
    pub async fn settle_membership_before_unstage(&self, volume_id: &str) -> Result<(), String> {
        use crate::membership_barrier::{self, Barrier, Step};
        struct NodeLocal<'a>(&'a SpdkCsiDriver);
        #[async_trait::async_trait]
        impl membership_barrier::Spdk for NodeLocal<'_> {
            async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
                let payload = json!({ "method": method, "params": params });
                self.0
                    .call_node_agent(&self.0.node_id, "/api/spdk/rpc", &payload)
                    .await
                    .map_err(|e| e.to_string())
            }
        }

        let raid_name =
            crate::identity::raid_name(&crate::identity::StagedHandle::new(volume_id));
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let raid = match self.get_raid_bdev(&raid_name).await {
                Ok(Some(raid)) => raid,
                Ok(None) | Err(_) => return Ok(()),
            };
            let barrier = match Barrier::of_raid(&raid) {
                Some(b) if b.pending => b,
                _ => return Ok(()),
            };
            // At unstage the attachment still names this node; one that does
            // not is a force-detach, and its held writes fail at once.
            let out = membership_barrier::step(
                &NodeLocal(self),
                &self.kube_client,
                &self.node_id,
                &raid,
                membership_barrier::NOWHERE_PASSES,
            )
            .await;
            if membership_barrier::unstage_may_proceed(&barrier, &out.step) {
                return Ok(());
            }
            let why = match out.step {
                Step::Confirmed { seq, .. } => {
                    println!("✅ [DRIVER] {}: losses through seq {} recorded before unstage", raid_name, seq);
                    continue;
                }
                Step::Idle | Step::Failed(_) => return Ok(()),
                Step::Waiting(why) | Step::Error(why) => why,
            };
            if tokio::time::Instant::now() >= deadline {
                return Err(format!(
                    "{raid_name} holds writes for a leg loss not yet recorded ({why}); the unstage \
                     waits for the record rather than fail them"
                ));
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    }

    /// Whether the node-local SPDK supports `bdev_raid_delete` with
    /// `clear_sb` (added in SPDK v26.05). Without it, deleting a phantom
    /// raid leaves the on-disk superblocks behind and they re-arm the §3
    /// examine hazard on the next bdev registration.
    pub async fn spdk_supports_clear_sb(&self) -> bool {
        *self
            .clear_sb_support
            .get_or_init(|| async {
                let payload = json!({ "method": "spdk_get_version" });
                match self.call_node_agent(&self.node_id, "/api/spdk/rpc", &payload).await {
                    Ok(resp) => {
                        let major = resp["result"]["fields"]["major"].as_i64().unwrap_or(0);
                        let minor = resp["result"]["fields"]["minor"].as_i64().unwrap_or(0);
                        let supported = major > 26 || (major == 26 && minor >= 5);
                        println!(
                            "ℹ️ [DRIVER] SPDK v{}.{:02} — bdev_raid_delete clear_sb {}",
                            major,
                            minor,
                            if supported { "supported" } else { "NOT supported (phantom deletes leave superblocks)" }
                        );
                        supported
                    }
                    Err(_) => false,
                }
            })
            .await
    }

    /// Best-effort PV annotation set/clear (merge patch; None removes).
    /// Used for operational state markers like `chert.us/degraded-direct` —
    /// a failed patch must never fail the data-path operation it decorates.
    pub async fn set_pv_annotation(&self, pv_name: &str, key: &str, value: Option<&str>) {
        use k8s_openapi::api::core::v1::PersistentVolume;
        use kube::api::{Api, Patch, PatchParams};
        let pvs: Api<PersistentVolume> = Api::all(self.kube_client.clone());
        let patch = serde_json::json!({ "metadata": { "annotations": { key: value } } });
        if let Err(e) = pvs
            .patch(pv_name, &PatchParams::default(), &Patch::Merge(&patch))
            .await
        {
            println!(
                "⚠️ [DRIVER] PV annotation patch failed ({}={:?} on {}): {}",
                key, value, pv_name, e
            );
        }
    }

    /// Read a PV's annotations. Best effort: None on API error or missing
    /// PV — callers treat that as "no markers".
    pub async fn get_pv_annotations(
        &self,
        pv_name: &str,
    ) -> Option<std::collections::BTreeMap<String, String>> {
        self.get_pv_annotations_checked(pv_name).await.ok().flatten()
    }

    /// Error-surfacing variant: Err = the API call FAILED and nothing may be
    /// concluded about marker state (C5 residual: the F36c gate's
    /// unwrap_or_default read let an API blip read as "no defer marker" and
    /// silently re-arm the loss deadline).
    pub async fn get_pv_annotations_checked(
        &self,
        pv_name: &str,
    ) -> Result<Option<std::collections::BTreeMap<String, String>>, String> {
        use k8s_openapi::api::core::v1::PersistentVolume;
        let pvs: Api<PersistentVolume> = Api::all(self.kube_client.clone());
        Ok(pvs
            .get_opt(pv_name)
            .await
            .map_err(|e| format!("PV {} annotations fetch failed: {e}", pv_name))?
            .and_then(|pv| pv.metadata.annotations))
    }

    /// F36c permanent-vs-transient evidence for a missing writer's node.
    /// An API blip reads as NodeReady (transient): deferring while blind is
    /// the bounded-safe direction — the defer deadline caps it. F33 caveat
    /// (Ready node, dead tgt) is likewise absorbed by the deadline, not by
    /// trusting Ready as proof of anything beyond "not permanently gone".
    async fn node_availability(&self, node_name: &str) -> crate::freshness_gate::LegAvailability {
        use crate::freshness_gate::LegAvailability;
        let nodes: Api<k8sNode> = Api::all(self.kube_client.clone());
        match nodes.get_opt(node_name).await {
            Err(_) => LegAvailability::NodeReady,
            Ok(None) => LegAvailability::NodeGone,
            Ok(Some(node)) => {
                let ready = node
                    .status
                    .as_ref()
                    .and_then(|s| s.conditions.as_ref())
                    .and_then(|cs| cs.iter().find(|c| c.type_ == "Ready"));
                match ready {
                    Some(c) if c.status == "True" => LegAvailability::NodeReady,
                    Some(c) => {
                        let not_ready_secs = c
                            .last_transition_time
                            .as_ref()
                            .map(|t| {
                                (chrono::Utc::now().timestamp() - t.0.as_second()).max(0) as u64
                            })
                            .unwrap_or(0);
                        LegAvailability::NodeNotReady { not_ready_secs }
                    }
                    // No Ready condition at all (node just registered):
                    // treat as freshly NotReady — transient, deadline-bounded.
                    None => LegAvailability::NodeNotReady { not_ready_secs: 0 },
                }
            }
        }
    }

    /// Wait for all in-flight bdev examine callbacks to finish. Examine is
    /// asynchronous: a bdev registered a moment ago (nvme attach, lvolstore
    /// load) may still be spawning a phantom raid. Settle before inspecting.
    async fn wait_for_examine(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let payload = json!({ "method": "bdev_wait_for_examine" });
        self.call_node_agent(&self.node_id, "/api/spdk/rpc", &payload).await?;
        Ok(())
    }

    /// Wait, at most `budget`, until every lvstore in `names` is loaded on
    /// this node's spdk-tgt (see `create_raid_from_replicas`). Returns the
    /// ones still absent at the deadline; a failed query counts as absent.
    async fn wait_for_local_lvstores(
        &self,
        volume_id: &str,
        names: &[String],
        budget: std::time::Duration,
    ) -> Vec<String> {
        let start = std::time::Instant::now();
        let payload = json!({ "method": "bdev_lvol_get_lvstores" });
        let mut waited = false;
        loop {
            let absent = match self.call_node_agent(&self.node_id, "/api/spdk/rpc", &payload).await {
                Ok(response) => lvstores_not_loaded(names, &response),
                Err(_) => names.to_vec(),
            };
            if absent.is_empty() {
                if waited {
                    println!(
                        "✅ [DRIVER] Local lvstore(s) loaded after {:.1}s; judging the local legs of {}",
                        start.elapsed().as_secs_f64(),
                        volume_id
                    );
                }
                return absent;
            }
            if start.elapsed() >= budget {
                println!(
                    "⚠️ [DRIVER] Local lvstore(s) {:?} still not loaded after {}s; the local legs of {} \
                     are judged without them",
                    absent,
                    budget.as_secs(),
                    volume_id
                );
                return absent;
            }
            if !waited {
                println!(
                    "⏳ [DRIVER] Local lvstore(s) {:?} not loaded yet (spdk-tgt restarted?); waiting up \
                     to {}s before judging the local legs of {}",
                    absent,
                    budget.as_secs(),
                    volume_id
                );
                waited = true;
            }
            let _ = self.wait_for_examine().await;
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }

    /// Fetch the raid bdev record by name on the local SPDK, if present.
    async fn get_raid_bdev(
        &self,
        raid_name: &str,
    ) -> Result<Option<Value>, Box<dyn std::error::Error + Send + Sync>> {
        let payload = json!({
            "method": "bdev_raid_get_bdevs",
            "params": { "category": "all" }
        });
        let response = self.call_node_agent(&self.node_id, "/api/spdk/rpc", &payload).await?;
        let raid = response
            .get("result")
            .and_then(|r| r.as_array())
            .and_then(|raids| {
                raids
                    .iter()
                    .find(|r| r.get("name").and_then(|n| n.as_str()) == Some(raid_name))
            })
            .cloned();
        Ok(raid)
    }

    /// Delete a raid bdev, clearing on-disk superblocks when SPDK supports it.
    async fn delete_raid_bdev(
        &self,
        raid_name: &str,
        clear_sb: bool,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let mut params = json!({ "name": raid_name });
        if clear_sb {
            params["clear_sb"] = json!(true);
        }
        let payload = json!({ "method": "bdev_raid_delete", "params": params });
        self.call_node_agent(&self.node_id, "/api/spdk/rpc", &payload).await?;
        Ok(())
    }

    /// Create-or-converge the RAID 1 bdev (phase 0 fix).
    ///
    /// The §3 examine hook auto-assembles a phantom raid under this very name
    /// the moment an attached base carrying a superblock registers, and a
    /// previous partially-failed NodeStage may have left a live raid behind —
    /// a blind `bdev_raid_create` then fails `-EEXIST` forever. Converge
    /// instead: reuse an ONLINE raid (idempotent restage), delete anything
    /// else (phantoms are CONFIGURING; clear_sb when available so the
    /// superblocks can't respawn them) and create, retrying once around races
    /// with in-flight examine. With `barrier` the raid is created with the
    /// membership barrier (§12, the record shape).
    async fn ensure_raid1_bdev(
        &self,
        raid_name: &str,
        base_bdevs: Vec<String>,
        barrier: bool,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        const MAX_ATTEMPTS: usize = 3;

        for attempt in 1..=MAX_ATTEMPTS {
            if let Some(raid) = self.get_raid_bdev(raid_name).await? {
                let state = raid.get("state").and_then(|s| s.as_str()).unwrap_or("unknown");
                if state == "online" {
                    if barrier && raid.get("membership_barrier").is_none() {
                        println!(
                            "⚠️ [DRIVER] RAID {} is ONLINE without the membership barrier (created \
                             before it was enabled): reused as it is, so a leg it loses is recorded \
                             by the health monitor, not before the writes it missed are \
                             acknowledged, until the next stage creates it again",
                            raid_name
                        );
                    }
                    let configured = raid
                        .get("base_bdevs_list")
                        .and_then(|b| b.as_array())
                        .map(|bases| {
                            bases
                                .iter()
                                .filter(|b| b.get("is_configured").and_then(|c| c.as_bool()).unwrap_or(false))
                                .count()
                        })
                        .unwrap_or(0);
                    println!(
                        "♻️ [DRIVER] RAID {} already ONLINE ({} base(s) configured) — reusing",
                        raid_name, configured
                    );
                    return Ok(raid_name.to_string());
                }

                // CONFIGURING (phantom from examine) or offline leftover:
                // remove it so our create can proceed.
                let clear_sb = self.spdk_supports_clear_sb().await;
                println!(
                    "🧹 [DRIVER] RAID {} exists in state '{}' (phantom/stale) — deleting (clear_sb: {})",
                    raid_name, state, clear_sb
                );
                self.delete_raid_bdev(raid_name, clear_sb).await?;
                // Examine may still be in flight for another base; let it
                // settle so the phantom can't re-create itself between our
                // delete and create.
                let _ = self.wait_for_examine().await;
            }

            // superblock:false — flint never uses SPDK's examine-based
            // auto-reassembly (raids are ephemeral, re-created here at every
            // NodeStage from the PV replica record), so the superblock only
            // ever hurt: it is the root of the §3 phantom-assembly hazard
            // class, and it shifted the filesystem 1 MiB into every base
            // lvol, which made snapshots/clones unmountable raw and silently
            // formatted volumes restored from multi-replica snapshots
            // (live-cluster regression, 2026-06-12). Without it the base
            // lvols carry the filesystem at LBA 0, identical to bare
            // single-replica volumes. Layout change: lvols written by
            // superblocked builds (≤1.2.0-rc4, pre-release only) are
            // incompatible — recreate, don't upgrade in place.
            let payload =
                crate::membership_barrier::raid1_create_payload(raid_name, &base_bdevs, barrier);

            match self.call_node_agent(&self.node_id, "/api/spdk/rpc", &payload).await {
                Ok(_) => {
                    println!(
                        "✅ [DRIVER] RAID 1 bdev created: {}{}",
                        raid_name,
                        if barrier { " (membership barrier)" } else { "" }
                    );
                    return Ok(raid_name.to_string());
                }
                Err(e) => {
                    let msg = e.to_string();
                    let eexist = msg.contains("File exists") || msg.contains("Code=-17");
                    if eexist && attempt < MAX_ATTEMPTS {
                        println!(
                            "🔄 [DRIVER] bdev_raid_create hit EEXIST (attempt {}/{}) — phantom re-appeared, re-converging",
                            attempt, MAX_ATTEMPTS
                        );
                        let _ = self.wait_for_examine().await;
                        continue;
                    }
                    return Err(format!("Failed to create RAID bdev {}: {}", raid_name, e).into());
                }
            }
        }

        Err(format!(
            "RAID bdev {} did not converge after {} attempts (phantom kept re-appearing)",
            raid_name, MAX_ATTEMPTS
        )
        .into())
    }

    /// Setup NVMe-oF target and return connection info. `consumer_node` is
    /// the node whose kernel/SPDK initiator will connect — the fencing
    /// whitelist admits exactly that host, so the caller must pass the real
    /// consumer (ControllerPublish runs in the controller process, where
    /// `self.node_id` is the controller pod, not the consumer).
    pub async fn setup_nvmeof_target_on_node(&self, node_name: &str, bdev_name: &str, volume_id: &str, consumer_node: &str) -> Result<NvmeofConnectionInfo, Box<dyn std::error::Error + Send + Sync>> {
        let nqn = crate::identity::volume_nqn(volume_id);
        self.setup_export_on_node_with_nqn(node_name, bdev_name, &nqn, consumer_node).await
    }

    /// Per-replica LEG export (F46/F45-S3): the NQN is the inner-domain
    /// `replica_export_nqn` regardless of which handle the caller stages
    /// under, resolved through the transition belt so a leg still served by
    /// a pre-unification wrapper-shape subsystem is adopted rather than
    /// fought over (the `-32602` duplicate-claim family).
    pub async fn setup_replica_export_on_node(
        &self,
        node_name: &str,
        bdev_name: &str,
        volume_id: &str,
        replica_index: usize,
        consumer_node: &str,
    ) -> Result<NvmeofConnectionInfo, Box<dyn std::error::Error + Send + Sync>> {
        let transport = crate::nvmeof_export::NodeAgentTransport { driver: self, node_name };
        let nqn = crate::nvmeof_export::resolve_replica_export_nqn(
            &transport,
            volume_id,
            replica_index,
            bdev_name,
            &[],
        )
        .await?;
        self.setup_export_on_node_with_nqn(node_name, bdev_name, &nqn, consumer_node).await
    }

    async fn setup_export_on_node_with_nqn(&self, node_name: &str, bdev_name: &str, nqn: &str, consumer_node: &str) -> Result<NvmeofConnectionInfo, Box<dyn std::error::Error + Send + Sync>> {
        println!("🌐 [DRIVER] Setting up NVMe-oF target on node: {} for bdev: {}", node_name, bdev_name);

        let node_ip = self.get_leg_ip(node_name).await
            .map_err(|e| format!("Failed to get the leg address of node {}: {}", node_name, e))?;

        // Convergent export: inspects subsystem/namespace/listener state and
        // only issues the RPCs that are missing, so a partially-created export
        // from an earlier failed attempt is completed instead of failing on
        // duplicates (phase 0 fix; see docs/phase0-hazard-repro-2026-06-10.md).
        // Fencing: the consumer doing the staging is the single admitted
        // host — staging IS the fence flip that locks out a previous
        // consumer (doc §3).
        let allowed = vec![crate::nvmeof_export::flint_host_nqn(consumer_node)];
        let transport = crate::nvmeof_export::NodeAgentTransport { driver: self, node_name };
        let spec = crate::nvmeof_export::ExportSpec {
            nqn,
            bdev_name,
            bdev_aliases: &[],
            trtype: &self.nvmeof_transport,
            traddr: &node_ip,
            trsvcid: self.nvmeof_target_port,
            allowed_hosts: crate::nvmeof_export::fencing_enabled().then_some(allowed.as_slice()),
            ns_identity: None,
            ptpl_file: None,
            cntlid_band: None,
        };
        crate::nvmeof_export::ensure_export(&transport, &spec).await?;

        println!("🎉 [DRIVER] NVMe-oF target setup completed: {}", nqn);

        Ok(NvmeofConnectionInfo {
            nqn: nqn.to_string(),
            target_ip: node_ip.clone(),
            target_port: self.nvmeof_target_port,
            transport: self.nvmeof_transport.clone(),
        })
    }

    /// Connect to NVMe-oF target from current node
    pub async fn connect_to_nvmeof_target(&self, conn_info: &NvmeofConnectionInfo) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        println!("🔌 [DRIVER] Connecting to NVMe-oF target");
        println!("   NQN: {}", conn_info.nqn);
        println!("   Target: {}:{}", conn_info.target_ip, conn_info.target_port);
        println!("   Transport: {}", conn_info.transport);
        
        let controller_name = format!("nvme_{}", conn_info.nqn.replace(":", "_").replace(".", "_"));
        println!("   Controller name: {}", controller_name);

        let expected_bdev = format!("{}n1", controller_name);

        // Pre-check (phase 0 fix): an earlier stage attempt, a kubelet retry,
        // or a previous consumer of this volume on this node may have left
        // this controller behind. Reuse it while it serves a bdev; replace it
        // when it is dead weight (e.g. state=failed after the remote rebooted
        // — exactly what the live repro observed). The old code only reacted
        // to an "already exists" error string SPDK does not reliably emit.
        if self.nvme_controller_exists(&controller_name).await {
            if self.verify_bdev_exists(&expected_bdev).await.is_ok() {
                println!("♻️ [DRIVER] NVMe controller {} already attached with bdev {} — reusing",
                         controller_name, expected_bdev);
                return Ok(expected_bdev);
            }
            println!("🧹 [DRIVER] NVMe controller {} exists without usable bdev (stale/failed) — detaching",
                     controller_name);
            if let Err(e) = self.delete_nvme_controller(&controller_name).await {
                println!("⚠️ [DRIVER] Failed to delete stale controller (continuing): {}", e);
            }
        }

        let mut attach_params = json!({
            "method": "bdev_nvme_attach_controller",
            "params": {
                "name": controller_name,
                "trtype": conn_info.transport.to_uppercase(),
                "traddr": conn_info.target_ip,
                "trsvcid": conn_info.target_port.to_string(),
                "subnqn": conn_info.nqn,
                "adrfam": "IPv4",
                // Stable per-node identity so the target's host fencing can
                // admit exactly this consumer (doc §3). Default initiator
                // NQNs are random, which makes host filtering impossible.
                "hostnqn": crate::nvmeof_export::flint_host_nqn(&self.node_id)
            }
        });
        // Survivable reconnect + bounded I/O (B3 + F42): ctrlr-loss -1 keeps
        // the bdev identity alive across a target outage (dropping it
        // cascades into the ublk/raid chain teardown — drill 1u/B3), while
        // fast_io_fail bounds the I/O queue so a leg on a DEAD node faults
        // out of its raid instead of stalling every consumer write forever
        // (F42 — the raid reported online 2/2 while postgres sat in D-state;
        // the kernel-side mirror is nvme_recovery's ReconnectPolicy).
        crate::nvme_recovery::LegTransportPolicy::from_env()
            .apply(&mut attach_params["params"]);

        println!("📡 [DRIVER] Calling bdev_nvme_attach_controller...");
        match self.call_node_agent(&self.node_id, "/api/spdk/rpc", &attach_params).await {
            Ok(response) => {
                // The response should contain the bdev names created
                if let Some(bdev_name) = response
                    .get("result")
                    .and_then(|r| r.as_array())
                    .and_then(|names| names.first())
                    .and_then(|b| b.as_str())
                {
                    println!("✅ [DRIVER] Connected to NVMe-oF target, bdev created: {}", bdev_name);
                    return Ok(bdev_name.to_string());
                }
                // Fallback - construct expected bdev name
                println!("✅ [DRIVER] Connected to NVMe-oF target, expected bdev: {}", expected_bdev);
                Ok(expected_bdev)
            }
            Err(e) => {
                // Attach failed — possibly a race with a concurrent attach of
                // the same controller. Verify state before giving up.
                if self.verify_bdev_exists(&expected_bdev).await.is_ok() {
                    println!("♻️ [DRIVER] Attach raced but bdev {} exists — reusing", expected_bdev);
                    return Ok(expected_bdev);
                }
                println!("❌ [DRIVER] bdev_nvme_attach_controller failed: {}", e);
                Err(format!("Failed to attach NVMe controller: {}", e).into())
            }
        }
    }

    /// Whether an NVMe-oF initiator controller with this name exists locally.
    async fn nvme_controller_exists(&self, controller_name: &str) -> bool {
        let payload = json!({
            "method": "bdev_nvme_get_controllers",
            "params": { "name": controller_name }
        });
        match self.call_node_agent(&self.node_id, "/api/spdk/rpc", &payload).await {
            Ok(response) => response
                .get("result")
                .and_then(|r| r.as_array())
                .map(|c| !c.is_empty())
                .unwrap_or(false),
            // Missing controller surfaces as an RPC error; treat lookup
            // failures as absent and let the attach surface real problems.
            Err(_) => false,
        }
    }

    /// Delete a failed NVMe controller
    pub async fn delete_nvme_controller(&self, controller_name: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        println!("🧹 [DRIVER] Deleting NVMe controller: {}", controller_name);
        
        let rpc = json!({
            "method": "bdev_nvme_detach_controller",
            "params": {
                "name": controller_name
            }
        });
        
        match self.call_node_agent(&self.node_id, "/api/spdk/rpc", &rpc).await {
            Ok(_) => {
                println!("   ✓ Controller deleted successfully: {}", controller_name);
                Ok(())
            }
            Err(e) => {
                println!("   ⚠️ Failed to delete controller: {}", e);
                Err(format!("Failed to delete controller {}: {}", controller_name, e).into())
            }
        }
    }

    /// Disconnect from NVMe-oF target
    pub async fn disconnect_from_nvmeof_target(&self, nqn: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        println!("🔌 [DRIVER] Disconnecting from NVMe-oF target: {}", nqn);
        
        let controller_name = format!("nvme_{}", nqn.replace(":", "_").replace(".", "_"));
        
        let detach_params = json!({
            "method": "bdev_nvme_detach_controller",
            "params": {
                "name": controller_name
            }
        });

        match self.call_node_agent(&self.node_id, "/api/spdk/rpc", &detach_params).await {
            Ok(_) => {
                println!("✅ [DRIVER] Disconnected from NVMe-oF target: {}", nqn);
                Ok(())
            }
            Err(e) if e.to_string().contains("does not exist") => {
                println!("ℹ️ [DRIVER] NVMe controller not found (already disconnected): {}", controller_name);
                Ok(())
            }
            Err(e) => {
                println!("⚠️ [DRIVER] Failed to disconnect (continuing anyway): {}", e);
                Ok(()) // Best effort cleanup
            }
        }
    }

    /// Inspect the node-local raid bdev for a multi-replica volume.
    /// Returns None when no raid exists locally (single-replica volume or
    /// not staged here); otherwise (degraded, message).
    /// Phase 0 fix: leg failure used to be invisible — the control plane kept
    /// reporting both replicas online while the array ran un-redundant.
    pub async fn check_local_raid_health(&self, volume_id: &str) -> Option<(bool, String)> {
        let raid_name =
            crate::identity::raid_name(&crate::identity::StagedHandle::new(volume_id));
        let raid = self.get_raid_bdev(&raid_name).await.ok()??;

        let state = raid.get("state").and_then(|s| s.as_str()).unwrap_or("unknown");
        let total = raid.get("num_base_bdevs").and_then(|n| n.as_u64()).unwrap_or(0);
        let bases = raid
            .get("base_bdevs_list")
            .and_then(|b| b.as_array())
            .cloned()
            .unwrap_or_default();
        let configured = bases
            .iter()
            .filter(|b| b.get("is_configured").and_then(|c| c.as_bool()).unwrap_or(false))
            .count() as u64;

        let degraded = state != "online" || configured < total;
        let message = if degraded {
            format!(
                "RAID {} state={} with {}/{} base bdevs configured — volume is running without full redundancy",
                raid_name, state, configured, total
            )
        } else {
            format!("RAID {} online with {}/{} base bdevs", raid_name, configured, total)
        };
        Some((degraded, message))
    }

    /// Tear down all node-local SPDK state for a volume at NodeUnstage
    /// (phase 0 fix). The shipped driver left the raid bdev ONLINE after
    /// unstage; its exclusive claims on the local replica lvol and the
    /// remote-replica bdevs then blocked every later export/stage of the
    /// volume (docs/phase0-hazard-repro-2026-06-10.md, bug 1).
    ///
    /// Order matters: stop serving (loopback subsystem) → delete the raid
    /// (clear_sb while the remote legs are still attached, so the wipe
    /// reaches all replicas) → detach the per-replica initiator controllers.
    ///
    /// Raid-delete failure is returned as an error so kubelet retries
    /// unstage — a live raid's claims cannot be converged around later.
    /// Subsystem and controller cleanup are best-effort.
    pub async fn teardown_volume_spdk_state(&self, volume_id: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        // 1. Loopback subsystem (idempotent; absent for never-staged volumes).
        // Through the GUARDED endpoint, not a raw nvmf_delete_subsystem: this
        // runs during NodeUnstage, where the F9 guard must decide whether the
        // subsystem is still serving a cross-node consumer (a stale unstage
        // after force-detach + re-attach would otherwise kill the live
        // export — the raw RPC here bypassed the guard placed on the
        // delete_nvmeof path).
        // F47: sweep BOTH id domains — the loopback family is inner-minted
        // at stage while this belt is keyed on the staged handle, so the
        // old single staged-domain NQN was a silent no-op on RWX server
        // nodes and the real (inner) subsystem outlived every unstage
        // (docs/f47-loopback-export-teardown-domain.md §3c). RWO sweeps one.
        for loopback_nqn in
            crate::identity::loopback_teardown_nqns(&crate::identity::StagedHandle::new(volume_id))
        {
            let delete_body = json!({ "nqn": loopback_nqn });
            match self.call_node_agent(&self.node_id, "/api/blockdev/delete_nvmeof", &delete_body).await {
                Ok(_) => println!("✅ [DRIVER] Loopback subsystem cleanup done (guarded): {}", loopback_nqn),
                Err(e) => println!("ℹ️ [DRIVER] Loopback subsystem not deleted (may not exist): {}", e),
            }
        }

        // 2. Raid bdev — frees the exclusive_write claims. Serving stopped
        // in step 1 (and NodeUnstage unmounted and disconnected before
        // this), so the raid's base list is final: capture it first.
        let raid_name =
            crate::identity::raid_name(&crate::identity::StagedHandle::new(volume_id));
        if let Some(raid) = self.get_raid_bdev(&raid_name).await? {
            self.capture_raid_membership_at_unstage(volume_id, &raid).await;
            let clear_sb = self.spdk_supports_clear_sb().await;
            self.delete_raid_bdev(&raid_name, clear_sb)
                .await
                .map_err(|e| format!("Failed to delete raid {} at unstage: {}", raid_name, e))?;
            println!("✅ [DRIVER] RAID deleted at unstage: {} (clear_sb: {})", raid_name, clear_sb);
        }

        // 3. Per-replica initiator controllers (nvme_..._volume_{vol}_{i}).
        // F44: leg controllers are named for the INNER storage id (the
        // per-replica export NQNs are `volume:<pv>_N`), but an RWX server
        // stages under the `nfs-server-<pv>` backing handle. Deriving this
        // prefix from the staged id alone made the sweep a silent no-op on
        // the NFS server's node; the leaked controllers pinned the
        // replacement leg's head and deadlocked catch-up behind the F36
        // guard (docs/f44-cutover-leg-detach-leak.md). Sweep BOTH
        // identities — for RWO they are the same string.
        let per_replica_prefixes = per_replica_controller_prefixes(volume_id);
        let list = json!({ "method": "bdev_nvme_get_controllers" });
        if let Ok(response) = self.call_node_agent(&self.node_id, "/api/spdk/rpc", &list).await {
            if let Some(controllers) = response.get("result").and_then(|r| r.as_array()) {
                for ctrlr in controllers {
                    if let Some(name) = ctrlr.get("name").and_then(|n| n.as_str()) {
                        if per_replica_prefixes.iter().any(|p| name.starts_with(p.as_str())) {
                            match self.delete_nvme_controller(name).await {
                                Ok(_) => println!("✅ [DRIVER] Detached replica controller: {}", name),
                                Err(e) => println!("⚠️ [DRIVER] Failed to detach controller {} (continuing): {}", name, e),
                            }
                        }
                    }
                }
            }
        }

        // 4. EMPTY per-replica export shells, both id domains (F46 hygiene).
        // A node that briefly served an RWX volume kept a wrapper-domain leg
        // subsystem whose namespace had been claimed by its inner-domain
        // sibling — an empty shell that convinces name-keyed probes the head
        // is "exported to somebody else" and wedges the next assembly
        // (docs/f46-cutover-serving-node-residue.md). Empty = no namespace =
        // no data path, so deletion cannot sever a consumer; leg exports
        // that HOLD a namespace belong to the leg's current consumer and
        // must survive this node's unstage untouched.
        let storage_id = crate::identity::storage_id_of_handle(volume_id);
        let subs_list = json!({ "method": "nvmf_get_subsystems" });
        if let Ok(response) = self.call_node_agent(&self.node_id, "/api/spdk/rpc", &subs_list).await {
            for sub in response.get("result").and_then(|r| r.as_array()).into_iter().flatten() {
                let nqn = sub.get("nqn").and_then(|n| n.as_str()).unwrap_or("");
                let is_leg = is_leg_export_nqn_for(nqn, volume_id)
                    || is_leg_export_nqn_for(nqn, storage_id);
                let empty = sub
                    .get("namespaces")
                    .and_then(|n| n.as_array())
                    .map(|n| n.is_empty())
                    .unwrap_or(false);
                if is_leg && empty {
                    let del = json!({ "method": "nvmf_delete_subsystem", "params": { "nqn": nqn } });
                    match self.call_node_agent(&self.node_id, "/api/spdk/rpc", &del).await {
                        Ok(_) => println!("✅ [DRIVER] Retired empty leg-export shell: {}", nqn),
                        Err(e) => println!("⚠️ [DRIVER] Failed to retire empty shell {} (continuing): {}", nqn, e),
                    }
                }
            }
        }

        Ok(())
    }

    /// The unstage capture (design §5 "Source trust"): mark the in-sync
    /// legs that are not configured bases of the raid stale, in one
    /// record write, before the raid and its base list are gone. Without
    /// it a leg whose stale mark the monitor never wrote (a failure in
    /// the tick's lag, or a lost write) is assembled in_sync at the next
    /// stage while missing acked writes.
    ///
    /// Only the volume's consumer may write it: the attached
    /// VolumeAttachment must name this node, and every configured base
    /// must be a writer ([`replica_sync::unstage_capture`]). A late
    /// unstage on a former consumer writes nothing. Best effort: a failed
    /// lookup or write leaves the record as it was, never the unstage.
    async fn capture_raid_membership_at_unstage(&self, volume_id: &str, raid: &serde_json::Value) {
        use crate::replica_sync::{self, UnstageCapture};

        let pv = crate::identity::pv_name_of_handle(volume_id);
        match self.get_attached_node_checked(&pv).await {
            Ok(Some(node)) if node == self.node_id => {}
            Ok(other) => {
                info!(
                    volume_id, attached = ?other,
                    "[UNSTAGE] Not the volume's consumer — the raid's base list is not recorded"
                );
                return;
            }
            Err(e) => {
                warn!(volume_id, error = %e, "[UNSTAGE] VolumeAttachment lookup failed — the raid's base list is not recorded");
                return;
            }
        }

        let now = replica_sync::now_rfc3339();
        let node = self.node_id.clone();
        let mut marked: Vec<String> = Vec::new();
        let mut skipped: Option<String> = None;
        let result = replica_sync::update_sync_record(&self.kube_client, volume_id, |record| {
            // The closure may run more than once on write conflicts.
            marked.clear();
            skipped = None;
            match replica_sync::unstage_capture(raid, volume_id, record) {
                UnstageCapture::Skip(why) => skipped = Some(why),
                UnstageCapture::Mark(missing) => {
                    for uuid in missing {
                        let why = format!("not a configured base of the raid at unstage on {}", node);
                        if record.mark_stale(&uuid, &why, &now) {
                            marked.push(uuid);
                        }
                    }
                }
            }
        })
        .await;

        match result {
            Ok(_) if skipped.is_some() => info!(
                volume_id, why = skipped.as_deref().unwrap_or(""),
                "[UNSTAGE] The raid's base list is not recorded"
            ),
            Ok(_) => {
                for uuid in &marked {
                    warn!(volume_id, lvol_uuid = %uuid, "[UNSTAGE] Replica marked stale: not a configured base of the raid at unstage");
                    replica_sync::emit_pv_event(
                        &self.kube_client,
                        &self.node_id,
                        volume_id,
                        "Warning",
                        "ReplicaStale",
                        &format!(
                            "Replica {} of volume {} was not a configured base of the raid when it was unstaged on {} — it misses writes the raid acknowledged",
                            uuid, volume_id, self.node_id
                        ),
                    )
                    .await;
                }
            }
            Err(e) => warn!(volume_id, error = %e, "[UNSTAGE] Failed to record the raid's base list"),
        }
    }

    /// Remove NVMe-oF target from a node
    pub async fn remove_nvmeof_target(&self, node_name: &str, nqn: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        println!("🧹 [DRIVER] Removing NVMe-oF target from node: {} nqn: {}", node_name, nqn);
        
        let delete_params = json!({
            "method": "nvmf_delete_subsystem",
            "params": {
                "nqn": nqn
            }
        });

        match self.call_node_agent(node_name, "/api/spdk/rpc", &delete_params).await {
            Ok(_) => {
                println!("✅ [DRIVER] Successfully removed NVMe-oF target: {}", nqn);
                Ok(())
            }
            Err(e) if e.to_string().contains("does not exist") => {
                println!("ℹ️ [DRIVER] NVMe-oF target not found (already removed): {}", nqn);
                Ok(())
            }
            Err(e) => {
                println!("⚠️ [DRIVER] Failed to remove target (continuing anyway): {}", e);
                Ok(()) // Best effort cleanup
            }
        }
    }

    /// Node currently attached to this volume per its VolumeAttachment, if
    /// any (controller-side helper; the node agent keeps an equivalent).
    /// Used to keep snapshot-restore copy reads off the data path (§11).
    pub async fn get_attached_node(&self, volume_id: &str) -> Option<String> {
        self.get_attached_node_checked(volume_id).await.ok().flatten()
    }

    /// [`Self::get_attached_node`] with the error surfaced: Ok(None) means
    /// verifiably unattached; Err means the lookup failed and nothing may
    /// be concluded from it.
    pub async fn get_attached_node_checked(&self, volume_id: &str) -> Result<Option<String>, String> {
        use k8s_openapi::api::storage::v1::VolumeAttachment;
        use kube::api::ListParams;

        let vas: Api<VolumeAttachment> = Api::all(self.kube_client.clone());
        let list = vas
            .list(&ListParams::default())
            .await
            .map_err(|e| format!("VolumeAttachment list failed: {e}"))?;
        Ok(list.items.into_iter().find_map(|va| {
            let source_pv = va.spec.source.persistent_volume_name.as_deref();
            let attached = va.status.as_ref().map(|s| s.attached).unwrap_or(false);
            if source_pv == Some(volume_id) && attached {
                Some(va.spec.node_name)
            } else {
                None
            }
        }))
    }

    /// Get list of all node names in the cluster
    /// Used by snapshot controller to query all nodes for snapshots
    /// Node name → failure domain, from the standard topology label
    /// (with the pre-1.17 beta label as a fallback — clusters upgraded
    /// from it keep both, but a long-lived one may carry only the old).
    ///
    /// This is the block tier's ONLY use of the Kubernetes API for
    /// placement, and it lives here rather than in the MDS on purpose:
    /// the block record must not depend on the API server being up
    /// (fencing and failover run when it is not), so topology is read
    /// once, by the controller, at the only moment a placement decision
    /// is made.
    ///
    /// A node with no zone label maps to nothing rather than to an
    /// empty-string zone shared with every other unlabelled node —
    /// "unknown" and "the same place" must not be the same value.
    pub async fn node_zones(
        &self,
    ) -> Result<std::collections::HashMap<String, String>, Box<dyn std::error::Error + Send + Sync>>
    {
        use k8s_openapi::api::core::v1::Node as k8sNode;
        use kube::api::ListParams;

        const ZONE: &str = "topology.kubernetes.io/zone";
        const ZONE_BETA: &str = "failure-domain.beta.kubernetes.io/zone";

        let nodes_api: Api<k8sNode> = Api::all(self.kube_client.clone());
        let nodes = nodes_api.list(&ListParams::default()).await?;
        let mut out = std::collections::HashMap::new();
        for n in nodes.items {
            let Some(name) = n.metadata.name.clone() else { continue };
            let labels = n.metadata.labels.unwrap_or_default();
            if let Some(zone) = labels
                .get(ZONE)
                .or_else(|| labels.get(ZONE_BETA))
                .filter(|z| !z.is_empty())
            {
                out.insert(name, zone.clone());
            }
        }
        Ok(out)
    }

    pub async fn get_all_nodes(&self) -> Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>> {
        use kube::api::ListParams;
        use k8s_openapi::api::core::v1::Node as k8sNode;
        
        let nodes_api: Api<k8sNode> = Api::all(self.kube_client.clone());
        let nodes = nodes_api.list(&ListParams::default()).await?;
        
        let node_names: Vec<String> = nodes.items
            .iter()
            .filter_map(|n| n.metadata.name.clone())
            .collect();
        
        println!("✅ [DRIVER] Found {} nodes in cluster", node_names.len());
        Ok(node_names)
    }
}

/// Pick the placement node for a single-replica volume: the first node in
/// `preferred` (topology hint order) that is also a viable candidate, else
/// the candidate with the most free capacity.
///
/// `candidates` is `(node_name, free_capacity)` for every node already known
/// to have enough room (any order). Pure and total so it can be unit-tested
/// without a cluster; the async caller wraps it with capacity discovery and
/// reservation. Returns `None` only when `candidates` is empty. An empty
/// `preferred` (or one naming only nodes without capacity) yields the
/// max-free node — byte-identical to the pre-topology behaviour.
pub fn pick_placement_node(candidates: &[(String, u64)], preferred: &[String]) -> Option<String> {
    if candidates.is_empty() {
        return None;
    }
    // Honor the first preferred node that is a viable candidate.
    for want in preferred {
        if let Some((name, _)) = candidates.iter().find(|(name, _)| name == want) {
            return Some(name.clone());
        }
    }
    // Fallback: most free capacity. max_by is stable on the first max seen;
    // matches the previous sort-desc-then-[0] selection.
    candidates
        .iter()
        .max_by(|a, b| a.1.cmp(&b.1))
        .map(|(name, _)| name.clone())
}

/// How long multi-replica placement waits for one node's disk report before
/// it leaves that node out. The report is one bdev list and one lvstore list
/// from that node's SPDK, normally well under a second.
pub const PLACEMENT_DISK_QUERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Pick the nodes and disks for a multi-replica volume's legs, one leg a node.
///
/// `nodes` is each node that answered, with the initialized disks its agent
/// reported (any order). `preferred` is the CSI topology hint in its order;
/// under WaitForFirstConsumer with `--strict-topology` it names the
/// consumer's node. A disk fits if it has an lvstore and
/// `free_space >= size_bytes`; a node is a candidate if one of its disks
/// fits, and its leg goes on its emptiest fitting disk (ties by device name).
///
/// - The first leg goes on the first preferred candidate, so the consumer's
///   raid has a local base (`create_raid_from_replicas`).
/// - The rest go on the other candidates with the fewest lvols (over all of
///   the node's disks), then the most free space on the disk the leg would
///   use, then by node name. The lvol count comes first because every create
///   raises it, thin or thick. Free space is the lvstore's free clusters,
///   which an unwritten thin lvol does not take, so with the default thin
///   classes free space alone would send every new volume's legs to the same
///   node until data is written. Snapshots count as lvols.
///
/// Returns up to `n` selections on distinct nodes, the preferred one first;
/// fewer when fewer nodes fit, which the caller reports. Pure, so placement
/// can be tested without a cluster; nothing here reserves the space.
pub fn pick_replica_nodes(
    nodes: &[(String, Vec<DiskInfo>)],
    preferred: &[String],
    n: usize,
    size_bytes: u64,
) -> Vec<crate::raid::NodeDiskSelection> {
    struct Candidate<'a> {
        node: &'a str,
        disk: &'a DiskInfo,
        lvols: u64,
    }
    let fits = |d: &DiskInfo| d.lvs_name.is_some() && d.free_space >= size_bytes;
    let mut candidates: Vec<Candidate> = Vec::new();
    for (node, disks) in nodes {
        if candidates.iter().any(|c| c.node == node.as_str()) {
            continue; // a node listed twice is still one node
        }
        // The emptiest fitting disk; among equals, the lowest device name.
        let best = disks.iter().filter(|d| fits(d)).max_by(|a, b| {
            a.free_space
                .cmp(&b.free_space)
                .then_with(|| b.device_name.cmp(&a.device_name))
        });
        if let Some(disk) = best {
            let lvols = disks.iter().map(|d| u64::from(d.lvol_count)).sum();
            candidates.push(Candidate { node: node.as_str(), disk, lvols });
        }
    }
    let pick = |c: Candidate| crate::raid::NodeDiskSelection {
        node_name: c.node.to_string(),
        disk: c.disk.clone(),
    };

    let mut out = Vec::with_capacity(n);
    if n == 0 {
        return out;
    }
    if let Some(i) = preferred
        .iter()
        .find_map(|want| candidates.iter().position(|c| c.node == want.as_str()))
    {
        out.push(pick(candidates.remove(i)));
    }
    candidates.sort_by(|a, b| {
        a.lvols
            .cmp(&b.lvols)
            .then_with(|| b.disk.free_space.cmp(&a.disk.free_space))
            .then_with(|| a.node.cmp(b.node))
    });
    let rest = n - out.len();
    out.extend(candidates.into_iter().take(rest).map(pick));
    out
}

/// No PV carries this volumeHandle, as proved by a successful PV list.
/// Typed so a caller can tell it from a failed API call, which proves
/// nothing: DeleteVolume used to read either as "already deleted" and
/// return success with the lvols still on disk (csi-sanity 2026-10-28).
#[derive(Debug)]
pub struct PvNotFound(pub String);

impl std::fmt::Display for PvNotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PV not found")
    }
}

impl std::error::Error for PvNotFound {}

pub fn is_pv_not_found(e: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
    e.downcast_ref::<PvNotFound>().is_some()
}

/// What an assembly does about a replica that will not be in it.
///
/// `Degradable` is every assembly before 2026-12: NodeStage's, and the
/// in-place repair the detector fires after its strikes. A leg that does
/// not attach is left out — with the membership barrier the raid is created
/// around it and the record marks it stale, and catch-up heals it later.
/// Right when a leg is really gone, and it costs a copy when a leg is only
/// slow to answer.
///
/// `CompleteOnly` is the boot-time repair's. It assembles only if every
/// replica is recorded in sync and every one attaches, and otherwise creates
/// nothing, writes nothing, and says why. The boot-time repair runs seconds
/// after a restart, when legs on nodes that restarted with this one may not
/// answer yet (the restart drill that deletes every node's pod at once); the
/// detector's repair runs two minutes later, when they do. A `CompleteOnly`
/// attempt therefore does exactly what the later one would do at its best,
/// or leaves the volume to it (docs/roll-consumer-nodes.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssemblyMode {
    Degradable,
    CompleteOnly,
}

/// The start of every error a `CompleteOnly` assembly returns for declining.
pub const ASSEMBLY_INCOMPLETE: &str = "complete-only assembly declined";

/// Why the record alone rules a complete assembly out, if it does: each
/// replica as `(sync state, hot-rejoin marked)`. Asked before any leg is
/// attached, so a volume that is already degraded is not touched at all.
pub fn complete_only_blocked_by_record(
    replicas: &[(crate::replica_sync::SyncState, bool)],
) -> Option<String> {
    use crate::replica_sync::SyncState;
    let not_in_sync = replicas.iter().filter(|(s, _)| *s != SyncState::InSync).count();
    let rejoining = replicas.iter().filter(|(_, h)| *h).count();
    if not_in_sync == 0 && rejoining == 0 {
        return None;
    }
    Some(format!(
        "the record has {not_in_sync} of {} replica(s) not in sync and {rejoining} mid hot-rejoin",
        replicas.len()
    ))
}

/// How long a stage waits for this node's lvstores before it judges a local
/// leg (`create_raid_from_replicas`). The restart gate saw a node's disk bdev
/// come back about 50 s after its spdk-tgt was killed (gate1650, drill 1.9).
const LOCAL_LVSTORE_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// The lvstores on `node` that hold a leg in `replicas`, each once, in order.
fn local_lvstores_to_await(replicas: &[ReplicaInfo], node: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for r in replicas.iter().filter(|r| r.node_name == node && !r.lvs_name.is_empty()) {
        if !out.contains(&r.lvs_name) {
            out.push(r.lvs_name.clone());
        }
    }
    out
}

/// Of `want`, the lvstores a `bdev_lvol_get_lvstores` response does not list.
/// A response without a result list lists none.
fn lvstores_not_loaded(want: &[String], response: &Value) -> Vec<String> {
    let loaded: Vec<&str> = response
        .get("result")
        .and_then(|r| r.as_array())
        .map(|a| a.iter().filter_map(|l| l.get("name").and_then(|n| n.as_str())).collect())
        .unwrap_or_default();
    want.iter().filter(|w| !loaded.contains(&w.as_str())).cloned().collect()
}

/// Volume information
#[derive(Debug, Clone)]
pub struct VolumeInfo {
    pub volume_id: String,
    pub node_name: String,
    pub lvol_uuid: String,
    pub lvs_name: String,
    pub size_bytes: u64,
}

/// NVMe-oF connection information
#[derive(Debug, Clone)]
pub struct NvmeofConnectionInfo {
    pub nqn: String,
    pub target_ip: String,
    pub target_port: u16,
    pub transport: String,
}

/// Health status of backing storage
/// Used for volume health monitoring and graceful deletion
#[derive(Debug, Clone)]
pub struct BackingStorageHealth {
    /// Whether the storage exists
    pub exists: bool,
    /// Whether the storage is healthy
    pub healthy: bool,
    /// Human-readable status message
    pub message: String,
    /// Whether the node was reachable for the health check
    pub node_reachable: bool,
}

impl BackingStorageHealth {
    /// A replicated volume has no single backing lvol to check: its health
    /// is the local raid's, which NodeGetVolumeStats reads next.
    pub fn replicated() -> Self {
        Self {
            exists: true,
            healthy: true,
            message: "replicated volume: health is the local raid's".to_string(),
            node_reachable: true,
        }
    }
}

/// NQNs of flint-owned NVMe-oF subsystems (`:volume:` NQNs) that export
/// `bdev`, matched against each namespace's `bdev_name`, `uuid` or `name`.
/// Matching by namespace — not by reconstructing the NQN — covers every
/// historical NQN shape and the `active_lvol_uuid` override after a
/// catch-up revert. The raid loopback subsystem exports the raid bdev, not
/// the lvol, so it can never match.
fn flint_subsystems_exporting_bdev(subsystems: &Value, bdev: &str) -> Vec<String> {
    let mut nqns = Vec::new();
    let Some(list) = subsystems.as_array() else {
        return nqns;
    };
    for s in list {
        let nqn = s.get("nqn").and_then(|v| v.as_str()).unwrap_or("");
        if !nqn.contains(":volume:") {
            continue;
        }
        let exports_bdev = s
            .get("namespaces")
            .and_then(|v| v.as_array())
            .is_some_and(|ns| {
                ns.iter().any(|n| {
                    ["bdev_name", "uuid", "name"]
                        .iter()
                        .any(|k| n.get(*k).and_then(|v| v.as_str()) == Some(bdev))
                })
            });
        if exports_bdev {
            nqns.push(nqn.to_string());
        }
    }
    nqns
}

/// Controller-name prefixes identifying a volume's per-replica initiator
/// controllers at teardown (F44). The attach path names leg controllers
/// `nvme_<replica_export_nqn sanitized>` with the *inner* storage id, so
/// the sweep must derive its prefix from `storage_id_of_handle`; the
/// staged-handle prefix is kept as a belt (identical for RWO, harmless
/// extra for RWX).
fn per_replica_controller_prefixes(staged_volume_id: &str) -> Vec<String> {
    let sanitized = |id: &str| {
        format!(
            "nvme_{}_",
            crate::identity::volume_nqn(id).replace(":", "_").replace(".", "_")
        )
    };
    let inner = sanitized(crate::identity::storage_id_of_handle(staged_volume_id));
    let staged = sanitized(staged_volume_id);
    if staged == inner {
        vec![inner]
    } else {
        vec![inner, staged]
    }
}

/// Exact-shape test: is `nqn` a per-replica leg export of the volume known
/// by `id`? Matches `…:volume:<id>_<N>` with strictly numeric N — the bare
/// volume export (no suffix) and hrpad exports (`_hrpad<N>`) don't match,
/// and the mandatory `_` keeps `pvc-a` from claiming `pvc-ab`'s exports.
/// Used by the F46 teardown sweep, which must pair it with an
/// empty-namespace check before deleting anything.
fn is_leg_export_nqn_for(nqn: &str, id: &str) -> bool {
    let prefix = crate::identity::volume_nqn(id);
    nqn.strip_prefix(prefix.as_str())
        .and_then(|rest| rest.strip_prefix('_'))
        .map(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .unwrap_or(false)
}

#[cfg(test)]
mod f44_teardown_prefix_tests {
    use super::per_replica_controller_prefixes;

    /// F44 regression (docs/f44-cutover-leg-detach-leak.md): on an RWX
    /// server node the volume stages under the `nfs-server-<pv>` backing
    /// handle while leg controllers are named for the inner PV. The old
    /// sweep derived its prefix from the staged id and never matched —
    /// NodeUnstage reported success while leaking every leg controller.
    #[test]
    fn backing_handle_sweep_matches_inner_leg_controller_names() {
        let pv = "pvc-737e63a3-5099-4a88-90e4-64a399107a42";
        // The name the attach path builds for replica 1's controller.
        let leg_nqn = crate::identity::replica_export_nqn(&crate::identity::StorageId::of_handle(pv), 1);
        let leg_controller = format!("nvme_{}", leg_nqn.replace(":", "_").replace(".", "_"));

        let staged = crate::identity::backing_handle(pv);
        let prefixes = per_replica_controller_prefixes(&staged);
        assert!(
            prefixes.iter().any(|p| leg_controller.starts_with(p.as_str())),
            "RWX sweep must match inner-id leg controllers; prefixes={prefixes:?} leg={leg_controller}"
        );

        // RWO: staged id IS the pv — single prefix, unchanged behavior.
        let rwo = per_replica_controller_prefixes(pv);
        assert_eq!(rwo.len(), 1, "RWO must not gain a second prefix");
        assert!(rwo.iter().any(|p| leg_controller.starts_with(p.as_str())));
    }

    /// The trailing underscore is the boundary that keeps the sweep from
    /// matching a different volume whose id shares a prefix.
    #[test]
    fn prefixes_end_at_the_volume_id_boundary() {
        for p in per_replica_controller_prefixes("nfs-server-pvc-a") {
            assert!(p.ends_with("_"), "prefix must end at the id boundary: {p}");
        }
        let other = format!(
            "nvme_{}",
            crate::identity::replica_export_nqn(&crate::identity::StorageId::of_handle("pvc-ab"), 0).replace(":", "_").replace(".", "_")
        );
        assert!(
            !per_replica_controller_prefixes("pvc-a").iter().any(|p| other.starts_with(p.as_str())),
            "pvc-a's sweep must not match pvc-ab's controllers"
        );
    }

    /// F46 shell sweep: match exactly the leg-export shapes in either id
    /// domain, nothing adjacent (bare volume export, hrpad, other volumes).
    #[test]
    fn leg_export_shape_matcher_is_exact() {
        use super::is_leg_export_nqn_for;
        let pv = "pvc-5574462a-a13a-4641-ae02-8c7d2e293490";
        let staged = crate::identity::backing_handle(pv);
        let inner_leg = crate::identity::replica_export_nqn(&crate::identity::StorageId::of_handle(pv), 1);
        let wrapper_leg = crate::identity::legacy_replica_export_nqn(&crate::identity::StorageId::of_handle(pv), 1);

        assert!(is_leg_export_nqn_for(&inner_leg, pv));
        assert!(is_leg_export_nqn_for(&wrapper_leg, &staged), "the F46 shell shape must match");
        assert!(!is_leg_export_nqn_for(&crate::identity::volume_nqn(pv), pv), "bare volume export");
        assert!(
            !is_leg_export_nqn_for(&crate::identity::volume_nqn(&crate::identity::hrpad_export_id(&crate::identity::StorageId::of_handle(pv), 1)), pv),
            "hrpad exports are not leg exports"
        );
        assert!(!is_leg_export_nqn_for(&crate::identity::replica_export_nqn(&crate::identity::StorageId::of_handle("pvc-ab"), 0), "pvc-a"));
    }
}

#[cfg(test)]
mod quantity_tests {
    use super::SpdkCsiDriver;

    /// Review finding 2026-07-26: Kubernetes canonicalizes BinarySI to the
    /// largest even suffix, so Ti+ volumes MUST parse — the old Ki/Mi/Gi
    /// parser silently disabled the leg-size floor for them and made
    /// replica re-placement refuse Ti volumes.
    #[test]
    fn parses_the_quantity_grammar_kubernetes_emits() {
        let q = |s: &str| SpdkCsiDriver::parse_quantity(s).unwrap();
        assert_eq!(q("1Ti"), 1 << 40);
        assert_eq!(q("2048Gi"), 2048 * (1u64 << 30));
        assert_eq!(q("10Gi"), 10 * (1u64 << 30));
        assert_eq!(q("512Mi"), 512 * (1u64 << 20));
        assert_eq!(q("3Ki"), 3 * 1024);
        assert_eq!(q("2Pi"), 1u64 << 51);
        assert_eq!(q("5G"), 5_000_000_000);
        assert_eq!(q("5e9"), 5_000_000_000);
        assert_eq!(q("1.5Gi"), 3 * (1u64 << 29));
        assert_eq!(q("1073741824"), 1 << 30);
        assert_eq!(q(" 1Ti "), 1 << 40, "trimmed");
        assert!(SpdkCsiDriver::parse_quantity("banana").is_err());
        assert!(SpdkCsiDriver::parse_quantity("-5Gi").is_err(), "negative refused");
    }
}

#[cfg(test)]
mod local_export_tests {
    use super::flint_subsystems_exporting_bdev;

    fn subsystems() -> serde_json::Value {
        serde_json::json!([
            {
                "nqn": "nqn.2014-08.org.nvmexpress.discovery",
                "namespaces": []
            },
            {
                "nqn": "nqn.2024-11.com.flint:volume:pvc-aaa_1",
                "namespaces": [{"nsid": 1, "bdev_name": "6f21eb70-63fb-4dbe-9caa-ef3af2253592",
                                "uuid": "6f21eb70-63fb-4dbe-9caa-ef3af2253592"}]
            },
            {
                "nqn": "nqn.2024-11.com.flint:volume:pvc-aaa",
                "namespaces": [{"nsid": 1, "bdev_name": "raid_pvc-aaa"}]
            },
            {
                "nqn": "nqn.2024-11.com.flint:volume:pvc-bbb_0",
                "namespaces": [{"nsid": 1, "bdev_name": "lvs/vol_pvc-bbb_replica_0",
                                "uuid": "11111111-2222-3333-4444-555555555555"}]
            }
        ])
    }

    #[test]
    fn matches_only_subsystems_exporting_the_bdev() {
        // Live-cluster repro (runf, 2026-06-12): consumer re-staged onto the
        // replica-hosting node; the replica export (here pvc-aaa_1) blocked
        // bdev_raid_create with EPERM and had to be dropped.
        let nqns = flint_subsystems_exporting_bdev(
            &subsystems(),
            "6f21eb70-63fb-4dbe-9caa-ef3af2253592",
        );
        assert_eq!(nqns, vec!["nqn.2024-11.com.flint:volume:pvc-aaa_1".to_string()]);
    }

    #[test]
    fn matches_namespace_uuid_when_bdev_name_is_an_alias() {
        let nqns = flint_subsystems_exporting_bdev(
            &subsystems(),
            "11111111-2222-3333-4444-555555555555",
        );
        assert_eq!(nqns, vec!["nqn.2024-11.com.flint:volume:pvc-bbb_0".to_string()]);
    }

    #[test]
    fn ignores_raid_loopback_and_foreign_subsystems() {
        // The volume-level loopback exports the raid bdev — never the lvol —
        // and non-flint NQNs are out of scope entirely.
        assert!(flint_subsystems_exporting_bdev(&subsystems(), "raid_pvc-zzz").is_empty());
        let nqns = flint_subsystems_exporting_bdev(&subsystems(), "raid_pvc-aaa");
        assert_eq!(nqns, vec!["nqn.2024-11.com.flint:volume:pvc-aaa".to_string()]);
    }

    #[test]
    fn tolerates_malformed_subsystem_lists() {
        assert!(flint_subsystems_exporting_bdev(&serde_json::json!(null), "x").is_empty());
        assert!(flint_subsystems_exporting_bdev(&serde_json::json!({}), "x").is_empty());
        assert!(flint_subsystems_exporting_bdev(&serde_json::json!([{"no_nqn": true}]), "x").is_empty());
    }
}

#[cfg(test)]
mod placement_tests {
    use super::pick_placement_node;

    fn c(pairs: &[(&str, u64)]) -> Vec<(String, u64)> {
        pairs.iter().map(|(n, f)| (n.to_string(), *f)).collect()
    }

    #[test]
    fn empty_candidates_is_none() {
        assert_eq!(pick_placement_node(&[], &["a".to_string()]), None);
    }

    #[test]
    fn empty_preferred_picks_max_free() {
        // No topology hint => historical behaviour: most free capacity wins.
        let cands = c(&[("a", 10), ("b", 100), ("cc", 50)]);
        assert_eq!(pick_placement_node(&cands, &[]).as_deref(), Some("b"));
    }

    #[test]
    fn preferred_with_capacity_wins_over_max_free() {
        // "a" is preferred and viable even though "b" has far more room.
        let cands = c(&[("a", 10), ("b", 100)]);
        assert_eq!(
            pick_placement_node(&cands, &["a".to_string()]).as_deref(),
            Some("a")
        );
    }

    #[test]
    fn preferred_without_capacity_falls_back_to_max_free() {
        // "z" is preferred but not a candidate (no capacity) => max-free "b".
        let cands = c(&[("a", 10), ("b", 100)]);
        assert_eq!(
            pick_placement_node(&cands, &["z".to_string()]).as_deref(),
            Some("b")
        );
    }

    #[test]
    fn first_viable_preferred_wins_in_hint_order() {
        // Ordered hint: "z" has no capacity, so the next preferred "a" wins
        // even though "b" is also preferred and has more room.
        let cands = c(&[("a", 10), ("b", 100)]);
        let preferred = vec!["z".to_string(), "a".to_string(), "b".to_string()];
        assert_eq!(pick_placement_node(&cands, &preferred).as_deref(), Some("a"));
    }

    #[test]
    fn single_candidate_returned_regardless_of_hint() {
        let cands = c(&[("only", 5)]);
        assert_eq!(pick_placement_node(&cands, &[]).as_deref(), Some("only"));
        assert_eq!(
            pick_placement_node(&cands, &["other".to_string()]).as_deref(),
            Some("only")
        );
    }
}

#[cfg(test)]
mod replica_placement_tests {
    use super::{pick_replica_nodes, DiskInfo};
    use std::collections::BTreeMap;

    const GIB: u64 = 1 << 30;

    fn disk(node: &str, dev: &str, free_gib: u64, lvols: u32) -> DiskInfo {
        DiskInfo {
            node_name: node.to_string(),
            pci_address: format!("0000:00:{dev}"),
            device_name: dev.to_string(),
            bdev_name: format!("uring_{dev}"),
            size_bytes: 1000 * GIB,
            free_space: free_gib * GIB,
            model: "test".to_string(),
            serial: None,
            firmware: None,
            healthy: true,
            blobstore_initialized: true,
            lvs_name: Some(format!("lvs_{node}_{dev}")),
            lvol_count: lvols,
            is_system_disk: false,
            mounted_partitions: vec![],
            driver: "kernel".to_string(),
            device_type: "NVMe".to_string(),
        }
    }

    /// One disk a node: (name, free GiB, lvols).
    fn nodes(spec: &[(&str, u64, u32)]) -> Vec<(String, Vec<DiskInfo>)> {
        spec.iter()
            .map(|(n, free, lvols)| (n.to_string(), vec![disk(n, "nvme0n1", *free, *lvols)]))
            .collect()
    }

    fn names(picked: &[crate::raid::NodeDiskSelection]) -> Vec<&str> {
        picked.iter().map(|s| s.node_name.as_str()).collect()
    }

    fn pref(p: &[&str]) -> Vec<String> {
        p.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn nothing_to_pick_picks_nothing() {
        assert!(pick_replica_nodes(&[], &pref(&["a"]), 2, GIB).is_empty());
        let ns = nodes(&[("a", 100, 0), ("b", 100, 0)]);
        assert!(pick_replica_nodes(&ns, &pref(&["a"]), 0, GIB).is_empty());
    }

    #[test]
    fn the_preferred_node_gets_the_first_leg_even_when_it_is_the_fullest() {
        let ns = nodes(&[("a", 900, 0), ("b", 900, 0), ("c", 10, 9)]);
        assert_eq!(names(&pick_replica_nodes(&ns, &pref(&["c"]), 2, GIB)), ["c", "a"]);
    }

    #[test]
    fn the_first_preferred_node_with_room_wins_in_hint_order() {
        // "z" is not a node, "c" has no room, so "b" holds the first leg.
        let ns = nodes(&[("a", 100, 0), ("b", 100, 5), ("c", 0, 0)]);
        let picked = pick_replica_nodes(&ns, &pref(&["z", "c", "b"]), 2, GIB);
        assert_eq!(names(&picked), ["b", "a"]);
    }

    #[test]
    fn a_preferred_node_without_room_holds_no_leg() {
        let ns = nodes(&[("a", 100, 3), ("b", 100, 1), ("c", 0, 0)]);
        assert_eq!(names(&pick_replica_nodes(&ns, &pref(&["c"]), 2, GIB)), ["b", "a"]);
    }

    #[test]
    fn no_hint_spreads_by_lvols_then_free_space_then_name() {
        // Fewest lvols beat more free space: "b" before "a".
        let ns = nodes(&[("a", 900, 2), ("b", 100, 1), ("c", 500, 1), ("d", 500, 1)]);
        // Among one-lvol nodes, more free space first ("c" and "d" before "b"),
        // and "c" before "d" by name.
        assert_eq!(names(&pick_replica_nodes(&ns, &[], 4, GIB)), ["c", "d", "b", "a"]);
    }

    #[test]
    fn the_leg_goes_on_the_nodes_emptiest_fitting_disk() {
        let mut no_lvs = disk("a", "nvme2n1", 950, 0);
        no_lvs.lvs_name = None; // the most free space, but no lvstore to put a leg in
        let ns = vec![(
            "a".to_string(),
            vec![
                disk("a", "nvme0n1", 200, 0),
                disk("a", "nvme1n1", 600, 0),
                no_lvs,
                disk("a", "nvme3n1", 600, 0), // as empty as nvme1n1; loses on the name
            ],
        )];
        let picked = pick_replica_nodes(&ns, &[], 1, GIB);
        assert_eq!(picked[0].disk.device_name, "nvme1n1");
        // A size that only one disk can hold.
        let picked = pick_replica_nodes(&ns, &[], 1, 300 * GIB);
        assert_eq!(picked[0].disk.free_space, 600 * GIB);
        assert!(pick_replica_nodes(&ns, &[], 1, 700 * GIB).is_empty());
    }

    #[test]
    fn a_nodes_lvols_are_counted_over_all_its_disks() {
        let ns = vec![
            ("a".to_string(), vec![disk("a", "nvme0n1", 500, 1), disk("a", "nvme1n1", 500, 1)]),
            ("b".to_string(), vec![disk("b", "nvme0n1", 100, 1)]),
        ];
        assert_eq!(names(&pick_replica_nodes(&ns, &[], 2, GIB)), ["b", "a"]);
    }

    #[test]
    fn legs_are_on_distinct_nodes_and_too_few_nodes_give_too_few_legs() {
        let mut ns = nodes(&[("a", 100, 0), ("b", 100, 0), ("c", 0, 0)]);
        ns.push(("a".to_string(), vec![disk("a", "nvme1n1", 900, 0)])); // "a" again
        let picked = pick_replica_nodes(&ns, &pref(&["a"]), 3, GIB);
        assert_eq!(names(&picked), ["a", "b"]);
    }

    /// Create `volumes` two-replica volumes one after another on four equal
    /// nodes, each disk updated as the create would leave it: one more lvol,
    /// and for a thick volume the size taken from free space (a thin one
    /// takes nothing until written). Volume `v`'s consumer is on node
    /// `v % 4`, or unknown. Returns the legs each node holds and, per
    /// volume, its legs' nodes.
    fn simulate(
        rule: impl Fn(&[(String, Vec<DiskInfo>)], &[String], usize, u64) -> Vec<String>,
        volumes: usize,
        thin: bool,
        with_consumer: bool,
    ) -> (BTreeMap<String, usize>, Vec<Vec<String>>) {
        const NODES: [&str; 4] = ["node-a", "node-b", "node-c", "node-d"];
        let size = 50 * GIB;
        let mut cluster = nodes(&NODES.map(|n| (n, 1000u64, 0u32)));
        let mut legs = BTreeMap::new();
        let mut placed = Vec::new();
        for v in 0..volumes {
            let preferred = if with_consumer { pref(&[NODES[v % 4]]) } else { vec![] };
            let picked = rule(&cluster, &preferred, 2, size);
            assert_eq!(picked.len(), 2, "volume {v} got {picked:?}");
            for node in &picked {
                let d = &mut cluster.iter_mut().find(|(n, _)| n == node).unwrap().1[0];
                d.lvol_count += 1;
                if !thin {
                    d.free_space -= size;
                }
                *legs.entry(node.clone()).or_insert(0) += 1;
            }
            placed.push(picked);
        }
        (legs, placed)
    }

    fn new_rule(ns: &[(String, Vec<DiskInfo>)], p: &[String], n: usize, size: u64) -> Vec<String> {
        pick_replica_nodes(ns, p, n, size).into_iter().map(|s| s.node_name).collect()
    }

    /// The rule this replaces: the first `n` nodes in list order with a disk
    /// that has room, the hint ignored.
    fn old_rule(ns: &[(String, Vec<DiskInfo>)], _: &[String], n: usize, size: u64) -> Vec<String> {
        ns.iter()
            .filter(|(_, ds)| ds.iter().any(|d| d.free_space >= size))
            .take(n)
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Free space first, the hint honored: the alternative not taken.
    fn free_first_rule(ns: &[(String, Vec<DiskInfo>)], p: &[String], n: usize, size: u64) -> Vec<String> {
        let mut out: Vec<String> = p.iter().filter(|w| ns.iter().any(|(m, _)| m == *w)).take(1).cloned().collect();
        let mut rest: Vec<&(String, Vec<DiskInfo>)> = ns.iter().filter(|(m, _)| !out.contains(m)).collect();
        rest.sort_by(|a, b| b.1[0].free_space.cmp(&a.1[0].free_space).then_with(|| a.0.cmp(&b.0)));
        out.extend(rest.into_iter().filter(|(_, ds)| ds[0].free_space >= size).take(n - out.len()).map(|(m, _)| m.clone()));
        out
    }

    fn evenly_spread(legs: &BTreeMap<String, usize>) -> bool {
        legs.len() == 4 && legs.values().all(|&k| k == 4)
    }

    #[test]
    fn eight_two_replica_volumes_spread_over_four_nodes() {
        for thin in [true, false] {
            for with_consumer in [true, false] {
                let (legs, placed) = simulate(new_rule, 8, thin, with_consumer);
                assert!(evenly_spread(&legs), "thin={thin} consumer={with_consumer}: {legs:?}");
                for (v, p) in placed.iter().enumerate() {
                    assert_ne!(p[0], p[1], "volume {v}: both legs on one node");
                    if with_consumer {
                        assert_eq!(p[0], ["node-a", "node-b", "node-c", "node-d"][v % 4],
                            "thin={thin}: volume {v}'s first leg is not on its consumer's node");
                    }
                }
            }
        }
    }

    #[test]
    fn the_spread_check_fails_the_old_rule_and_free_space_first_on_thin_volumes() {
        // The old rule: every volume on node-a and node-b, thin or thick.
        for thin in [true, false] {
            let (legs, _) = simulate(old_rule, 8, thin, true);
            assert_eq!(legs.get("node-a"), Some(&8), "thin={thin}: {legs:?}");
            assert_eq!(legs.get("node-b"), Some(&8), "thin={thin}: {legs:?}");
        }
        // Free space first, on thin volumes, with no hint: free space never
        // moves, so every volume lands on the same two nodes.
        let (legs, _) = simulate(free_first_rule, 8, true, false);
        assert!(!evenly_spread(&legs), "{legs:?}");
        assert_eq!(legs.get("node-a"), Some(&8), "{legs:?}");
        // With a hint the first legs follow the consumers, but every second
        // leg goes to the emptiest-by-name node: node-a, or node-b for
        // node-a's consumers.
        let (legs, _) = simulate(free_first_rule, 8, true, true);
        assert!(!evenly_spread(&legs), "{legs:?}");
        // Thick volumes do move free space, so that rule spreads them.
        let (legs, _) = simulate(free_first_rule, 8, false, false);
        assert!(evenly_spread(&legs), "{legs:?}");
    }
}

/// The PV name behind a volume handle: the storage id without the
/// `nfs-server-` prefix (`identity::storage_id_of_handle`) and without a
/// pNFS shard pin (`~m<shard>`), which handles carry and PV names do not.
pub(crate) fn pv_name_of_handle(volume_id: &str) -> &str {
    let id = crate::identity::storage_id_of_handle(volume_id);
    crate::pnfs_csi::parse_shard_suffix(id).map(|(bare, _)| bare).unwrap_or(id)
}

/// A PV classification from [`SpdkCsiDriver::pv_volume_attributes`]'s answer:
/// `is` of the attributes, `false` for an absent PV, the error otherwise.
fn classify_pv(
    attrs: Result<Option<std::collections::BTreeMap<String, String>>, String>,
    is: impl Fn(&std::collections::BTreeMap<String, String>) -> bool,
) -> Result<bool, String> {
    attrs.map(|a| a.as_ref().is_some_and(is))
}

#[cfg(test)]
mod pv_name_of_handle_tests {
    #[test]
    fn a_pnfs_handle_names_its_pv_without_the_shard_pin() {
        assert_eq!(super::pv_name_of_handle("pvc-1234~m0"), "pvc-1234");
        assert_eq!(super::pv_name_of_handle("pvc-1234~m12"), "pvc-1234");
        assert_eq!(super::pv_name_of_handle("pvc-1234"), "pvc-1234");
        assert_eq!(super::pv_name_of_handle("pvc-1234~mx"), "pvc-1234~mx", "not a shard pin");
    }

    #[test]
    fn an_unreadable_pv_is_unknown_not_false() {
        use std::collections::BTreeMap;
        let pnfs = |a: &BTreeMap<String, String>| a.contains_key("pnfs.chert.us/mds-ip");
        let attrs = BTreeMap::from([("pnfs.chert.us/mds-ip".to_string(), "10.0.0.1".to_string())]);
        assert_eq!(super::classify_pv(Ok(Some(attrs)), pnfs), Ok(true));
        assert_eq!(super::classify_pv(Ok(Some(BTreeMap::new())), pnfs), Ok(false));
        assert_eq!(super::classify_pv(Ok(None), pnfs), Ok(false), "no PV: the block path's fallbacks");
        assert!(super::classify_pv(Err("API down".into()), pnfs).is_err(), "never a legal false");
    }
}


/// The lvols a volume teardown deletes, in the order it deletes them:
/// heads and legs first, then epochs newest first and the clone source, so
/// no snapshot is deleted while a clone of it is still there to delete
/// (SPDK refuses a snapshot with two clones). Never a user snapshot
/// (`snap_<vol>_*`): CSI lets one outlive its source volume, and
/// DeleteSnapshot is what deletes it. The replicated DeleteVolume's sweep
/// used to take every copy with the volume, so a VolumeSnapshot whose PVC
/// was deleted could no longer be restored (2026-10-28). Deleting an epoch
/// that is a user snapshot's parent is safe: SPDK merges a snapshot with
/// one clone into that clone.
pub fn teardown_order(
    volume_id: &crate::identity::StorageId,
    owned: Vec<(String, String)>,
) -> Vec<(String, String)> {
    use crate::identity::LvolKind;
    let mut doomed: Vec<(u8, u64, String, String)> = owned
        .into_iter()
        .filter_map(|(name, uuid)| {
            let rank = match crate::identity::lvol_owner(&name)?.1 {
                LvolKind::UserSnapshot => return None,
                LvolKind::Primary | LvolKind::Replica => 0,
                LvolKind::EpochSnapshot | LvolKind::CloneSource => 1,
            };
            let seq = crate::identity::epoch_seq(volume_id.as_str(), &name).unwrap_or(0);
            Some((rank, u64::MAX - seq, name, uuid))
        })
        .collect();
    doomed.sort();
    doomed.into_iter().map(|(_, _, name, uuid)| (name, uuid)).collect()
}

/// The entry of a `bdev_get_bdevs` answer that carries `alias`.
fn bdev_with_alias<'a>(bdevs: &'a Value, alias: &str) -> Option<&'a Value> {
    bdevs.as_array()?.iter().find(|b| {
        b["aliases"].as_array().is_some_and(|al| al.iter().any(|x| x == alias))
    })
}

/// The uuid of `bdev` -- a `bdev_get_bdevs` entry for an lvol a create found
/// already there -- when it holds at least `size_bytes` (SPDK rounds a create
/// up to MiB and clusters, never down). Smaller is not this request's lvol.
/// An lvol [`SpdkCsiDriver::find_lvol_by_name`] found: its uuid, lvstore and
/// size.
#[derive(Debug, Clone, PartialEq)]
pub struct FoundLvol {
    pub uuid: String,
    pub lvs_name: String,
    pub size_bytes: u64,
}

/// The `bdev_get_bdevs` entry aliased `<lvs_name>/<lvol_name>`, read as a
/// [`FoundLvol`]; `None` when there is none or its uuid or size is unreadable.
fn found_lvol(bdevs: &Value, lvs_name: &str, lvol_name: &str) -> Option<FoundLvol> {
    let bdev = bdev_with_alias(bdevs, &format!("{lvs_name}/{lvol_name}"))?;
    Some(FoundLvol {
        uuid: bdev["uuid"].as_str()?.to_string(),
        lvs_name: lvs_name.to_string(),
        size_bytes: bdev["num_blocks"].as_u64()?.checked_mul(bdev["block_size"].as_u64()?)?,
    })
}

fn existing_lvol_fits(size_bytes: u64) -> impl Fn(&Value) -> Option<String> {
    move |bdev| {
        let bytes = bdev["num_blocks"].as_u64()?.checked_mul(bdev["block_size"].as_u64()?)?;
        (bytes >= size_bytes).then(|| bdev["uuid"].as_str().map(str::to_string)).flatten()
    }
}

#[cfg(test)]
mod create_adoption_tests {
    use super::*;

    #[test]
    fn a_teardown_deletes_heads_then_epochs_newest_first_and_keeps_user_snapshots() {
        let vol = "pvc-a6846916-3267-404e-bb22-72d820652299";
        let owned = [
            format!("snap_{vol}_76878503594463742"),
            format!("epoch-{vol}-1"),
            format!("epoch-{vol}-12"),
            format!("vol_{vol}_replica_0"),
            format!("epoch-{vol}-2"),
            format!("vol_{vol}_replica_0_hr"),
            format!("temp_pvc_clone_{vol}"),
        ]
        .into_iter()
        .map(|n| (n.clone(), format!("uuid-of-{n}")))
        .collect();
        let order: Vec<String> = teardown_order(&crate::identity::StorageId::of_handle(vol), owned)
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        assert_eq!(
            order,
            [
                format!("vol_{vol}_replica_0"),
                format!("vol_{vol}_replica_0_hr"),
                format!("epoch-{vol}-12"),
                format!("epoch-{vol}-2"),
                format!("epoch-{vol}-1"),
                format!("temp_pvc_clone_{vol}"),
            ]
        );
    }

    #[test]
    fn an_existing_lvol_is_adopted_only_when_it_holds_the_request() {
        let gib = 1u64 << 30;
        let bdev = json!({"uuid": "u-1", "aliases": ["lvs_n/vol_pvc-1"], "num_blocks": 2 * gib / 512, "block_size": 512});
        assert_eq!(existing_lvol_fits(gib)(&bdev), Some("u-1".to_string()));
        assert_eq!(existing_lvol_fits(2 * gib)(&bdev), Some("u-1".to_string()));
        // smaller than asked: not this request's volume
        assert_eq!(existing_lvol_fits(2 * gib + 1)(&bdev), None);
        // unreadable size or uuid: never adopted
        assert_eq!(existing_lvol_fits(1)(&json!({"uuid": "u-1", "block_size": 512})), None);
        assert_eq!(existing_lvol_fits(1)(&json!({"num_blocks": 8, "block_size": 512})), None);
    }

    // An answer the name filter did not narrow must not adopt the first
    // lvol in it -- another volume's.
    #[test]
    fn adoption_reads_the_entry_with_the_alias_not_the_first() {
        let answer = json!([
            {"uuid": "other", "aliases": ["lvs_n/vol_pvc-0"], "num_blocks": 8, "block_size": 512},
            {"uuid": "mine", "aliases": ["lvs_n/vol_pvc-1"], "num_blocks": 8, "block_size": 512},
        ]);
        assert_eq!(bdev_with_alias(&answer, "lvs_n/vol_pvc-1").unwrap()["uuid"], "mine");
        assert!(bdev_with_alias(&answer, "lvs_n/vol_pvc-2").is_none());
        assert!(bdev_with_alias(&json!({"code": -19}), "lvs_n/vol_pvc-1").is_none());
    }

    // A restore's retry reads back the clone an earlier attempt made: by its
    // alias on that lvstore, never another lvol in the answer.
    #[test]
    fn a_found_lvol_is_the_entry_with_its_alias() {
        let answer = json!([
            {"uuid": "other", "aliases": ["lvs_n/vol_pvc-0_replica_0"], "num_blocks": 8, "block_size": 512},
            {"uuid": "mine", "aliases": ["lvs_n/vol_pvc-1_replica_0"], "num_blocks": 16, "block_size": 512},
        ]);
        assert_eq!(
            found_lvol(&answer, "lvs_n", "vol_pvc-1_replica_0"),
            Some(FoundLvol { uuid: "mine".into(), lvs_name: "lvs_n".into(), size_bytes: 16 * 512 })
        );
        // the same name on another lvstore is not this one
        assert_eq!(found_lvol(&answer, "lvs_m", "vol_pvc-1_replica_0"), None);
        assert_eq!(found_lvol(&answer, "lvs_n", "vol_pvc-2_replica_0"), None);
        // unreadable uuid or size: not found
        let bad = json!([{"aliases": ["lvs_n/x"], "num_blocks": 8, "block_size": 512}]);
        assert_eq!(found_lvol(&bad, "lvs_n", "x"), None);
        let bad = json!([{"uuid": "u", "aliases": ["lvs_n/x"], "block_size": 512}]);
        assert_eq!(found_lvol(&bad, "lvs_n", "x"), None);
    }
}

/// Runs `legs` concurrently. All succeeded: their values, in order. Otherwise
/// the first failing leg's index and error, with the values of the legs that
/// succeeded (the caller undoes them).
async fn all_legs<T, E, F>(legs: impl IntoIterator<Item = F>) -> Result<Vec<T>, (usize, E, Vec<T>)>
where
    F: std::future::Future<Output = Result<T, E>>,
{
    let mut done = Vec::new();
    let mut failed = None;
    for (i, r) in futures::future::join_all(legs).await.into_iter().enumerate() {
        match r {
            Ok(v) => done.push(v),
            Err(e) => {
                failed.get_or_insert((i, e));
            }
        }
    }
    match failed {
        None => Ok(done),
        Some((i, e)) => Err((i, e, done)),
    }
}

#[cfg(test)]
mod all_legs_tests {
    use super::all_legs;
    use std::sync::Arc;
    use tokio::sync::Barrier;

    // Every leg waits until all of them have started: legs run one after
    // another never get past the first.
    #[tokio::test]
    async fn the_legs_run_at_the_same_time() {
        let barrier = Arc::new(Barrier::new(3));
        let legs = (0..3).map(|i| {
            let barrier = barrier.clone();
            async move {
                barrier.wait().await;
                Ok::<_, ()>(i)
            }
        });
        let out = tokio::time::timeout(std::time::Duration::from_secs(10), all_legs(legs))
            .await
            .expect("the legs did not run at the same time");
        assert_eq!(out, Ok(vec![0, 1, 2]));
    }

    #[tokio::test]
    async fn a_failed_leg_returns_the_legs_that_succeeded() {
        let legs = (0..4).map(|i| async move { if i % 2 == 1 { Err(format!("leg {i}")) } else { Ok(i) } });
        assert_eq!(all_legs(legs).await, Err((1, "leg 1".to_string(), vec![0, 2])));
    }
}

#[cfg(test)]
mod local_lvstore_wait_tests {
    use super::{local_lvstores_to_await, lvstores_not_loaded};
    use crate::minimal_models::ReplicaInfo;
    use serde_json::json;

    fn leg(node: &str, lvs: &str) -> ReplicaInfo {
        ReplicaInfo {
            node_name: node.to_string(),
            node_uid: String::new(),
            disk_pci_address: String::new(),
            lvol_uuid: format!("{node}-{lvs}-lvol"),
            lvol_name: String::new(),
            lvs_name: lvs.to_string(),
            nqn: None,
            target_ip: None,
            target_port: None,
            health: "online".to_string(),
        }
    }

    // gate1650 2.2a: the raid host's own leg must be waited for; the remote
    // legs' lvstores are not this node's to wait on.
    #[test]
    fn a_stage_waits_only_for_this_nodes_lvstores_each_once() {
        let legs = [leg("a", "lvs_a0"), leg("b", "lvs_b0"), leg("a", "lvs_a1"), leg("a", "lvs_a0"), leg("c", "lvs_c0")];
        assert_eq!(local_lvstores_to_await(&legs, "a"), vec!["lvs_a0", "lvs_a1"]);
        assert!(local_lvstores_to_await(&legs, "z").is_empty());
        assert!(local_lvstores_to_await(&[leg("a", "")], "a").is_empty());
    }

    // The response the stage saw right after the restart: no lvstore yet.
    #[test]
    fn an_lvstore_counts_as_loaded_only_when_listed() {
        let want = vec!["lvs_a0".to_string(), "lvs_a1".to_string()];
        assert_eq!(lvstores_not_loaded(&want, &json!({"result": []})), want);
        assert_eq!(
            lvstores_not_loaded(&want, &json!({"result": [{"name": "lvs_a1"}, {"name": "lvs_x"}]})),
            vec!["lvs_a0"]
        );
        assert!(lvstores_not_loaded(&want, &json!({"result": [{"name": "lvs_a0"}, {"name": "lvs_a1"}]})).is_empty());
        assert_eq!(lvstores_not_loaded(&want, &json!({"error": "spdk-tgt not up"})), want);
    }
}

#[cfg(test)]
mod complete_only_tests {
    use super::*;
    use crate::replica_sync::SyncState;

    #[test]
    fn a_fully_in_sync_record_does_not_block_a_complete_assembly() {
        assert_eq!(
            complete_only_blocked_by_record(&[(SyncState::InSync, false), (SyncState::InSync, false)]),
            None
        );
        // No replicas recorded: nothing to object to (a legacy volume).
        assert_eq!(complete_only_blocked_by_record(&[]), None);
    }

    #[test]
    fn any_replica_out_of_sync_or_rejoining_blocks_it() {
        for bad in [
            vec![(SyncState::InSync, false), (SyncState::Stale, false)],
            vec![(SyncState::Standby, false), (SyncState::InSync, false)],
            vec![(SyncState::InSync, true), (SyncState::InSync, false)],
        ] {
            let why = complete_only_blocked_by_record(&bad);
            assert!(why.is_some(), "{bad:?} must block a complete assembly");
        }
        let why = complete_only_blocked_by_record(&[
            (SyncState::Stale, false),
            (SyncState::InSync, true),
            (SyncState::InSync, false),
        ])
        .unwrap();
        assert!(why.contains("1 of 3") && why.contains("1 mid hot-rejoin"), "{why}");
    }
}
