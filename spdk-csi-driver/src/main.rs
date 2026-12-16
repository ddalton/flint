// main.rs - Entry point for Minimal State SPDK CSI Driver

// The dashboard warp route chain's nested filter type overflows the default
// trait-solver recursion limit on rustc <=1.92 when monomorphized here (the
// lib carries the same attribute — both crates evaluate the type).
#![recursion_limit = "256"]

use std::sync::Arc;
use tonic::transport::Server;
use warp::Filter;
use tracing_subscriber;

// Import minimal state components from library
use spdk_csi_driver::node_agent::NodeAgent;
use spdk_csi_driver::driver::{SpdkCsiDriver, NvmeofConnectionInfo};
use spdk_csi_driver::spdk_dashboard_backend_minimal::start_minimal_dashboard_backend;
use spdk_csi_driver::ReplicaInfo;

// Use the CSI protobuf types from lib.rs instead of duplicating them
// This avoids the tonic::include_proto! macro issue

use spdk_csi_driver::csi::{
    controller_server::ControllerServer,
    identity_server::IdentityServer,
    node_server::NodeServer,
};

/// Simple health check endpoint for Kubernetes liveness probes
async fn start_health_server() {
    let health = warp::path("healthz")
        .and(warp::get())
        .map(move || {
            // Simple health check - always return OK for liveness probe
            // The fact that the container is running means it's healthy
            warp::reply::with_status("OK", warp::http::StatusCode::OK)
        })
        // Boxed, and the reply made a Response: over the unboxed filter
        // warp 0.4's server future is not `Send` for every lifetime (the
        // `&'static str` path and body), and this one is spawned.
        .map(warp::Reply::into_response)
        .boxed();

    let health_port = std::env::var("HEALTH_PORT")
        .unwrap_or("9809".to_string())
        .parse()
        .unwrap_or(9809);
    
    println!("Starting health server on port {}", health_port);
    warp::serve(health)
        .run(([0, 0, 0, 0], health_port))
        .await;
}

/// Get the current pod's namespace from the service account token
async fn get_current_namespace() -> Result<String, Box<dyn std::error::Error>> {
    // Try environment variable first (allows override)
    if let Ok(namespace) = std::env::var("FLINT_NAMESPACE") {
        return Ok(namespace);
    }
    
    // Read namespace from service account token file
    let namespace_path = "/var/run/secrets/kubernetes.io/serviceaccount/namespace";
    if std::path::Path::new(namespace_path).exists() {
        match tokio::fs::read_to_string(namespace_path).await {
            Ok(namespace) => {
                let namespace = namespace.trim().to_string();
                println!("📍 [NAMESPACE] Detected current namespace: {}", namespace);
                return Ok(namespace);
            }
            Err(e) => {
                println!("⚠️ [NAMESPACE] Failed to read namespace file: {}", e);
            }
        }
    }
    
    // Fallback to default if running outside cluster
    println!("⚠️ [NAMESPACE] Using fallback namespace: flint-system");
    Ok("flint-system".to_string())
}

/// Cleanup any ghost mounts at startup
/// Ghost mounts are mount table entries that reference non-existent ublk devices
async fn cleanup_ghost_mounts() {
    println!("🧹 [STARTUP] Scanning for ghost mounts...");
    
    // Get all mount entries
    let mount_output = match std::process::Command::new("mount").output() {
        Ok(output) => output,
        Err(e) => {
            println!("⚠️ [STARTUP] Failed to read mount table: {}", e);
            return;
        }
    };
    
    let mount_text = String::from_utf8_lossy(&mount_output.stdout);
    let mut ghost_count = 0;
    let mut cleaned_count = 0;
    
    // Parse mount output and look for ublk devices
    for line in mount_text.lines() {
        if line.contains("/dev/ublkb") {
            // Parse the mount line: /dev/ublkbXXXXX on /path/to/mount type ext4 (options)
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 3 {
                let device = parts[0];
                let mount_point = parts[2];
                
                // Check if the device actually exists
                let device_exists = std::path::Path::new(device).exists();
                
                if !device_exists {
                    ghost_count += 1;
                    println!("👻 [STARTUP] Found ghost mount: {} -> {} (device doesn't exist)", device, mount_point);
                    
                    // Try to lazy unmount the ghost mount
                    let unmount_result = std::process::Command::new("umount")
                        .arg("-l")
                        .arg(mount_point)
                        .output();
                    
                    match unmount_result {
                        Ok(output) if output.status.success() => {
                            cleaned_count += 1;
                            println!("✅ [STARTUP] Cleaned ghost mount: {}", mount_point);
                        }
                        Ok(output) => {
                            let error = String::from_utf8_lossy(&output.stderr);
                            println!("⚠️ [STARTUP] Failed to clean ghost mount {}: {}", mount_point, error);
                        }
                        Err(e) => {
                            println!("⚠️ [STARTUP] Failed to execute umount for {}: {}", mount_point, e);
                        }
                    }
                    
                    // Small delay to allow cleanup to propagate
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                } else {
                    println!("✅ [STARTUP] Valid ublk mount: {} -> {}", device, mount_point);
                }
            }
        }
    }
    
    if ghost_count == 0 {
        println!("✅ [STARTUP] No ghost mounts found");
    } else {
        println!("📊 [STARTUP] Ghost mount cleanup: found {}, cleaned {}", ghost_count, cleaned_count);
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Initialize tracing subscriber for better log formatting
    // This adds timestamps to all println!/eprintln! output
    // Future: migrate to tracing::info!, tracing::debug!, etc. for proper log levels
    // Configure via RUST_LOG env var (default: info level)
    tracing_subscriber::fmt()
        .with_target(false)  // Don't show module paths (cleaner output)
        .with_thread_ids(false)  // Don't show thread IDs (cleaner for CSI)
        .with_line_number(false)  // Don't show line numbers (we have emojis for context)
        .with_ansi(true)  // Enable colors in terminal
        .init();

    // MUST precede any TLS client. Without it, the kube client built
    // on the next line panics on "Could not automatically determine
    // the process-level CryptoProvider" — which is exactly what
    // 1.26.0 and 1.27.0 ship: the driver cannot start.
    // See spdk_csi_driver::install_crypto_provider.
    spdk_csi_driver::install_crypto_provider();

    let kube_client = spdk_csi_driver::kube_client().await?;
    let node_id = std::env::var("NODE_ID")
        .unwrap_or_else(|_| std::env::var("HOSTNAME").unwrap_or("unknown-node".to_string()));
    
    // Detect the namespace for custom resources
    let target_namespace = get_current_namespace().await?;
    
    let spdk_socket_path = std::env::var("SPDK_RPC_URL").unwrap_or("unix:///var/tmp/spdk.sock".to_string());
    // F50: an UNSET CSI_MODE silently becomes "all" — which includes the
    // controller role and therefore EVERY controller orchestrator. The
    // volume-claim registry that serializes them is in-process: a second
    // pod running the controller role arbitrates NOTHING against the real
    // controller (the vestigial spdk-controller-operator ran exactly this
    // shape and its unserialized hot-rejoin windows were F50). Defaulting
    // stays (kind/dev single-pod clusters rely on it), but loudly.
    let mode = std::env::var("CSI_MODE").unwrap_or_else(|_| {
        println!(
            "⚠️ [CONFIG] CSI_MODE is unset — defaulting to \"all\" (node + controller \
             + every orchestrator). If another pod already runs the controller role, \
             per-volume claim arbitration DOES NOT apply between the two processes \
             (F50). Set CSI_MODE explicitly in anything that is not a single-pod \
             dev cluster."
        );
        "all".to_string()
    });

    // F53: CSI_MODE decides which gRPC services this process SERVES; it does
    // not decide which process owns the cluster-wide singletons. Conflating
    // the two is what let the dashboard backend (CSI_MODE=controller, by the
    // chart's own hand) stand up a second cutover + hot-rejoin orchestrator
    // against its own empty in-process claim registry — F50's shape, still
    // shipping after F50's fix removed the operator pod. Ask the explicit
    // question instead. See orchestrator_role.rs.
    let run_orchestrators = spdk_csi_driver::orchestrator_role::orchestrators_enabled(&mode);

    // The role grant decides CANDIDACY; the kube Lease decides ACTIVITY.
    // F50 and F53 were both processes that drifted into the orchestrator
    // role through configuration alone — the election makes the singleton
    // mechanical: among however many candidates exist (one, in a correct
    // chart), the API server hands the lease to exactly one, and every
    // orchestrator tick checks it. FLINT_ORCHESTRATOR_LEASE=disabled
    // reverts to the pure role-grant behavior (dev/emergency).
    if run_orchestrators {
        let lease_cfg = spdk_csi_driver::orchestrator_lease::LeaseConfig::from_env();
        if lease_cfg.enabled {
            let identity = std::env::var("HOSTNAME")
                .unwrap_or_else(|_| format!("{}-{}", node_id, std::process::id()));
            let ops = std::sync::Arc::new(
                spdk_csi_driver::orchestrator_lease::KubeLeaseOps::new(
                    kube_client.clone(),
                    &target_namespace,
                    &lease_cfg,
                ),
            );
            println!(
                "🗳️ [ORCH_LEASE] leader election enabled (lease {}/{}, holder {})",
                target_namespace, lease_cfg.lease_name, identity
            );
            tokio::spawn(spdk_csi_driver::orchestrator_lease::run_election(
                ops, identity, lease_cfg,
            ));
        } else {
            println!(
                "⚠️ [ORCH_LEASE] leader election DISABLED by FLINT_ORCHESTRATOR_LEASE — orchestrators run on the role grant alone (the F50/F53 class is config-guarded only)"
            );
        }
    }

    // The fabric of every node-to-node leg (leg_fabric). Both settings are
    // checked HERE, before anything attaches or exports: a value that does
    // not parse stops the process rather than leaving legs on TCP.
    let leg_transport = spdk_csi_driver::leg_fabric::LegTransport::from_env()
        .map_err(|e| format!("startup: {}", e))?;
    let leg_interface = spdk_csi_driver::leg_fabric::leg_interface()
        .map_err(|e| format!("startup: {}", e))?;
    println!(
        "🧵 [CONFIG] Node-to-node legs: transport {}, address {}",
        leg_transport.as_str(),
        leg_interface
            .as_deref()
            .map(|i| format!("on interface {}", i))
            .unwrap_or_else(|| "the node's InternalIP".to_string())
    );

    // Create minimal state driver
    let driver = Arc::new(SpdkCsiDriver::new(
        kube_client.clone(),
        target_namespace.clone(),
        node_id.clone(),
        spdk_socket_path.clone(),
        leg_transport.as_str().to_string(), // nvmeof_transport
        4420, // nvmeof_target_port
    ));

    println!("🎯 [CONFIG] Using namespace for custom resources: {}", driver.target_namespace);

    // Initialize driver (warm up capacity cache, start background tasks)
    println!("🚀 [MAIN] Initializing CSI driver...");
    driver.initialize(&mode).await.map_err(|e| {
        eprintln!("❌ [MAIN] Failed to initialize driver: {}", e);
        std::io::Error::new(std::io::ErrorKind::Other, e.to_string())
    })?;
    println!("✅ [MAIN] CSI driver initialization complete");

    // Snapshot CRD preflight — controller mode only (snapshot RPCs are
    // controller-side). Reports whether the cluster's snapshot CRDs are
    // installed and surfaces the install commands if not. Non-fatal:
    // non-snapshot CSI operations work without snapshot CRDs, so the
    // pod must continue running regardless of the result.
    if mode == "controller" || mode == "all" {
        let preflight =
            spdk_csi_driver::snapshot::preflight::check_snapshot_crds(&kube_client).await;
        spdk_csi_driver::snapshot::preflight::log_preflight_result(&preflight);
    }

    // Epoch snapshot scheduler (incremental-rebuild phase 2) — controller
    // role: common epochs need a single coordinator that can reach every
    // replica's node agent (assumes one controller instance, as CreateVolume
    // placement already does). Default-disabled until the phase-3/4
    // consumers of epochs exist: epochs cost snapshot space on every
    // multi-replica volume and heal nothing on their own yet.
    if run_orchestrators {
        let epoch_cfg = spdk_csi_driver::epoch_scheduler::EpochConfig::from_env();
        if epoch_cfg.enabled {
            println!(
                "⏱️ [EPOCH] Epoch snapshot scheduler enabled (interval: {}s, retain: {})",
                epoch_cfg.interval.as_secs(),
                epoch_cfg.retain
            );
            let epoch_driver = driver.clone();
            tokio::spawn(async move {
                spdk_csi_driver::epoch_scheduler::run_epoch_scheduler(epoch_driver, epoch_cfg)
                    .await;
            });
        } else {
            println!("ℹ️ [EPOCH] Epoch snapshot scheduler disabled (set FLINT_EPOCH_SCHEDULER=enabled to activate)");
        }
    }

    // Replica catch-up orchestrator (incremental-rebuild phase 3) —
    // controller role, alongside the epoch scheduler it consumes. Brings
    // returned stale replicas to warm standby (revert → fenced re-export →
    // epoch-chain shallow copy) and keeps standbys chasing new epochs.
    // Default-disabled until phase 4 admits standbys at reassembly; it also
    // does nothing unless the epoch scheduler has cut common epochs.
    if run_orchestrators {
        let catchup_cfg = spdk_csi_driver::catchup::CatchupConfig::from_env();
        if catchup_cfg.enabled {
            println!(
                "🩹 [CATCHUP] Replica catch-up orchestrator enabled (t_back: {}s, poll: {}s, full build: {})",
                catchup_cfg.t_back.as_secs(),
                catchup_cfg.poll_interval.as_secs(),
                if catchup_cfg.full_build { "on" } else { "off" }
            );
            let catchup_driver = driver.clone();
            tokio::spawn(async move {
                spdk_csi_driver::catchup::run_catchup_orchestrator(catchup_driver, catchup_cfg)
                    .await;
            });
        } else {
            println!("ℹ️ [CATCHUP] Replica catch-up orchestrator disabled (set FLINT_CATCHUP=enabled to activate)");
        }
    }

    // Reassembly cutover orchestrator (incremental-rebuild phase 4, §6
    // cutover opportunities) — controller role. When a standby has caught up
    // (lag ≤ max_lag), creates the reassembly NodeStage needs: bounces the
    // RWX NFS server pod (delete → wait detach → recreate), or — strictly
    // opt-in via the PV annotation disk.chert.us/rejoin-bounce —
    // the RWO workload pods. Verifies the outcome (CutoverSucceeded /
    // CutoverIneffective events) instead of assuming it.
    if run_orchestrators {
        let cutover_cfg = spdk_csi_driver::cutover::CutoverConfig::from_env();
        if cutover_cfg.enabled {
            println!(
                "🔁 [CUTOVER] Reassembly cutover orchestrator enabled (cooldown: {}s, max lag: {} epoch(s))",
                cutover_cfg.cooldown.as_secs(),
                cutover_cfg.max_lag
            );
            let cutover_driver = driver.clone();
            tokio::spawn(async move {
                spdk_csi_driver::cutover::run_cutover_orchestrator(cutover_driver, cutover_cfg)
                    .await;
            });
        } else {
            println!("ℹ️ [CUTOVER] Reassembly cutover orchestrator disabled (set FLINT_CUTOVER=enabled to activate)");
        }
    }

    // Hot-rejoin trigger orchestrator (Tier-2 7b-2) — controller role.
    // Rejoins a converged standby into the LIVE raid through the leased
    // quiesce window (skip_rebuild patch) instead of waiting for a
    // reassembly that never comes on attached no-bounce RWO volumes, then
    // localizes the esnap chain. Decision 1 policy (B): automatic for that
    // class, per-PV opt-out via disk.chert.us/hot-rejoin=disabled.
    // Default-ENABLED (runad drill 2.5): without it a converged standby
    // parks forever and a node-loss volume serves degraded indefinitely.
    // The flint-shipped spdk-tgt always carries the skip_rebuild patch, so
    // the admission is safe here; fleet opt-out is FLINT_HOT_REJOIN=disabled.
    if run_orchestrators {
        let hr_cfg = spdk_csi_driver::hot_rejoin::HotRejoinTriggerConfig::from_env();
        if hr_cfg.enabled {
            let mech = spdk_csi_driver::hot_rejoin::HotRejoinConfig::from_env();
            println!(
                "♻️ [HOT_REJOIN] Hot-rejoin orchestrator enabled (max lag: {} epoch(s), retry backoff: {}s, window target: {}ms)",
                hr_cfg.max_lag,
                hr_cfg.retry_backoff.as_secs(),
                mech.window_target.as_millis()
            );
            let hr_driver = driver.clone();
            tokio::spawn(async move {
                spdk_csi_driver::hot_rejoin::run_hot_rejoin_orchestrator(hr_driver, hr_cfg).await;
            });
        } else {
            println!("ℹ️ [HOT_REJOIN] Hot-rejoin orchestrator disabled by FLINT_HOT_REJOIN=disabled (redundancy will NOT auto-restore after node loss)");
        }
    }

    // Maintenance roller — controller role (the csi-node roll landmine
    // fix, docs/maintenance-drain-csi-node-roll.md). Inert unless the
    // csi-node DS runs updateStrategy: OnDelete (the chart's
    // maintenance.drainRoll.enabled); with it, a template change (helm
    // upgrade) is rolled node-by-node: drain the node's serving legs
    // (fence), delete the pod, wait for full readmission (barrier), all
    // under leased suppression marks (lease). FLINT_MAINT_DRAIN=disabled
    // to opt out.
    if run_orchestrators {
        let mr_cfg = spdk_csi_driver::maint_roll::MaintRollConfig::from_env();
        if mr_cfg.enabled {
            let mr_driver = driver.clone();
            tokio::spawn(async move {
                spdk_csi_driver::maint_roll::run_maint_roll_orchestrator(mr_driver, mr_cfg).await;
            });
        } else {
            println!("ℹ️ [MAINT] Maintenance roller disabled by FLINT_MAINT_DRAIN=disabled (csi-node rolls fall back to raw DS semantics)");
        }
    }

    // NFS server-pod liveness reconciler — controller role. Closes the
    // contract's recorded open item: a bare server-pod death used to wait
    // for the next client publish or a cutover trigger; stable clients
    // meant an indefinite hang on the hard mount. Recreates an Absent
    // server (pvc-backed volumes only) through the exact publish-side
    // ensure machinery. Default-enabled; FLINT_NFS_RECONCILER=disabled
    // to opt out.
    if run_orchestrators {
        if spdk_csi_driver::rwx_nfs::nfs_reconciler_enabled() {
            let reconciler_client = kube_client.clone();
            let reconciler_node = node_id.clone();
            tokio::spawn(async move {
                spdk_csi_driver::rwx_nfs::run_nfs_server_reconciler(
                    reconciler_client,
                    reconciler_node,
                )
                .await;
            });
        } else {
            println!("ℹ️ [NFS-RECONCILER] NFS server-pod liveness reconciler disabled (FLINT_NFS_RECONCILER=disabled)");
        }
    }

    // Start health server for Kubernetes liveness probes
    tokio::spawn(async move {
        start_health_server().await;
    });

    // Start dashboard backend (if enabled)
    let enable_dashboard = std::env::var("ENABLE_DASHBOARD")
        .unwrap_or("false".to_string())
        .parse()
        .unwrap_or(false);
    
    if enable_dashboard {
        let dashboard_port = std::env::var("DASHBOARD_PORT")
            .unwrap_or("8080".to_string())
            .parse()
            .unwrap_or(8080);
        
        println!("📊 [DASHBOARD] Starting minimal dashboard backend on port {}", dashboard_port);
        tokio::spawn(async move {
            if let Err(e) = start_minimal_dashboard_backend(dashboard_port).await {
                eprintln!("❌ [DASHBOARD] Failed to start: {}", e);
            }
        });
    }

    let endpoint = std::env::var("CSI_ENDPOINT")
        .unwrap_or("unix:///csi/csi.sock".to_string());
    
    // Cleanup any ghost mounts from previous runs (only in node mode)
    if mode == "node" || mode == "all" {
        cleanup_ghost_mounts().await;

        // pnfs-block §4a: install the eui by-id udev rule on the host
        // when the block layout is enabled (the chart mounts
        // /etc/udev/rules.d and sets the env). udevd auto-reloads its
        // rules dirs, so future connects get the link natively; a
        // failure is loud but non-fatal — the stage-time managed link
        // still covers every staged volume.
        if std::env::var("FLINT_PNFS_BLOCK_LAYOUT").as_deref() == Ok("1") {
            // Kernel floor, announced once at startup. Non-fatal: this
            // node still serves file-layout volumes; every block-class
            // NodeStage will refuse individually with the same message.
            if let Err(e) = spdk_csi_driver::pnfs_block_session::kernel_block_layout_support() {
                eprintln!(
                    "🚫 [NODE] pnfs-block DISABLED on this node — {e}. File-layout \
                     volumes are unaffected; block-class stages will be refused"
                );
            }
            match spdk_csi_driver::pnfs_block_session::install_udev_rule() {
                Ok(true) => println!("🔗 [NODE] pnfs-block udev rule installed (§4a)"),
                Ok(false) => println!("🔗 [NODE] pnfs-block udev rule already current"),
                Err(e) => eprintln!(
                    "⚠️  [NODE] could not install the pnfs-block udev rule: {e} — \
                     staged volumes keep their managed by-id links, but device \
                     re-adds while staged will not re-link natively"
                ),
            }
        }
    }
    
    // Start node agent (if in node mode)
    if mode == "node" || mode == "all" {
        let node_agent = Arc::new(NodeAgent::new_with_reserved_devices(
            node_id.clone(),
            spdk_socket_path.clone(),
            driver.clone(),
        ).await);
        
        let node_agent_port = std::env::var("NODE_AGENT_PORT").unwrap_or("9081".to_string());
        println!("🔧 [NODE_AGENT] Starting node agent on port {}", node_agent_port);
        let node_agent_clone = node_agent.clone();
        tokio::spawn(async move {
            if let Err(e) = node_agent_clone.start().await {
                // FATAL, deliberately (2026-07-30). NodeAgent::start only
                // returns Err when one of its five components has died, which
                // leaves the pod partially dead in a way NO probe can see:
                // /healthz is this process's other server and answers OK
                // regardless, and the controller reaches the agent only over
                // the node-agent port. Logging and continuing produced a
                // zombie that served CSI while the controller believed the
                // node unreachable. Exiting hands it to kubelet, which
                // restarts THIS container only — spdk-tgt is a separate
                // native sidecar, so the data path is untouched.
                eprintln!("❌ [NODE_AGENT] FATAL: {e} — exiting so kubelet restarts the container");
                std::process::exit(1);
            }
        });
    }
    
    // Create minimal CSI services. pNFS support is opt-in via the
    // FLINT_PNFS_MDS_ENDPOINT env var: when unset, both services
    // hold None and behave exactly as the SPDK-only driver did
    // before this change. The Arc lets the same handle feed both
    // controller (CreateVolume / DeleteVolume) and node
    // (NodePublishVolume) services.
    // TLS to the MDS (FLINT_PNFS_CONTROL_TLS_DIR, Phase 5): a bad directory
    // refuses to start rather than falling back to plaintext.
    if let Err(e) = spdk_csi_driver::pnfs::control_tls::init_from_env() {
        eprintln!("❌ [pNFS] control TLS refused: {e}");
        return Err(e.into());
    }
    let pnfs_csi: Option<Arc<spdk_csi_driver::pnfs_csi::PnfsShards>> =
        spdk_csi_driver::pnfs_csi::PnfsShards::from_env().map(Arc::new);
    if let Some(p) = &pnfs_csi {
        eprintln!(
            "🔧 [pNFS] enabled — {} MDS shard(s), shard 0 at {}",
            p.count(),
            p.endpoint_of(0)
        );
    } else {
        eprintln!(
            "ℹ️  [pNFS] disabled (neither FLINT_PNFS_MDS_SHARD_ENDPOINTS nor \
             FLINT_PNFS_MDS_ENDPOINT set)"
        );
    }

    let identity_service = MinimalIdentityService::new();
    let controller_service = MinimalControllerService::new(driver.clone(), pnfs_csi);
    let node_service = MinimalNodeService::new(driver.clone());
    
    // Build the router with services
    let mut router = Server::builder()
        .add_service(IdentityServer::new(identity_service));
    
    if mode == "controller" || mode == "all" {
        println!("Starting in Controller mode...");
        router = router.add_service(ControllerServer::new(controller_service));
    }
    
    if mode == "node" || mode == "all" {
        println!("Starting in Node mode...");
        router = router.add_service(NodeServer::new(node_service));
    }
    
    eprintln!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
    eprintln!("✅ [CSI_SERVER] Minimal State SPDK CSI Driver starting");
    eprintln!("   Mode: {}", mode);
    eprintln!("   Endpoint: {}", endpoint);
    eprintln!("   Node ID: {}", node_id);
    eprintln!("   Clone Detection: ENABLED (commit c03bba7)");
    eprintln!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
    
    // Handle different endpoint types
    if endpoint.starts_with("unix://") {
        let socket_path = endpoint.trim_start_matches("unix://");
        
        eprintln!("🔧 [CSI_SERVER] Setting up Unix socket: {}", socket_path);
        
        // Remove existing socket file if it exists
        if std::path::Path::new(socket_path).exists() {
            eprintln!("   Removing existing socket file");
            std::fs::remove_file(socket_path)?;
        }
        
        // Create parent directory if it doesn't exist
        if let Some(parent) = std::path::Path::new(socket_path).parent() {
            eprintln!("   Creating parent directory: {:?}", parent);
            std::fs::create_dir_all(parent)?;
        }
        
        // Use UnixListener for Unix domain socket
        use tokio::net::UnixListener;
        use tokio_stream::wrappers::UnixListenerStream;
        
        eprintln!("   Binding to socket...");
        let listener = UnixListener::bind(socket_path)?;
        let stream = UnixListenerStream::new(listener);
        
        eprintln!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
        eprintln!("✅ [CSI_SERVER] CSI gRPC server listening on: {}", socket_path);
        eprintln!("   Waiting for CSI requests from kubelet...");
        eprintln!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
        
        router.serve_with_incoming(stream).await?;
        
    } else if endpoint.starts_with("tcp://") {
        // Handle tcp:// prefix
        let addr = endpoint.trim_start_matches("tcp://").parse()?;
        println!("Listening on TCP address: {}", addr);
        router.serve(addr).await?;
        
    } else {
        // Assume it's a direct address (e.g., "0.0.0.0:50051")
        let addr = endpoint.parse()?;
        println!("Listening on address: {}", addr);
        router.serve(addr).await?;
    }
    
    Ok(())
}

/// Minimal Identity Service Implementation
struct MinimalIdentityService;

impl MinimalIdentityService {
    fn new() -> Self {
        Self
    }
}

#[tonic::async_trait]
impl spdk_csi_driver::csi::identity_server::Identity for MinimalIdentityService {
    async fn get_plugin_info(
        &self,
        _request: tonic::Request<spdk_csi_driver::csi::GetPluginInfoRequest>,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::GetPluginInfoResponse>, tonic::Status> {
        println!("🔵 [GRPC] Identity.GetPluginInfo called");
        Ok(tonic::Response::new(spdk_csi_driver::csi::GetPluginInfoResponse {
            name: "disk.csi.chert.us".to_string(),
            vendor_version: env!("CARGO_PKG_VERSION").to_string(),
            manifest: std::collections::HashMap::new(),
        }))
    }

    async fn get_plugin_capabilities(
        &self,
        _request: tonic::Request<spdk_csi_driver::csi::GetPluginCapabilitiesRequest>,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::GetPluginCapabilitiesResponse>, tonic::Status> {
        println!("🔵 [GRPC] Identity.GetPluginCapabilities called");
        use spdk_csi_driver::csi::{plugin_capability::service::Type as ServiceType, PluginCapability, plugin_capability::Service};

        let capabilities = vec![
            PluginCapability {
                r#type: Some(spdk_csi_driver::csi::plugin_capability::Type::Service(Service {
                    r#type: ServiceType::ControllerService as i32,
                })),
            },
            // Topology awareness: nodes report their name via NodeGetInfo
            // (TOPOLOGY_NODE_KEY) so external-provisioner passes the
            // WaitForFirstConsumer-selected node as `preferred` on
            // CreateVolume, and single-replica placement lands the lvol on
            // the consuming pod's node. Degrades to max-free when absent.
            PluginCapability {
                r#type: Some(spdk_csi_driver::csi::plugin_capability::Type::Service(Service {
                    r#type: ServiceType::VolumeAccessibilityConstraints as i32,
                })),
            },
        ];

        Ok(tonic::Response::new(spdk_csi_driver::csi::GetPluginCapabilitiesResponse { capabilities }))
    }

    async fn probe(
        &self,
        _request: tonic::Request<spdk_csi_driver::csi::ProbeRequest>,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::ProbeResponse>, tonic::Status> {
        println!("🔵 [GRPC] Identity.Probe called");
        Ok(tonic::Response::new(spdk_csi_driver::csi::ProbeResponse { ready: Some(true) }))
    }
}

/// The Kubernetes/node-agent surface behind the extracted expand core
/// (expand.rs): record-home PV reads, per-leg resize via the node agent,
/// PV events. Everything decision-shaped stays in the core.
struct KubeExpandEnv<'a> {
    driver: &'a SpdkCsiDriver,
    /// The record-home PV — carried so `resize_leg` can stamp the
    /// expansion high-water annotation (`leg_size_guard::APPLIED_SIZE_KEY`)
    /// on each successful grow: PV capacity lags the device after a
    /// partial fan-out, and the stage floor reads max(capacity, applied)
    /// so a lone pre-expand leg never serves under a possibly-grown
    /// device (the DeviceFloor fix; model run ExpandShrinkReal).
    record_home: &'a str,
}

#[async_trait::async_trait]
impl spdk_csi_driver::expand::ExpandEnv for KubeExpandEnv<'_> {
    async fn record_home_state(
        &self,
        record_home: &str,
    ) -> Result<(Option<u64>, Option<spdk_csi_driver::replica_sync::VolumeSyncRecord>), String>
    {
        use k8s_openapi::api::core::v1::PersistentVolume;
        use kube::Api;
        let pvs: Api<PersistentVolume> = Api::all(self.driver.kube_client.clone());
        let record_pv = pvs.get(record_home).await.map_err(|e| e.to_string())?;
        let current_bytes = record_pv
            .spec
            .as_ref()
            .and_then(|s| s.capacity.as_ref())
            .and_then(|c| c.get("storage"))
            .and_then(|q| SpdkCsiDriver::parse_quantity(&q.0).ok());
        // A replicated volume that was never staged has no annotation yet;
        // it reads as the initial record its first transition writes, as
        // for every other reader. Refusing it left an expand before first
        // use retrying until a pod staged the volume (csi-sanity r3).
        let record = spdk_csi_driver::replica_sync::record_or_initial(&record_pv)
            .map_err(|e| format!("replica list unreadable: {e}"))?;
        Ok((current_bytes, record))
    }

    async fn resize_leg(
        &self,
        node: &str,
        lvol_uuid: &str,
        new_size_bytes: u64,
    ) -> Result<(), String> {
        let payload = serde_json::json!({
            "lvol_uuid": lvol_uuid,
            "new_size_bytes": new_size_bytes
        });
        self.driver
            .call_node_agent(node, "/api/volumes/resize_lvol", &payload)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())?;
        // The grow LANDED: record it durably before anything else can
        // observe the grown leg.  A failed stamp is loud but non-fatal —
        // the annotation is a belt over the PV-capacity floor, and the
        // next successful fan-out attempt re-stamps it.
        use k8s_openapi::api::core::v1::PersistentVolume;
        use kube::Api;
        let pvs: Api<PersistentVolume> = Api::all(self.driver.kube_client.clone());
        let prev = match pvs.get(self.record_home).await {
            Ok(pv) => pv
                .metadata
                .annotations
                .as_ref()
                .and_then(|a| a.get(spdk_csi_driver::leg_size_guard::APPLIED_SIZE_KEY))
                .cloned(),
            Err(e) => {
                println!(
                    "⚠️ [CONTROLLER] applied-size read failed for {} ({}); stamping fresh",
                    self.record_home, e
                );
                None
            }
        };
        let value = spdk_csi_driver::leg_size_guard::encode_applied(
            prev.as_deref(),
            new_size_bytes,
            lvol_uuid,
        );
        self.driver
            .set_pv_annotation(
                self.record_home,
                spdk_csi_driver::leg_size_guard::APPLIED_SIZE_KEY,
                Some(&value),
            )
            .await;
        Ok(())
    }

    async fn emit(&self, record_home: &str, type_: &str, reason: &str, msg: &str) {
        spdk_csi_driver::replica_sync::emit_pv_event(
            &self.driver.kube_client,
            "flint-controller",
            record_home,
            type_,
            reason,
            msg,
        )
        .await;
    }
}

/// A clone [`MinimalControllerService::clone_or_adopt`] made or adopted.
/// `size_bytes` is `None` when the node agent did not report one.
struct ClonedLvol {
    uuid: String,
    lvs_name: String,
    size_bytes: Option<u64>,
}

/// The parameters a create from a source is joined on: the source, size,
/// replica count and autoRebuild.
type SourceFlightParams = (String, u64, u32, Option<String>);

/// A create from a source's outcome, as its flight keeps it for every caller.
type SourceFlightResult = Result<spdk_csi_driver::csi::CreateVolumeResponse, tonic::Status>;

/// Minimal Controller Service Implementation
#[derive(Clone)]
struct MinimalControllerService {
    driver: Arc<SpdkCsiDriver>,
    /// pNFS MDS shard set. `Some` only when
    /// `FLINT_PNFS_MDS_SHARD_ENDPOINTS` (or the legacy
    /// `FLINT_PNFS_MDS_ENDPOINT`) is set at startup; `None` otherwise.
    /// The SPDK code paths never read this field — it is consulted
    /// exclusively by the `parameters.layout: pnfs` branch in
    /// `create_volume` (and the corresponding paths in
    /// `delete_volume`). Keeps SPDK behaviour byte-identical when
    /// pNFS is not configured.
    pnfs_csi: Option<Arc<spdk_csi_driver::pnfs_csi::PnfsShards>>,
    /// One detached create per volume name for a volume made from a snapshot
    /// or another volume ([`Self::create_from_source_once`]).
    source_flights:
        spdk_csi_driver::single_flight::SingleFlight<SourceFlightParams, SourceFlightResult>,
}

impl MinimalControllerService {
    fn new(
        driver: Arc<SpdkCsiDriver>,
        pnfs_csi: Option<Arc<spdk_csi_driver::pnfs_csi::PnfsShards>>,
    ) -> Self {
        Self { driver, pnfs_csi, source_flights: Default::default() }
    }

    /// Clone `snapshot_ref` on `node_name` as `clone_name`. An lvol of that
    /// name already there is this create's own, made by an earlier attempt
    /// that was cut off (the controller restarted mid-create): it is adopted.
    /// Retrying the clone would fail "File exists" on every attempt, and the
    /// orphan sweep never reaps an unbound PVC's lvols, so the claim would
    /// stay Pending for good.
    async fn clone_or_adopt(
        &self,
        node_name: &str,
        snapshot_ref: &str,
        clone_name: &str,
    ) -> Result<ClonedLvol, tonic::Status> {
        let payload = serde_json::json!({
            "snapshot_uuid": snapshot_ref,
            "clone_name": clone_name
        });
        match self.driver.call_node_agent(node_name, "/api/snapshots/clone", &payload).await {
            Ok(response) => {
                let uuid = response["clone_uuid"]
                    .as_str()
                    .ok_or_else(|| tonic::Status::internal("No clone UUID in response"))?
                    .to_string();
                // The node agent reads the lvstore from the snapshot's info.
                let lvs_name = response["lvs_name"]
                    .as_str()
                    .ok_or_else(|| {
                        tonic::Status::internal(format!(
                            "No lvs_name in clone response. Clone UUID: {}. This should not \
                             happen - the snapshot service should populate lvs_name",
                            uuid
                        ))
                    })?
                    .to_string();
                let size_bytes = response["size_bytes"].as_i64().map(|b| b.max(0) as u64);
                Ok(ClonedLvol { uuid, lvs_name, size_bytes })
            }
            Err(e) if e.to_string().contains("File exists") => {
                match self.driver.find_lvol_by_name(node_name, clone_name).await {
                    Ok(Some(found)) => {
                        println!(
                            "♻️  [CONTROLLER] {} on {} was made by an earlier attempt of this \
                             create: adopting it ({})",
                            clone_name, node_name, found.uuid
                        );
                        Ok(ClonedLvol {
                            uuid: found.uuid,
                            lvs_name: found.lvs_name,
                            size_bytes: Some(found.size_bytes),
                        })
                    }
                    Ok(None) => Err(tonic::Status::unavailable(format!(
                        "cloning to {} on {} found the name taken, and no lvstore there holds \
                         it now; retry",
                        clone_name, node_name
                    ))),
                    Err(e) => Err(tonic::Status::unavailable(format!(
                        "{} exists on {} but could not be read back: {}",
                        clone_name, node_name, e
                    ))),
                }
            }
            Err(e) => Err(tonic::Status::internal(format!("Failed to clone snapshot: {}", e))),
        }
    }

    /// Create a volume from a snapshot or another volume as one detached
    /// flight per volume name, as a plain create runs (`create_volume_once`).
    /// The provisioner's deadline then cancels the RPC, not the create, and
    /// its retry joins the flight. Before 2026-12-10 the deadline dropped the
    /// create between steps, and the retry met the half-made volume.
    async fn create_from_source_once(
        &self,
        volume_id: &str,
        source: spdk_csi_driver::csi::volume_content_source::Type,
        size_bytes: u64,
        replica_count: u32,
        auto_rebuild: Option<String>,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::CreateVolumeResponse>, tonic::Status> {
        use spdk_csi_driver::csi::volume_content_source::Type;
        use spdk_csi_driver::single_flight::Joined;
        let source_key = match &source {
            Type::Snapshot(s) => format!("snapshot {}", s.snapshot_id),
            Type::Volume(v) => format!("volume {}", v.volume_id),
        };
        let params = (source_key, size_bytes, replica_count, auto_rebuild.clone());
        let svc = self.clone();
        let vid = volume_id.to_string();
        let work = move || async move {
            let resp = match source {
                Type::Snapshot(s) => {
                    svc.create_volume_from_snapshot(
                        &vid,
                        &s.snapshot_id,
                        size_bytes,
                        replica_count,
                        auto_rebuild.as_deref(),
                    )
                    .await
                }
                Type::Volume(v) => {
                    svc.create_volume_from_volume(
                        &vid,
                        &v.volume_id,
                        size_bytes,
                        replica_count,
                        auto_rebuild.as_deref(),
                    )
                    .await
                }
            };
            resp.map(tonic::Response::into_inner)
        };
        match self.source_flights.run(volume_id, params, work).await {
            Joined::Done(result) => result.map(tonic::Response::new),
            Joined::ParamsDiffer => Err(tonic::Status::already_exists(format!(
                "a create of {} from a different source, size, replica count or autoRebuild \
                 is already running",
                volume_id
            ))),
            Joined::Lost => Err(tonic::Status::internal(format!(
                "the create task for {} ended without a result",
                volume_id
            ))),
        }
    }

    /// Create volume from snapshot by cloning the snapshot
    /// `replica_count` is the StorageClass's `numReplicas`: leg 0 is the
    /// clone, every further leg an empty placeholder seeded STALE that the
    /// catch-up full-builds from the clone (`snapshot::restore`). Until
    /// 2026-10-27 a restore was single-replica whatever the class said.
    async fn create_volume_from_snapshot(
        &self,
        volume_id: &str,
        snapshot_id: &str,
        size_bytes: u64,
        replica_count: u32,
        auto_rebuild: Option<&str>,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::CreateVolumeResponse>, tonic::Status> {
        eprintln!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
        eprintln!("🔄 [SNAPSHOT_RESTORE] ⚠️  ENTRY POINT - Creating volume from snapshot");
        eprintln!("   Volume ID: {}", volume_id);
        eprintln!("   Snapshot ID: {}", snapshot_id);
        eprintln!("   Size: {} bytes", size_bytes);
        eprintln!("   This log proves the NEW CODE is running!");
        eprintln!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");

        // Step 1: Locate a copy of the snapshot and the node to clone on.
        //
        // Multi-replica snapshots (incremental-rebuild §11, phase 5b) use
        // the snapshot NAME as the CSI id — there is one copy per replica,
        // so the source is picked by VERIFIED presence (listing the
        // replica's lvols), preferring an in-sync replica off the consumer
        // node, and the clone references the copy by its lvs/name alias.
        // Single-replica handles are ALSO names since the handle fix (only
        // pre-fix handles are SPDK uuids); a name that resolves to no
        // replica set is looked up by name per node, uuids by the legacy
        // get_info scan.
        let mut multi_source: Option<(spdk_csi_driver::minimal_models::ReplicaInfo, String)> =
            None;
        if let Some((src_volume, _)) =
            spdk_csi_driver::replica_sync::parse_user_snapshot_id(snapshot_id)
        {
            if let Ok(Some(replicas)) = self.driver.get_replicas_from_pv(src_volume).await {
                let record = spdk_csi_driver::replica_sync::update_sync_record(
                    &self.driver.kube_client,
                    src_volume,
                    |_| {},
                )
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| {
                    spdk_csi_driver::replica_sync::VolumeSyncRecord::initial(&replicas)
                });
                let consumer = self.driver.get_attached_node(src_volume).await;
                let src = spdk_csi_driver::snapshot::multi_replica::pick_snapshot_source(
                    self.driver.as_ref(),
                    snapshot_id,
                    &replicas,
                    &record,
                    consumer.as_deref(),
                )
                .await
                .ok_or_else(|| {
                    tonic::Status::not_found(format!(
                        "No replica holds a verified copy of snapshot {}",
                        snapshot_id
                    ))
                })?;
                println!(
                    "✅ [CONTROLLER] Snapshot copy verified on replica node: {}",
                    src.node_name
                );
                let snapshot_ref = format!("{}/{}", src.lvs_name, snapshot_id);
                multi_source = Some((src, snapshot_ref));
            }
        }

        let (node_name, snapshot_ref) = match &multi_source {
            Some((src, snapshot_ref)) => (src.node_name.clone(), snapshot_ref.clone()),
            None => {
                let nodes = self.driver.get_all_nodes().await
                    .map_err(|e| tonic::Status::internal(format!("Failed to list nodes: {}", e)))?;

                let name_shaped =
                    spdk_csi_driver::replica_sync::parse_user_snapshot_id(snapshot_id).is_some();
                let mut located: Option<(String, String)> = None;

                for node in &nodes {
                    if name_shaped {
                        // Single-replica name handle: SPDK bdev addressing
                        // doesn't resolve a bare lvol name, so list the
                        // node's snapshots and clone by the copy's uuid.
                        let listed = match self
                            .driver
                            .get_node_agent(node, "/api/snapshots/list")
                            .await
                        {
                            Ok(resp) => resp["snapshots"].as_array().cloned().unwrap_or_default(),
                            Err(_) => continue,
                        };
                        if let Some(uuid) = listed.iter().find_map(|snap| {
                            (snap["snapshot_name"].as_str() == Some(snapshot_id))
                                .then(|| snap["snapshot_uuid"].as_str().unwrap_or("").to_string())
                        }) {
                            println!("✅ [CONTROLLER] Found snapshot {} on node {} (uuid {})",
                                     snapshot_id, node, uuid);
                            located = Some((node.clone(), uuid));
                            break;
                        }
                    } else {
                        // Legacy uuid handle (pre-fix single-replica VSCs).
                        let payload = serde_json::json!({
                            "snapshot_uuid": snapshot_id
                        });
                        match self.driver.call_node_agent(node, "/api/snapshots/get_info", &payload).await {
                            Ok(_) => {
                                println!("✅ [CONTROLLER] Found snapshot on node: {}", node);
                                located = Some((node.clone(), snapshot_id.to_string()));
                                break;
                            }
                            Err(_) => continue,
                        }
                    }
                }

                located
                    .ok_or_else(|| tonic::Status::not_found(format!("Snapshot {} not found", snapshot_id)))?
            }
        };

        // Step 2: Clone the snapshot to create a new writable volume. With
        // more than one replica the clone is leg 0 and carries a leg's name
        // (`vol_<vol>_replica_0`): the orphan sweep, the per-replica NQNs
        // and the hot-rejoin head names all key on that shape.
        let clone_name = if replica_count > 1 {
            spdk_csi_driver::identity::replica_lvol_name(
                &spdk_csi_driver::identity::StorageId::of_handle(volume_id),
                0,
            )
        } else {
            spdk_csi_driver::identity::lvol_name(volume_id)
        };

        let cloned = self
            .clone_or_adopt(&node_name, &snapshot_ref, &clone_name)
            .await?;
        let (clone_uuid, lvs_name) = (cloned.uuid, cloned.lvs_name);
        let actual_size = cloned.size_bytes.map_or(size_bytes as i64, |b| b as i64);

        println!("✅ [CONTROLLER] Volume {} created from snapshot (clone UUID: {}, lvs: {})",
                 volume_id, clone_uuid, lvs_name);
        
        // Step 3: the leg list. Leg 0 is the clone; a class with numReplicas
        // N > 1 gets N-1 empty placeholder legs on other nodes, seeded STALE,
        // which the catch-up full-builds from the clone after cutting the
        // volume's first epoch on it (incremental-rebuild §11: "a
        // single-replica clone plus phase-5 full builds for the remaining
        // replicas").
        use spdk_csi_driver::snapshot::restore;
        let actual_size_u64 = actual_size.max(0) as u64;
        let node_uid = self.driver.get_node_uid(&node_name).await.unwrap_or_default();
        let source_pci = self
            .driver
            .get_initialized_disks_from_node(&node_name)
            .await
            .ok()
            .and_then(|disks| {
                disks
                    .into_iter()
                    .find(|d| d.lvs_name.as_deref() == Some(lvs_name.as_str()))
                    .map(|d| d.pci_address)
            })
            .unwrap_or_default();
        let mut replicas = vec![spdk_csi_driver::minimal_models::ReplicaInfo {
            node_name: node_name.clone(),
            node_uid,
            disk_pci_address: source_pci,
            lvol_uuid: clone_uuid.clone(),
            lvol_name: clone_name.clone(),
            lvs_name: lvs_name.clone(),
            nqn: None,
            target_ip: None,
            target_port: None,
            health: "online".to_string(),
        }];

        if replica_count > 1 {
            let mut candidates: Vec<restore::LegCandidate> = Vec::new();
            let nodes = self.driver.get_all_nodes().await.map_err(|e| {
                tonic::Status::internal(format!("Failed to list nodes for the extra legs: {}", e))
            })?;
            for node in nodes {
                if node == node_name {
                    continue;
                }
                match self.driver.get_initialized_disks_from_node(&node).await {
                    Ok(disks) => {
                        if let Some(disk) = disks
                            .iter()
                            .filter(|d| d.free_space >= actual_size_u64 && d.lvs_name.is_some())
                            .max_by_key(|d| d.free_space)
                        {
                            candidates.push(restore::LegCandidate {
                                node: node.clone(),
                                free_space: disk.free_space,
                                lvs_name: disk.lvs_name.clone().unwrap_or_default(),
                                pci_address: disk.pci_address.clone(),
                            });
                        }
                    }
                    Err(e) => println!(
                        "⚠️  [SNAPSHOT_RESTORE] Skipping node {} for the extra legs: {}",
                        node, e
                    ),
                }
            }
            let picked = match restore::pick_extra_leg_nodes(
                &node_name,
                &candidates,
                (replica_count - 1) as usize,
            ) {
                Ok(picked) => picked,
                Err(reason) => {
                    // The class promised N copies; deliver none rather than
                    // one. Unwind the clone so the provisioner's retry
                    // starts clean.
                    let _ = self.driver.delete_lvol(&node_name, &clone_uuid).await;
                    return Err(tonic::Status::resource_exhausted(format!(
                        "Cannot restore {} with {} replicas: {}",
                        volume_id, replica_count, reason
                    )));
                }
            };
            let storage_id = spdk_csi_driver::identity::StorageId::of_handle(volume_id);
            for (offset, leg) in picked.iter().enumerate() {
                let index = offset + 1;
                let replica_volume_id =
                    spdk_csi_driver::identity::replica_volume_id(&storage_id, index);
                // Thin: the full build recreates the head empty and thin
                // anyway (`revert_head_to_empty`); this only reserves the
                // identity and the lvstore's bookkeeping.
                match self
                    .driver
                    .create_lvol(&leg.node, &leg.lvs_name, &replica_volume_id, actual_size_u64, true)
                    .await
                {
                    Ok(uuid) => {
                        self.driver.capacity_cache.invalidate(&leg.node).await;
                        let uid = self.driver.get_node_uid(&leg.node).await.unwrap_or_default();
                        replicas.push(spdk_csi_driver::minimal_models::ReplicaInfo {
                            node_name: leg.node.clone(),
                            node_uid: uid,
                            disk_pci_address: leg.pci_address.clone(),
                            lvol_uuid: uuid,
                            lvol_name: spdk_csi_driver::identity::lvol_name(&replica_volume_id),
                            lvs_name: leg.lvs_name.clone(),
                            nqn: None,
                            target_ip: None,
                            target_port: None,
                            health: "online".to_string(),
                        });
                    }
                    Err(e) => {
                        for made in &replicas {
                            let _ = self.driver.delete_lvol(&made.node_name, &made.lvol_uuid).await;
                        }
                        return Err(tonic::Status::internal(format!(
                            "Placeholder leg {} of {} on {} failed: {}",
                            index, volume_id, leg.node, e
                        )));
                    }
                }
            }
            // Seed the record: the clone in_sync, the placeholders stale.
            // Best effort — the PV may not exist yet — which is why the
            // seeded-stale list ALSO rides in volumeAttributes below.
            let record = restore::seed_record_for_restore(
                &replicas,
                &spdk_csi_driver::replica_sync::now_rfc3339(),
            );
            if let Err(e) = self.driver.seed_replica_record(volume_id, &replicas, &record).await {
                println!(
                    "⚠️  [SNAPSHOT_RESTORE] Sync record not seeded on the PV yet ({}); the \
                     seeded-stale attribute keeps the placeholders stale",
                    e
                );
            }
            println!(
                "✅ [SNAPSHOT_RESTORE] {} extra leg(s) placed for {}: {}; full builds from the clone \
                 follow",
                replicas.len() - 1,
                volume_id,
                replicas
                    .iter()
                    .skip(1)
                    .map(|r| r.node_name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }

        let volume_context =
            restore::restore_volume_context(snapshot_id, actual_size_u64, &replicas, auto_rebuild)
                .map_err(|e| {
                    tonic::Status::internal(format!("Failed to serialize the replica list: {}", e))
                })?;
        println!(
            "📝 [SNAPSHOT_RESTORE] Volume context: replica-count {}, nodes {}, size {}",
            replicas.len(),
            volume_context
                .get("nfs.chert.us/replica-nodes")
                .map(String::as_str)
                .unwrap_or("-"),
            volume_context.get("size").map(String::as_str).unwrap_or("-")
        );

        // Step 4: Return volume with content_source and metadata populated
        let content_source = spdk_csi_driver::csi::VolumeContentSource {
            r#type: Some(spdk_csi_driver::csi::volume_content_source::Type::Snapshot(
                spdk_csi_driver::csi::volume_content_source::SnapshotSource {
                    snapshot_id: snapshot_id.to_string(),
                }
            )),
        };

        let response = spdk_csi_driver::csi::CreateVolumeResponse {
            volume: Some(spdk_csi_driver::csi::Volume {
                volume_id: volume_id.to_string(),
                capacity_bytes: actual_size,
                volume_context,  // Now includes metadata!
                content_source: Some(content_source),
                accessible_topology: vec![],
            }),
        };
        
        println!("🎉 [CONTROLLER] Volume from snapshot created successfully");
        Ok(tonic::Response::new(response))
    }

    /// Create volume from existing volume (PVC clone)
    /// PVC clone of a replicated volume (csi-sanity r3; it was refused with
    /// FAILED_PRECONDITION, which named this flow as the way round): a
    /// snapshot of the source cut on every in-sync replica (the
    /// user-snapshot path, under the source's claim), a restore from it at
    /// the class's replica count, then the snapshot's delete. The copy the
    /// restore cloned from has two children (the source's head and the
    /// clone), so SPDK keeps it while the clone lives: the delete tombstones
    /// it in the source's record and catch-up removes it once it is free, as
    /// after a user's restore. Every other copy goes at once.
    async fn clone_replicated_volume(
        &self,
        volume_id: &str,
        source_volume_id: &str,
        size_bytes: u64,
        replica_count: u32,
        auto_rebuild: Option<&str>,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::CreateVolumeResponse>, tonic::Status> {
        use spdk_csi_driver::snapshot::SnapshotController;
        let snapshots = SnapshotController::new(self.driver.clone());
        // Named for the NEW volume, so a provisioner retry converges on the
        // same copies (the cut adopts an existing copy by name).
        let cut = snapshots
            .create_snapshot(tonic::Request::new(spdk_csi_driver::csi::CreateSnapshotRequest {
                source_volume_id: source_volume_id.to_string(),
                name: spdk_csi_driver::identity::clone_snapshot_request_name(volume_id),
                ..Default::default()
            }))
            .await?;
        let snapshot_id = cut
            .get_ref()
            .snapshot
            .as_ref()
            .map(|s| s.snapshot_id.clone())
            .ok_or_else(|| tonic::Status::internal("snapshot cut for the clone returned no id"))?;
        println!(
            "📸 [PVC_CLONE] {} from replicated {}: snapshot {} cut, restoring with {} replica(s)",
            volume_id, source_volume_id, snapshot_id, replica_count
        );

        let mut resp = self
            .create_volume_from_snapshot(
                volume_id,
                &snapshot_id,
                size_bytes,
                replica_count,
                auto_rebuild,
            )
            .await?;

        if let Err(e) = snapshots
            .delete_snapshot(tonic::Request::new(spdk_csi_driver::csi::DeleteSnapshotRequest {
                snapshot_id: snapshot_id.clone(),
                ..Default::default()
            }))
            .await
        {
            // The clone exists; its source snapshot outliving it is a leak
            // to report, not a reason to fail the clone.
            println!(
                "⚠️ [PVC_CLONE] snapshot {} of {} not deleted after the clone (non-fatal): {}",
                snapshot_id, source_volume_id, e
            );
        }

        if let Some(vol) = resp.get_mut().volume.as_mut() {
            vol.content_source = Some(spdk_csi_driver::csi::VolumeContentSource {
                r#type: Some(spdk_csi_driver::csi::volume_content_source::Type::Volume(
                    spdk_csi_driver::csi::volume_content_source::VolumeSource {
                        volume_id: source_volume_id.to_string(),
                    },
                )),
            });
            vol.volume_context.insert(
                "disk.chert.us/source-volume".to_string(),
                source_volume_id.to_string(),
            );
        }
        Ok(resp)
    }

    async fn create_volume_from_volume(
        &self,
        volume_id: &str,
        source_volume_id: &str,
        size_bytes: u64,
        replica_count: u32,
        auto_rebuild: Option<&str>,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::CreateVolumeResponse>, tonic::Status> {
        eprintln!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
        eprintln!("🔄 [PVC_CLONE] ⚠️  ENTRY POINT - Creating volume as PVC clone");
        eprintln!("   New Volume ID: {}", volume_id);
        eprintln!("   Source Volume ID: {}", source_volume_id);
        eprintln!("   Size: {} bytes", size_bytes);
        eprintln!("   This log proves the NEW CODE is running!");
        eprintln!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");

        // Step 1: Get source volume metadata to find which node it's on
        // Query Kubernetes API for the source PV
        use kube::Api;
        use k8s_openapi::api::core::v1::PersistentVolume;
        
        let pv_api: Api<PersistentVolume> = Api::all(self.driver.kube_client.clone());
        
        // Find the source PV (volume_id is already in format "pvc-xxxxx")
        let source_pv = pv_api.get(source_volume_id)
            .await
            .map_err(|e| tonic::Status::not_found(format!("Source volume not found: {}", e)))?;
        
        let volume_attributes = source_pv.spec
            .as_ref()
            .and_then(|spec| spec.csi.as_ref())
            .and_then(|csi| csi.volume_attributes.as_ref())
            .ok_or_else(|| tonic::Status::internal("Source volume missing CSI volume attributes"))?;

        // Reject pNFS source volumes with FAILED_PRECONDITION (final,
        // non-retryable). PVC-to-PVC clone uses an internal SPDK snapshot
        // of the source; pNFS volumes have no snapshot path, so without
        // this guard the clone falls through to the SPDK metadata
        // extraction below and fails with `Status::internal("Source volume
        // missing node metadata")` — which external-provisioner classifies
        // as transient and retries indefinitely.
        if spdk_csi_driver::snapshot::snapshot_csi::is_pnfs_volume_attrs(volume_attributes) {
            return Err(tonic::Status::failed_precondition(
                "PVC clone source is a pNFS volume; cloning pNFS volumes is not \
                 supported. Use a non-pNFS StorageClass for clonable volumes, \
                 or enable SPDK on this cluster",
            ));
        }

        // A replicated source carries a replica list, not the single-replica
        // node/lvol attributes this path clones from: it clones through a
        // snapshot and a restore instead.
        if spdk_csi_driver::replica_sync::raw_replicas_json(&source_pv).is_some() {
            return self
                .clone_replicated_volume(
                    volume_id,
                    source_volume_id,
                    size_bytes,
                    replica_count,
                    auto_rebuild,
                )
                .await;
        }

        let source_node = volume_attributes.get("disk.chert.us/node-name")
            .ok_or_else(|| tonic::Status::internal("Source volume missing node metadata"))?
            .clone();
        
        let source_lvol_uuid = volume_attributes.get("disk.chert.us/lvol-uuid")
            .ok_or_else(|| tonic::Status::internal("Source volume missing lvol-uuid"))?
            .clone();

        println!("✅ [CONTROLLER] Found source volume on node: {}, lvol: {}", source_node, source_lvol_uuid);

        // Step 2: Create a temporary snapshot of the source volume
        // NOTE: SPDK bdev_lvol_clone requires a snapshot, can't clone regular lvol directly
        // We create a temp snapshot, clone it, then delete the temp snapshot
        let snapshot_name = spdk_csi_driver::identity::temp_clone_snapshot_name(volume_id);
        
        eprintln!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
        eprintln!("📸 [PVC_CLONE] Creating temporary snapshot for cloning");
        eprintln!("   Source lvol: {}", source_lvol_uuid);
        eprintln!("   Temp snapshot name: {}", snapshot_name);
        eprintln!("   (Will be deleted after clone succeeds)");
        eprintln!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
        
        let snapshot_payload = serde_json::json!({
            "lvol_name": source_lvol_uuid,  // API expects lvol_name (can be UUID or name)
            "snapshot_name": snapshot_name
        });
        
        // The snapshot is named for the NEW volume: one already there was cut
        // by an earlier attempt of this create, and is adopted (see
        // `clone_or_adopt`).
        let snapshot_uuid = match self
            .driver
            .call_node_agent(&source_node, "/api/snapshots/create", &snapshot_payload)
            .await
        {
            Ok(snapshot_response) => snapshot_response["snapshot_uuid"]
                .as_str()
                .ok_or_else(|| tonic::Status::internal("No snapshot UUID in response"))?
                .to_string(),
            Err(e) if e.to_string().contains("File exists") => {
                match self.driver.find_lvol_by_name(&source_node, &snapshot_name).await {
                    Ok(Some(found)) => {
                        println!(
                            "♻️  [CONTROLLER] Temporary snapshot {} was cut by an earlier attempt \
                             of this clone: adopting it ({})",
                            snapshot_name, found.uuid
                        );
                        found.uuid
                    }
                    Ok(None) => {
                        return Err(tonic::Status::unavailable(format!(
                            "temporary snapshot {} on {} found the name taken, and no lvstore \
                             there holds it now; retry",
                            snapshot_name, source_node
                        )))
                    }
                    Err(e) => {
                        return Err(tonic::Status::unavailable(format!(
                            "temporary snapshot {} exists on {} but could not be read back: {}",
                            snapshot_name, source_node, e
                        )))
                    }
                }
            }
            Err(e) => {
                return Err(tonic::Status::internal(format!(
                    "Failed to create temporary snapshot for PVC clone: {}",
                    e
                )))
            }
        };

        println!("✅ [CONTROLLER] Temporary snapshot created: {}", snapshot_uuid);

        // Step 3: Clone the snapshot to create the new volume
        let clone_name = spdk_csi_driver::identity::lvol_name(volume_id);
        let cloned = self
            .clone_or_adopt(&source_node, &snapshot_uuid, &clone_name)
            .await?;
        let (clone_uuid, lvs_name) = (cloned.uuid, cloned.lvs_name);

        println!("✅ [CONTROLLER] Volume {} cloned from {} (clone UUID: {})", volume_id, source_volume_id, clone_uuid);

        // Step 3.5: Delete temporary snapshot (cleanup)
        // The clone is now independent, we don't need the temp snapshot anymore
        println!("🧹 [CONTROLLER] Cleaning up temporary snapshot: {}", snapshot_uuid);
        
        let delete_payload = serde_json::json!({
            "snapshot_uuid": snapshot_uuid
        });
        
        match self.driver.call_node_agent(&source_node, "/api/snapshots/delete", &delete_payload).await {
            Ok(_) => {
                println!("✅ [CONTROLLER] Temporary snapshot deleted successfully");
            }
            Err(e) => {
                // Log but don't fail - clone succeeded, snapshot cleanup is nice-to-have
                println!("⚠️ [CONTROLLER] Failed to delete temporary snapshot (non-fatal): {}", e);
                println!("   Snapshot {} may need manual cleanup", snapshot_uuid);
            }
        }

        // Step 4: Build volume_context with metadata
        let mut volume_context = std::collections::HashMap::new();
        
        volume_context.insert("disk.chert.us/replica-count".to_string(), "1".to_string());
        volume_context.insert("disk.chert.us/node-name".to_string(), source_node.clone());
        volume_context.insert("disk.chert.us/lvol-uuid".to_string(), clone_uuid.clone());
        volume_context.insert("disk.chert.us/lvs-name".to_string(), lvs_name.clone());
        
        // CRITICAL: Mark filesystem as initialized (clone has filesystem from source PVC)
        // Without this, node can't distinguish SPDK block reuse from real filesystem
        volume_context.insert("disk.chert.us/filesystem-initialized".to_string(), "true".to_string());
        volume_context.insert("disk.chert.us/source-volume".to_string(), source_volume_id.to_string());
        
        // Add NFS replica-nodes attribute (needed for ROX volumes from PVC clones)
        // Since PVC clones are always single replica, this is just the node where the clone was created
        volume_context.insert(
            "nfs.chert.us/replica-nodes".to_string(),
            source_node.clone(),
        );
        
        eprintln!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
        eprintln!("📝 [PVC_CLONE] Volume context populated:");
        eprintln!("   replica-count: {}", volume_context.get("disk.chert.us/replica-count").unwrap_or(&"MISSING".to_string()));
        eprintln!("   node-name: {}", volume_context.get("disk.chert.us/node-name").unwrap_or(&"MISSING".to_string()));
        eprintln!("   lvol-uuid: {}", volume_context.get("disk.chert.us/lvol-uuid").unwrap_or(&"MISSING".to_string()));
        eprintln!("   lvs-name: {}", volume_context.get("disk.chert.us/lvs-name").unwrap_or(&"MISSING".to_string()));
        eprintln!("   filesystem-initialized: {}", volume_context.get("disk.chert.us/filesystem-initialized").unwrap_or(&"MISSING".to_string()));
        eprintln!("   source-volume: {}", volume_context.get("disk.chert.us/source-volume").unwrap_or(&"MISSING".to_string()));
        eprintln!("   ⚠️  nfs.chert.us/replica-nodes: {}", volume_context.get("nfs.chert.us/replica-nodes").unwrap_or(&"🔴 MISSING - THIS IS THE BUG!".to_string()));
        eprintln!("   Total attributes: {}", volume_context.len());
        eprintln!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");

        // Step 5: Return volume with content_source and metadata
        let content_source = spdk_csi_driver::csi::VolumeContentSource {
            r#type: Some(spdk_csi_driver::csi::volume_content_source::Type::Volume(
                spdk_csi_driver::csi::volume_content_source::VolumeSource {
                    volume_id: source_volume_id.to_string(),
                }
            )),
        };

        let actual_size = size_bytes as i64;
        
        let response = spdk_csi_driver::csi::CreateVolumeResponse {
            volume: Some(spdk_csi_driver::csi::Volume {
                volume_id: volume_id.to_string(),
                capacity_bytes: actual_size,
                volume_context,
                content_source: Some(content_source),
                accessible_topology: vec![],
            }),
        };

        println!("🎉 [CONTROLLER] PVC clone created successfully");
        Ok(tonic::Response::new(response))
    }

    // ── v1.21.0 volume expansion (docs/volume-expansion-status-2026-07.md) ──

    /// Block-side expand: grow every replica lvol. The SPDK
    /// lvol→NVMe-oF→bdev_nvme→raid resize chain then propagates on its own
    /// (`raid1_resize` is event-driven; there is no raid-resize RPC and none
    /// is needed — doc §2.1), and the kernel-exposure device is verified
    /// grown by NodeExpandVolume's device-size guard before any fs resize.
    /// The replicated core lives in expand.rs (extracted for the F56 sim
    /// tier); this impl and KubeExpandEnv own only the Kubernetes/
    /// node-agent surface plus the legacy single-replica arm.
    ///
    /// `handle` is the volumeHandle whose PV carries the replica identity
    /// list (user handle for RWO, backing handle for RWX); `record_home` is
    /// the storage id whose PV holds the sync record and authoritative
    /// capacity (== `handle` for RWO, the parent user PV for RWX). The
    /// caller holds the volume claim.
    async fn expand_block_core(
        &self,
        handle: &str,
        record_home: &str,
        new_size_bytes: u64,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::ControllerExpandVolumeResponse>, tonic::Status>
    {
        let replicas = match self.driver.get_replicas_from_pv(handle).await {
            Ok(r) => r,
            Err(e) => {
                return Err(tonic::Status::failed_precondition(format!(
                    "Volume {} metadata not found: {}",
                    handle, e
                )))
            }
        };

        let Some(replicas) = replicas else {
            // Legacy single-replica volume (no replicas attribute): the
            // pre-v1.21 path, behavior-identical.
            let volume_info = self.driver.get_volume_info(handle).await.map_err(|e| {
                tonic::Status::failed_precondition(format!(
                    "Volume {} metadata not found: {}",
                    handle, e
                ))
            })?;

            println!("✅ [CONTROLLER] Found volume on node: {}", volume_info.node_name);

            // Check if new size is larger than current size
            if new_size_bytes <= volume_info.size_bytes {
                println!(
                    "ℹ️ [CONTROLLER] New size {} <= current size {}, no expansion needed",
                    new_size_bytes, volume_info.size_bytes
                );
                // Return current size - CSI spec says this is OK
                return Ok(tonic::Response::new(
                    spdk_csi_driver::csi::ControllerExpandVolumeResponse {
                        capacity_bytes: volume_info.size_bytes as i64,
                        node_expansion_required: false,
                    },
                ));
            }

            let payload = serde_json::json!({
                "lvol_uuid": volume_info.lvol_uuid,
                "new_size_bytes": new_size_bytes
            });
            self.driver
                .call_node_agent(&volume_info.node_name, "/api/volumes/resize_lvol", &payload)
                .await
                .map_err(|e| {
                    tonic::Status::internal(format!("Failed to resize volume: {}", e))
                })?;

            println!(
                "✅ [CONTROLLER] Volume {} expanded to {} bytes",
                handle, new_size_bytes
            );
            // node_expansion_required=true tells Kubernetes to call
            // NodeExpandVolume to resize the filesystem (ext4, xfs, etc.)
            return Ok(tonic::Response::new(
                spdk_csi_driver::csi::ControllerExpandVolumeResponse {
                    capacity_bytes: new_size_bytes as i64,
                    node_expansion_required: true,
                },
            ));
        };

        // Replicated volume: the extracted core (expand.rs) runs the
        // shrink/no-op guard + C2 sync belt + live-uuid fan-out against the
        // record-home PV; this wrapper only maps its outcome onto the CSI
        // surface.
        match spdk_csi_driver::expand::expand_replicated(
            &KubeExpandEnv { driver: &self.driver, record_home },
            record_home,
            &replicas,
            new_size_bytes,
        )
        .await
        {
            Ok(done) => Ok(tonic::Response::new(
                spdk_csi_driver::csi::ControllerExpandVolumeResponse {
                    capacity_bytes: done.capacity_bytes as i64,
                    node_expansion_required: done.node_expansion_required,
                },
            )),
            Err(spdk_csi_driver::expand::ExpandRefusal::FailedPrecondition(m)) => {
                Err(tonic::Status::failed_precondition(m))
            }
            Err(spdk_csi_driver::expand::ExpandRefusal::Unavailable(m)) => {
                Err(tonic::Status::unavailable(m))
            }
        }
    }

    /// RWX expand orchestration (v1.21.0, doc §3): grow the backing chain,
    /// let kubelet on the server node grow the filesystem, and report
    /// success to the USER PV's resizer only once the whole chain landed.
    ///
    /// Deliberately controller-driven end to end: the backing PV/PVC pair
    /// is statically provisioned with `storageClassName: "flint"` — an SC
    /// that need not exist as an object — so external-resizer machinery
    /// cannot be relied on for the backing chain. Instead:
    ///   1. fan the lvol resize across the backing replicas (claim already
    ///      held by the caller; raid + namespace growth is automatic),
    ///   2. patch the backing PV's spec.capacity — kubelet's volume-manager
    ///      populator compares it against the backing PVC's status.capacity
    ///      for a mounted volume and drives NodeExpandVolume on the server
    ///      node (the fs grow under the NFS export, protected by the
    ///      device-size guard),
    ///   3. succeed only once the backing PVC's status.capacity reached the
    ///      target (kubelet stamps it after the fs grew); until then return
    ///      Unavailable so the user-side resizer retries.
    /// Every step is idempotent. A cutover mid-flow (resolver, preempts our
    /// maintainer claim on retry) relocates the server pod; kubelet on the
    /// NEW node then completes the pending fs grow — the flow converges.
    /// NFS clients need nothing: statfs comes from the server (layer 5).
    async fn expand_rwx(
        &self,
        storage_id: &str,
        new_size_bytes: u64,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::ControllerExpandVolumeResponse>, tonic::Status>
    {
        use k8s_openapi::api::core::v1::{PersistentVolume, PersistentVolumeClaim};
        use kube::api::{Patch, PatchParams};
        use kube::Api;

        let backing_handle = spdk_csi_driver::identity::backing_handle(storage_id);
        let backing_pv_name = spdk_csi_driver::identity::backing_pv_name(storage_id);

        // 1. Block side — replica fan-out + sync belt, records keyed on the
        //    parent user PV (the record home).
        self.expand_block_core(&backing_handle, storage_id, new_size_bytes)
            .await?;

        // 2. Backing PV capacity — the kubelet fs-grow trigger.
        let pvs: Api<PersistentVolume> = Api::all(self.driver.kube_client.clone());
        let backing_pv = pvs.get(&backing_pv_name).await.map_err(|e| {
            tonic::Status::unavailable(format!(
                "backing PV {} unreadable (NFS server infrastructure not ready?): {}",
                backing_pv_name, e
            ))
        })?;
        let capacity_patch = serde_json::json!({
            "spec": { "capacity": { "storage": format!("{}", new_size_bytes) } }
        });
        pvs.patch(
            &backing_pv_name,
            &PatchParams::default(),
            &Patch::Merge(&capacity_patch),
        )
        .await
        .map_err(|e| {
            tonic::Status::unavailable(format!(
                "failed to patch backing PV {} capacity: {}",
                backing_pv_name, e
            ))
        })?;

        // 3. Completion: kubelet stamps the backing PVC's status.capacity
        //    after NodeExpandVolume grew the filesystem on the server node.
        let claim_ref = backing_pv.spec.as_ref().and_then(|s| s.claim_ref.as_ref());
        let (pvc_ns, pvc_name) = match claim_ref {
            Some(cr) => (
                cr.namespace.clone().unwrap_or_default(),
                cr.name.clone().unwrap_or_default(),
            ),
            None => (String::new(), String::new()),
        };
        if pvc_ns.is_empty() || pvc_name.is_empty() {
            return Err(tonic::Status::unavailable(format!(
                "backing PV {} has no claimRef — NFS server infrastructure incomplete",
                backing_pv_name
            )));
        }
        let pvcs: Api<PersistentVolumeClaim> =
            Api::namespaced(self.driver.kube_client.clone(), &pvc_ns);
        let backing_pvc = pvcs.get(&pvc_name).await.map_err(|e| {
            tonic::Status::unavailable(format!(
                "backing PVC {}/{} unreadable: {}",
                pvc_ns, pvc_name, e
            ))
        })?;
        let grown_bytes = backing_pvc
            .status
            .as_ref()
            .and_then(|s| s.capacity.as_ref())
            .and_then(|c| c.get("storage"))
            .and_then(|q| SpdkCsiDriver::parse_quantity(&q.0).ok())
            .unwrap_or(0);
        if grown_bytes < new_size_bytes {
            println!(
                "⏳ [CONTROLLER] RWX {} backing fs grow pending on the server node \
                 ({}/{} bytes) — kubelet completes it; the resizer retries us",
                storage_id, grown_bytes, new_size_bytes
            );
            return Err(tonic::Status::unavailable(format!(
                "Volume {}: backing filesystem grow to {} bytes pending on the NFS server \
                 node ({} bytes so far) — completes automatically",
                storage_id, new_size_bytes, grown_bytes
            )));
        }

        // Tidy: align the backing PVC's requests with reality so
        // `kubectl get pvc` reads sane. Best-effort — status above is the
        // completion authority.
        let requests_patch = serde_json::json!({
            "spec": { "resources": { "requests": { "storage": format!("{}", new_size_bytes) } } }
        });
        if let Err(e) = pvcs
            .patch(&pvc_name, &PatchParams::default(), &Patch::Merge(&requests_patch))
            .await
        {
            println!(
                "⚠️ [CONTROLLER] backing PVC {}/{} requests patch failed (cosmetic): {}",
                pvc_ns, pvc_name, e
            );
        }

        println!(
            "✅ [CONTROLLER] RWX volume {} fully expanded to {} bytes (backing chain \
             grown; NFS clients observe the new statfs, no client node work)",
            storage_id, new_size_bytes
        );
        Ok(tonic::Response::new(
            spdk_csi_driver::csi::ControllerExpandVolumeResponse {
                capacity_bytes: new_size_bytes as i64,
                node_expansion_required: false,
            },
        ))
    }
}

#[tonic::async_trait]
impl spdk_csi_driver::csi::controller_server::Controller for MinimalControllerService {
    async fn create_volume(
        &self,
        request: tonic::Request<spdk_csi_driver::csi::CreateVolumeRequest>,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::CreateVolumeResponse>, tonic::Status> {
        let req = request.into_inner();
        spdk_csi_driver::csi_args::create_volume(&req)?;
        let volume_id = req.name.clone();
        println!("🎯 [CONTROLLER] Creating volume: {}", volume_id);

        // -------------------------------------------------------------
        // Layout dispatch gate. `layout` is a closed set: absent (the
        // SPDK class never sets it) or a value this driver knows. An
        // UNKNOWN value must hard-fail here — the old exact-string `if`
        // fell through to the SPDK path, so `layout: pnfs-block` (or a
        // typo like `pNFS`) silently provisioned a plain SPDK volume
        // that reported success. Every future layout class
        // (docs/plans/pnfs-block-layout-design.md §7) gets an explicit
        // arm; nothing falls through by default.
        // -------------------------------------------------------------
        // pnfs-block ships dark until the phase-1 surface is complete:
        // FLINT_PNFS_BLOCK_LAYOUT=1 opts a rig in, checked once. The
        // refusal happens HERE, at the PVC, with a message the
        // StorageClass author can act on — never downstream where it
        // would look like an MDS fault.
        fn pnfs_block_enabled() -> bool {
            static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            *ON.get_or_init(|| {
                matches!(
                    std::env::var("FLINT_PNFS_BLOCK_LAYOUT").as_deref(),
                    Ok("1") | Ok("on") | Ok("true")
                )
            })
        }
        let layout_param = req.parameters.get("layout").map(String::as_str);
        match layout_param {
            None | Some("pnfs") => {} // known: fall into the branches below
            Some("pnfs-block") if pnfs_block_enabled() => {}
            Some("pnfs-block") => {
                return Err(tonic::Status::failed_precondition(
                    "layout: pnfs-block is present in this build but not enabled — \
                     set FLINT_PNFS_BLOCK_LAYOUT=1 on the controller to opt in \
                     (phase-1 surface; docs/plans/pnfs-block-layout-design.md §7)",
                ));
            }
            Some(other) => {
                return Err(tonic::Status::invalid_argument(format!(
                    "StorageClass parameter layout: {other:?} is not supported by \
                     this driver (supported: \"pnfs\", \"pnfs-block\", or omit for \
                     SPDK volumes). Refusing rather than silently provisioning a \
                     non-{other} volume",
                )));
            }
        }

        // -------------------------------------------------------------
        // pNFS branch — runs BEFORE all SPDK / nfsEmptyDir paths so a
        // misconfigured StorageClass can't accidentally consume SPDK
        // resources. Selected by `parameters.layout: pnfs`.
        //
        // The volume_context returned here is what NodePublishVolume
        // consumes to mount the kernel client at the MDS. We don't go
        // through ControllerPublishVolume because pNFS doesn't need
        // per-node attach state (unlike NVMe-oF in the SPDK path) —
        // every node mounts the same MDS export by name.
        // -------------------------------------------------------------
        if matches!(layout_param, Some("pnfs") | Some("pnfs-block")) {
            // pNFS volumes do not support creation from a snapshot or PVC
            // source. Without this guard the pNFS branch silently ignores
            // volume_content_source and returns an empty volume, masking
            // the user error and producing data loss in the dataSource
            // contract. FAILED_PRECONDITION (final, non-retryable) tells
            // external-provisioner to record the error and stop retrying.
            if req.volume_content_source.is_some() {
                return Err(tonic::Status::failed_precondition(
                    "pNFS volumes do not support creation from snapshot or PVC source \
                     (volume_content_source); pNFS-with-snapshots requires SPDK. \
                     Use a non-pNFS StorageClass for clonable volumes",
                ));
            }

            let pnfs = match self.pnfs_csi.as_ref() {
                Some(p) => p,
                None => {
                    return Err(tonic::Status::failed_precondition(
                        "StorageClass requested layout: pnfs, but pNFS is not enabled \
                         on this driver (FLINT_PNFS_MDS_ENDPOINT not set)",
                    ));
                }
            };

            let size_bytes = req.capacity_range.as_ref()
                .and_then(|cr| if cr.required_bytes > 0 {
                    Some(cr.required_bytes)
                } else if cr.limit_bytes > 0 {
                    Some(cr.limit_bytes)
                } else { None })
                .unwrap_or(1024 * 1024 * 1024) as u64;

            // Shard pick: hash-of-name — retry-stable (the provisioner
            // retries by name; a load-based pick could double-provision
            // on two shards). The pin travels in the returned volume_id
            // (`<name>~m<shard>`) so delete/expand route statelessly.
            // StorageClass parameters. Unknown `pnfs.chert.us/*` keys are
            // rejected rather than ignored: a typo would otherwise
            // provision a healthy-looking volume with none of the
            // geometry the author asked for, and stripe geometry is
            // fixed at create — there is no later point at which the
            // mistake becomes visible or fixable.
            let mut vol_opts = match spdk_csi_driver::pnfs_csi::VolumeOptions::from_parameters(
                &req.parameters,
            ) {
                Ok(o) => o,
                Err(msg) => {
                    eprintln!("❌ [pNFS] bad StorageClass parameters: {}", msg);
                    return Err(tonic::Status::invalid_argument(format!(
                        "pNFS StorageClass: {}", msg
                    )));
                }
            };
            if layout_param == Some("pnfs-block") {
                // Stripe geometry is files-class machinery; on a volume
                // whose data lives in extents the parameters would be
                // recorded and silently meaningless. Refuse the mix.
                if vol_opts.stripe_size != 0 || vol_opts.stripe_width != 0 {
                    return Err(tonic::Status::invalid_argument(
                        "layout: pnfs-block does not take stripeSize/stripeWidth — \
                         extents are allocated, not striped; drop the \
                         pnfs.chert.us/stripe* parameters",
                    ));
                }
                // ONE WRITER, ONE NODE, AND A FILESYSTEM. Refused HERE
                // because this branch returns long before the driver's
                // own RWX/ROX handling at the bottom of this function,
                // while the driver advertises MULTI_NODE_MULTI_WRITER
                // fleet-wide — so without a gate the user gets an RWX
                // block PVC that provisions cleanly and then behaves as
                // nothing in particular. The reasoning per refusal, and
                // the tests, are on the function.
                if let Some(refusal) = spdk_csi_driver::pnfs_csi::block_layout_capability_refusal(
                    &req.volume_capabilities,
                ) {
                    return Err(tonic::Status::invalid_argument(refusal));
                }
                vol_opts.layout_class = spdk_csi_driver::pnfs::mds::layout::LayoutClass::Scsi;
            } else if vol_opts.replicas >= 2 {
                // The files class has its own replication, with its own
                // record, its own catch-up and its own parameters. One
                // key meaning two different machines depending on a
                // sibling parameter is how an operator ends up with
                // neither.
                return Err(tonic::Status::invalid_argument(format!(
                    "{} applies to layout: pnfs-block only — the files class replicates through \
                     its own machinery",
                    spdk_csi_driver::pnfs_csi::sc_params::REPLICAS
                )));
            }

            let (shard, shard_client) = pnfs.pick_for_create(&volume_id);

            // PLACEMENT — where the SECOND copy goes, and the only
            // decision in this tier that needs to see the whole fleet.
            // MDS shards share nothing (each has its own sqlite), so a
            // target cannot discover a peer; the controller is the one
            // component that can, and it decides here, once, at create.
            let placed = if vol_opts.replicas >= 2 {
                let mut fleet = pnfs.block_fleet().await;
                let zones = match self.driver.node_zones().await {
                    Ok(z) => z,
                    Err(e) => {
                        return Err(tonic::Status::failed_precondition(format!(
                            "replicas: 2 needs node topology and the Node list could not be \
                             read ({e}) — refusing rather than placing a copy whose failure \
                             domain is unknown"
                        )))
                    }
                };
                for h in fleet.iter_mut() {
                    h.zone = zones.get(&h.target_id).cloned().unwrap_or_default();
                }
                let Some(composer) = fleet
                    .iter()
                    .find(|h| h.shard == shard)
                    .map(|h| h.target_id.clone())
                    .filter(|t| !t.is_empty())
                else {
                    return Err(tonic::Status::failed_precondition(format!(
                        "replicas: 2 but MDS shard {shard} reports no block export to compose \
                         the volume — is blockExport enabled on every shard?"
                    )));
                };
                let leg = spdk_csi_driver::pnfs_csi::choose_leg_host(
                    &volume_id,
                    &composer,
                    &fleet,
                    vol_opts.cross_zone,
                    // The leg is the same size as the volume, and it is
                    // a PROMISE the peer's store has to be able to make:
                    // `host_leg` runs its own capacity gate and refuses,
                    // and the pick here is deterministic, so a full peer
                    // chosen once is chosen on every retry forever.
                    size_bytes,
                )
                .map_err(|refusal| tonic::Status::failed_precondition(refusal.to_string()))?
                .clone();
                // Host the leg BEFORE creating the volume. The reverse
                // order can return a healthy-looking volume whose second
                // copy has nowhere to live, and nothing afterwards would
                // ever go back and make one — a silently single-copy
                // replicated volume, which is the exact failure this
                // tier is built to refuse.
                let Some(peer) = pnfs.shard_at(leg.shard) else {
                    return Err(tonic::Status::internal(format!(
                        "placement chose shard {} which is not configured",
                        leg.shard
                    )));
                };
                if let Err(e) =
                    peer.host_block_leg(&volume_id, size_bytes, &composer).await
                {
                    return Err(tonic::Status::failed_precondition(format!(
                        "hosting the second copy of {volume_id} on '{}' failed: {e}",
                        leg.target_id
                    )));
                }
                println!(
                    "🧩 [pNFS] {}: second copy placed on '{}' (shard {}, zone {}) — composer \
                     '{}' in zone {}",
                    volume_id,
                    leg.target_id,
                    leg.shard,
                    if leg.zone.is_empty() { "<unknown>" } else { &leg.zone },
                    composer,
                    zones.get(&composer).map(String::as_str).unwrap_or("<unknown>"),
                );
                Some(leg)
            } else {
                None
            };
            println!(
                "📡 [pNFS] Volume {} via MDS shard {} at {} ({} bytes)",
                volume_id,
                shard,
                shard_client.endpoint(),
                size_bytes,
            );

            let ctx = match shard_client
                .create_volume_with(&volume_id, size_bytes, &vol_opts, placed.as_ref())
                .await
            {
                Ok(ctx) => ctx,
                Err(e) => {
                    eprintln!("❌ [pNFS] CreateVolume failed: {}", e);
                    // Translate the typed error into a meaningful gRPC
                    // status. MDS-level rejection (size mismatch,
                    // bad volume_id) is FAILED_PRECONDITION; transport
                    // failures are UNAVAILABLE so retries from the
                    // CSI provisioner are encouraged.
                    use spdk_csi_driver::pnfs_csi::PnfsError;
                    let status = match e {
                        PnfsError::Mds(msg) =>
                            tonic::Status::failed_precondition(format!("pNFS MDS: {}", msg)),
                        PnfsError::Transport(msg) =>
                            tonic::Status::unavailable(format!("pNFS transport: {}", msg)),
                        PnfsError::BadEndpoint(msg) =>
                            tonic::Status::internal(format!("pNFS endpoint: {}", msg)),
                        PnfsError::ShardRouting(msg) =>
                            tonic::Status::failed_precondition(format!("pNFS sharding: {}", msg)),
                    };
                    return Err(status);
                }
            };

            let pinned_volume_id = pnfs.shard_volume_id(&volume_id, shard);
            let response = spdk_csi_driver::csi::CreateVolumeResponse {
                volume: Some(spdk_csi_driver::csi::Volume {
                    capacity_bytes: size_bytes as i64,
                    volume_id: pinned_volume_id.clone(),
                    volume_context: ctx,
                    content_source: None,
                    accessible_topology: vec![],
                }),
            };
            println!("✅ [pNFS] Volume {} created (shard {})", pinned_volume_id, shard);
            return Ok(tonic::Response::new(response));
        }

        // Canonical role (identity Phase 2): derived from the CSI access
        // capabilities — by construction equal to what the resolver reads
        // off the PV's access modes later. Stamped into every returned
        // volume_context so context-carrying RPCs seed the role cache
        // without a PV read. Old volumes without the stamp resolve
        // identically through the resolver.
        let canonical_role =
            spdk_csi_driver::identity::role_from_csi_capabilities(&req.volume_capabilities);
        let role_value =
            spdk_csi_driver::identity::role_context_value(canonical_role).to_string();

        // Check nfsEmptyDir FIRST — in emptyDir mode all volumes (including clones/snapshots)
        // are backed by ephemeral emptyDir, so we skip SPDK entirely
        let nfs_empty_dir_early = req.parameters.get("nfsEmptyDir")
            .map(|v| v == "true")
            .unwrap_or(false);

        // nfs.chert.us/dirMode: checked before anything is created, a restore
        // or clone included, and recorded only on the NFS-served volumes, the
        // only ones with an export root.
        let nfs_dir_mode = spdk_csi_driver::nfs_dir_mode::from_parameters(&req.parameters)
            .map_err(|msg| {
                eprintln!("❌ [NFS] bad StorageClass parameters: {}", msg);
                tonic::Status::invalid_argument(format!("NFS StorageClass: {}", msg))
            })?;

        if !nfs_empty_dir_early {
            // Check if creating from snapshot or volume (PVC clone) — requires SPDK
            if let Some(content_source) = &req.volume_content_source {
                if let Some(source_type) = &content_source.r#type {
                    use spdk_csi_driver::csi::volume_content_source::Type;

                    let size_bytes = req.capacity_range.as_ref()
                        .and_then(|cr| if cr.required_bytes > 0 { Some(cr.required_bytes) } else { Some(cr.limit_bytes) })
                        .unwrap_or(1024 * 1024 * 1024) as u64;

                    // The class's replica count applies to a restore too
                    // (2026-10-27); autoRebuild rides along as on a plain create.
                    let replica_count = spdk_csi_driver::csi_args::replica_count(&req.parameters)?;
                    let auto_rebuild = req.parameters.get("autoRebuild").cloned();

                    match source_type {
                        Type::Snapshot(snapshot) => println!(
                            "🔄 [CONTROLLER] Creating volume from snapshot: {} ({} replica(s))",
                            snapshot.snapshot_id, replica_count
                        ),
                        Type::Volume(volume_source) => println!(
                            "🔄 [CONTROLLER] Creating volume from PVC (clone): {}",
                            volume_source.volume_id
                        ),
                    }
                    let mut resp = self
                        .create_from_source_once(
                            &volume_id,
                            source_type.clone(),
                            size_bytes,
                            replica_count,
                            auto_rebuild,
                        )
                        .await?;
                    if let Some(vol) = resp.get_mut().volume.as_mut() {
                        vol.volume_context.insert(
                            spdk_csi_driver::identity::ROLE_CONTEXT_KEY.to_string(),
                            role_value.clone(),
                        );
                        // A ReadWriteMany or ReadOnlyMany restore or clone is
                        // NFS-served like a plain create of that claim: without
                        // these keys ControllerPublish routed an RWX one as a
                        // block device to every node that mounted it.
                        if spdk_csi_driver::rwx_nfs::stamp_nfs_shared_context(
                            &mut vol.volume_context,
                            canonical_role,
                            nfs_dir_mode,
                            &req.parameters,
                        ) {
                            println!(
                                "📡 [NFS] Volume {} from a data source will be served via NFS ({})",
                                volume_id, role_value
                            );
                        }
                        spdk_csi_driver::nfs_krb5::mark_new_volume(&mut vol.volume_context);
                    }
                    return Ok(resp);
                }
            }
        }

        // Extract parameters for volume creation
        let size_bytes = req.capacity_range
            .and_then(|cr| if cr.required_bytes > 0 { Some(cr.required_bytes) } else { Some(cr.limit_bytes) })
            .unwrap_or(1024 * 1024 * 1024) as u64; // Default 1GB

        let replica_count = spdk_csi_driver::csi_args::replica_count(&req.parameters)?;

        let thin_provision = spdk_csi_driver::csi_args::thin_provision(&req.parameters)?;

        let nfs_empty_dir = req.parameters.get("nfsEmptyDir")
            .map(|v| v == "true")
            .unwrap_or(false);

        // NFS emptyDir mode: skip SPDK entirely, serve all volumes via NFS with emptyDir backing
        if nfs_empty_dir {
            println!("📡 [NFS-EMPTYDIR] Volume {} will be served via NFS with emptyDir backend", volume_id);
            println!("   Size: {} bytes ({}Gi)", size_bytes, size_bytes / (1024 * 1024 * 1024));

            let mut volume_context = std::collections::HashMap::new();
            volume_context.insert("nfs.chert.us/enabled".to_string(), "true".to_string());
            volume_context.insert("nfs.chert.us/backend".to_string(), "emptydir".to_string());
            volume_context.insert("size".to_string(), format!("{}Gi", size_bytes / (1024 * 1024 * 1024)));
            if let Some(mode) = nfs_dir_mode {
                volume_context.insert(
                    spdk_csi_driver::nfs_dir_mode::KEY.to_string(),
                    spdk_csi_driver::nfs_dir_mode::context_value(mode),
                );
            }
            // NOTE: for emptyDir volumes the canonical role can be Block
            // (RWO PVC) while the SERVING path is NFS — a pre-existing
            // backend quirk, which is why the publish-side divergence
            // assertion is scoped to non-emptydir volumes.
            volume_context.insert(
                spdk_csi_driver::identity::ROLE_CONTEXT_KEY.to_string(),
                role_value.clone(),
            );
            spdk_csi_driver::nfs_krb5::mark_new_volume(&mut volume_context);

            // Echo back content_source if this was a clone/snapshot request
            // The provisioner requires this in the response to confirm the clone was handled
            let content_source = req.volume_content_source.as_ref().and_then(|cs| {
                cs.r#type.as_ref().map(|t| {
                    use spdk_csi_driver::csi::volume_content_source::Type;
                    match t {
                        Type::Volume(v) => spdk_csi_driver::csi::VolumeContentSource {
                            r#type: Some(Type::Volume(spdk_csi_driver::csi::volume_content_source::VolumeSource {
                                volume_id: v.volume_id.clone(),
                            })),
                        },
                        Type::Snapshot(s) => spdk_csi_driver::csi::VolumeContentSource {
                            r#type: Some(Type::Snapshot(spdk_csi_driver::csi::volume_content_source::SnapshotSource {
                                snapshot_id: s.snapshot_id.clone(),
                            })),
                        },
                    }
                })
            });

            let response = spdk_csi_driver::csi::CreateVolumeResponse {
                volume: Some(spdk_csi_driver::csi::Volume {
                    volume_id: volume_id.clone(),
                    capacity_bytes: size_bytes as i64,
                    volume_context,
                    content_source,
                    accessible_topology: vec![],
                }),
            };
            return Ok(tonic::Response::new(response));
        }

        // Check if ReadWriteMany (RWX) or ReadOnlyMany (ROX) is requested
        // Both use NFS for multi-pod access
        let is_rwx = req.volume_capabilities.iter().any(|cap| {
            if let Some(access_mode) = &cap.access_mode {
                use spdk_csi_driver::csi::volume_capability::access_mode::Mode;
                access_mode.mode == Mode::MultiNodeMultiWriter as i32
            } else {
                false
            }
        });

        let is_rox = req.volume_capabilities.iter().any(|cap| {
            if let Some(access_mode) = &cap.access_mode {
                use spdk_csi_driver::csi::volume_capability::access_mode::Mode;
                access_mode.mode == Mode::MultiNodeReaderOnly as i32
            } else {
                false
            }
        });

        let uses_nfs = is_rwx || is_rox;

        if uses_nfs {
            if is_rox {
                println!("🔒 [ROX] ReadOnlyMany access mode detected for volume: {}", volume_id);
            } else {
                println!("📡 [RWX] ReadWriteMany access mode detected for volume: {}", volume_id);
            }
            println!("✅ [NFS] Volume will be served via NFS");
        }

        println!("📊 [CONTROLLER] Volume {} - Size: {} bytes, Replicas: {}, Thin: {}, RWX: {}, ROX: {}",
                 volume_id, size_bytes, replica_count, thin_provision, is_rwx, is_rox);

        // Topology hint: for a WaitForFirstConsumer bind the CO passes the
        // node the consuming pod scheduled onto as `preferred`. Steers
        // single-replica placement onto that node (data locality; and lets
        // anti-affinity-spread pods pull their disks apart). Empty for
        // Immediate binding or topology-unaware COs → max-free fallback.
        let preferred_nodes = spdk_csi_driver::preferred_nodes_from_topology(
            req.accessibility_requirements.as_ref(),
        );
        if !preferred_nodes.is_empty() {
            println!(
                "📍 [CONTROLLER] Volume {} topology-preferred nodes: {:?}",
                volume_id, preferred_nodes
            );
        }

        // Call the driver's create volume method -- as one detached flight per
        // name: the provisioner's deadline cancels this RPC, not the create
        // (a thick volume is zeroed as it is created), and its retry joins it.
        match self.driver.create_volume_once(&volume_id, size_bytes, replica_count, thin_provision, &preferred_nodes).await {
            Ok(result) => {
                println!("✅ [CONTROLLER] Volume {} created successfully with {} replica(s)", 
                         volume_id, result.replicas.len());
                
                // Build volume_context with metadata
                let mut volume_context = std::collections::HashMap::new();
                
                // Add size (needed for inline CSI volumes which treat it like ephemeral)
                volume_context.insert(
                    "size".to_string(),
                    format!("{}Gi", size_bytes / (1024 * 1024 * 1024)),
                );

                // Canonical role hint (identity Phase 2)
                volume_context.insert(
                    spdk_csi_driver::identity::ROLE_CONTEXT_KEY.to_string(),
                    role_value.clone(),
                );
                spdk_csi_driver::nfs_krb5::mark_new_volume(&mut volume_context);

                // Add replica count
                volume_context.insert(
                    "disk.chert.us/replica-count".to_string(),
                    result.replicas.len().to_string(),
                );

                // autoRebuild SC parameter → PV attribute: the per-volume
                // gate for the replica re-placement orchestrator (U11).
                // Absent means enabled; only "false" opts a volume out.
                if let Some(auto_rebuild) = req.parameters.get("autoRebuild") {
                    volume_context.insert(
                        spdk_csi_driver::replica_sync::AUTO_REBUILD_ATTRIBUTE.to_string(),
                        auto_rebuild.clone(),
                    );
                }

                if result.replicas.len() == 1 {
                    // SINGLE REPLICA: Store simple metadata
                    let replica = &result.replicas[0];
                    volume_context.insert(
                        "disk.chert.us/node-name".to_string(),
                        replica.node_name.clone(),
                    );
                    volume_context.insert(
                        "disk.chert.us/lvol-uuid".to_string(),
                        replica.lvol_uuid.clone(),
                    );
                    volume_context.insert(
                        "disk.chert.us/lvs-name".to_string(),
                        replica.lvs_name.clone(),
                    );
                    
                    println!("📝 [CONTROLLER] Storing metadata in PV: node={}, lvol={}", 
                             replica.node_name, replica.lvol_uuid);
                } else {
                    // MULTI-REPLICA: Store full replica array as JSON (future use)
                    let replicas_json = serde_json::to_string(&result.replicas)
                        .map_err(|e| tonic::Status::internal(format!("Failed to serialize replicas: {}", e)))?;
                    
                    volume_context.insert(
                        "disk.chert.us/replicas".to_string(),
                        replicas_json,
                    );
                }
                
                // Add NFS metadata if RWX or ROX is requested (the restore and
                // clone path above stamps the same keys).
                if spdk_csi_driver::rwx_nfs::stamp_nfs_shared_context(
                    &mut volume_context,
                    canonical_role,
                    nfs_dir_mode,
                    &req.parameters,
                ) {
                    // Store all replica nodes (for NFS pod node affinity)
                    let replica_nodes: Vec<String> = result.replicas
                        .iter()
                        .map(|r| r.node_name.clone())
                        .collect();
                    let replica_nodes_str = replica_nodes.join(",");
                    
                    volume_context.insert(
                        "nfs.chert.us/replica-nodes".to_string(),
                        replica_nodes_str.clone(),
                    );

                    if is_rox {
                        println!("🔒 [ROX] NFS metadata added to volume context (read-only)");
                    } else {
                        println!("📡 [RWX] NFS metadata added to volume context (read-write)");
                    }
                    println!("   Replica nodes (for NFS pod affinity): {}", replica_nodes_str);
                }
                
                let response = spdk_csi_driver::csi::CreateVolumeResponse {
                    volume: Some(spdk_csi_driver::csi::Volume {
                        volume_id: volume_id.clone(),
                        capacity_bytes: size_bytes as i64,
                        volume_context,  // Kubernetes stores this in PV.spec.csi.volumeAttributes
                        content_source: None,
                        accessible_topology: vec![],
                    }),
                };
                Ok(tonic::Response::new(response))
            }
            Err(spdk_csi_driver::minimal_models::MinimalStateError::InProgress { message }) => {
                println!("⏳ [CONTROLLER] Volume {} still being created: {}", volume_id, message);
                Err(tonic::Status::aborted(format!("Volume creation in progress: {}", message)))
            }
            Err(spdk_csi_driver::minimal_models::MinimalStateError::AlreadyExists { message }) => {
                println!("❌ [CONTROLLER] Volume {} exists and does not match: {}", volume_id, message);
                Err(tonic::Status::already_exists(message))
            }
            Err(e) => {
                println!("❌ [CONTROLLER] Volume creation failed: {}", e);
                Err(tonic::Status::internal(format!("Volume creation failed: {}", e)))
            }
        }
    }

    async fn delete_volume(
        &self,
        request: tonic::Request<spdk_csi_driver::csi::DeleteVolumeRequest>,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::DeleteVolumeResponse>, tonic::Status> {
        let req = request.into_inner();
        spdk_csi_driver::csi_args::delete_volume(&req)?;
        let volume_id = req.volume_id.clone();

        println!("🗑️ [CONTROLLER] Deleting volume: {}", volume_id);

        // -------------------------------------------------------------
        // pNFS branch — early-exit so we don't also try to delete
        // SPDK lvols / NFS-server pods for pNFS volumes (those don't
        // exist on this path). We detect pNFS by the presence of
        // `pnfs.chert.us/mds-ip` in the PV's volumeAttributes — that
        // key is only ever written by `pnfs_csi::create_volume`.
        // -------------------------------------------------------------
        if let Some(pnfs) = self.pnfs_csi.as_ref() {
            use k8s_openapi::api::core::v1::PersistentVolume;
            use kube::Api;
            // A shard-pinned volume_id (`<name>~m<shard>`) is only ever
            // minted by the pNFS create path — it alone marks the volume
            // as pNFS, no PV lookup needed. That also closes the
            // pre-sharding gap where a PV that k8s GC'd first made
            // `is_pnfs` false and the MDS-side directory leaked.
            let suffix_pinned =
                spdk_csi_driver::pnfs_csi::parse_shard_suffix(&volume_id).is_some();
            let is_pnfs = suffix_pinned || {
                let pvs: Api<PersistentVolume> = Api::all(self.driver.kube_client.clone());
                // Best-effort lookup for pre-sharding ids: if the PV is
                // already gone (k8s garbage collection ran first), we
                // still want to try the MDS delete in case the volume_id
                // matches and the MDS still has the file. The MDS-side
                // delete is itself idempotent (success on absent volume).
                match pvs.list(&Default::default()).await {
                    Ok(list) => list.items.iter().any(|pv| {
                        pv.spec.as_ref()
                            .and_then(|s| s.csi.as_ref())
                            .filter(|csi| csi.volume_handle == volume_id)
                            .and_then(|csi| csi.volume_attributes.as_ref())
                            .map(|attrs| attrs.contains_key("pnfs.chert.us/mds-ip"))
                            .unwrap_or(false)
                    }),
                    Err(_) => false,
                }
            };
            if is_pnfs {
                use spdk_csi_driver::pnfs_csi::PnfsError;
                let to_status = |e: PnfsError| match e {
                    PnfsError::Mds(msg) =>
                        tonic::Status::failed_precondition(format!("pNFS MDS: {}", msg)),
                    PnfsError::Transport(msg) =>
                        tonic::Status::unavailable(format!("pNFS transport: {}", msg)),
                    PnfsError::BadEndpoint(msg) =>
                        tonic::Status::internal(format!("pNFS endpoint: {}", msg)),
                    PnfsError::ShardRouting(msg) =>
                        tonic::Status::failed_precondition(format!("pNFS sharding: {}", msg)),
                };
                // Route by the pin; bare (pre-sharding) ids go to shard 0,
                // and the MDS receives the BARE name — the suffix is a CSI
                // routing artifact, not part of the volume's identity.
                let (owner, bare_id, candidates) = match pnfs.route_with_siblings(&volume_id) {
                    Ok(r) => r,
                    Err(e) => {
                        eprintln!("❌ [pNFS] DeleteVolume routing failed: {}", e);
                        return Err(to_status(e));
                    }
                };
                // OWNER FIRST, THEN SIBLINGS — otherwise a composer
                // death makes the volume UNDELETABLE FOREVER, and the
                // lvol, the PVC and the namespace finalizer stay stuck
                // behind a shard that is never coming back. A sibling
                // releases what still exists (its own copy, its rows,
                // the shared record); the dead node's copy returns with
                // the node, or not at all — either way the cluster is
                // no longer wedged on it.
                println!("🗑️ [pNFS] Deleting volume {} (owner shard {})", bare_id, owner);
                let mut legs = None;
                let mut last: Option<PnfsError> = None;
                for (i, (shard, client)) in candidates.iter().enumerate() {
                    match client.delete_volume_reporting_legs(bare_id).await {
                        Ok(l) => {
                            if i > 0 {
                                println!(
                                    "🧭 [pNFS] '{}' deleted via shard {} after owner shard {} \
                                     did not answer",
                                    bare_id, shard, owner
                                );
                            }
                            legs = Some(l);
                            break;
                        }
                        // Transport only. An MDS refusal is a verdict
                        // (and delete is idempotent, so a shard that
                        // holds nothing says yes rather than refusing).
                        Err(PnfsError::Transport(m)) => last = Some(PnfsError::Transport(m)),
                        Err(e) => {
                            eprintln!("❌ [pNFS] DeleteVolume failed: {}", e);
                            return Err(to_status(e));
                        }
                    }
                }
                let Some(legs) = legs else {
                    let e = last.unwrap_or_else(|| {
                        PnfsError::Transport("no shard answered".into())
                    });
                    eprintln!("❌ [pNFS] DeleteVolume failed on every shard: {}", e);
                    return Err(to_status(e));
                };
                // Second copies die with the volume. The composer's
                // record named them and has now swept it, so this reply
                // is the last thing in the system that knows where they
                // are — a failure here leaks an lvol that no record on
                // any target will ever name again, so it FAILS the
                // delete and lets the provisioner retry (the MDS side is
                // idempotent, and a shard that holds no leg says yes).
                let fleet = if legs.is_empty() { Vec::new() } else { pnfs.block_fleet().await };
                for target in &legs {
                    let peer = fleet
                        .iter()
                        .find(|h| h.target_id == *target)
                        .and_then(|h| pnfs.shard_at(h.shard));
                    let Some(peer) = peer else {
                        eprintln!(
                            "❌ [pNFS] {}: leg target '{}' is not in the fleet — its copy \
                             cannot be dropped and would leak",
                            bare_id, target
                        );
                        return Err(tonic::Status::failed_precondition(format!(
                            "leg target '{target}' of {bare_id} is unreachable or no longer \
                             configured; retrying once it answers"
                        )));
                    };
                    if let Err(e) = peer.drop_block_leg(bare_id).await {
                        eprintln!("❌ [pNFS] {}: dropping the leg on '{}': {}", bare_id, target, e);
                        return Err(to_status(e));
                    }
                    println!("🧹 [pNFS] {}: leg on '{}' dropped", bare_id, target);
                }
                println!("✅ [pNFS] Volume {} deleted (owner shard {})", bare_id, owner);
                return Ok(tonic::Response::new(
                    spdk_csi_driver::csi::DeleteVolumeResponse {},
                ));
            }
        }

        // Behavior-matrix contract (identity Phase 1): the synthetic backing
        // PV is driver-managed — its handle must never arrive via the
        // provisioner. Refuse rather than tear down under an aliased name.
        if spdk_csi_driver::identity::parse_backing_handle(&volume_id).is_some() {
            return Err(tonic::Status::invalid_argument(format!(
                "refusing DeleteVolume for NFS backing handle {} — backing volumes are driver-managed (deleted with their user volume)",
                volume_id
            )));
        }

        // Delete NFS server pod if this is an NFS-enabled volume
        // This is safe to call even if pod doesn't exist
        let _ = spdk_csi_driver::rwx_nfs::delete_nfs_server_pod(
            self.driver.kube_client.clone(),
            &volume_id
        ).await;
        
        // Check if this is a multi-replica volume
        match self.driver.get_replicas_from_pv(&volume_id).await {
            Ok(Some(replicas)) => {
                // MULTI-REPLICA: Delete all replicas
                println!("📊 [CONTROLLER] Deleting multi-replica volume ({} replicas)", replicas.len());

                // The one wrapper→inner conversion for this delete path
                // (backing handles were refused above, so this is a no-op
                // normalization — the typed id is the domain proof).
                let sid = spdk_csi_driver::identity::StorageId::of_handle(&volume_id);

                // Delete each replica lvol
                for (i, replica) in replicas.iter().enumerate() {
                    println!("🗑️ [CONTROLLER] Deleting replica {} on node {}",
                             i + 1, replica.node_name);

                    // GRACEFUL DELETION: Check if backing storage exists before attempting delete
                    // This handles: memory disk destroyed, NVMe failed, node offline
                    match self.driver.check_backing_storage_exists(&replica.node_name, &replica.lvol_uuid).await {
                        Ok(true) => {
                            // Storage exists - proceed with normal deletion
                            match self.driver.delete_lvol(&replica.node_name, &replica.lvol_uuid).await {
                                Ok(()) => println!("✅ Deleted replica {} (UUID: {})", i + 1, replica.lvol_uuid),
                                Err(e) => println!("⚠️ Failed to delete replica {}: {}", i + 1, e),
                            }
                        }
                        Ok(false) => {
                            // Storage already gone (memory disk destroyed, NVMe failed, etc.)
                            println!("ℹ️ [CONTROLLER] Replica {} backing storage already gone (UUID: {})", i + 1, replica.lvol_uuid);
                            println!("   This can happen when: memory disk destroyed, NVMe failed, or node offline");
                            // Continue - this is fine, storage is already cleaned up
                        }
                        Err(e) => {
                            // Could not determine storage status - log and continue
                            println!("⚠️ [CONTROLLER] Could not check replica {} storage status: {}", i + 1, e);
                        }
                    }

                    // Cleanup NVMe-oF leg exports, both id domains (F45 S5:
                    // the alias shape `…:volume:<vol>:replica:<i>` this used
                    // to delete is minted by NOTHING — live leg exports leaked
                    // until the orphan sweep condemned them). replica_export_nqn
                    // is the canonical inner-domain shape; the legacy wrapper
                    // shape covers exports minted by pre-F46 stage-side code.
                    let nqn = spdk_csi_driver::identity::replica_export_nqn(&sid, i);
                    let _ = self.driver.remove_nvmeof_target(&replica.node_name, &nqn).await;
                    let legacy = spdk_csi_driver::identity::legacy_replica_export_nqn(&sid, i);
                    let _ = self.driver.remove_nvmeof_target(&replica.node_name, &legacy).await;
                }

                // F51: the loop above deletes by the UUID recorded on the PV,
                // which a catch-up rebuild invalidates — the leg comes back
                // under the same NAME with a new uuid, `check_exists` says
                // "already gone", and the whole replica is skipped. Nothing
                // above looks at `epoch-<vol>-<n>` snapshots at all. Sweep
                // each replica node by name to catch both; the orphan sweep
                // would eventually reap them (60s tick, 3 strikes), but the
                // delete path should not be leaning on its own backstop.
                let mut swept_nodes: std::collections::HashSet<&str> = Default::default();
                let (mut swept, mut stuck) = (0usize, 0usize);
                for replica in replicas.iter() {
                    if !swept_nodes.insert(replica.node_name.as_str()) {
                        continue;
                    }
                    let (d, f) = self.driver.sweep_volume_lvols(&replica.node_name, &sid).await;
                    swept += d;
                    stuck += f;
                }
                if swept > 0 || stuck > 0 {
                    println!("🧹 [CONTROLLER] Teardown sweep: {} residual lvol(s) deleted, {} left to the orphan sweep",
                             swept, stuck);
                }

                println!("✅ [CONTROLLER] Multi-replica volume deleted: {} ({} replicas, {} residual lvols swept)",
                         volume_id, replicas.len(), swept);
                self.driver.role_resolver.invalidate(&volume_id);
                return Ok(tonic::Response::new(spdk_csi_driver::csi::DeleteVolumeResponse {}));
            }
            Ok(None) => {
                // SINGLE REPLICA: Use existing logic
                println!("📊 [CONTROLLER] Single-replica volume");
            }
            Err(e) if spdk_csi_driver::driver::is_pv_not_found(e.as_ref()) => {
                // No PV names this volume (a successful list proved it), so
                // nothing records where its lvols are: find them by name on
                // every node. This arm used to return success without
                // looking, which left every lvol of a PV-less delete on disk
                // until the orphan sweep came by (csi-sanity, 2026-10-28).
                self.driver.role_resolver.invalidate(&volume_id);
                if spdk_csi_driver::identity::parse_backing_handle(&volume_id).is_some() {
                    println!("ℹ️  [CONTROLLER] No PV for backing handle {}: its lvols are the user volume's, not this handle's", volume_id);
                    return Ok(tonic::Response::new(spdk_csi_driver::csi::DeleteVolumeResponse {}));
                }
                let sid = spdk_csi_driver::identity::StorageId::of_handle(&volume_id);
                return match self.driver.delete_unrecorded_volume_lvols(&sid).await {
                    Ok(n) => {
                        println!("✅ [CONTROLLER] Volume {} had no PV: {} lvol(s) found by name and deleted", volume_id, n);
                        Ok(tonic::Response::new(spdk_csi_driver::csi::DeleteVolumeResponse {}))
                    }
                    Err(why) => Err(tonic::Status::unavailable(format!(
                        "volume {volume_id} has no PV and {why}; retry"
                    ))),
                };
            }
            Err(e) => {
                // A failed read proves nothing about the volume: answering
                // success here let the CO forget a volume whose lvols were
                // never looked at.
                return Err(tonic::Status::unavailable(format!(
                    "cannot read the PV of {volume_id} to find its replicas ({e}); not deleting blind -- retry"
                )));
            }
        }

        // SINGLE REPLICA deletion logic (existing code)
        let volume_info = match self.driver.get_volume_info(&volume_id).await {
            Ok(info) => info,
            Err(e) => {
                println!("⚠️ [CONTROLLER] Volume not found (may already be deleted): {}", e);
                // Not an error - idempotent delete
                self.driver.role_resolver.invalidate(&volume_id);
                return Ok(tonic::Response::new(spdk_csi_driver::csi::DeleteVolumeResponse {}));
            }
        };

        println!("📊 [CONTROLLER] Deleting volume on node: {}", volume_info.node_name);

        // GRACEFUL DELETION: Check if backing storage exists before attempting delete
        // This handles: memory disk destroyed, NVMe failed, node offline
        let storage_exists = match self.driver.check_backing_storage_exists(&volume_info.node_name, &volume_info.lvol_uuid).await {
            Ok(exists) => exists,
            Err(e) => {
                println!("⚠️ [CONTROLLER] Could not check storage status (assuming exists): {}", e);
                true // Assume exists on error - let normal deletion flow handle it
            }
        };

        if !storage_exists {
            // Storage already gone (memory disk destroyed, NVMe failed, node offline, etc.)
            println!("ℹ️ [CONTROLLER] Backing storage already gone for volume: {}", volume_id);
            println!("   This can happen when:");
            println!("   - Memory disk was destroyed (SPDK pod restart)");
            println!("   - NVMe disk failed or was removed");
            println!("   - Node is offline or unreachable");
            println!("✅ [CONTROLLER] Treating as successful deletion (storage already cleaned up)");

            // Still clean up any NVMe-oF targets that might exist on other nodes
            let nqn = spdk_csi_driver::identity::volume_nqn(&volume_id);
            let _ = self.driver.remove_nvmeof_target(&volume_info.node_name, &nqn).await;

            self.driver.role_resolver.invalidate(&volume_id);
            return Ok(tonic::Response::new(spdk_csi_driver::csi::DeleteVolumeResponse {}));
        }

        // Storage exists - proceed with normal deletion flow

        // DEFENSIVE CLEANUP: Check if volume is still staged (NodeUnstageVolume may not have been called)
        // This happens when PVC is deleted before VolumeAttachment, causing kubelet to skip NodeUnstageVolume
        println!("🔍 [CONTROLLER] Checking if volume is still staged on node (defensive cleanup)...");

        let ublk_id = self.driver.generate_ublk_id(&volume_id);

        if let Err(e) = self.driver.force_unstage_volume_if_needed(&volume_info.node_name, &volume_id, ublk_id).await {
            println!("⚠️ [CONTROLLER] Force unstaging failed (may not be staged): {}", e);
            // Continue - this is best-effort cleanup
        }

        // Now safe to delete the logical volume on the storage node
        match self.driver.delete_lvol(&volume_info.node_name, &volume_info.lvol_uuid).await {
            Ok(_) => {
                println!("✅ [CONTROLLER] Logical volume deleted successfully");
            }
            Err(e) => {
                // Check if error is "Device or resource busy" - this means volume is still mounted
                let error_msg = format!("{}", e);
                if error_msg.contains("Device or resource busy") || error_msg.contains("busy") {
                    println!("❌ [CONTROLLER] Lvol deletion failed - volume still in use!");
                    println!("🔍 [CONTROLLER] This usually means:");
                    println!("   1. Volume is still mounted somewhere");
                    println!("   2. ublk device still exists and has active I/O");
                    println!("   3. NodeUnstageVolume was not called by kubelet");
                    println!("⚠️ [CONTROLLER] Retrying with more aggressive cleanup...");

                    // Try one more time with explicit cleanup
                    if let Err(cleanup_err) = self.driver.force_cleanup_volume(&volume_info.node_name, &volume_id, ublk_id).await {
                        println!("❌ [CONTROLLER] Aggressive cleanup also failed: {}", cleanup_err);
                        return Err(tonic::Status::internal(format!("Failed to delete volume (still in use): {}", e)));
                    }

                    // Retry lvol deletion after cleanup
                    match self.driver.delete_lvol(&volume_info.node_name, &volume_info.lvol_uuid).await {
                        Ok(_) => println!("✅ [CONTROLLER] Lvol deleted after aggressive cleanup"),
                        Err(retry_err) => {
                            println!("❌ [CONTROLLER] Lvol deletion still failed: {}", retry_err);
                            return Err(tonic::Status::internal(format!("Failed to delete volume: {}", retry_err)));
                        }
                    }
                } else if error_msg.contains("No such device") || error_msg.contains("not found") || error_msg.contains("does not exist") {
                    // Storage disappeared between our check and deletion attempt
                    // This is fine - treat as successful deletion
                    println!("ℹ️ [CONTROLLER] Storage disappeared during deletion (race condition) - treating as success");
                } else {
                    println!("❌ [CONTROLLER] Failed to delete logical volume: {}", e);
                    return Err(tonic::Status::internal(format!("Failed to delete volume: {}", e)));
                }
            }
        }

        // Clean up any NVMe-oF targets that might still exist
        let nqn = spdk_csi_driver::identity::volume_nqn(&volume_id);
        if let Err(e) = self.driver.remove_nvmeof_target(&volume_info.node_name, &nqn).await {
            println!("⚠️ [CONTROLLER] Failed to remove NVMe-oF target (may not exist): {}", e);
            // Continue anyway - best effort cleanup
        }

        println!("✅ [CONTROLLER] Volume {} deleted successfully", volume_id);

        // Role-cache hygiene: volume ids are never reused, so this is
        // memory bookkeeping, not correctness (identity Phase 1).
        self.driver.role_resolver.invalidate(&volume_id);

        Ok(tonic::Response::new(spdk_csi_driver::csi::DeleteVolumeResponse {}))
    }

    async fn controller_publish_volume(
        &self,
        request: tonic::Request<spdk_csi_driver::csi::ControllerPublishVolumeRequest>,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::ControllerPublishVolumeResponse>, tonic::Status> {
        let req = request.into_inner();
        spdk_csi_driver::csi_args::controller_publish(&req)?;
        self.driver.require_node(&req.node_id).await?;
        let volume_id = req.volume_id.clone();
        let node_id = req.node_id.clone();
        
        // Handle synthetic volumeHandle for NFS PVs
        // NFS PV uses "nfs-server-{original_volume_id}" to avoid conflicts.
        // The storage id is derived from the HANDLE (identity Phase 1, audit
        // L5) — the `originalVolumeId` attr carries the same fact and is kept
        // as a transitional divergence assertion + debugging aid.
        let actual_volume_id = match spdk_csi_driver::identity::parse_backing_handle(&volume_id) {
            Some(storage_id) => {
                println!("📤 [CONTROLLER] NFS PV detected: {} → original volume: {}", volume_id, storage_id);
                storage_id.to_string()
            }
            None => volume_id.clone(),
        };
        
        println!("📤 [CONTROLLER] Publishing volume {} to node {}", actual_volume_id, node_id);

        let mut publish_context = std::collections::HashMap::new();

        // -------------------------------------------------------------
        // pNFS branch — pNFS volumes have no per-node attach state (the
        // kernel client mounts the MDS export by name in NodePublish),
        // but the external-attacher still drives ControllerPublishVolume
        // because attachRequired is driver-global and the SPDK path
        // needs it. Without this early return the pNFS PV falls through
        // to the SPDK PV-metadata lookup, which cannot succeed ("PV
        // found but missing flint metadata" — found live on runn,
        // 2026-07-06, first cluster with a real attacher in the loop).
        // -------------------------------------------------------------
        if req.volume_context.contains_key(spdk_csi_driver::pnfs_csi::ctx_keys::MDS_IP) {
            publish_context.insert("volumeType".to_string(), "pnfs".to_string());
            publish_context.insert("volumeId".to_string(), volume_id.clone());
            // pNFS Kerberos (chart pnfs.kerberos): the name of the MDS
            // shard serving this volume, which the node maps the MDS IP to
            // before a sec=krb5* mount so rpc.gssd asks for that shard's
            // principal (`nfs_krb5::prepare_pnfs_node_mount`). Absent with
            // it off (PNFS_KRB5_MDS_NAME_BASE unset).
            if let Some(name) = spdk_csi_driver::nfs_krb5::pnfs_mds_server_name_from_env(&volume_id) {
                publish_context.insert(spdk_csi_driver::nfs_krb5::SERVER_NAME_CONTEXT.to_string(), name);
            }

            // Block-class volumes DO have per-node attach state (design
            // doc §5, "per-node hostnqn registration via
            // ControllerPublish"): the MDS must admit the node's NQN
            // onto the export allow-list BEFORE NodeStage's `nvme
            // connect` — the allow-list is default-closed, and the
            // LAYOUTGET-time admission arrives too late (the session
            // must exist before the kernel's first device resolution).
            // The answered session coordinates ride publish_context to
            // NodeStage, which is exactly what publish_context is for.
            let is_block = req.volume_context
                .get(spdk_csi_driver::pnfs_csi::ctx_keys::LAYOUT)
                .map(String::as_str)
                == Some("block");
            if is_block {
                let Some(shards) = self.pnfs_csi.as_ref() else {
                    return Err(tonic::Status::failed_precondition(
                        "pnfs-block volume but pNFS is not enabled on this controller \
                         (FLINT_PNFS_MDS_ENDPOINT unset)",
                    ));
                };
                // ASK THE OWNER, THEN ITS SIBLINGS. A composer death
                // takes out precisely this volume's shard (shard and
                // target share a node), and this is the verb a
                // RESTARTING POD calls — so without the fan-out the pod
                // can never come back while that node is gone, even
                // though a survivor holds the bytes and the node lane
                // would happily redirect to it.
                let (owner, bare_id, candidates) =
                    shards.route_with_siblings(&volume_id).map_err(|e| {
                        tonic::Status::failed_precondition(format!("pNFS sharding: {e}"))
                    })?;
                let mut attached = None;
                let mut last_transport: Option<String> = None;
                for (i, (shard, client)) in candidates.iter().enumerate() {
                    match client.attach_block_node(bare_id, &node_id).await {
                        Ok(attach) => {
                            if i > 0 {
                                println!(
                                    "🧭 [pNFS-BLOCK] '{}' attach answered by shard {} after \
                                     owner shard {} did not — the witness is shared, so any \
                                     live shard can place this volume",
                                    bare_id, shard, owner
                                );
                            }
                            attached = Some((*shard, attach));
                            break;
                        }
                        // Only an unreachable shard is worth asking the
                        // next one about.
                        Err(spdk_csi_driver::pnfs_csi::PnfsError::Transport(m)) => {
                            last_transport = Some(m);
                        }
                        // AN MDS REFUSAL IS A VERDICT, AND IT STOPS THE
                        // FAN-OUT. A fenced node above all: the fence
                        // guard lives in the SHARED witness, so every
                        // shard returns the same answer, and walking on
                        // to ask another one could only ever launder a
                        // refusal into an admission.
                        Err(e) => {
                            return Err(tonic::Status::failed_precondition(format!(
                                "AttachBlockNode refused: {e}"
                            )));
                        }
                    }
                }
                match attached {
                    Some((shard, attach)) => {
                        println!(
                            "🔌 [pNFS-BLOCK] node {} admitted to '{}' (shard {}): {}:{} {}",
                            node_id, bare_id, shard, attach.traddr, attach.trsvcid,
                            attach.subnqn
                        );
                        attach.stamp(&mut publish_context);
                    }
                    // Every shard unreachable: retryable, as before —
                    // the attacher re-drives.
                    None => {
                        return Err(tonic::Status::unavailable(format!(
                            "AttachBlockNode transport (retryable) — none of {} shard(s) \
                             answered; last error: {}",
                            candidates.len(),
                            last_transport.unwrap_or_else(|| "none tried".into())
                        )));
                    }
                }
            } else {
                println!("📡 [pNFS] Volume {} needs no attach — returning no-op publish", volume_id);
            }
            return Ok(tonic::Response::new(
                spdk_csi_driver::csi::ControllerPublishVolumeResponse { publish_context },
            ));
        }

        // Contract R1: generation-before-authority. Publishing IS the attach
        // grant — bump the chain generation FIRST, so any destructive flow
        // that captured the prior generation (phantom hygiene, guarded
        // unstage) fails its pre-commit re-check instead of destroying a
        // chain the new consumer is about to build on. Best-effort on a
        // MISSING PV (statically provisioned edge), gating on API errors —
        // an ungranted retry beats an unfenced grant.
        match spdk_csi_driver::replica_sync::bump_chain_generation(
            &self.driver.kube_client,
            &actual_volume_id,
        )
        .await
        {
            Ok(gen) => {
                println!("🔢 [CONTROLLER] chain-gen bumped to {} before attach grant", gen);
            }
            Err(e) if e.contains("PV get failed") && e.contains("NotFound") => {
                println!("ℹ️ [CONTROLLER] chain-gen skipped (no PV object): {}", e);
            }
            Err(e) => {
                return Err(tonic::Status::unavailable(format!(
                    "chain-gen bump failed before attach grant (retryable): {e}"
                )));
            }
        }

        // Check if this is a ROX (ReadOnlyMany) or RWX (ReadWriteMany) volume
        let is_rox = req.volume_capability.as_ref()
            .and_then(|cap| cap.access_mode.as_ref())
            .map(|am| {
                use spdk_csi_driver::csi::volume_capability::access_mode::Mode;
                am.mode == Mode::MultiNodeReaderOnly as i32
            })
            .unwrap_or(false);
        
        let is_rwx = req.volume_context
            .get(spdk_csi_driver::rwx_nfs::NFS_ENABLED_KEY)
            .map(|v| v == "true")
            .unwrap_or(false);

        let is_emptydir_nfs = req.volume_context
            .get("nfs.chert.us/backend")
            .map(|v| v == "emptydir")
            .unwrap_or(false);

        // Seed the role cache from the CreateVolume-stamped hint — the later
        // context-free RPCs then classify without a PV read. (The Phase-3
        // transitional divergence assertion earned removal: zero hits across
        // the full runk campaign, 2026-07-04.)
        if let Some(hint) = spdk_csi_driver::identity::role_hint_from_context(&req.volume_context) {
            self.driver.role_resolver.seed(&actual_volume_id, hint);
        }

        // NFS path: RWX, ROX, or emptyDir-backed volumes
        if is_rox || is_rwx || is_emptydir_nfs {
            if is_emptydir_nfs {
                println!("📡 [NFS-EMPTYDIR] Volume {} using NFS with emptyDir backend", volume_id);
            } else if is_rox {
                println!("🔒 [ROX] ReadOnlyMany volume detected - using NFS (read-only)");
            } else {
                println!("🔄 [RWX] ReadWriteMany volume detected - using NFS (read-write)");
            }
            println!("   Volume ID: {}", volume_id);
            println!("   Node requesting: {}", node_id);

            let nfs_backend = if is_emptydir_nfs {
                spdk_csi_driver::rwx_nfs::NfsBackend::EmptyDir
            } else {
                spdk_csi_driver::rwx_nfs::NfsBackend::Pvc
            };

            let replica_nodes = if is_emptydir_nfs {
                vec![node_id.clone()]
            } else {
                match spdk_csi_driver::rwx_nfs::parse_replica_nodes(&req.volume_context) {
                    Ok(nodes) => nodes,
                    Err(e) => {
                        println!("❌ [RWX] Failed to parse replica nodes: {}", e);
                        return Err(e);
                    }
                }
            };
            
            // Check if NFS pod already exists. A Terminating pod is NOT
            // reusable (drill A′): wait bounded for it to exit so the
            // deterministic name frees up, then create fresh.
            let pod_exists = match spdk_csi_driver::rwx_nfs::nfs_pod_liveness(
                self.driver.kube_client.clone(),
                &volume_id
            ).await? {
                spdk_csi_driver::rwx_nfs::NfsPodLiveness::Present => true,
                spdk_csi_driver::rwx_nfs::NfsPodLiveness::Absent => false,
                spdk_csi_driver::rwx_nfs::NfsPodLiveness::Dead => {
                    println!("💀 [RWX] NFS server pod is TERMINAL (evicted/failed) — deleting the corpse and recreating (F35)");
                    if !spdk_csi_driver::rwx_nfs::delete_dead_nfs_pod(
                        self.driver.kube_client.clone(),
                        &volume_id,
                    ).await {
                        println!("⚠️ [RWX] dead NFS server pod not gone after 30s — letting the CO retry");
                    }
                    false
                }
                spdk_csi_driver::rwx_nfs::NfsPodLiveness::Terminating => {
                    println!("⏳ [RWX] Existing NFS server pod is Terminating — waiting for it to exit before recreating");
                    if !spdk_csi_driver::rwx_nfs::wait_for_nfs_pod_gone(
                        self.driver.kube_client.clone(),
                        &volume_id,
                        90,
                    ).await {
                        println!("⚠️ [RWX] NFS server pod still Terminating after 90s — creation will conflict; letting the CO retry");
                    }
                    false
                }
            };

            if !pod_exists {
                println!("🚀 [NFS] Creating NFS server pod for volume: {}", volume_id);
                
                // Create NFS server infrastructure (RWO PVC/PV + Pod)
                // Get capacity from volume_context
                let capacity_bytes = req.volume_context
                    .get("size")
                    .and_then(|s| {
                        if s.ends_with("Gi") {
                            s.trim_end_matches("Gi").parse::<i64>().ok().map(|v| v * 1024 * 1024 * 1024)
                        } else {
                            s.parse::<i64>().ok()
                        }
                    })
                    .unwrap_or(1073741824); // Default 1GB if missing
                
                spdk_csi_driver::rwx_nfs::create_nfs_server_pod(
                    self.driver.kube_client.clone(),
                    &volume_id,
                    &replica_nodes,
                    &req.volume_context,
                    capacity_bytes,
                    is_rox,
                    nfs_backend.clone(),
                ).await?;
            } else {
                println!("ℹ️  [RWX] NFS server pod already exists for volume: {}", volume_id);
            }
            
            // Wait for NFS pod to be ready and get its IP
            println!("⏳ [RWX] Waiting for NFS pod to be ready...");
            let (nfs_node, nfs_ip) = spdk_csi_driver::rwx_nfs::wait_for_nfs_pod_ready(
                self.driver.kube_client.clone(),
                &volume_id
            ).await?;
            
            println!("✅ [RWX] NFS server ready at {}:{}", nfs_ip, 2049);
            
            // Add NFS connection info to publish_context
            publish_context.insert("nfs.chert.us/server-ip".to_string(), nfs_ip);
            publish_context.insert("nfs.chert.us/server-node".to_string(), nfs_node);
            publish_context.insert("nfs.chert.us/export-path".to_string(), 
                                   format!("/exports/{}", volume_id));
            publish_context.insert("nfs.chert.us/port".to_string(), "2049".to_string());
            // The name its Kerberos key is for: the node maps the IP to it.
            if let Some(name) = spdk_csi_driver::rwx_nfs::nfs_pod_krb5_server_name(
                self.driver.kube_client.clone(),
                &volume_id,
            ).await {
                publish_context.insert(spdk_csi_driver::nfs_krb5::SERVER_NAME_CONTEXT.to_string(), name);
            }
            
            // For RWX volumes, we don't need to setup NVMe-oF to client nodes
            // Client nodes will mount NFS instead
            publish_context.insert("volumeType".to_string(), "nfs".to_string());
            publish_context.insert("volumeId".to_string(), volume_id.clone());
            
            println!("✅ [CONTROLLER] NFS volume {} published successfully", volume_id);
            
            let response = spdk_csi_driver::csi::ControllerPublishVolumeResponse {
                publish_context,
            };
            
            return Ok(tonic::Response::new(response));
        }

        // Check if this is a multi-replica volume
        // Use actual_volume_id to query the real volume's metadata
        match self.driver.get_replicas_from_pv(&actual_volume_id).await {
            Ok(Some(replicas)) => {
                // MULTI-REPLICA: Store replicas as JSON for NodeStage
                println!("📊 [CONTROLLER] Multi-replica volume with {} replicas", replicas.len());
                
                let replicas_json = serde_json::to_string(&replicas)
                    .map_err(|e| tonic::Status::internal(format!("Failed to serialize replicas: {}", e)))?;
                
                publish_context.insert("volumeType".to_string(), "multi-replica".to_string());
                publish_context.insert("replicas".to_string(), replicas_json);
                publish_context.insert("volumeId".to_string(), volume_id.clone());
            }
            Ok(None) => {
                // SINGLE REPLICA: Use existing logic
                // Use actual_volume_id to query the real volume's metadata
                let volume_info = match self.driver.get_volume_info(&actual_volume_id).await {
                    Ok(info) => info,
                    Err(e) => {
                        println!("❌ [CONTROLLER] Failed to get volume info: {}", e);
                        return Err(tonic::Status::not_found(format!("Volume not found: {}", e)));
                    }
                };

                println!("📊 [CONTROLLER] Single-replica volume on node {}", volume_info.node_name);

                // Check if pod is on the same node as the logical volume
                // Note: ROX volumes are now handled via NFS (see earlier check), not here
                if volume_info.node_name == node_id {
                    println!("✅ [CONTROLLER] Volume is local to node - no NVMe-oF needed");
                    
                    // Store volume info in publish context for NodeStage
                    publish_context.insert("volumeType".to_string(), "local".to_string());
                    publish_context.insert("bdevName".to_string(), volume_info.lvol_uuid.clone());
                    publish_context.insert("lvsName".to_string(), volume_info.lvs_name.clone());
                } else {
                    println!("🌐 [CONTROLLER] Volume is remote - setting up NVMe-oF");
                    
                    // Construct bdev name for lvol
                    let bdev_name = volume_info.lvol_uuid.clone();
                    
                    // Setup NVMe-oF target on the node hosting the logical
                    // volume. The consumer is the node the pod runs on
                    // (req.node_id) — fencing admits that host, not this
                    // controller.
                    let conn_info = match self.driver.setup_nvmeof_target_on_node(
                        &volume_info.node_name,
                        &bdev_name,
                        &volume_id,
                        &node_id
                    ).await {
                        Ok(info) => info,
                        Err(e) => {
                            println!("❌ [CONTROLLER] Failed to setup NVMe-oF target: {}", e);
                            return Err(tonic::Status::internal(format!("Failed to setup NVMe-oF: {}", e)));
                        }
                    };

                    println!("✅ [CONTROLLER] NVMe-oF target ready: {}", conn_info.nqn);

                    // Store connection info in publish context for NodeStage
                    publish_context.insert("volumeType".to_string(), "remote".to_string());
                    publish_context.insert("nqn".to_string(), conn_info.nqn.clone());
                    publish_context.insert("targetIp".to_string(), conn_info.target_ip.clone());
                    publish_context.insert("targetPort".to_string(), conn_info.target_port.to_string());
                    publish_context.insert("transport".to_string(), conn_info.transport.clone());
                    publish_context.insert("storageNode".to_string(), volume_info.node_name.clone());
                }

                publish_context.insert("volumeId".to_string(), volume_id.clone());
            }
            Err(e) => {
                println!("❌ [CONTROLLER] Failed to get volume replicas: {}", e);
                return Err(tonic::Status::not_found(format!("Volume not found: {}", e)));
            }
        }

        println!("✅ [CONTROLLER] Volume {} published successfully", volume_id);
        
        let response = spdk_csi_driver::csi::ControllerPublishVolumeResponse {
            publish_context,
        };
        
        Ok(tonic::Response::new(response))
    }

    async fn controller_unpublish_volume(
        &self,
        request: tonic::Request<spdk_csi_driver::csi::ControllerUnpublishVolumeRequest>,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::ControllerUnpublishVolumeResponse>, tonic::Status> {
        let req = request.into_inner();
        spdk_csi_driver::csi_args::controller_unpublish(&req)?;
        let volume_id = req.volume_id.clone();
        let node_id = req.node_id.clone();
        
        println!("📥 [CONTROLLER] Unpublishing volume {} from node {:?}", volume_id, node_id);

        // -------------------------------------------------------------
        // pNFS branch — a shard-pinned id (`~m<shard>`) is only ever
        // minted by the pNFS create path (same classifier as
        // DeleteVolume; this RPC carries no volume_context). pNFS
        // volumes own no SPDK objects, so this returns early either
        // way; block-class volumes first withdraw the node's host
        // admission (the DetachBlockNode inverse of the publish-time
        // attach) so a departed node's NQN does not stay on the export
        // allow-list forever.
        // -------------------------------------------------------------
        if spdk_csi_driver::pnfs_csi::parse_shard_suffix(&volume_id).is_some() {
            if let Some(shards) = self.pnfs_csi.as_ref() {
                if !node_id.is_empty() {
                    // Class from the live PV. Unreadable/absent PV ⇒ skip
                    // the detach rather than fail the unpublish: if the
                    // volume is mid-delete, DeleteVolume's drop_volume
                    // sweeps the attach rows; if not, the next fence or
                    // reconcile pass converges. Loud either way.
                    match self.driver.pnfs_layout_of_handle(&volume_id).await {
                        Ok(Some(layout)) if layout == "block" => {
                            // Owner first, then siblings: the admission
                            // being withdrawn lives in the SHARED
                            // witness, so any live shard can drop it —
                            // and if the owner is the node that just
                            // died, only a sibling can.
                            let (owner, bare_id, candidates) = shards
                                .route_with_siblings(&volume_id)
                                .map_err(|e| {
                                    tonic::Status::failed_precondition(format!(
                                        "pNFS sharding: {e}"
                                    ))
                                })?;
                            let mut detached = false;
                            let mut last: Option<String> = None;
                            for (i, (shard, client)) in candidates.iter().enumerate() {
                                match client.detach_block_node(bare_id, &node_id).await {
                                    Ok(detail) => {
                                        if i > 0 {
                                            println!(
                                                "🧭 [pNFS-BLOCK] '{}' detach answered by \
                                                 shard {} after owner shard {} did not",
                                                bare_id, shard, owner
                                            );
                                        }
                                        println!("🔌 [pNFS-BLOCK] shard {}: {}", shard, detail);
                                        detached = true;
                                        break;
                                    }
                                    Err(e) => last = Some(e.to_string()),
                                }
                            }
                            // A dead MDS must not orphan the admission
                            // silently — Unavailable makes the attacher
                            // re-drive until the detach lands.
                            if !detached {
                                return Err(tonic::Status::unavailable(format!(
                                    "DetachBlockNode (retryable) — none of {} shard(s) \
                                     answered; last error: {}",
                                    candidates.len(),
                                    last.unwrap_or_else(|| "none tried".into())
                                )));
                            }
                        }
                        Ok(_) => {}
                        Err(e) => println!(
                            "⚠️ [pNFS] cannot classify {} for detach ({}) — skipping \
                             host-admission withdrawal (drop_volume or the next \
                             reconcile converges it)",
                            volume_id, e
                        ),
                    }
                }
            }
            println!("✅ [CONTROLLER] pNFS volume {} unpublished", volume_id);
            return Ok(tonic::Response::new(
                spdk_csi_driver::csi::ControllerUnpublishVolumeResponse {},
            ));
        }

        // Get volume information
        let volume_info = match self.driver.get_volume_info(&volume_id).await {
            Ok(info) => info,
            Err(e) => {
                println!("⚠️ [CONTROLLER] Volume not found (may already be deleted): {}", e);
                // Not an error - volume might already be deleted
                return Ok(tonic::Response::new(spdk_csi_driver::csi::ControllerUnpublishVolumeResponse {}));
            }
        };

        // If node_id is specified and volume is remote, we need to cleanup
        if !node_id.is_empty() {
            // SHARED-VOLUME CLASSIFICATION — the ControllerUnpublish side of
            // the d7490de access-modes fix. RWX/ROX consumers are NFS
            // *clients*: they never had a block path, and the volume-level
            // NVMe-oF target is the NFS server's live backing export.
            // Removing it when a client departs strands the server's kernel
            // initiator in a reconnect loop against a vanished subsystem
            // with its dirty journal pinned in D-state — the server pod is
            // then unkillable until ctrl_loss_tmo (~10 min; observed live
            // on the v1.5.0 gate teardown). Shared volumes keep their
            // target: DeleteVolume owns its teardown, ordered after the
            // server pod exits. Backing handles (`nfs-server-…`) ARE the
            // block path and self-identify by prefix, no API read needed.
            let vref = match self.driver.role_resolver.volume_ref(&volume_id).await {
                Ok(v) => v,
                Err(e) => {
                    println!(
                        "⚠️ [CONTROLLER] Could not read PV access modes ({}); assuming RWO fencing semantics",
                        e.reason
                    );
                    e.default_block()
                }
            };
            if !vref.has_block_path() {
                println!(
                    "📡 [CONTROLLER] Shared (RWX/ROX) volume — departing node {} is an NFS client; leaving the backing NVMe-oF target alone",
                    node_id
                );
            } else if volume_info.node_name != node_id {
                println!("🧹 [CONTROLLER] Volume is remote - cleaning up NVMe-oF connections");

                // Target NQN keys on the RAW handle (a backing attachment's
                // target is `…:volume:nfs-server-<id>`), not the storage id.
                let nqn = spdk_csi_driver::identity::volume_nqn(&volume_id);

                // Disconnect from NVMe-oF target on the node where pod was running
                // Note: We need to create a temporary driver instance for the target node
                // For now, we'll use the controller's node_id since this is a cleanup operation
                println!("🔌 [CONTROLLER] Note: NVMe disconnection handled by NodeUnpublish on node {}", node_id);

                // Remove the NVMe-oF target from the storage node
                if let Err(e) = self.driver.remove_nvmeof_target(&volume_info.node_name, &nqn).await {
                    println!("⚠️ [CONTROLLER] Failed to remove NVMe-oF target (continuing): {}", e);
                }
            } else {
                println!("ℹ️ [CONTROLLER] Volume is local - no NVMe-oF cleanup needed");
            }
        }

        println!("✅ [CONTROLLER] Volume {} unpublished successfully", volume_id);
        
        Ok(tonic::Response::new(spdk_csi_driver::csi::ControllerUnpublishVolumeResponse {}))
    }

    async fn validate_volume_capabilities(
        &self,
        request: tonic::Request<spdk_csi_driver::csi::ValidateVolumeCapabilitiesRequest>,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::ValidateVolumeCapabilitiesResponse>, tonic::Status> {
        use spdk_csi_driver::csi::volume_capability::access_mode::Mode;
        
        let req = request.into_inner();
        spdk_csi_driver::csi_args::validate_volume_capabilities(&req)?;
        println!("🔵 [CONTROLLER] ValidateVolumeCapabilities for volume: {}", req.volume_id);
        
        // Check if volume exists. A replicated volume has a replica list,
        // not the single-replica attributes get_volume_info reads: it used
        // to answer NOT_FOUND for every r2/r3 volume (csi-sanity r3).
        if !matches!(self.driver.get_replicas_from_pv(&req.volume_id).await, Ok(Some(_))) {
            self.driver.get_volume_info(&req.volume_id).await
                .map_err(|e| tonic::Status::not_found(format!("Volume not found: {}", e)))?;
        }
        
        // Supported access modes
        let supported_modes = vec![
            Mode::SingleNodeWriter,         // RWO - single node read-write
            Mode::SingleNodeSingleWriter,   // RWOP - single pod read-write (stricter than RWO)
            Mode::MultiNodeReaderOnly,      // ROX - multi-node read-only (via NFS)
            Mode::MultiNodeMultiWriter,     // RWX - multi-node read-write (via NFS)
        ];
        
        // Validate requested capabilities
        for cap in &req.volume_capabilities {
            if let Some(access_mode) = &cap.access_mode {
                let mode = Mode::try_from(access_mode.mode).unwrap_or(Mode::Unknown);
                if !supported_modes.contains(&mode) {
                    println!("⚠️ [CONTROLLER] Unsupported access mode: {:?}", mode);
                    return Ok(tonic::Response::new(
                        spdk_csi_driver::csi::ValidateVolumeCapabilitiesResponse {
                            confirmed: None,
                            message: format!("Access mode {:?} not supported", mode),
                        }
                    ));
                }
            }
        }
        
        // All capabilities are supported
        let confirmed = Some(spdk_csi_driver::csi::validate_volume_capabilities_response::Confirmed {
            volume_context: req.volume_context.clone(),
            volume_capabilities: req.volume_capabilities.clone(),
            parameters: req.parameters.clone(),
            mutable_parameters: req.mutable_parameters.clone(),
        });
        
        println!("✅ [CONTROLLER] Volume capabilities validated successfully");
        Ok(tonic::Response::new(
            spdk_csi_driver::csi::ValidateVolumeCapabilitiesResponse {
                confirmed,
                message: String::new(),
            }
        ))
    }

    async fn list_volumes(
        &self,
        _request: tonic::Request<spdk_csi_driver::csi::ListVolumesRequest>,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::ListVolumesResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("List volumes not implemented"))
    }

    async fn get_capacity(
        &self,
        _request: tonic::Request<spdk_csi_driver::csi::GetCapacityRequest>,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::GetCapacityResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("Get capacity not implemented"))
    }

    async fn controller_get_capabilities(
        &self,
        _request: tonic::Request<spdk_csi_driver::csi::ControllerGetCapabilitiesRequest>,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::ControllerGetCapabilitiesResponse>, tonic::Status> {
        println!("🔵 [GRPC] Controller.ControllerGetCapabilities called");
        use spdk_csi_driver::csi::{controller_service_capability::rpc::Type as RpcType, ControllerServiceCapability, controller_service_capability::Rpc};
        
        let capabilities = vec![
            ControllerServiceCapability {
                r#type: Some(spdk_csi_driver::csi::controller_service_capability::Type::Rpc(Rpc {
                    r#type: RpcType::CreateDeleteVolume as i32,
                })),
            },
            ControllerServiceCapability {
                r#type: Some(spdk_csi_driver::csi::controller_service_capability::Type::Rpc(Rpc {
                    r#type: RpcType::PublishUnpublishVolume as i32,
                })),
            },
            ControllerServiceCapability {
                r#type: Some(spdk_csi_driver::csi::controller_service_capability::Type::Rpc(Rpc {
                    r#type: RpcType::CreateDeleteSnapshot as i32,
                })),
            },
            ControllerServiceCapability {
                r#type: Some(spdk_csi_driver::csi::controller_service_capability::Type::Rpc(Rpc {
                    r#type: RpcType::CloneVolume as i32,
                })),
            },
            ControllerServiceCapability {
                r#type: Some(spdk_csi_driver::csi::controller_service_capability::Type::Rpc(Rpc {
                    r#type: RpcType::ExpandVolume as i32,
                })),
            },
        ];
        
        Ok(tonic::Response::new(spdk_csi_driver::csi::ControllerGetCapabilitiesResponse { capabilities }))
    }

    // ============= SNAPSHOT MODULE INTEGRATION =============
    // Delegate to SnapshotController (isolated snapshot module)
    async fn create_snapshot(
        &self,
        request: tonic::Request<spdk_csi_driver::csi::CreateSnapshotRequest>,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::CreateSnapshotResponse>, tonic::Status> {
        use spdk_csi_driver::snapshot::SnapshotController;
        spdk_csi_driver::csi_args::create_snapshot(request.get_ref())?;
        let snapshot_controller = SnapshotController::new(self.driver.clone());
        snapshot_controller.create_snapshot(request).await
    }

    async fn delete_snapshot(
        &self,
        request: tonic::Request<spdk_csi_driver::csi::DeleteSnapshotRequest>,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::DeleteSnapshotResponse>, tonic::Status> {
        use spdk_csi_driver::snapshot::SnapshotController;
        spdk_csi_driver::csi_args::delete_snapshot(request.get_ref())?;
        let snapshot_controller = SnapshotController::new(self.driver.clone());
        snapshot_controller.delete_snapshot(request).await
    }

    async fn list_snapshots(
        &self,
        request: tonic::Request<spdk_csi_driver::csi::ListSnapshotsRequest>,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::ListSnapshotsResponse>, tonic::Status> {
        use spdk_csi_driver::snapshot::SnapshotController;
        let snapshot_controller = SnapshotController::new(self.driver.clone());
        snapshot_controller.list_snapshots(request).await
    }
    // ============= END SNAPSHOT INTEGRATION =============

    async fn controller_expand_volume(
        &self,
        request: tonic::Request<spdk_csi_driver::csi::ControllerExpandVolumeRequest>,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::ControllerExpandVolumeResponse>, tonic::Status> {
        let req = request.into_inner();
        spdk_csi_driver::csi_args::controller_expand(&req)?;
        let volume_id = req.volume_id.clone();
        let new_size_bytes = req.capacity_range
            .ok_or_else(|| tonic::Status::invalid_argument("capacity_range is required"))?
            .required_bytes as u64;

        println!("📏 [CONTROLLER] Expanding volume {} to {} bytes", volume_id, new_size_bytes);

        // pNFS volumes don't support expansion yet. Shard-pinned ids
        // (`~m<shard>`) are pNFS by construction — refuse here with the
        // honest reason instead of falling through to the PV-name
        // lookup below, which would 404 (PV names lack the pin suffix)
        // and misreport the situation as "volume not found".
        // pNFS volumes route to the MDS. Directory volumes — the current
        // model — hold no per-volume size there, so this is a
        // metadata-only acknowledgement; legacy sparse-file volumes are
        // grown in place. This used to be an unconditional refusal,
        // which left the PVC stuck in `Resizing` forever over an
        // operation that had nothing to do: FAILED_PRECONDITION is final
        // for external-resizer, so the condition never cleared and the
        // only exit was editing the PVC back down.
        //
        // `node_expansion_required: false` — there is no filesystem on
        // the node to grow; the mount is a kernel NFS client.
        if spdk_csi_driver::pnfs_csi::parse_shard_suffix(&volume_id).is_some() {
            let pnfs = match self.pnfs_csi.as_ref() {
                Some(p) => p,
                None => {
                    return Err(tonic::Status::failed_precondition(
                        "volume looks like a pNFS volume but pNFS is not enabled \
                         on this driver (FLINT_PNFS_MDS_ENDPOINT unset)",
                    ));
                }
            };
            // `route` also strips the `~m<shard>` pin — the MDS knows the
            // volume by its bare name, and passing the pinned id would
            // 404 on a name that has never existed on disk.
            let (shard, shard_client, bare) = match pnfs.route(&volume_id) {
                Ok(c) => c,
                Err(e) => {
                    return Err(tonic::Status::failed_precondition(format!(
                        "pNFS sharding: {}", e
                    )));
                }
            };
            let to_err = |e: spdk_csi_driver::pnfs_csi::PnfsError| match e {
                spdk_csi_driver::pnfs_csi::PnfsError::Transport(m) => {
                    tonic::Status::unavailable(format!("pNFS transport: {}", m))
                }
                other => tonic::Status::failed_precondition(other.to_string()),
            };
            let mut attempt = shard_client
                .try_expand_volume(bare, new_size_bytes as u64)
                .await
                .map_err(to_err)?;
            // A COMPOSED volume serves min(legs), so it expands only as
            // far as its smallest copy — and a copy on another target is
            // reachable only from here. Grow the named legs, then ask
            // again. The MDS raises no ceiling until the array can
            // actually serve it, which is what keeps a one-leg ENOSPC
            // from becoming EIO at the tail of a volume the PVC says is
            // bigger.
            if let Err((msg, legs)) = &attempt {
                if legs.is_empty() {
                    return Err(tonic::Status::failed_precondition(msg.clone()));
                }
                println!("📏 [pNFS] {}: growing leg(s) {:?} first — {}", bare, legs, msg);
                let fleet = pnfs.block_fleet().await;
                // The composer's own name, so the peer's leg export
                // keeps admitting exactly it — the same argument that
                // placed the leg, because this is the same call.
                let Some(composer) = fleet
                    .iter()
                    .find(|h| h.shard == shard)
                    .map(|h| h.target_id.clone())
                    .filter(|t| !t.is_empty())
                else {
                    return Err(tonic::Status::unavailable(format!(
                        "cannot grow the legs of {bare}: MDS shard {shard} did not report its \
                         block export"
                    )));
                };
                for target in legs {
                    let Some(peer) =
                        fleet.iter().find(|h| h.target_id == *target).and_then(|h| pnfs.shard_at(h.shard))
                    else {
                        return Err(tonic::Status::unavailable(format!(
                            "leg target '{target}' of {bare} is unreachable — its copy cannot \
                             grow, so the volume cannot either"
                        )));
                    };
                    // The same idempotent call that placed the leg: it
                    // carries the leg's DESIRED size, so this grows it.
                    // Its own capacity gate runs there, on the target
                    // that would run out of room.
                    peer.host_block_leg(bare, new_size_bytes as u64, &composer)
                        .await
                        .map_err(to_err)?;
                }
                attempt = shard_client
                    .try_expand_volume(bare, new_size_bytes as u64)
                    .await
                    .map_err(to_err)?;
            }
            let recorded = match attempt {
                Ok(n) => n,
                Err((msg, _)) => return Err(tonic::Status::failed_precondition(msg)),
            };
            println!(
                "✅ [pNFS] Volume {} expanded to {} bytes (metadata-only; capacity is \
                 pool-side at the data servers)",
                volume_id, recorded,
            );
            return Ok(tonic::Response::new(
                spdk_csi_driver::csi::ControllerExpandVolumeResponse {
                    capacity_bytes: recorded as i64,
                    node_expansion_required: false,
                },
            ));
        }

        // Dispatch on PV volume_attributes rather than swallowing metadata-lookup errors:
        // a transient K8s API failure must not be mistaken for "this is an NFS volume"
        // and silently report expansion success on a real SPDK volume.
        use kube::Api;
        use k8s_openapi::api::core::v1::PersistentVolume;

        let pv_api: Api<PersistentVolume> = Api::all(self.driver.kube_client.clone());
        // F32 rule: resolve the PV via pv_name_of_handle — a backing
        // volumeHandle's PV lives under `flint-nfs-pv-…`, so a raw-handle
        // get 404s and would misreport the (refused) backing expand as
        // "volume not found" instead of stating the real policy.
        let pv_lookup_name = spdk_csi_driver::identity::pv_name_of_handle(&volume_id);
        let pv = match pv_api.get(&pv_lookup_name).await {
            Ok(pv) => pv,
            Err(kube::Error::Api(err)) if err.code == 404 => {
                return Err(tonic::Status::not_found(format!("Volume {} not found", volume_id)));
            }
            Err(e) => {
                return Err(tonic::Status::internal(format!(
                    "Failed to look up PV for volume {}: {}", volume_id, e
                )));
            }
        };

        let attrs = pv.spec.as_ref()
            .and_then(|spec| spec.csi.as_ref())
            .and_then(|csi| csi.volume_attributes.as_ref());

        let is_nfs_emptydir = attrs
            .and_then(|a| a.get("nfs.chert.us/backend"))
            .map(|v| v == "emptydir")
            .unwrap_or(false);

        if is_nfs_emptydir {
            println!("📏 [CONTROLLER] Volume {} is NFS emptyDir-backed — expansion is a no-op", volume_id);
            return Ok(tonic::Response::new(spdk_csi_driver::csi::ControllerExpandVolumeResponse {
                capacity_bytes: new_size_bytes as i64,
                node_expansion_required: false,
            }));
        }

        // Identity contract, audit L1: a shared (RWX/ROX) user handle has
        // no block-expand path here — growing the lvols alone half-applies
        // the operation (capacity reported, fs under the server's backing
        // attachment untouched) and the client-side NodeExpand can never
        // finish it. Refuse loudly instead. Failure default Block keeps
        // today's RWO behavior when the PV is unreadable.
        let vref = match self.driver.role_resolver.volume_ref(&volume_id).await {
            Ok(v) => v,
            Err(e) => {
                println!(
                    "⚠️ [CONTROLLER] Could not read PV access modes ({}); assuming RWO expand semantics",
                    e.reason
                );
                e.default_block()
            }
        };
        if let Some(reason) = spdk_csi_driver::identity::expand_refusal(&vref) {
            println!("📏 [CONTROLLER] Refusing expansion of {}: {}", volume_id, reason);
            return Err(tonic::Status::failed_precondition(format!(
                "Volume {}: {}", volume_id, reason
            )));
        }

        // v1.21.0 (F43 ordering constraint, C1): every expand that reaches
        // a mutation path runs under the volume's claim as OP_EXPAND —
        // maintainer class, so cutover/hot-rejoin (resolvers) preempt it
        // and catch-up excludes it (spdk_blob_resize during a shallow copy
        // is -EBUSY, i.e. an unclaimed expand mid-catch-up partially
        // fails). Single-replica RWO volumes never contend (no other op
        // claims them), so this is behavior-neutral for the v1.20 path.
        let claim_key = vref.storage_id().to_string();
        let claims = spdk_csi_driver::volume_claims::global();
        let Some(_claim) =
            claims.try_claim(&claim_key, spdk_csi_driver::volume_claims::OP_EXPAND)
        else {
            spdk_csi_driver::volume_claims::log_claim_skip(
                &claim_key,
                spdk_csi_driver::volume_claims::OP_EXPAND,
                claims,
            );
            return Err(tonic::Status::unavailable(format!(
                "Volume {} is claimed by another operation — expansion retries automatically",
                volume_id
            )));
        };

        // Dispatch on the access modes of the PV ALREADY IN HAND, not on
        // `vref`: the resolver's unreadable-PV fallback defaults to Block,
        // and the block arm now mutates every replica — a shared volume
        // misread as Block would fan out onto the backing lvols while
        // skipping the server-side filesystem grow (exactly the half-apply
        // the identity-contract L1 refusal exists to prevent). The fetched
        // PV is the authority; vref keeps the refusal-matrix duty above.
        let modes = pv
            .spec
            .as_ref()
            .and_then(|s| s.access_modes.clone())
            .unwrap_or_default();
        let shared_write = modes.iter().any(|m| m == "ReadWriteMany");
        if !shared_write && modes.iter().any(|m| m == "ReadOnlyMany") {
            return Err(tonic::Status::failed_precondition(format!(
                "Volume {}: read-only shared (ROX) NFS volume — readers hold no writable \
                 filesystem to grow",
                volume_id
            )));
        }
        if shared_write {
            return self.expand_rwx(&volume_id, new_size_bytes).await;
        }
        self.expand_block_core(&volume_id, &volume_id, new_size_bytes)
            .await
    }

    async fn controller_get_volume(
        &self,
        _request: tonic::Request<spdk_csi_driver::csi::ControllerGetVolumeRequest>,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::ControllerGetVolumeResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("Controller get volume not implemented"))
    }

    async fn controller_modify_volume(
        &self,
        _request: tonic::Request<spdk_csi_driver::csi::ControllerModifyVolumeRequest>,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::ControllerModifyVolumeResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("Controller modify volume not implemented"))
    }
}

/// Minimal Node Service Implementation
struct MinimalNodeService {
    driver: Arc<SpdkCsiDriver>,
}

impl MinimalNodeService {
    fn new(driver: Arc<SpdkCsiDriver>) -> Self {
        // The node side of pNFS doesn't need a gRPC handle to the MDS —
        // every input it needs (mds-ip, port, export path) flows in
        // through NodePublishVolumeRequest.volume_context. Keeping
        // this constructor SPDK-symmetric also means the SPDK code
        // path is byte-identical when pNFS is disabled.
        Self { driver }
    }
}

#[tonic::async_trait]
impl spdk_csi_driver::csi::node_server::Node for MinimalNodeService {
    async fn node_stage_volume(
        &self,
        request: tonic::Request<spdk_csi_driver::csi::NodeStageVolumeRequest>,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::NodeStageVolumeResponse>, tonic::Status> {
        eprintln!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
        eprintln!("🔵 [GRPC] *** NodeStageVolume CALLED ***");
        eprintln!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
        
        let req = request.into_inner();
        spdk_csi_driver::csi_args::node_stage(&req)?;
        let volume_id = req.volume_id.clone();
        let staging_target_path = req.staging_target_path.clone();
        let publish_context = req.publish_context.clone();
        let volume_context = req.volume_context.clone();
        let is_block_stage = matches!(
            req.volume_capability.as_ref().and_then(|c| c.access_type.as_ref()),
            Some(spdk_csi_driver::csi::volume_capability::AccessType::Block(_))
        );
        
        // Contract R2: serialize stage against unstage and the background
        // repair on this volume (probe→mutate window). Kill switch
        // FLINT_VOLUME_LOCK; bounded acquire surfaces as a retryable error
        // well inside kubelet's CSI deadline. NESTING RULE: HTTP handlers
        // the staging path reaches (via call_node_agent to self) must never
        // acquire — see node_volume_locks.rs.
        let _volume_guard = spdk_csi_driver::node_volume_locks::acquire(
            &spdk_csi_driver::identity::StorageId::of_handle(&volume_id),
        )
        .await
        .map_err(tonic::Status::aborted)?;

        // Handle synthetic volumeHandle for NFS PVs
        // NFS PV uses "nfs-server-{original_volume_id}" to avoid conflicts.
        // Storage id derived from the HANDLE (identity Phase 1, audit L5);
        // the `originalVolumeId` attr stays as a divergence assertion.
        let actual_volume_id = match spdk_csi_driver::identity::parse_backing_handle(&volume_id) {
            Some(storage_id) => {
                eprintln!("📦 [NODE_STAGE] NFS PV detected: {} → original volume: {}", volume_id, storage_id);
                storage_id.to_string()
            }
            None => volume_id.clone(),
        };

        // Identity Phase 2: warm the node-side role cache from the stamped
        // hint — NodeUnstage (context-free) then classifies without a PV
        // read, which matters most during teardown storms. A backing PV's
        // context inherits the USER volume's hint, so the seed is correct
        // for either handle shape.
        if let Some(hint) = spdk_csi_driver::identity::role_hint_from_context(&volume_context) {
            self.driver.role_resolver.seed(&actual_volume_id, hint);
        }
        
        eprintln!("📦 [NODE_STAGE] Volume ID: {}", actual_volume_id);
        eprintln!("📦 [NODE_STAGE] Staging path: {}", staging_target_path);
        eprintln!("📦 [NODE_STAGE] Publish context keys: {:?}", publish_context.keys().collect::<Vec<_>>());
        eprintln!("📦 [NODE_STAGE] Volume context keys: {:?}", volume_context.keys().collect::<Vec<_>>());

        // Check if this is an ephemeral volume
        let is_ephemeral = volume_context.get("csi.storage.k8s.io/ephemeral")
            .map(|v| v == "true")
            .unwrap_or(false);
        
        if is_ephemeral {
            println!("📦 [NODE_STAGE] Ephemeral volume detected (no PV exists)");
        }

        // pNFS volumes: the kernel NFS mount happens per-pod in
        // NodePublishVolume (same shape as the "nfs" branch below, but
        // detected from volume_context so it holds even if a future
        // publish path forgets the volumeType marker). BLOCK-class
        // volumes stage their nvme session here first — it must exist
        // before any publish can trigger the kernel's first LAYOUTGET,
        // whose device resolution otherwise fails once and silently
        // degrades the volume to MDS I/O for 120 s at a time (§4a).
        if volume_context.contains_key(spdk_csi_driver::pnfs_csi::ctx_keys::MDS_IP) {
            match spdk_csi_driver::pnfs_csi::BlockAttach::from_publish_context(&publish_context)
            {
                Ok(Some(attach)) => {
                    // Kernel floor FIRST, as FailedPrecondition: kubelet
                    // retries cannot change the kernel, and Unavailable
                    // would have it re-driving a permanent refusal.
                    if let Err(e) =
                        spdk_csi_driver::pnfs_block_session::kernel_block_layout_support()
                    {
                        return Err(tonic::Status::failed_precondition(format!(
                            "pnfs-block stage for {volume_id}: {e}"
                        )));
                    }
                    println!(
                        "🔌 [NODE_STAGE] pnfs-block volume — establishing nvme session to {} at {}:{}",
                        attach.subnqn, attach.traddr, attach.trsvcid
                    );
                    match spdk_csi_driver::pnfs_block_session::ensure_session(&attach).await {
                        Ok(dev) => println!(
                            "✅ [NODE_STAGE] session up: {} (eui link ensured for {})",
                            dev, attach.nguid
                        ),
                        // Retryable: kubelet re-drives NodeStage; the
                        // connect/admission race (attach converged but
                        // tgt momentarily behind) resolves itself.
                        Err(e) => {
                            return Err(tonic::Status::unavailable(format!(
                                "pnfs-block session for {volume_id}: {e}"
                            )));
                        }
                    }
                }
                Ok(None) => println!(
                    "📡 [NODE_STAGE] pNFS volume — no session to stage (files layout)"
                ),
                Err(e) => {
                    // Present-but-unusable keys: fail loudly rather than
                    // stage a volume whose every I/O would silently
                    // proxy through the MDS.
                    return Err(tonic::Status::invalid_argument(format!(
                        "pnfs-block publish_context for {volume_id}: {e}"
                    )));
                }
            }
            std::fs::create_dir_all(&staging_target_path)
                .map_err(|e| tonic::Status::internal(format!("Failed to create staging directory: {}", e)))?;
            return Ok(tonic::Response::new(spdk_csi_driver::csi::NodeStageVolumeResponse {}));
        }

        // For ephemeral volumes (attachRequired=false), publish_context is empty
        // because ControllerPublishVolume is never called. Treat as local volume.
        let volume_type = if publish_context.is_empty() {
            println!("📦 [NODE_STAGE] Empty publish_context - treating as local volume");
            "local"
        } else {
            publish_context.get("volumeType")
                .ok_or_else(|| tonic::Status::invalid_argument("No volumeType in publish context"))?
        };

        // Handle NFS volumes - no staging needed, mount happens in NodePublishVolume
        if volume_type == "nfs" {
            println!("📡 [NODE_STAGE] NFS volume detected - skipping staging (mount happens in NodePublishVolume)");
            println!("   Volume ID: {}", volume_id);
            println!("   NFS server IP: {}", publish_context.get("nfs.chert.us/server-ip").unwrap_or(&"unknown".to_string()));
            
            // For NFS volumes, just create the staging directory
            std::fs::create_dir_all(&staging_target_path)
                .map_err(|e| tonic::Status::internal(format!("Failed to create staging directory: {}", e)))?;
            
            println!("✅ [NODE_STAGE] NFS volume staged successfully (no device mount needed)");
            return Ok(tonic::Response::new(spdk_csi_driver::csi::NodeStageVolumeResponse {}));
        }

        let bdev_name = if volume_type == "multi-replica" {
            // MULTI-REPLICA: Create RAID 1 from replicas
            println!("🔧 [NODE] Multi-replica volume - creating RAID");
            
            // F41 (runab 2026-07-23): publish_context is a snapshot kubelet
            // cached in the VolumeAttachment at ATTACH time. A same-node
            // restage after U11 replica re-placement reuses it, so assembly
            // saw the PRE-replacement identities: the dead leg attached-and-
            // failed while the caught-up replacement standby was invisible —
            // the volume stayed single-survivor direct-serve forever. Read
            // the LIVE PV (override-aware) first; the cached context is the
            // fallback for ephemeral volumes and API outages (staging must
            // survive an API blip — the stale list is still safe: the gate
            // and record checks run downstream either way).
            let live_replicas = self.driver.get_replicas_from_pv(&volume_id).await;
            let replicas: Vec<ReplicaInfo> = match live_replicas {
                Ok(Some(live)) => {
                    println!("📊 [NODE] Replica identities from LIVE PV (override-aware)");
                    live
                }
                other => {
                    if let Err(e) = &other {
                        println!("⚠️ [NODE] Live PV replica read failed ({}) — falling back to cached publish context", e);
                    }
                    let replicas_json = publish_context.get("replicas")
                        .ok_or_else(|| tonic::Status::invalid_argument("No replicas in publish context"))?;
                    serde_json::from_str(replicas_json)
                        .map_err(|e| tonic::Status::internal(format!("Failed to parse replicas: {}", e)))?
                }
            };
            
            println!("📊 [NODE] Volume has {} replicas", replicas.len());
            for (i, replica) in replicas.iter().enumerate() {
                println!("   Replica {}: node={}, lvol={}", 
                         i + 1, replica.node_name, replica.lvol_uuid);
            }
            
            // Create RAID 1 bdev with mixed local/remote access
            match self.driver.create_raid_from_replicas(&volume_id, &replicas).await {
                Ok(raid_bdev) => {
                    println!("✅ [NODE] RAID created: {}", raid_bdev);
                    raid_bdev
                }
                Err(e) => {
                    println!("❌ [NODE] Failed to create RAID: {}", e);
                    return Err(tonic::Status::internal(format!("Failed to create RAID: {}", e)));
                }
            }
        } else if volume_type == "local" {
            // Local volume - bdev is the lvol UUID
            let bdev = if let Some(bdev_name) = publish_context.get("bdevName") {
                // Persistent volume: From ControllerPublishVolume
                println!("✅ [NODE_STAGE] Local volume - using bdev from publish_context: {}", bdev_name);
                bdev_name.clone()
            } else {
                // Persistent volume with empty publish_context (attachRequired=false)
                // Query PV metadata to get lvol UUID
                // Use actual_volume_id for NFS PVs (synthetic volumeHandle)
                println!("📦 [NODE_STAGE] Persistent local volume - querying PV metadata");
                let volume_info = self.driver.get_volume_info(&actual_volume_id).await
                    .map_err(|e| tonic::Status::not_found(format!("Volume not found: {}", e)))?;
                println!("✅ [NODE_STAGE] Found volume: node={}, lvol={}", 
                         volume_info.node_name, volume_info.lvol_uuid);
                volume_info.lvol_uuid
            };
            bdev
        } else if volume_type == "remote" {
            // Remote volume - need to connect to NVMe-oF target first
            println!("🌐 [NODE] Remote volume - connecting to NVMe-oF target");
            
            let nqn = publish_context.get("nqn")
                .ok_or_else(|| tonic::Status::invalid_argument("No nqn in publish context"))?;
            let target_ip = publish_context.get("targetIp")
                .ok_or_else(|| tonic::Status::invalid_argument("No targetIp in publish context"))?;
            let target_port = publish_context.get("targetPort")
                .ok_or_else(|| tonic::Status::invalid_argument("No targetPort in publish context"))?
                .parse::<u16>()
                .map_err(|e| tonic::Status::invalid_argument(format!("Invalid targetPort: {}", e)))?;
            let transport = publish_context.get("transport")
                .ok_or_else(|| tonic::Status::invalid_argument("No transport in publish context"))?;

            let conn_info = NvmeofConnectionInfo {
                nqn: nqn.clone(),
                target_ip: target_ip.clone(),
                target_port,
                transport: transport.clone(),
            };

            // Connect to NVMe-oF target
            match self.driver.connect_to_nvmeof_target(&conn_info).await {
                Ok(bdev) => {
                    println!("✅ [NODE] Connected to NVMe-oF target, bdev: {}", bdev);
                    bdev
                }
                Err(e) => {
                    // SELF-HEAL (v1.9.0 gate finding): NVMe-oF subsystems are
                    // spdk-tgt runtime state — a restarted spdk-tgt reloads
                    // its lvolstores but NOT the export objects, so every
                    // attach retry fails with EIO until someone re-runs
                    // ControllerPublishVolume (previously: a human deleting
                    // the VolumeAttachment). setup_nvmeof_target_on_node is
                    // convergent (ensure_export issues only the missing
                    // RPCs), so re-ensuring the export here and retrying
                    // once turns kubelet's mount-retry loop into the
                    // reconciler. Fencing is preserved: the admitted host is
                    // this consumer node, same as the controller's publish.
                    println!("⚠️ [NODE] NVMe-oF attach failed ({}); re-ensuring target export on the storage node and retrying once", e);
                    let volume_info = self.driver.get_volume_info(&actual_volume_id).await
                        .map_err(|ve| tonic::Status::internal(format!(
                            "Failed to connect to NVMe-oF: {} (and could not resolve volume for target re-ensure: {})", e, ve)))?;
                    // Identity-domain audit B2 (2026-07-27, confirmed LIVE on
                    // runae): this re-ensure must use the RAW handle —
                    // ControllerPublish minted the export from `volume_id`
                    // (the wrapper for backing volumes), and unstage /
                    // rehydrate are keyed on that same domain. Passing the
                    // inner id here created a spurious `volume:<pv>`
                    // subsystem and MIGRATED the leg's namespace into it,
                    // leaving the wrapper-domain subsystem the next stage
                    // attaches as an empty shell (F36c defer loop, observed
                    // after drill 3.6e run 2).
                    let healed_conn = self.driver.setup_nvmeof_target_on_node(
                        &volume_info.node_name,
                        &volume_info.lvol_uuid,
                        &volume_id,
                        &self.driver.node_id,
                    ).await.map_err(|se| tonic::Status::internal(format!(
                        "Failed to connect to NVMe-oF: {} (and target re-ensure failed: {})", e, se)))?;
                    match self.driver.connect_to_nvmeof_target(&healed_conn).await {
                        Ok(bdev) => {
                            println!("✅ [NODE] Connected after target re-ensure (self-heal), bdev: {}", bdev);
                            bdev
                        }
                        Err(e2) => {
                            println!("❌ [NODE] Failed to connect to NVMe-oF even after target re-ensure: {}", e2);
                            return Err(tonic::Status::internal(format!(
                                "Failed to connect to NVMe-oF after target re-ensure: {}", e2)));
                        }
                    }
                }
            }
        } else {
            return Err(tonic::Status::invalid_argument(format!("Unknown volume type: {}", volume_type)));
        };

        // Create block device (ublk or NVMe-oF based on configuration)
        // Use actual_volume_id for consistent device ID generation
        println!("🔧 [NODE] Creating block device for bdev: {}", bdev_name);

        let device_info = match self.driver.create_block_device(&bdev_name, &actual_volume_id).await {
            Ok(info) => {
                println!("✅ [NODE] Block device created: {} (backend: {:?})", info.device_path, info.backend_type);
                info
            }
            Err(e) => {
                println!("❌ [NODE] Failed to create block device: {}", e);
                return Err(tonic::Status::internal(format!("Failed to create block device: {}", e)));
            }
        };

        let device_path = device_info.device_path.clone();

        // Store cleanup info in PV annotations for later deletion
        if let Err(e) = self.driver.store_block_device_info(&volume_id, &device_info).await {
            println!("⚠️ [NODE] Failed to store block device info in PV: {}", e);
            // Non-fatal - cleanup may be less clean but will still work
        };

        
        // Device now exists (either created or already existed)
        {
            println!("✅ [NODE] ublk device available: {}", device_path);
            
            // SOLUTION TO UBLK ID REUSE: Detect clones by querying SPDK metadata
            //
            // PROBLEM: ublk IDs are hash-based (deterministic from volume ID)
            // When ublk device is deleted and recreated with same ID, kernel can cache
            // stale filesystem signatures from PREVIOUS volumes that used this ublk ID
            //
            // UNIFIED SOLUTION: Single "filesystem-initialized" attribute
            // - Controller sets filesystem-initialized=true for clones (snapshot/PVC)
            // - Node runs wipefs ONLY on brand new volumes (filesystem-initialized missing or false)
            // - Works for thin AND non-thin volumes (doesn't depend on allocation semantics)
            //
            
            // UNIFIED CACHE CLEARING LOGIC
            // 
            // CRITICAL: Must use filesystem-initialized attribute!
            // blkid CANNOT distinguish:
            // - SPDK block reuse (old corrupted signatures) vs
            // - Real valid filesystem (clone/restage)
            //
            // STRATEGY:
            // - Clones (filesystem-initialized=true): blockdev only, skip wipefs
            // - Regular volumes: ALWAYS wipefs (clears SPDK block reuse)
            //
            
            // Wait a moment for device to be ready
            std::thread::sleep(std::time::Duration::from_millis(300));
            
            // Check filesystem-initialized from volume_context (clones) OR PV annotations (regular volumes)
            let fs_initialized_from_context = req.volume_context.get("disk.chert.us/filesystem-initialized")
                .map(|v| v == "true")
                .unwrap_or(false);
            
            // Also check PV annotations (set after formatting regular volumes)
            let fs_initialized_from_pv = self.driver.check_pv_filesystem_initialized(&volume_id).await.unwrap_or(false);
            
            let fs_initialized = fs_initialized_from_context || fs_initialized_from_pv;
            
            if fs_initialized {
                eprintln!("✅ [WIPEFS_CHECK] filesystem-initialized detected");
                eprintln!("   From volume_context: {}", fs_initialized_from_context);
                eprintln!("   From PV annotations: {}", fs_initialized_from_pv);
            } else {
                eprintln!("🆕 [WIPEFS_CHECK] Brand new volume (no filesystem-initialized marker)");
            }
            
            // Structural no-op check FIRST (contract, C8): if the staging
            // path is already a live mountpoint, this call is a kubelet
            // retry over a staged volume and NO cache-clear step may run.
            // wipefs-after-the-fact is the 2026-06-12 reformat incident's
            // shape — the blkid signature guard below stays as defense in
            // depth, no longer as the only thing between a retry and a wipe.
            let already_staged = std::process::Command::new("mountpoint")
                .arg("-q")
                .arg(&staging_target_path)
                .status()
                .map(|s| s.success())
                .unwrap_or(false);

            if already_staged {
                eprintln!("✅ [WIPEFS_CHECK] Staging path already mounted — skipping cache-clear (idempotent restage)");
            } else if is_block_stage {
                // A raw block volume's contents are the user's, filesystem
                // or not, and it never gets the filesystem-initialized
                // marker: every restage would look brand new. Never wipe
                // one; a new volume reads zeroes already (spdk-tgt zeroes a
                // cluster before mapping it unwritten).
                eprintln!("🧱 [WIPEFS_CHECK] Raw block volume — blockdev flush only, never wipefs");
                let _ = std::process::Command::new("blockdev")
                    .arg("--flushbufs")
                    .arg(&device_path)
                    .output();
            } else if fs_initialized {
                // Filesystem exists (clone/snapshot/previously formatted) - only flush cache
                eprintln!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
                eprintln!("🧹 [CACHE_CLEAR] Filesystem initialized - blockdev flush only");
                eprintln!("   Device: {}", device_path);
                eprintln!("   Volume: {}", volume_id);
                eprintln!("   filesystem-initialized: true");
                eprintln!("   Action: blockdev --flushbufs (preserves filesystem)");
                eprintln!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
                
                let flush_output = std::process::Command::new("blockdev")
                    .arg("--flushbufs")
                    .arg(&device_path)
                    .output();
                
                match flush_output {
                    Ok(output) if output.status.success() => {
                        eprintln!("✅ [BLOCKDEV] Kernel cache flushed successfully");
                    }
                    Ok(output) => {
                        let stderr = String::from_utf8_lossy(&output.stderr);
                        eprintln!("⚠️ [BLOCKDEV] Flush error (continuing): {}", stderr.trim());
                    }
                    Err(e) => {
                        eprintln!("⚠️ [BLOCKDEV] Flush failed (continuing): {}", e);
                    }
                }
            } else if {
                // Last line of defense before destroying data: a volume can
                // be formatted yet carry no marker (marker write raced a
                // crash, pre-fix synthetic NFS volumes whose marker landed
                // nowhere, operator-restored PVs). A truly new thin lvol
                // reads zeros, so a present filesystem signature can only
                // mean real data — never wipe it on the say-so of a missing
                // annotation (this exact path reformatted live RWX volumes
                // on every restage, 2026-06-12).
                let probe = std::process::Command::new("blkid").arg(&device_path).output();
                matches!(&probe, Ok(o) if o.status.success() && !o.stdout.is_empty())
            } {
                eprintln!("🛡️ [WIPEFS_CHECK] No marker but the device carries a filesystem signature — treating as initialized (marker re-recorded after mount)");
                let _ = std::process::Command::new("blockdev")
                    .arg("--flushbufs")
                    .arg(&device_path)
                    .output();
                if let Err(e) = self.driver.update_pv_filesystem_initialized(&volume_id).await {
                    eprintln!("⚠️ [WIPEFS_CHECK] Could not re-record filesystem-initialized: {}", e);
                }
            } else {
                // Brand new volume - run wipefs (clears SPDK block reuse + kernel cache)
                eprintln!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
                eprintln!("🧹 [CACHE_CLEAR] Brand new volume - wipefs");
                eprintln!("   Device: {}", device_path);
                eprintln!("   Volume: {}", volume_id);
                eprintln!("   filesystem-initialized: false");
                eprintln!("   Action: wipefs (clears SPDK block reuse + kernel cache)");
                eprintln!("   Note: PV will be updated after formatting completes");
                eprintln!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");

                let wipefs_output = std::process::Command::new("wipefs")
                    .arg("--all")
                    .arg("--force")
                    .arg(&device_path)
                    .output();
                
                match wipefs_output {
                    Ok(output) if output.status.success() => {
                        let stdout = String::from_utf8_lossy(&output.stdout);
                        if !stdout.trim().is_empty() {
                            eprintln!("🧹 [WIPEFS] Cleared SPDK block reuse signatures:");
                            eprintln!("{}", stdout.trim());
                        } else {
                            eprintln!("✅ [WIPEFS] Device was clean (no SPDK block reuse)");
                        }
                    }
                    Ok(output) => {
                        let stderr = String::from_utf8_lossy(&output.stderr);
                        if !stderr.contains("No such file") && !stderr.trim().is_empty() {
                            eprintln!("ℹ️ [WIPEFS] Output: {}", stderr.trim());
                        }
                    }
                    Err(e) => {
                        eprintln!("⚠️ [WIPEFS] Command failed (continuing): {}", e);
                    }
                }
            }
            
            println!("🔍 [NODE] Checking filesystem state from lvol");
                
                // Create staging directory if it doesn't exist
                if let Err(e) = std::fs::create_dir_all(&staging_target_path) {
                    println!("⚠️ [NODE] Failed to create staging directory (may exist): {}", e);
                }

                // Operator `mountOptions` for the stage mount below (read
                // before the capability is moved out of the request).
                let stage_mount_args = spdk_csi_driver::mount_opts::build_block_fs_mount_args(
                    false,
                    &spdk_csi_driver::mount_opts::operator_mount_flags(
                        "NODE_STAGE",
                        req.volume_capability.as_ref(),
                    ),
                );

                // For filesystem volumes, format and mount the device
                // Check if this is a filesystem volume by looking at volume_capability
                if let Some(volume_capability) = req.volume_capability {
                    if let Some(access_type) = volume_capability.access_type {
                        match access_type {
                            spdk_csi_driver::csi::volume_capability::AccessType::Mount(mount_config) => {
                                let fs_type = if mount_config.fs_type.is_empty() {
                                    "ext4".to_string()
                                } else {
                                    mount_config.fs_type
                                };
                                
                                // Wait a moment for device to be ready
                                std::thread::sleep(std::time::Duration::from_millis(500));
                                
                                // Check if device already has a valid filesystem
                                // This preserves data across pod migrations and restages
                                let blkid_output = std::process::Command::new("blkid")
                                    .arg(&device_path)
                                    .output()
                                    .map_err(|e| tonic::Status::internal(format!("Failed to check filesystem: {}", e)))?;
                                
                                let has_filesystem = blkid_output.status.success();
                                
                                let should_format = if has_filesystem {
                                    let blkid_info = String::from_utf8_lossy(&blkid_output.stdout);
                                    println!("📁 [NODE] Device {} already has filesystem: {}", device_path, blkid_info.trim());
                                    
                                    // GEOMETRY MISMATCH DETECTION
                                    // Get actual device size
                                    let blockdev_output = std::process::Command::new("blockdev")
                                        .arg("--getsize64")
                                        .arg(&device_path)
                                        .output()
                                        .ok();
                                    
                                    let mut needs_reformat = false;
                                    
                                    if let Some(output) = blockdev_output {
                                        if let Ok(size_str) = String::from_utf8(output.stdout) {
                                            if let Ok(device_size) = size_str.trim().parse::<u64>() {
                                                // Get filesystem size for ext4
                                                let fs_size_output = std::process::Command::new("dumpe2fs")
                                                    .arg("-h")
                                                    .arg(&device_path)
                                                    .output()
                                                    .ok();
                                                
                                                if let Some(fs_output) = fs_size_output {
                                                    let fs_info = String::from_utf8_lossy(&fs_output.stdout);
                                                    // Parse block count and block size
                                                    let mut block_count = 0u64;
                                                    let mut block_size = 0u64;
                                                    
                                                    for line in fs_info.lines() {
                                                        if line.starts_with("Block count:") {
                                                            block_count = line.split_whitespace().nth(2)
                                                                .and_then(|s| s.parse().ok()).unwrap_or(0);
                                                        }
                                                        if line.starts_with("Block size:") {
                                                            block_size = line.split_whitespace().nth(2)
                                                                .and_then(|s| s.parse().ok()).unwrap_or(0);
                                                        }
                                                    }
                                                    
                                                    let fs_size = block_count * block_size;
                                                    
                                                    if fs_size > 0 && device_size > 0 {
                                                        // CRITICAL: Only reformat if filesystem thinks it's LARGER than device
                                                        // If device > filesystem, that's normal during volume expansion
                                                        // (NodeExpandVolume will resize the filesystem later)
                                                        if fs_size > device_size {
                                                            let size_diff = fs_size - device_size;
                                                            let diff_percent = (size_diff as f64 / device_size as f64) * 100.0;
                                                            
                                                            if diff_percent > 10.0 {
                                                                println!("⚠️ [NODE] GEOMETRY MISMATCH DETECTED!");
                                                                println!("⚠️ [NODE] Device size: {} bytes", device_size);
                                                                println!("⚠️ [NODE] Filesystem thinks: {} bytes", fs_size);
                                                                println!("⚠️ [NODE] Difference: {:.1}%", diff_percent);
                                                                println!("🔧 [NODE] This indicates ublk ID reuse - will reformat to fix");
                                                                needs_reformat = true;
                                                            }
                                                        } else if device_size > fs_size {
                                                            let diff_percent = ((device_size - fs_size) as f64 / device_size as f64) * 100.0;
                                                            println!("✅ [NODE] Device larger than filesystem (diff: {:.1}%) - normal for expansion", diff_percent);
                                                            println!("   Device: {} bytes, Filesystem: {} bytes", device_size, fs_size);
                                                            println!("   NodeExpandVolume will resize filesystem after mounting");
                                                        } else {
                                                            println!("✅ [NODE] Filesystem size matches device exactly");
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    
                                    // Verify filesystem type matches
                                    if !needs_reformat && !blkid_info.contains(&format!("TYPE=\"{}\"", fs_type)) {
                                        println!("⚠️ [NODE] Warning: Expected {} but found different filesystem type", fs_type);
                                        println!("⚠️ [NODE] This may indicate ublk ID reuse");
                                        needs_reformat = true;
                                    }
                                    
                                    if !needs_reformat {
                                        println!("✅ [NODE] Preserving existing filesystem (data persistence)");
                                    }
                                    
                                    needs_reformat
                                } else {
                                    // A volume marked filesystem-initialized
                                    // (clone, restore, or previously formatted)
                                    // is supposed to carry data; formatting
                                    // here silently destroys it. Fail the
                                    // stage instead so the real cause (wrong
                                    // device, missing offset, lost data) gets
                                    // investigated.
                                    if fs_initialized && !is_ephemeral {
                                        return Err(tonic::Status::internal(format!(
                                            "Volume {} is marked filesystem-initialized but no filesystem \
                                             was found on {}; refusing to format (would destroy data)",
                                            volume_id, device_path
                                        )));
                                    }
                                    println!("📁 [NODE] No filesystem found on {}", device_path);
                                    true // Need to format
                                };
                                
                                if should_format {
                                    println!("🔧 [NODE] Formatting device {} with {}", device_path, fs_type);
                                    
                                    let mkfs_output = if fs_type == "ext4" {
                                        std::process::Command::new("mkfs.ext4")
                                            .arg("-F")  // Force - don't ask for confirmation
                                            .arg(&device_path)
                                            .output()
                                            .map_err(|e| tonic::Status::internal(format!("Failed to format device: {}", e)))?
                                    } else if fs_type == "xfs" {
                                        std::process::Command::new("mkfs.xfs")
                                            .arg("-f")  // Force
                                            .arg(&device_path)
                                            .output()
                                            .map_err(|e| tonic::Status::internal(format!("Failed to format device: {}", e)))?
                                    } else {
                                        std::process::Command::new(format!("mkfs.{}", fs_type))
                                            .arg(&device_path)
                                            .output()
                                            .map_err(|e| tonic::Status::internal(format!("Failed to format device: {}", e)))?
                                    };
                                    
                                    if !mkfs_output.status.success() {
                                        let error = String::from_utf8_lossy(&mkfs_output.stderr);
                                        println!("❌ [NODE] Format failed: {}", error);
                                        return Err(tonic::Status::internal(format!("Failed to format device: {}", error)));
                                    }
                                    println!("✅ [NODE] Device formatted successfully with {}", fs_type);
                                    
                                    // CRITICAL: Update PV to mark filesystem as initialized
                                    // This prevents wipefs from running on future restaging
                                    // Skip for ephemeral volumes (no PV exists)
                                    if !fs_initialized && !is_ephemeral {
                                        println!("📝 [NODE] Updating PV to mark filesystem as initialized...");
                                        match self.driver.update_pv_filesystem_initialized(&volume_id).await {
                                            Ok(_) => {
                                                println!("✅ [NODE] PV updated with filesystem-initialized=true");
                                            }
                                            Err(e) => {
                                                println!("⚠️ [NODE] Failed to update PV (continuing): {}", e);
                                                println!("   Volume will work but wipefs may run on next restaging");
                                            }
                                        }
                                    } else if is_ephemeral {
                                        println!("ℹ️ [NODE] Skipping PV update (ephemeral volume - no PV exists)");
                                    }
                                }
                                
                                // Check if already mounted (idempotency)
                                let is_mounted = std::process::Command::new("mountpoint")
                                    .arg("-q")
                                    .arg(&staging_target_path)
                                    .status()
                                    .map(|s| s.success())
                                    .unwrap_or(false);
                                
                                if is_mounted {
                                    println!("✅ [NODE] Staging path already mounted (idempotent)");
                                } else {
                                    // fsck-before-mount (SafeFormatAndMount parity).
                                    // Chaos drill 1u/1.12 (U8): kubelet-death +
                                    // force-detach leaves ext4 with its error flag
                                    // set (in-flight writes cut off mid-cycle); the
                                    // journal replay on the next mount is not enough
                                    // and the fs comes back EUCLEAN ("Structure needs
                                    // cleaning") — postgres crash-loops on its WAL.
                                    // A freshly-mkfs'd device is clean so preen is a
                                    // no-op there. Only ext-family needs this: xfs
                                    // replays its log on mount, and mkfs.xfs writes no
                                    // fsck-checkable state (fsck.xfs is a stub).
                                    if fs_type.starts_with("ext") {
                                        // -f is load-bearing: without it e2fsck
                                        // trusts the superblock clean flag after
                                        // journal replay and skips the full
                                        // check — but a force-detach corrupts
                                        // metadata WITHOUT setting the error
                                        // flag (the kernel only sets it when it
                                        // later trips over the damage at
                                        // runtime, EUCLEAN). Drill 1u/1.12 on a
                                        // fresh volume: plain -p exited 0 and
                                        // postgres died on pg_internal.init.
                                        // Cost is a full metadata scan per
                                        // stage; stages are rare (attach-time
                                        // only) and correctness wins.
                                        println!("🔧 [NODE] fsck -fp {} before mount", device_path);
                                        match std::process::Command::new("e2fsck")
                                            .arg("-fp")
                                            .arg(&device_path)
                                            .output()
                                        {
                                            Ok(out) => {
                                                // e2fsck -p: 0=clean, 1=fixed,
                                                // 2=fixed+reboot-advised (fine in a
                                                // container). >=4 = uncorrected/fatal.
                                                let code = out.status.code().unwrap_or(-1);
                                                let log = String::from_utf8_lossy(&out.stdout);
                                                if code <= 2 {
                                                    if code != 0 {
                                                        println!("✅ [NODE] e2fsck repaired {} (code {}): {}", device_path, code, log.trim());
                                                    }
                                                } else {
                                                    // Preen can't fix everything a
                                                    // force-detach leaves behind (drill
                                                    // 1u/1.12 hit multiply-claimed WAL
                                                    // blocks + dangling dir entries →
                                                    // code 4). Escalate once to full
                                                    // auto-repair — the same command an
                                                    // operator would run by hand — and
                                                    // only refuse the mount if that
                                                    // also fails. The workload's own
                                                    // crash recovery (e.g. postgres WAL
                                                    // replay) is the arbiter of data
                                                    // durability above the fs layer.
                                                    println!("⚠️ [NODE] e2fsck -p could not repair {} (code {}); escalating to e2fsck -fy", device_path, code);
                                                    match std::process::Command::new("e2fsck")
                                                        .arg("-fy")
                                                        .arg(&device_path)
                                                        .output()
                                                    {
                                                        Ok(out2) => {
                                                            let code2 = out2.status.code().unwrap_or(-1);
                                                            let log2 = String::from_utf8_lossy(&out2.stdout);
                                                            if code2 <= 2 {
                                                                println!("✅ [NODE] e2fsck -fy repaired {} (code {}): {}", device_path, code2, log2.trim());
                                                            } else {
                                                                // Do not mount a filesystem
                                                                // fsck could not repair — a
                                                                // dirty mount corrupts
                                                                // further. Fail so kubelet
                                                                // retries (and surfaces the
                                                                // state).
                                                                let err2 = String::from_utf8_lossy(&out2.stderr);
                                                                println!("❌ [NODE] e2fsck -fy could not repair {} (code {}): {} {}", device_path, code2, log2.trim(), err2.trim());
                                                                return Err(tonic::Status::internal(format!(
                                                                    "e2fsck -fy could not repair {} (code {}) — refusing to mount a corrupt filesystem",
                                                                    device_path, code2
                                                                )));
                                                            }
                                                        }
                                                        Err(e) => {
                                                            return Err(tonic::Status::internal(format!(
                                                                "e2fsck -fy exec failed on {} after preen found uncorrected errors: {}",
                                                                device_path, e
                                                            )));
                                                        }
                                                    }
                                                }
                                            }
                                            Err(e) => {
                                                // Tool missing/exec failure is not a
                                                // reason to skip mounting a healthy fs;
                                                // warn and proceed (mount's own journal
                                                // replay still runs).
                                                println!("⚠️ [NODE] e2fsck exec failed ({}); mounting anyway", e);
                                            }
                                        }
                                    }
                                    // Mount the device to staging path
                                    println!("🔧 [NODE] Mounting {} to {} {:?}", device_path, staging_target_path, stage_mount_args);
                                    let mount_output = std::process::Command::new("mount")
                                        .args(&stage_mount_args)
                                        .arg(&device_path)
                                        .arg(&staging_target_path)
                                        .output()
                                        .map_err(|e| tonic::Status::internal(format!("Failed to mount device: {}", e)))?;
                                    
                                    if !mount_output.status.success() {
                                        let error = String::from_utf8_lossy(&mount_output.stderr);
                                        println!("❌ [NODE] Mount failed: {}", error);
                                        return Err(tonic::Status::internal(format!("Failed to mount device: {}", error)));
                                    }
                                    
                                    println!("✅ [NODE] Device mounted to staging path");
                                    
                                    // CRITICAL: Apply fsGroup ownership as required by ReadWriteOnceWithFSType policy
                                    // According to CSI spec, fsGroup is passed via volume_capability.mount.volume_mount_group
                                    // when VOLUME_MOUNT_GROUP capability is advertised.
                                    if !mount_config.volume_mount_group.is_empty() {
                                        let volume_mount_group = &mount_config.volume_mount_group;
                                        if let Ok(fs_group) = volume_mount_group.parse::<u32>() {
                                                println!("🔧 [NODE] Applying fsGroup {} to {} (required by ReadWriteOnceWithFSType)", fs_group, staging_target_path);
                                                
                                                // Change group ownership to fsGroup value
                                                let chgrp_output = std::process::Command::new("chgrp")
                                                    .arg(fs_group.to_string())
                                                    .arg(&staging_target_path)
                                                    .output()
                                                    .map_err(|e| tonic::Status::internal(format!("Failed to chgrp: {}", e)))?;
                                                
                                                if !chgrp_output.status.success() {
                                                    let error = String::from_utf8_lossy(&chgrp_output.stderr);
                                                    println!("⚠️ [NODE] Warning: Failed to set group ownership: {}", error);
                                                }
                                                
                                            // Set group write permission and setgid bit (chmod g+ws) so:
                                            // 1. Group members can create files/directories
                                            // 2. New files/dirs inherit the group (2775 permissions)
                                            let chmod_output = std::process::Command::new("chmod")
                                                .arg("g+ws")
                                                .arg(&staging_target_path)
                                                .output()
                                                .map_err(|e| tonic::Status::internal(format!("Failed to chmod: {}", e)))?;
                                                
                                                if !chmod_output.status.success() {
                                                    let error = String::from_utf8_lossy(&chmod_output.stderr);
                                                    println!("⚠️ [NODE] Warning: Failed to set setgid bit: {}", error);
                                                } else {
                                                    println!("✅ [NODE] fsGroup applied: group={}, setgid=true", fs_group);
                                                }
                                        } else {
                                            println!("⚠️ [NODE] Invalid volume_mount_group value: {}", volume_mount_group);
                                        }
                                    } else {
                                        println!("ℹ️ [NODE] No volume_mount_group in request (pod may not have securityContext.fsGroup set)");
                                    }
                                }
                            }
                            spdk_csi_driver::csi::volume_capability::AccessType::Block(_) => {
                                // The device this stage connected, whatever
                                // the backend: publish binds this file.
                                let staged = spdk_csi_driver::block_bind::staged_device(&staging_target_path);
                                spdk_csi_driver::block_bind::bind_device(&device_path, &staged, false)
                                    .await
                                    .map_err(|e| tonic::Status::internal(format!("Block volume stage: {e}")))?;
                                println!("✅ [NODE] Block volume - {} bound at {}", device_path, staged.display());
                            }
                        }
                    }
                }

        // F30: stamp the identity marker onto freshly staged NFS BACKING
        // volumes (never user filesystems — no `.flint-nfs/` droppings
        // there). The server refuses to start without it, which is what
        // turns the silent empty-dir export into a loud failure.
        if spdk_csi_driver::identity::parse_backing_handle(&volume_id).is_some() {
            let storage_id =
                spdk_csi_driver::identity::storage_id_of_handle(&volume_id).to_string();
            match spdk_csi_driver::nfs::volume_marker::stamp(
                std::path::Path::new(&staging_target_path),
                &storage_id,
            ) {
                Ok(()) => println!("✅ [NODE] F30 identity marker stamped ({})", storage_id),
                Err(e) => {
                    println!("❌ [NODE] F30 marker conflict/failure on staging: {}", e);
                    return Err(tonic::Status::failed_precondition(format!(
                        "volume-identity marker: {}",
                        e
                    )));
                }
            }
        }

        println!("✅ [NODE] Volume {} staged successfully", volume_id);

        let response = tonic::Response::new(spdk_csi_driver::csi::NodeStageVolumeResponse {});
        println!("🔵 [GRPC] NodeStageVolume returning success response");
        Ok(response)
        }
    }

    async fn node_unstage_volume(
        &self,
        request: tonic::Request<spdk_csi_driver::csi::NodeUnstageVolumeRequest>,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::NodeUnstageVolumeResponse>, tonic::Status> {
        println!("🔵 [GRPC] Node.NodeUnstageVolume called");
        let req = request.into_inner();
        spdk_csi_driver::csi_args::node_unstage(&req)?;
        let volume_id = req.volume_id.clone();
        let staging_target_path = req.staging_target_path.clone();
        
        // Contract R2: same serialization as NodeStageVolume.
        let _volume_guard = spdk_csi_driver::node_volume_locks::acquire(
            &spdk_csi_driver::identity::StorageId::of_handle(&volume_id),
        )
        .await
        .map_err(tonic::Status::aborted)?;

        // Handle synthetic volumeHandle for NFS PVs (same rule as
        // NodeStageVolume; context-free RPC, so the handle is the source).
        let actual_volume_id =
            spdk_csi_driver::identity::storage_id_of_handle(&volume_id).to_string();

        println!("📤 [NODE] Unstaging volume {} from {}", actual_volume_id, staging_target_path);

        // pnfs-block session teardown, keyed on the SESSION's existence
        // rather than on PV classification — the PV may already be gone
        // in a teardown storm, and the kernel controller for the
        // volume's derived block-subsystem NQN is the ground truth for
        // "this node staged it". The `:block:` NQN prefix is unique to
        // pnfs-block exports, so nothing else ever matches. Kubelet
        // orders NodeUnstage after every NodeUnpublish, so the NFS
        // mounts (and with them any layout-driven I/O) are gone by now.
        {
            let bare = spdk_csi_driver::pnfs_csi::parse_shard_suffix(&actual_volume_id)
                .map(|(b, _)| b)
                .unwrap_or(&actual_volume_id);
            let subnqn = spdk_csi_driver::identity::block_volume_export_nqn(bare);
            if spdk_csi_driver::pnfs_block_session::controller_for_nqn(&subnqn).is_some() {
                let (_uuid, nguid) = spdk_csi_driver::nvmeof_export::stable_ns_identity(bare);
                match spdk_csi_driver::pnfs_block_session::teardown_session(&subnqn, &nguid)
                    .await
                {
                    Ok(detail) => {
                        println!("🔌 [NODE] pnfs-block {}: {}", bare, detail)
                    }
                    // Retryable: a half-torn session must not be
                    // reported unstaged — kubelet re-drives.
                    Err(e) => {
                        return Err(tonic::Status::unavailable(format!(
                            "pnfs-block session teardown for {bare}: {e}"
                        )));
                    }
                }
            }
        }

        // RWX/ROX consumers mount NFS — at PUBLISH time, per pod target;
        // the staging path never holds the NFS mount — and own no SPDK
        // objects: their unstage is unmount-only. Running the block/SPDK
        // cleanup here is not merely wasted work: the teardown's
        // per-replica sweep detaches the raid's live legs and deletes the
        // NFS server's backing exports under this same PV identity
        // (`…:volume:<pv>_N`). Observed twice: scale-down ejected a leg
        // within seconds (RWX round 3, 2026-06-12), and a consumer unstage
        // deleted the live backing export mid-teardown, crashing the NFS
        // server and wedging the last consumer's unmount (v1.4.0 gate,
        // 2026-07-03).
        //
        // Classify by the PV's ACCESS MODES — the authority. The previous
        // findmnt-on-staging-path check misclassified every shared-volume
        // consumer (the staging dir reports the parent filesystem, never
        // nfs), and gates passed only while the teardown race was won.
        // findmnt survives solely as the fallback when the PV no longer
        // exists (deleted mid-teardown); a PV the API cannot read makes
        // the unstage retry. The synthetic backing volume (`nfs-server-…` handle)
        // is exempt: it IS the block consumer. Resolution goes through the
        // ONE cached role resolver (identity Phase 1; modes are immutable
        // and ids never reused, so the cache cannot go stale).
        //
        // A shard-pinned handle (`<pv>~m<shard>`) is pNFS by construction:
        // only the pNFS create path mints one (ControllerUnpublish and
        // DeleteVolume classify by it too). It is checked first because the
        // PV is named WITHOUT the suffix, so every name-keyed read below
        // 404'd for it: the volume fell through to the SPDK teardown, which
        // fails on a node without SPDK, and kubelet retried NodeUnstage
        // forever. The volume stayed in the node's volumesInUse, so the
        // attach/detach controller never detached it (every pNFS volume,
        // since the shard suffix, 2026-07-07; found by the pNFS Kerberos
        // Phase 2 kind step, 2026-10-16).
        let pnfs_handle = spdk_csi_driver::pnfs_csi::parse_shard_suffix(&actual_volume_id).is_some();
        let is_shared_nfs_consumer = if pnfs_handle
            || spdk_csi_driver::identity::parse_backing_handle(&volume_id).is_some()
        {
            false
        } else {
            match self.driver.role_resolver.resolve_present(&actual_volume_id).await {
                Ok(Some(role)) => matches!(role, spdk_csi_driver::identity::Role::NfsShared { .. }),
                // Unreadable is not absent. The sniff below misreads every
                // shared consumer as block (its staging path never holds
                // the NFS mount), and the block path's SPDK teardown then
                // detaches the live raid legs and deletes the NFS server's
                // backing export (see above). A transient API error must
                // not decide that: retryable, kubelet re-drives.
                Err(e) => {
                    return Err(tonic::Status::unavailable(format!(
                        "classifying {actual_volume_id} for unstage: reading its PV's access modes: {e}"
                    )));
                }
                Ok(None) => {
                    println!(
                        "⚠️ [NODE] PV {} is gone — falling back to mount-state sniffing",
                        actual_volume_id
                    );
                    std::process::Command::new("sh")
                        .arg("-c")
                        .arg(format!(
                            "findmnt -n -o FSTYPE --target {} 2>/dev/null | head -1",
                            staging_target_path
                        ))
                        .output()
                        .ok()
                        .map(|o| String::from_utf8_lossy(&o.stdout).trim().starts_with("nfs"))
                        .unwrap_or(false)
                }
            }
        };
        // pNFS volumes own no SPDK objects either — same unmount-only
        // unstage. NodeUnstage is context-free, so classification reads
        // the PV's volumeAttributes (pnfs.chert.us/* keys).
        //
        // A PV the API cannot read is UNKNOWN, not "not pNFS": answering
        // false sent the volume to the SPDK teardown. Retryable instead;
        // kubelet re-drives NodeUnstage. A PV that does not exist reads
        // false, for the block path's own fallbacks.
        let unknown = |e: String| {
            tonic::Status::unavailable(format!("classifying {actual_volume_id} for unstage: {e}"))
        };
        let is_pnfs = pnfs_handle
            || (!is_shared_nfs_consumer
                && self.driver.pv_is_pnfs(&actual_volume_id).await.map_err(unknown)?);
        // nfs-only (emptyDir) volumes are NFS-served whatever their access
        // mode — an RWO claim resolves to the Block role above — and own
        // no SPDK object. Through the block path their unstage reached the
        // SPDK teardown, which fails on an nfs-only node (no spdk.sock):
        // kubelet retried forever and the volume never detached, so an RWO
        // pod could not move nodes (found by the kind nfs-only suite,
        // 2026-10-02).
        let is_emptydir_nfs = !is_shared_nfs_consumer
            && !is_pnfs
            && self.driver.pv_is_nfs_emptydir(&actual_volume_id).await.map_err(unknown)?;

        if is_shared_nfs_consumer || is_pnfs || is_emptydir_nfs {
            if is_pnfs {
                println!("📡 [NODE] pNFS volume — unmount-only unstage (no SPDK teardown)");
            } else if is_emptydir_nfs {
                println!("📡 [NODE] nfs-only (emptyDir) volume — unmount-only unstage (no SPDK teardown)");
            } else {
                println!("ℹ️ [NODE] Shared (RWX/ROX) NFS consumer — unmount-only unstage (no SPDK teardown)");
            }
            // The staging path is normally NOT mounted for these volumes
            // (NFS lives at the publish targets) — only unmount when it is.
            let is_mounted = std::process::Command::new("mountpoint")
                .arg("-q")
                .arg(&staging_target_path)
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if is_mounted {
                let mut ok = spdk_csi_driver::mount_util::bounded_umount(&staging_target_path, false, 10).await;
                if !ok {
                    ok = spdk_csi_driver::mount_util::bounded_umount(&staging_target_path, true, 10).await;
                }
                if !ok {
                    return Err(tonic::Status::internal(format!(
                        "Failed to unmount NFS staging path {}",
                        staging_target_path
                    )));
                }
            }
            println!("✅ [NODE] Volume {} unstaged successfully (NFS consumer, unmount-only)", volume_id);
            return Ok(tonic::Response::new(
                spdk_csi_driver::csi::NodeUnstageVolumeResponse {},
            ));
        }

        // Membership barrier (§12, the record shape): a leg loss not yet
        // recorded holds the raid's writes, the unmount below would flush
        // into them, and the raid delete would then fail them (EIO on
        // writeback). Record the loss and release them first; retryable while
        // that cannot happen yet.
        self.driver
            .settle_membership_before_unstage(&volume_id)
            .await
            .map_err(tonic::Status::unavailable)?;

        // A block volume's staged device (block_bind): unbind it before the
        // device goes. A bind left behind keeps the device NUMBER, which the
        // kernel can give to the next volume's device. Probed bounded: on a
        // filesystem volume this path is inside a mount whose device may be
        // dead.
        let staged_block = spdk_csi_driver::block_bind::staged_device(&staging_target_path);
        let has_staged_block = std::process::Command::new("timeout")
            .arg("3")
            .arg("test")
            .arg("-e")
            .arg(&staged_block)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if has_staged_block {
            spdk_csi_driver::block_bind::unbind_device(&staged_block)
                .await
                .map_err(|e| tonic::Status::internal(format!("Block volume unstage: {e}")))?;
            println!("✅ [NODE] Block volume staged device {} unbound", staged_block.display());
        }

        // Check if staging path is actually mounted before attempting unmount
        if std::path::Path::new(&staging_target_path).exists() {
            let is_mounted = std::process::Command::new("mountpoint")
                .arg("-q")
                .arg(&staging_target_path)
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            
            if is_mounted {
                println!("🔧 [NODE] Staging path is mounted, attempting unmount: {}", staging_target_path);

                // One bounded plain-umount attempt (flushes in the healthy
                // case), then bounded lazy fallback. A plain umount on a
                // dead backing device blocks in uninterruptible sleep, and
                // one such hang here froze the whole node plugin — kubelet
                // got connection-refused for every volume on the node
                // (found by the 1.2.0 release gate, 2026-06-12). See
                // mount_util for the containment layers.
                // #4 state-driven deadline: the consumer has left, so I/O
                // still queued on a same-node controller that is not live
                // has no one waiting for it — fail it now rather than let
                // the unmount's flush park in D-state until ctrl_loss_tmo.
                let failed = spdk_csi_driver::nvme_recovery::fail_queued_io_for_departed_consumer(
                    &staging_target_path,
                );
                if !failed.is_empty() {
                    println!("🧯 [NODE] failed queued I/O on {:?} before unmount (target not live)", failed);
                }
                println!("🔄 [NODE] Bounded unmount attempt");
                let mut unmount_success =
                    spdk_csi_driver::mount_util::bounded_umount(&staging_target_path, false, 10)
                        .await;
                if unmount_success {
                    println!("✅ [NODE] Unmount succeeded");
                } else {
                    println!("⚠️ [NODE] Plain unmount failed/timed out, trying lazy unmount (-l)...");
                    unmount_success =
                        spdk_csi_driver::mount_util::bounded_umount(&staging_target_path, true, 10)
                            .await;
                    if unmount_success {
                        println!("✅ [NODE] Lazy unmount succeeded, flushing before teardown...");
                        // A lazily-detached fs still holds dirty pages; the
                        // raid teardown below would discard them. One bounded
                        // global sync flushes what the device can still take
                        // (live backend: everything; dead backend: times out
                        // and the data was unreachable anyway).
                        if !spdk_csi_driver::mount_util::bounded_sync(15).await {
                            println!("⚠️ [NODE] Post-lazy-unmount sync did not complete — proceeding (backend likely dead)");
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    } else {
                        println!("❌ [NODE] Lazy unmount also failed");
                    }
                }
                let _ = unmount_success;
                
                // CRITICAL: Verify unmount was successful before proceeding
                let still_mounted = std::process::Command::new("mountpoint")
                    .arg("-q")
                    .arg(&staging_target_path)
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                
                if still_mounted {
                    return Err(tonic::Status::internal(
                        format!("Failed to unmount staging path: {} - refusing to delete ublk device to prevent ghost mount",
                                staging_target_path)
                    ));
                }

                println!("✅ [NODE] Verified staging path is no longer mounted");
            } else {
                println!("ℹ️ [NODE] Staging path exists but is not mounted");
            }
        } else {
            println!("ℹ️ [NODE] Staging path does not exist, skipping unmount");
        }

        // Only delete the block device after verified unmount
        // Retrieve device info from PV annotations
        match self.driver.get_block_device_info(&volume_id).await {
            Ok(device_info) => {
                println!("🔧 [NODE] Deleting block device (backend: {:?})", device_info.backend_type);
                match self.driver.delete_block_device(&device_info).await {
                    Ok(_) => {
                        println!("✅ [NODE] Block device deleted successfully");
                    }
                    Err(e) => {
                        println!("⚠️ [NODE] Failed to delete block device (may not exist): {}", e);
                        // Continue anyway - best effort cleanup
                    }
                }
            }
            Err(e) => {
                println!("⚠️ [NODE] Failed to retrieve block device info from PV: {}", e);
                // F32 hardening: the old fallback stopped the volume-id
                // HASH id, which never matches the agent-allocated serving
                // id — a silent no-op that leaks the real disk (and every
                // backing volume took this path while the annotation
                // patch 404'd). Resolve the serving disk by its backing
                // bdev (lvol uuid from PV attributes) instead; the agent
                // matches live SPDK state and refuses to guess.
                match self.driver.get_volume_info(&volume_id).await {
                    Ok(info) => {
                        println!("🔧 [NODE] Fallback: stopping ublk disk by bdev {}", info.lvol_uuid);
                        match self.driver.delete_ublk_device_by_bdev(&info.lvol_uuid).await {
                            Ok(_) => println!("✅ [NODE] Fallback ublk cleanup by bdev done"),
                            Err(e) => println!("⚠️ [NODE] Fallback ublk cleanup by bdev failed: {}", e),
                        }
                    }
                    Err(e2) => {
                        // Last resort (pre-attrs PVs only): the legacy hash
                        // id — kept for backward compatibility, loudly.
                        println!("⚠️ [NODE] No lvol uuid either ({}); legacy hash-id cleanup", e2);
                        let ublk_id = self.driver.generate_ublk_id(&actual_volume_id);
                        match self.driver.delete_ublk_device(ublk_id).await {
                            Ok(_) => println!("✅ [NODE] Legacy ublk device deleted"),
                            Err(e) => println!("⚠️ [NODE] Legacy cleanup failed: {}", e),
                        }
                    }
                }
            }
        }

        // Disconnect from NVMe-oF if this was a remote volume
        let nqn = spdk_csi_driver::identity::volume_nqn(&volume_id);
        if let Err(e) = self.driver.disconnect_from_nvmeof_target(&nqn).await {
            println!("⚠️ [NODE] Failed to disconnect from NVMe-oF (may not be connected): {}", e);
            // Continue anyway - best effort cleanup
        }

        // Kernel-side loopback disconnect fallback: delete_block_device above
        // handles this when PV info is available, but that lookup can fail
        // (e.g. the device info was never stored). A leftover kernel
        // controller needs an async ns rescan on the next stage and made the
        // 3s device wait flaky in the live repro. Best effort; harmless when
        // already disconnected.
        let kernel_disconnect = std::process::Command::new("nvme")
            .args(["disconnect", "-n", &nqn])
            .output();
        match kernel_disconnect {
            Ok(out) if out.status.success() => {
                println!("✅ [NODE] Kernel NVMe disconnect: {}", nqn);
            }
            _ => println!("ℹ️ [NODE] Kernel NVMe disconnect skipped (not connected)"),
        }

        // Full SPDK teardown (phase 0): loopback subsystem, raid bdev (frees
        // the claims that brick later restage), per-replica controllers.
        // Raid-delete failure must fail the unstage so kubelet retries it.
        // The FULL volume_id, not the nfs-server-stripped one: stage names
        // every SPDK object (raid_<id>, nqn …:volume:<id>) from the full
        // handle, so a stripped teardown no-ops on names that don't exist
        // and leaves a zombie raid whose claims block every later export
        // of the replica (found by the RWX cutover round, 2026-06-12).
        if let Err(e) = self.driver.teardown_volume_spdk_state(&volume_id).await {
            println!("❌ [NODE] SPDK teardown failed: {}", e);
            return Err(tonic::Status::internal(format!(
                "Failed to tear down SPDK state for volume {}: {}",
                volume_id, e
            )));
        }

        println!("✅ [NODE] Volume {} unstaged successfully", volume_id);
        
        let response = tonic::Response::new(spdk_csi_driver::csi::NodeUnstageVolumeResponse {});
        println!("🔵 [GRPC] NodeUnstageVolume returning success response");
        Ok(response)
    }

    async fn node_publish_volume(
        &self,
        request: tonic::Request<spdk_csi_driver::csi::NodePublishVolumeRequest>,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::NodePublishVolumeResponse>, tonic::Status> {
        eprintln!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
        eprintln!("🔵 [GRPC] *** NodePublishVolume CALLED ***");
        eprintln!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
        
        let req = request.into_inner();
        spdk_csi_driver::csi_args::node_publish(&req)?;
        eprintln!("📦 [NODE_PUBLISH] Volume ID: {}", req.volume_id);
        eprintln!("📦 [NODE_PUBLISH] Target path: {}", req.target_path);
        let volume_id = req.volume_id.clone();
        let target_path = req.target_path.clone();
        let staging_target_path = req.staging_target_path.clone();
        // kubelet's `readonly` bit OR a reader-only access mode: a ROX PV
        // whose pod forgot `readOnly: true` still mounts `ro` (the server
        // enforces ROX regardless since F70; this is the client's half).
        let readonly = spdk_csi_driver::mount_opts::publish_is_read_only(&req);
        if readonly && !req.readonly {
            println!(
                "📋 [NODE] Read-only from the volume's ACCESS MODE (kubelet's readonly bit was not set)"
            );
        }
        
        // Check if this is an ephemeral volume
        let is_ephemeral = req.volume_context.get("csi.storage.k8s.io/ephemeral")
            .map(|v| v == "true")
            .unwrap_or(false);
        
        if is_ephemeral {
            println!("📦 [NODE] Publishing EPHEMERAL volume {} to {}", volume_id, target_path);
        } else {
            println!("📋 [NODE] Publishing volume {} to {}", volume_id, target_path);
        }
        println!("📋 [NODE] Staging path: {}", staging_target_path);
        if readonly {
            println!("📋 [NODE] Mount mode: READ-ONLY (ROX)");
        }

        // Create target directory if it doesn't exist. A block volume's
        // target is a FILE (kubelet makes only its parent): block_bind
        // creates it, and a directory there could never take the device.
        let is_block_publish = matches!(
            req.volume_capability.as_ref().and_then(|c| c.access_type.as_ref()),
            Some(spdk_csi_driver::csi::volume_capability::AccessType::Block(_))
        );
        if !is_block_publish {
            if let Err(e) = std::fs::create_dir_all(&target_path) {
                println!("⚠️ [NODE] Failed to create target directory (may exist): {}", e);
            }
        }

        // -------------------------------------------------------------
        // pNFS branch — runs *before* the existing single-server-NFS
        // path so a pNFS PV can never accidentally end up in the
        // Backend B / rwx_nfs flow. We detect pNFS by the volume_id
        // having `pnfs.chert.us/mds-ip` in its volume_context. These
        // keys are written by `pnfs_csi::create_volume` and survive
        // into NodePublishVolumeRequest.volume_context.
        // -------------------------------------------------------------
        if let Some(mds_ip) = req.volume_context.get("pnfs.chert.us/mds-ip") {
            use spdk_csi_driver::pnfs_csi::ctx_keys;
            // Context always carries the port (create_volume stamps the
            // MDS-reported NFS port); the default is a last resort and
            // is the RFC-standard port, not the lima rig's 20490.
            let mds_port = req.volume_context.get(ctx_keys::MDS_PORT)
                .map(String::as_str).unwrap_or("2049");
            let volume_file = req.volume_context.get(ctx_keys::VOLUME_FILE)
                .map(String::as_str).unwrap_or("");
            // Directory-per-volume PVs mount their own subtree —
            // `MDS:/<volume>` — so each PVC is an isolated namespace
            // (Spark dry-run Finding 1: mounting the export root let
            // every PVC see every other volume's files). Legacy
            // sparse-file PVs (volume-mode absent or "file") keep the
            // old root mount; their consumer finds the sized file by
            // name and pNFS resolves its stripes via LAYOUTGET.
            let volume_mode = req.volume_context.get(ctx_keys::VOLUME_MODE)
                .map(String::as_str).unwrap_or("file");

            eprintln!("📡 [pNFS] Mounting volume {} at {}", volume_id, target_path);
            eprintln!("   MDS: {}:{}", mds_ip, mds_port);
            eprintln!("   Volume file (under export): {} (mode: {})", volume_file, volume_mode);

            let nfs_source = if volume_mode == "dir" && !volume_file.is_empty() {
                format!("{}:/{}", mds_ip, volume_file)
            } else {
                format!("{}:/", mds_ip)
            };
            // Operator-supplied options (StorageClass `mountOptions` →
            // PV `spec.mountOptions` → VolumeCapability.mount.mount_flags).
            // Honored so the minor version — and anything else here — is
            // reachable without a driver rebuild. There was no override at
            // all before: `mount_flags` was consulted nowhere on this path,
            // so every knob below was effectively a compile-time constant.
            // Logged explicitly: after runax we could not tell "the operator
            // set nothing" from "kubelet did not pass them" from "the kernel
            // ignored them", because this read was a silent unwrap_or_default.
            let user_flags = spdk_csi_driver::mount_opts::operator_mount_flags(
                "pNFS",
                req.volume_capability.as_ref(),
            );

            let mount_opts =
                spdk_csi_driver::pnfs_csi::build_pnfs_mount_opts(mds_port, readonly, &user_flags);
            // sec=krb5*: rpc.gssd names the MDS from its IP through the
            // HOST's resolver, so the host must map it to the MDS shard's
            // Kerberos name first. Strict: no name in the publish context
            // fails the mount rather than guessing one (nfs_krb5).
            spdk_csi_driver::nfs_krb5::prepare_pnfs_node_mount(
                mds_ip,
                &mount_opts,
                req.publish_context
                    .get(spdk_csi_driver::nfs_krb5::SERVER_NAME_CONTEXT)
                    .map(String::as_str),
            )
            .map_err(tonic::Status::failed_precondition)?;
            // And every data server's address to its own principal's
            // name, for the I/O the layouts send there (Phase 3).
            spdk_csi_driver::nfs_krb5::prepare_pnfs_ds_hosts(&mount_opts)
                .map_err(tonic::Status::failed_precondition)?;

            eprintln!("📋 [pNFS] mount -t nfs4 -o {} {} {}",
                      mount_opts, nfs_source, target_path);

            let output = std::process::Command::new("mount")
                .args(["-t", "nfs4", "-o", &mount_opts, &nfs_source, &target_path])
                .output()
                .map_err(|e| tonic::Status::internal(format!("mount exec: {}", e)))?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                eprintln!("❌ [pNFS] mount failed: {}", stderr);
                return Err(tonic::Status::internal(format!(
                    "pNFS mount failed: {}", stderr.trim()
                )));
            }

            eprintln!("✅ [pNFS] mount succeeded for {}", volume_id);
            // BEFORE THE CONSUMER TOUCHES IT. The kernel resolves a SCSI
            // layout's device by path under /dev/disk/by-id, in the mount
            // namespace of whoever first triggers the layout — and a
            // container has no such directory, so it resolves to -ENOENT and
            // every I/O degrades to MDS proxying, permanently, for that
            // mount. Doing one byte of I/O here (host namespace, /dev
            // present) decides it correctly instead; the container then
            // inherits the resolved deviceid. Only block-class volumes have
            // a device to resolve, so this is scoped to them.
            if req
                .volume_context
                .get(spdk_csi_driver::pnfs_csi::ctx_keys::LAYOUT)
                .map(|v| v == "block")
                .unwrap_or(false)
            {
                spdk_csi_driver::pnfs_block_session::warm_block_layout_device(&target_path);
            }
            return Ok(tonic::Response::new(
                spdk_csi_driver::csi::NodePublishVolumeResponse {},
            ));
        }

        // Check if this is an NFS volume (RWX)
        let nfs_server_ip = req.publish_context.get("nfs.chert.us/server-ip");
        if let Some(server_ip) = nfs_server_ip {
            // ═══════════════════════════════════════════════════════════════
            // ENHANCED NFS MOUNT DEBUG LOGGING
            // ═══════════════════════════════════════════════════════════════
            eprintln!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
            eprintln!("🌐 [NFS_MOUNT] NFS Volume Detected - Starting Mount Operation");
            eprintln!("   Volume ID: {}", volume_id);
            eprintln!("   Target Path: {}", target_path);
            eprintln!("   Server IP: {}", server_ip);
            eprintln!("   Timestamp: {:?}", std::time::SystemTime::now());
            eprintln!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
            
            let export_path = req.publish_context
                .get("nfs.chert.us/export-path")
                .ok_or_else(|| tonic::Status::internal("Missing NFS export path"))?;
            let port = req.publish_context
                .get("nfs.chert.us/port")
                .map(|s| s.as_str())
                .unwrap_or("2049");
            
            eprintln!("📋 [NFS_MOUNT] Mount Parameters:");
            eprintln!("   Server: {}", server_ip);
            eprintln!("   Export: {}", export_path);
            eprintln!("   Port: {}", port);
            eprintln!("   Read-only: {}", readonly);
            
            // Mount NFS
            // Our NFS server exports at NFSv4 pseudo-root "/"
            let nfs_source = format!("{}:/", server_ip);
            
            // Build mount options
            // Note: NFSv4 uses standard port 2049, no need to specify if default
            // sec=sys is load-bearing: without it the client negotiates
            // AUTH_NULL (SECINFO lists it first), no uid reaches the server,
            // and every file lands owned by root — ownership-sensitive
            // workloads (postgres) refuse to start on the volume.
            //
            // Until 2026-08-02 this was a compile-time literal and
            // `mount_flags` was read NOWHERE on this path, so PV
            // `spec.mountOptions` were dropped on the floor for every RWX
            // volume — the same defect measured on pNFS, in a stronger form
            // (there the options at least reached the string).
            let user_flags = spdk_csi_driver::mount_opts::operator_mount_flags(
                "NFS_MOUNT",
                req.volume_capability.as_ref(),
            );
            let mount_opts =
                spdk_csi_driver::mount_opts::build_rwx_nfs_mount_opts(readonly, &user_flags);
            // sec=krb5*: rpc.gssd names the server from this ClusterIP
            // through the HOST's resolver, so the host must map it to the
            // Kerberos server name first (nfs_krb5).
            spdk_csi_driver::nfs_krb5::prepare_node_mount(
                server_ip,
                &mount_opts,
                req.publish_context
                    .get(spdk_csi_driver::nfs_krb5::SERVER_NAME_CONTEXT)
                    .map(String::as_str),
            )
            .map_err(tonic::Status::failed_precondition)?;
            
            // PRE-MOUNT CHECKS
            eprintln!("🔍 [NFS_MOUNT] Pre-mount checks:");
            let target_path_obj = std::path::Path::new(&target_path);
            eprintln!("   Target directory exists: {}", target_path_obj.exists());
            
            // Check if already mounted
            let mountpoint_check = std::process::Command::new("mountpoint")
                .arg("-q")
                .arg(&target_path)
                .status();
            let already_mounted = mountpoint_check.map(|s| s.success()).unwrap_or(false);
            eprintln!("   Already mounted: {}", already_mounted);
            
            if already_mounted {
                eprintln!("⚠️  [NFS_MOUNT] Target path is already mounted! Skipping mount.");
                let response = tonic::Response::new(spdk_csi_driver::csi::NodePublishVolumeResponse {});
                return Ok(response);
            }
            
            // Ensure target directory exists
            eprintln!("📁 [NFS_MOUNT] Creating target directory if needed...");
            std::fs::create_dir_all(&target_path)
                .map_err(|e| tonic::Status::internal(format!("Failed to create mount target: {}", e)))?;
            eprintln!("   Directory ready: {}", target_path);
            
            // MOUNT EXECUTION WITH TIMING
            let mount_start = std::time::Instant::now();
            eprintln!("⚡ [NFS_MOUNT] Executing mount command:");
            eprintln!("   Command: mount -t nfs -o {} {} {}", mount_opts, nfs_source, target_path);
            eprintln!("   Start time: {:?}", std::time::SystemTime::now());
            
            // F34: bounded. A blind `.output()` here against a black-holed
            // dead-server ClusterIP blocks a tokio worker for 15-30 min;
            // enough concurrent NodePublishes in that state wedge the whole
            // node plugin (gRPC listener alive, driver unresponsive). The
            // deadline returns a RETRYABLE Unavailable so the CO re-drives
            // the publish once the server/route recovers.
            let mount_argv = vec![
                "-t".to_string(), "nfs".to_string(),
                "-o".to_string(), mount_opts.clone(),
                nfs_source.clone(), target_path.clone(),
            ];
            let outcome = spdk_csi_driver::mount_util::bounded_mount(mount_argv, 60).await;
            let mount_duration = mount_start.elapsed();
            eprintln!("⏱️  [NFS_MOUNT] Mount command completed in {:?}", mount_duration);

            match outcome {
                spdk_csi_driver::mount_util::MountOutcome::Ok => {}
                spdk_csi_driver::mount_util::MountOutcome::TimedOut => {
                    eprintln!(
                        "❌ [NFS_MOUNT] Mount of {} timed out after {:?} — dead server \
                         black-hole; returning Unavailable for CO retry (F34)",
                        nfs_source, mount_duration
                    );
                    return Err(tonic::Status::unavailable(format!(
                        "NFS mount of {} timed out (server unreachable) — retryable (F34)",
                        nfs_source
                    )));
                }
                spdk_csi_driver::mount_util::MountOutcome::Failed(stderr) => {
                    eprintln!("❌ [NFS_MOUNT] Mount FAILED after {:?}: {}", mount_duration, stderr);
                    eprintln!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
                    return Err(tonic::Status::internal(format!("NFS mount failed: {}", stderr)));
                }
            }
            
            // POST-MOUNT VERIFICATION
            eprintln!("🔍 [NFS_MOUNT] Post-mount verification:");
            let verify_mounted = std::process::Command::new("mountpoint")
                .arg("-q")
                .arg(&target_path)
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            eprintln!("   Mountpoint verified: {}", verify_mounted);
            
            if !verify_mounted {
                eprintln!("⚠️  [NFS_MOUNT] WARNING: Mount command succeeded but mountpoint check failed!");
            }
            
            eprintln!("✅ [NFS_MOUNT] Mount completed successfully in {:?}", mount_duration);
            eprintln!("   Volume: {}", volume_id);
            eprintln!("   Mounted at: {}", target_path);
            eprintln!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
            
            let response = tonic::Response::new(spdk_csi_driver::csi::NodePublishVolumeResponse {});
            return Ok(response);
        }

        // Determine if this is a filesystem or block volume  
        let is_block_volume = if let Some(ref volume_capability) = req.volume_capability {
            matches!(volume_capability.access_type, 
                Some(spdk_csi_driver::csi::volume_capability::AccessType::Block(_)))
        } else {
            false // Default to filesystem
        };

        // Check if staging was skipped
        // With attachRequired=false, Kubernetes skips NodeStageVolume for ephemeral volumes
        // even though we advertise STAGE_UNSTAGE_VOLUME capability
        let staging_skipped = staging_target_path.is_empty();
        
        if staging_skipped && is_ephemeral {
            // EPHEMERAL VOLUME with no staging: Create lvol and mount directly
            println!("📦 [NODE_PUBLISH] Ephemeral volume - NodeStageVolume was skipped, creating lvol now");

            // Check if SPDK is available — if not, use tmpfs (nfs-only mode)
            let socket_path = self.driver.spdk_rpc_url.trim_start_matches("unix://");
            if !std::path::Path::new(socket_path).exists() {
                println!("📦 [NODE_PUBLISH] SPDK unavailable — using tmpfs for ephemeral volume");
                let size_str = req.volume_context.get("size").map(|s| s.as_str()).unwrap_or("100Mi");
                // Convert Kubernetes size format (e.g. "100Mi", "1Gi") to tmpfs format (bytes)
                let tmpfs_size = if size_str.ends_with("Gi") {
                    let n: u64 = size_str.trim_end_matches("Gi").parse().unwrap_or(1);
                    format!("{}", n * 1024 * 1024 * 1024)
                } else if size_str.ends_with("Mi") {
                    let n: u64 = size_str.trim_end_matches("Mi").parse().unwrap_or(100);
                    format!("{}", n * 1024 * 1024)
                } else {
                    size_str.to_string()
                };
                let mount_output = std::process::Command::new("mount")
                    .args(["-t", "tmpfs", "-o", &format!("size={}", tmpfs_size), "tmpfs", &target_path])
                    .output()
                    .map_err(|e| tonic::Status::internal(format!("Failed to mount tmpfs: {}", e)))?;
                if !mount_output.status.success() {
                    let error = String::from_utf8_lossy(&mount_output.stderr);
                    return Err(tonic::Status::internal(format!("tmpfs mount failed: {}", error)));
                }
                println!("✅ [NODE_PUBLISH] Ephemeral volume mounted as tmpfs at {}", target_path);
                let response = tonic::Response::new(spdk_csi_driver::csi::NodePublishVolumeResponse {});
                return Ok(response);
            }

            // For ephemeral volumes, use a shorter name (SPDK has ~64 char limit)
            // Extract last 56 chars of volume_id (keeps it unique while fitting limit)
            let short_volume_id = if volume_id.len() > 56 {
                &volume_id[volume_id.len() - 56..]
            } else {
                volume_id.as_str()
            };
            let lvol_name = format!("eph_{}", short_volume_id);
            println!("📦 [NODE_PUBLISH] Using short lvol name: {} (len: {})", lvol_name, lvol_name.len());
            let spdk = spdk_csi_driver::spdk_native::SpdkNative::new(Some(socket_path.to_string())).await
                .map_err(|e| tonic::Status::internal(format!("Failed to connect to SPDK: {}", e)))?;
            
            // Check if lvol already exists (idempotency)
            let lvol_uuid = if let Some(bdev_info) = spdk.get_bdev_by_name(&lvol_name).await
                .map_err(|e| tonic::Status::internal(format!("Failed to query SPDK: {}", e)))? {
                // Already exists
                let uuid = bdev_info["uuid"].as_str()
                    .ok_or_else(|| tonic::Status::internal("Missing UUID"))?
                    .to_string();
                println!("✅ [NODE_PUBLISH] Ephemeral volume already exists: {}", uuid);
                uuid
            } else {
                // Create the lvol
                println!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
                println!("📦 [NODE_PUBLISH] Creating ephemeral lvol on local node");
                println!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
                
                let size_str = req.volume_context.get("size")
                    .ok_or_else(|| tonic::Status::invalid_argument("Missing 'size' in volumeAttributes"))?;
                
                println!("📊 [NODE_PUBLISH] Size from volumeAttributes: {}", size_str);
                
                let size_bytes = if size_str.ends_with("Gi") {
                    size_str.trim_end_matches("Gi").parse::<u64>()
                        .map_err(|e| tonic::Status::invalid_argument(format!("Invalid size: {}", e)))? * 1024 * 1024 * 1024
                } else if size_str.ends_with("Mi") {
                    size_str.trim_end_matches("Mi").parse::<u64>()
                        .map_err(|e| tonic::Status::invalid_argument(format!("Invalid size: {}", e)))? * 1024 * 1024
                } else {
                    size_str.parse().map_err(|e| tonic::Status::invalid_argument(format!("Invalid size: {}", e)))?
                };
                
                println!("📊 [NODE_PUBLISH] Parsed size: {} bytes ({} MiB)", size_bytes, size_bytes / 1024 / 1024);
                
                println!("🔍 [NODE_PUBLISH] Querying SPDK for available LVS...");
                let lvstores = spdk.get_lvol_stores().await
                    .map_err(|e| tonic::Status::internal(format!("Failed to get LVS: {}", e)))?;
                
                println!("📊 [NODE_PUBLISH] Found {} LVS on node", lvstores.len());
                
                let lvs_name = if !lvstores.is_empty() {
                    let name = lvstores[0].name.clone();
                    println!("✅ [NODE_PUBLISH] Selected LVS: {}", name);
                    println!("   LVS free space: {} MiB", lvstores[0].free_clusters * lvstores[0].cluster_size / 1024 / 1024);
                    name
                } else {
                    return Err(tonic::Status::internal("No LVS available on this node"));
                };
                
                println!("🔧 [NODE_PUBLISH] Calling SPDK bdev_lvol_create:");
                println!("   lvs_name: {}", lvs_name);
                println!("   lvol_name: {}", lvol_name);
                println!("   size_in_mib: {}", size_bytes / 1024 / 1024);
                println!("   thin_provision: true");
                
                let uuid = spdk.create_lvol(&lvs_name, &lvol_name, size_bytes, 1048576, true).await
                    .map_err(|e| {
                        println!("❌ [NODE_PUBLISH] SPDK bdev_lvol_create failed: {}", e);
                        tonic::Status::internal(format!("Failed to create lvol: {}", e))
                    })?;
                
                println!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
                println!("✅ [NODE_PUBLISH] Created ephemeral lvol: {} (UUID: {})", lvol_name, uuid);
                println!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
                uuid
            };
            
            // Create block device (respects BLOCK_DEVICE_BACKEND environment variable)
            let device_info = self.driver.create_block_device(&lvol_uuid, &volume_id).await
                .map_err(|e| tonic::Status::internal(format!("Failed to create block device: {}", e)))?;

            let device_path = device_info.device_path;
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            
            if is_block_volume {
                // Block mode - bind the device onto the target file
                spdk_csi_driver::block_bind::bind_device(&device_path, std::path::Path::new(&target_path), readonly)
                    .await
                    .map_err(|e| tonic::Status::internal(format!("Block volume publish: {e}")))?;
            } else {
                // Format and mount filesystem
                let fs_type = req.volume_capability
                    .as_ref()
                    .and_then(|vc| {
                        if let Some(spdk_csi_driver::csi::volume_capability::AccessType::Mount(ref m)) = vc.access_type {
                            Some(m.fs_type.clone())
                        } else {
                            None
                        }
                    })
                    .unwrap_or_else(|| "ext4".to_string());
                
                let format_output = std::process::Command::new(format!("mkfs.{}", fs_type))
                    .arg(&device_path)
                    .output()
                    .map_err(|e| tonic::Status::internal(format!("Failed to format: {}", e)))?;
                
                if !format_output.status.success() {
                    let error = String::from_utf8_lossy(&format_output.stderr);
                    return Err(tonic::Status::internal(format!("Format failed: {}", error)));
                }
                
                let user_flags = spdk_csi_driver::mount_opts::operator_mount_flags(
                    "NODE_PUBLISH",
                    req.volume_capability.as_ref(),
                );
                let mut mount_cmd = std::process::Command::new("mount");
                mount_cmd
                    .args(spdk_csi_driver::mount_opts::build_block_fs_mount_args(readonly, &user_flags))
                    .args([&device_path, &target_path]);
                let mount_output = mount_cmd
                    .output()
                    .map_err(|e| tonic::Status::internal(format!("Failed to mount: {}", e)))?;

                if !mount_output.status.success() {
                    let error = String::from_utf8_lossy(&mount_output.stderr);
                    return Err(tonic::Status::internal(format!("Mount failed: {}", error)));
                }
            }
        } else if is_block_volume {
            // Block volume: bind the device NodeStage bound into the staging
            // directory -- the device its backend connected, never a name
            // derived here (this used to be /dev/ublkb<id> on every backend).
            let staged = spdk_csi_driver::block_bind::staged_device(&staging_target_path);
            if !matches!(
                spdk_csi_driver::block_bind::held(&staged),
                Ok(spdk_csi_driver::block_bind::Held::Device(_))
            ) {
                // F29 for block: kubelet believes the volume staged but the
                // staged device is gone (node reboot, a skipped NodeUnstage).
                // Re-drive NodeStage, as the filesystem path does.
                println!(
                    "🩹 [NODE] Block volume: {} holds no device — re-driving NodeStage",
                    staged.display()
                );
                let stage_req = spdk_csi_driver::csi::NodeStageVolumeRequest {
                    volume_id: req.volume_id.clone(),
                    publish_context: req.publish_context.clone(),
                    staging_target_path: staging_target_path.clone(),
                    volume_capability: req.volume_capability.clone(),
                    secrets: req.secrets.clone(),
                    volume_context: req.volume_context.clone(),
                };
                self.node_stage_volume(tonic::Request::new(stage_req))
                    .await
                    .map_err(|e| {
                        tonic::Status::new(e.code(), format!("Block volume restage failed: {}", e.message()))
                    })?;
            }
            println!("📋 [NODE] Block volume - binding {} to {}", staged.display(), target_path);
            spdk_csi_driver::block_bind::bind_device(
                &staged.to_string_lossy(),
                std::path::Path::new(&target_path),
                readonly,
            )
            .await
            .map_err(|e| tonic::Status::internal(format!("Block volume publish: {e}")))?;
        } else {
            // Filesystem volume - bind mount from staging path
            println!("📋 [NODE] Filesystem volume - bind mounting staging path to target");

            // F29: NEVER blind-bind the staging path. The kubelet
            // volume-manager cache can say "staged" after a force-delete
            // skipped NodeUnstage — the old code then bind-mounted a dead
            // superblock (reads from page cache, writes parked in jbd2)
            // or, worse, the EMPTY directory under a vanished mount (the
            // F30 fresh-fh.key export). Probe first, bounded (the probe
            // itself can hang on a dead device).
            let needs_restage = match spdk_csi_driver::mount_util::probe_staging_liveness(
                &staging_target_path,
                readonly,
                10,
            )
            .await
            {
                spdk_csi_driver::mount_util::StagingLiveness::Live => false,
                spdk_csi_driver::mount_util::StagingLiveness::NotMounted => {
                    println!(
                        "🩹 [NODE] F29: staging path {} is NOT a mountpoint — \
                         kubelet cache is stale (skipped NodeUnstage / reboot); \
                         re-driving NodeStage instead of bind-mounting the \
                         bare directory",
                        staging_target_path
                    );
                    true
                }
                spdk_csi_driver::mount_util::StagingLiveness::Dead(why) => {
                    println!(
                        "🩹 [NODE] F29: staging mount {} is DEAD ({}) — \
                         lazy-unmounting it and re-driving NodeStage instead \
                         of serving a dead superblock",
                        staging_target_path, why
                    );
                    let _ = spdk_csi_driver::mount_util::bounded_umount(
                        &staging_target_path,
                        true,
                        10,
                    )
                    .await;
                    true
                }
            };

            // F29 self-heal. Refusing here (the pre-fix behavior) wedged
            // the volume PERMANENTLY: kubelet's actual-state-of-world
            // still says "staged", so it retries publish — never stage —
            // and a driver-side umount does not update that cache. The
            // publish request carries the complete staging input set
            // (publish_context, volume_context, capability, secrets),
            // and NodeStage is idempotent over a live mount and refuses
            // to reformat a device carrying a filesystem signature — so
            // re-drive it, then require the probe to say Live before
            // bind-mounting. A stage that cannot succeed still surfaces
            // as an error: the heal never trades the refusal for a
            // blind bind.
            if needs_restage {
                let stage_req = spdk_csi_driver::csi::NodeStageVolumeRequest {
                    volume_id: req.volume_id.clone(),
                    publish_context: req.publish_context.clone(),
                    staging_target_path: staging_target_path.clone(),
                    volume_capability: req.volume_capability.clone(),
                    secrets: req.secrets.clone(),
                    volume_context: req.volume_context.clone(),
                };
                self.node_stage_volume(tonic::Request::new(stage_req))
                    .await
                    .map_err(|e| {
                        tonic::Status::new(
                            e.code(),
                            format!("F29 self-heal restage failed: {}", e.message()),
                        )
                    })?;
                match spdk_csi_driver::mount_util::probe_staging_liveness(
                    &staging_target_path,
                    readonly,
                    10,
                )
                .await
                {
                    spdk_csi_driver::mount_util::StagingLiveness::Live => {
                        println!(
                            "✅ [NODE] F29 self-heal: volume {} restaged at {}",
                            volume_id, staging_target_path
                        );
                    }
                    verdict => {
                        return Err(tonic::Status::failed_precondition(format!(
                            "staging path {} still not live after F29 self-heal \
                             restage ({:?}) — refusing to bind-mount",
                            staging_target_path, verdict
                        )));
                    }
                }
            }

            // CSI publish is idempotent: a target already showing this
            // staging mount is published. Binding again stacked one more
            // mount per call -- csi-sanity's ten-publish spec left ten;
            // NodeUnpublish took one off and answered OK, NodeUnstage
            // pulled the device from under the other nine, and the next
            // unmount hung in D state until ctrl_loss_tmo (2026-10-28).
            let already_published = match spdk_csi_driver::mount_util::mount_at(&target_path) {
                None => false,
                Some(existing) => match spdk_csi_driver::mount_util::mount_at(&staging_target_path) {
                    Some(staged)
                        if staged.dev == existing.dev
                            && staged.root == existing.root
                            && existing.read_only == readonly =>
                    {
                        true
                    }
                    staged => {
                        return Err(tonic::Status::already_exists(format!(
                            "{} already holds a mount (dev {} root {}, read_only={}) that is not this \
                             volume's staging mount ({:?}) with read_only={}; not stacking another on it",
                            target_path,
                            existing.dev,
                            existing.root,
                            existing.read_only,
                            staged.map(|s| format!("dev {} root {}", s.dev, s.root)),
                            readonly
                        )));
                    }
                },
            };
            if already_published {
                println!("✅ [NODE] {} already publishes volume {}: nothing to bind", target_path, volume_id);
            } else {
                let mut mount_cmd = std::process::Command::new("mount");
                if readonly {
                    mount_cmd.args(["--bind", "-o", "ro", &staging_target_path, &target_path]);
                } else {
                    mount_cmd.args(["--bind", &staging_target_path, &target_path]);
                }
                let mount_output = mount_cmd
                    .output()
                    .map_err(|e| tonic::Status::internal(format!("Failed to execute mount: {}", e)))?;

                if !mount_output.status.success() {
                    let error = String::from_utf8_lossy(&mount_output.stderr);
                    println!("❌ [NODE] Mount failed: {}", error);
                    return Err(tonic::Status::internal(format!("Failed to mount: {}", error)));
                }
            }
        }

        // Write ephemeral marker so NodeUnpublishVolume knows to tear down the
        // block device and lvol (it doesn't receive volume_context).
        if is_ephemeral {
            let marker_dir = "/var/lib/kubelet/plugins/disk.csi.chert.us/ephemeral";
            let _ = std::fs::create_dir_all(marker_dir);
            let marker_path = format!("{}/{}", marker_dir, volume_id);
            if let Err(e) = std::fs::write(&marker_path, "") {
                println!("⚠️ [NODE] Failed to write ephemeral marker: {}", e);
            }
        }

        println!("✅ [NODE] Volume {} published successfully at {}", volume_id, target_path);

        let response = tonic::Response::new(spdk_csi_driver::csi::NodePublishVolumeResponse {});
        println!("🔵 [GRPC] NodePublishVolume returning success response");
        Ok(response)
    }

    async fn node_unpublish_volume(
        &self,
        request: tonic::Request<spdk_csi_driver::csi::NodeUnpublishVolumeRequest>,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::NodeUnpublishVolumeResponse>, tonic::Status> {
        println!("🔵 [GRPC] Node.NodeUnpublishVolume called");
        let req = request.into_inner();
        spdk_csi_driver::csi_args::node_unpublish(&req)?;
        let volume_id = req.volume_id.clone();
        let target_path = req.target_path.clone();
        
        println!("📤 [NODE] Unpublishing volume {} from {}", volume_id, target_path);

        // A block volume's target is a FILE holding the device (block_bind):
        // unbind it and remove the file; the directory steps below then find
        // nothing. Kubelet keeps block targets under `volumeDevices/`; the
        // probes are bounded all the same.
        let is_block_target = target_path.contains("/volumeDevices/") && ["-b", "-f"].iter().any(|t| {
            std::process::Command::new("timeout")
                .args(["3", "test", t, target_path.as_str()])
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        });
        if is_block_target {
            spdk_csi_driver::block_bind::unbind_device(std::path::Path::new(&target_path))
                .await
                .map_err(|e| tonic::Status::internal(format!("Block volume unpublish: {e}")))?;
            println!("✅ [NODE] Block volume target {} unbound and removed", target_path);
        }
        println!("🔍 [DEBUG] Target path: {}", target_path);

        // Check if target path exists BEFORE unmount
        // IMPORTANT: Use 'test -e' with timeout instead of Path::exists() because
        // Path::exists() can hang indefinitely if the path is on a stale NFS mount
        println!("🔍 [DEBUG] Step 1: Checking if target path exists (with timeout)...");
        let path_check = std::process::Command::new("timeout")
            .arg("3")  // 3 second timeout for existence check
            .arg("test")
            .arg("-e")
            .arg(&target_path)
            .status();
        
        let path_check_result = match path_check {
            Ok(status) => {
                if status.success() {
                    println!("🔍 [DEBUG] Path check completed: exists=true");
                    "exists"
                } else {
                    // Check if it was a timeout (exit code 124)
                    match status.code() {
                        Some(124) => {
                            println!("⚠️ [DEBUG] Path check TIMED OUT (exit 124) - likely stale mount!");
                            "timeout_or_error"
                        }
                        Some(code) => {
                            println!("🔍 [DEBUG] Path check completed: exists=false (exit {})", code);
                            "not_found"
                        }
                        None => {
                            println!("⚠️ [DEBUG] Path check terminated by signal - treating as timeout");
                            "timeout_or_error"
                        }
                    }
                }
            }
            Err(e) => {
                println!("⚠️ [DEBUG] Path existence check failed: {}", e);
                println!("⚠️ [DEBUG] This likely means a stale mount - will try cleanup anyway");
                "timeout_or_error"
            }
        };
        
        // IMPORTANT: If path check timed out, that's a strong signal of a stale mount!
        // We should try to clean it up, not skip cleanup.
        let should_try_cleanup = match path_check_result {
            "exists" => true,
            "timeout_or_error" => true,  // Timeout = likely stale mount = try cleanup!
            "not_found" => false,
            _ => false,
        };
        
        if should_try_cleanup {
            println!("🔍 [DEBUG] Step 2: Attempting cleanup (path check result: {})...", path_check_result);
            // Check if it's actually mounted (with timeout to prevent hanging on stale mounts)
            println!("🔍 [DEBUG] Step 2a: Executing 'timeout 5 mountpoint -q {}' command...", target_path);
            let mount_check = match std::process::Command::new("timeout")
                .arg("5")  // 5 second timeout
                .arg("mountpoint")
                .arg("-q")
                .arg(&target_path)
                .status()
            {
                Ok(status) => {
                    println!("🔍 [DEBUG] Step 2b: mountpoint command completed with status: {:?}", status);
                    Ok(status)
                }
                Err(e) => {
                    println!("⚠️ [DEBUG] Step 2b: mountpoint command failed: {}", e);
                    println!("⚠️ [DEBUG] Probe inconclusive — will assume mounted (dead-mount safe)");
                    Err(e)
                }
            };
            // Drill-A fix (2026-07-04): only a clean exit 1 means "not a
            // mountpoint". A timed-out probe (exit 124) is the signature of
            // a DEAD hard NFS mount — the one case the lazy unmount below
            // exists for. Reading it as "not mounted" returned success to
            // kubelet with the mount still present; kubelet then EBUSY-
            // looped on the pod dir forever and the node stopped admitting
            // pods.
            let is_mounted = spdk_csi_driver::mount_util::mountpoint_probe_says_unmount(
                mount_check.as_ref().ok().and_then(|s| s.code()),
            );
            println!("🔍 [DEBUG] Step 2c: Treating target path as mounted: {}", is_mounted);
            
            if is_mounted {
                println!("🔍 [DEBUG] Step 3: Path is mounted, attempting unmount...");
                println!("🔧 [NODE] Unmounting target path: {}", target_path);

                // Try lazy-only unmount first. `umount -l` detaches the mount
                // point from the VFS immediately and never blocks in D-state,
                // even if the backing NFS server is dead. Only fall back to
                // force+lazy if the lazy-only attempt fails.
                println!("🔍 [DEBUG] Step 3a: Trying 'umount -l {}' (lazy-only, non-blocking)...", target_path);
                // Bounded, not a bare `umount -l`: dropping the LAST mount of
                // a superblock syncs it inside the umount syscall, so even a
                // lazy unmount of a dead device sleeps in D state -- one did
                // here and froze the node plugin until ctrl_loss_tmo
                // (2026-10-28, jbd2_log_wait_commit under cleanup_mnt). The
                // lazy unmount detaches the mount before that sync, so a
                // timed-out one is gone from the mount table and needs no
                // fallback (a second blocking umount would just hang too).
                let lazy_ok =
                    spdk_csi_driver::mount_util::bounded_umount(&target_path, true, 10).await;
                if lazy_ok {
                    println!("✅ [NODE] Lazy unmount succeeded");
                } else {
                    println!("⚠️ [NODE] Lazy unmount did not confirm (failed or timed out)");
                }

                if !lazy_ok && spdk_csi_driver::mount_util::mount_at(&target_path).is_some() {
                    println!("🔍 [DEBUG] Step 3b: Falling back to 'timeout 10 umount -f -l {}'...", target_path);
                    let umount_result = std::process::Command::new("timeout")
                        .arg("10")
                        .arg("umount")
                        .arg("-f")
                        .arg("-l")
                        .arg(&target_path)
                        .output();

                    match umount_result {
                        Ok(output) if output.status.success() => {
                            println!("✅ [NODE] Force+lazy unmount succeeded");
                        }
                        Ok(output) => {
                            let error = String::from_utf8_lossy(&output.stderr);
                            println!("⚠️ [NODE] Force+lazy unmount failed: {} (continuing cleanup)", error);
                        }
                        Err(e) => {
                            println!("⚠️ [NODE] Force+lazy unmount exec error: {} (continuing cleanup)", e);
                        }
                    }
                }

                // Peel every mount still stacked on the target (the pre-fix
                // NodePublish bound once per call), checking the mount table
                // rather than probing the path. A mount that survives is an
                // error, not a warning behind success: NodeUnstage would
                // otherwise disconnect the device from under it.
                let mut peeled = 0;
                while spdk_csi_driver::mount_util::mount_at(&target_path).is_some() && peeled < 16 {
                    spdk_csi_driver::mount_util::bounded_umount(&target_path, true, 10).await;
                    peeled += 1;
                }
                if peeled > 0 {
                    println!("🔧 [NODE] Peeled {} more mount(s) stacked on {}", peeled, target_path);
                }
                if spdk_csi_driver::mount_util::mount_at(&target_path).is_some() {
                    return Err(tonic::Status::internal(format!(
                        "{} is still a mountpoint after {} more unmounts; not reporting it unpublished",
                        target_path, peeled
                    )));
                }

                // Verify unmount — bounded: an unbounded mountpoint(1) here
                // blocks the whole RPC if the umount failed and the mount is
                // still dead (same drill-A family as Step 2c).
                let verify_mount = std::process::Command::new("timeout")
                    .arg("5")
                    .arg("mountpoint")
                    .arg("-q")
                    .arg(&target_path)
                    .status();
                let still_mounted = spdk_csi_driver::mount_util::mountpoint_probe_says_unmount(
                    verify_mount.as_ref().ok().and_then(|s| s.code()),
                );
                if still_mounted {
                    println!("⚠️ [NODE] WARNING: Path still shows as mounted (or probe inconclusive) after umount!");
                } else {
                    println!("✅ [NODE] Verified: Target path is no longer mounted");
                }
            } else {
                println!("🔍 [DEBUG] Step 3: Path is NOT mounted, skipping umount");
                println!("ℹ️ [NODE] Target path exists but is not mounted, skipping umount");
            }
            
            // Check directory state before removal (with timeout)
            println!("🔍 [DEBUG] Step 4: Checking directory state before removal...");
            let dir_check = std::process::Command::new("timeout")
                .arg("3")
                .arg("test")
                .arg("-d")  // test if it's a directory
                .arg(&target_path)
                .status();
            let is_dir = dir_check.map(|s| s.success()).unwrap_or(false);
            println!("🔍 [DEBUG] Target path is directory: {}", is_dir);
            
            // Try to remove the directory
            println!("🔍 [DEBUG] Step 5: Attempting to remove directory...");
            match std::fs::remove_dir(&target_path) {
                Ok(_) => {
                    println!("✅ [NODE] Target directory removed successfully");
                    
                    // Verify removal (with timeout)
                    let verify_check = std::process::Command::new("timeout")
                        .arg("3")
                        .arg("test")
                        .arg("-e")
                        .arg(&target_path)
                        .status();
                    let still_exists = verify_check.map(|s| s.success()).unwrap_or(false);
                    if still_exists {
                        println!("⚠️ [NODE] WARNING: Directory still exists after removal!");
                    } else {
                        println!("✅ [NODE] Verified: Directory no longer exists");
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // Directory already gone - this is success!
                    println!("ℹ️ [NODE] Target directory already removed (not an error)");
                }
                Err(e) => {
                    println!("🔍 [DEBUG] Step 5b: Failed to remove directory");
                    println!("⚠️ [NODE] Failed to remove target directory: {}", e);
                    println!("🔍 [DEBUG] Error kind: {:?}", e.kind());
                    // Check if directory still exists and what's in it (with timeout)
                    let exists_check = std::process::Command::new("timeout")
                        .arg("3")
                        .arg("test")
                        .arg("-e")
                        .arg(&target_path)
                        .status();
                    if exists_check.map(|s| s.success()).unwrap_or(false) {
                        // Try to count entries, but don't block if it hangs
                        // read_dir itself can hang on stale mounts, so just skip it
                        println!("🔍 [DEBUG] Directory still exists (skipping entry count to avoid hanging)");
                    }
                }
            }
        } else {
            println!("🔍 [DEBUG] Step 2: Path confirmed not found, skipping cleanup");
            println!("ℹ️ [NODE] Target path does not exist, nothing to clean up");
        }
        
        // Final state check (with timeout to avoid hanging on stale mounts)
        println!("🔍 [DEBUG] Step 6: Final state check...");
        let final_check = std::process::Command::new("timeout")
            .arg("3")
            .arg("test")
            .arg("-e")
            .arg(&target_path)
            .status();
        let path_exists_after = final_check.map(|s| s.success()).unwrap_or(false);
        println!("🔍 [DEBUG] Target path exists after cleanup: {}", path_exists_after);

        // Ephemeral volume cleanup: tear down block device + lvol.
        // For ephemeral CSI volumes, NodeUnpublishVolume is the ONLY cleanup call —
        // NodeUnstageVolume and DeleteVolume are never called by kubelet.
        let ephemeral_marker = format!("/var/lib/kubelet/plugins/disk.csi.chert.us/ephemeral/{}", volume_id);
        let is_ephemeral = std::path::Path::new(&ephemeral_marker).exists();
        if is_ephemeral {
            let _ = std::fs::remove_file(&ephemeral_marker);
            let eph_start = std::time::Instant::now();
            println!("🧹 [NODE] Ephemeral volume detected — cleaning up block device and lvol");
            let nqn = spdk_csi_driver::identity::volume_nqn(&volume_id);
            let backend_mode = std::env::var("BLOCK_DEVICE_BACKEND").unwrap_or("ublk".to_string());
            println!("🧹 [NODE] Ephemeral cleanup: backend={}, nqn={}", backend_mode, nqn);

            match backend_mode.as_str() {
                "nvmeof" => {
                    // Use the node agent endpoint which handles both kernel disconnect
                    // and SPDK subsystem deletion in the correct order.
                    println!("🧹 [NODE] Ephemeral: calling /api/blockdev/delete_nvmeof...");
                    let delete_params = serde_json::json!({ "nqn": nqn });
                    match self.driver.call_node_agent(&self.driver.node_id, "/api/blockdev/delete_nvmeof", &delete_params).await {
                        Ok(_) => println!("✅ [NODE] Ephemeral NVMe-oF block device deleted ({:?})", eph_start.elapsed()),
                        Err(e) => println!("⚠️ [NODE] Ephemeral NVMe-oF deletion failed ({:?}): {}", eph_start.elapsed(), e),
                    }
                }
                _ => {
                    println!("🧹 [NODE] Ephemeral: deleting ublk device...");
                    let ublk_id = self.driver.generate_ublk_id(&volume_id);
                    if let Err(e) = self.driver.delete_ublk_device(ublk_id).await {
                        println!("⚠️ [NODE] Ephemeral ublk device deletion failed ({:?}): {}", eph_start.elapsed(), e);
                    } else {
                        println!("✅ [NODE] Ephemeral ublk device deleted ({:?})", eph_start.elapsed());
                    }
                }
            }

            // Delete the lvol — derive the name the same way NodePublishVolume created it
            let short_volume_id = if volume_id.len() > 56 {
                &volume_id[volume_id.len() - 56..]
            } else {
                volume_id.as_str()
            };
            let lvol_name = format!("eph_{}", short_volume_id);
            println!("🧹 [NODE] Ephemeral: deleting lvol '{}'...", lvol_name);
            match self.driver.delete_lvol(&self.driver.node_id, &lvol_name).await {
                Ok(_) => println!("✅ [NODE] Ephemeral lvol '{}' deleted ({:?})", lvol_name, eph_start.elapsed()),
                Err(e) if e.to_string().contains("No such device") || e.to_string().contains("not found") => {
                    println!("ℹ️ [NODE] Ephemeral lvol '{}' already removed ({:?})", lvol_name, eph_start.elapsed());
                }
                Err(e) => println!("⚠️ [NODE] Ephemeral lvol deletion failed ({:?}): {}", eph_start.elapsed(), e),
            }
            println!("🧹 [NODE] Ephemeral cleanup complete — total time: {:?}", eph_start.elapsed());
        }

        println!("🔍 [DEBUG] Step 7: Preparing success response...");
        println!("✅ [NODE] Volume {} unpublished successfully", volume_id);

        let response = tonic::Response::new(spdk_csi_driver::csi::NodeUnpublishVolumeResponse {});
        println!("🔵 [GRPC] NodeUnpublishVolume returning success response");
        println!("🔍 [DEBUG] Step 8: Returning response to caller");
        Ok(response)
    }

    async fn node_get_volume_stats(
        &self,
        request: tonic::Request<spdk_csi_driver::csi::NodeGetVolumeStatsRequest>,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::NodeGetVolumeStatsResponse>, tonic::Status> {
        let req = request.into_inner();
        spdk_csi_driver::csi_args::node_get_volume_stats(&req)?;
        spdk_csi_driver::csi_args::volume_path_exists(&req.volume_path)?;
        println!("🔵 [GRPC] Node.NodeGetVolumeStats called for volume: {}", req.volume_id);
        println!("   Volume path: {}", req.volume_path);

        use spdk_csi_driver::csi::{VolumeUsage, VolumeCondition, volume_usage::Unit};

        // Get volume info to find the lvol UUID and node. A replicated
        // volume carries a replica list instead of the single-replica
        // node/lvol attributes read here; its health is the local raid's
        // (below). Returning early for it left every r2/r3 volume with no
        // usage and an abnormal "Volume not found" condition (csi-sanity,
        // 2026-10-28).
        let replicated = matches!(self.driver.get_replicas_from_pv(&req.volume_id).await, Ok(Some(_)));
        let volume_info = match self.driver.get_volume_info(&req.volume_id).await {
            Ok(info) => Some(info),
            Err(_) if replicated => None,
            Err(e) => {
                println!("⚠️ [NODE] Could not get volume info: {}", e);
                // Volume not found - report as abnormal
                return Ok(tonic::Response::new(spdk_csi_driver::csi::NodeGetVolumeStatsResponse {
                    usage: vec![],
                    volume_condition: Some(VolumeCondition {
                        abnormal: true,
                        message: format!("Volume not found: {}", e),
                    }),
                }));
            }
        };

        // Check if backing storage exists and is healthy
        let health = match &volume_info {
            Some(info) => self.driver.check_backing_storage_health(&info.node_name, &info.lvol_uuid).await,
            None => Ok(spdk_csi_driver::driver::BackingStorageHealth::replicated()),
        };

        let (abnormal, message) = match health {
            Ok(h) if h.exists && h.healthy => {
                (false, "Volume is healthy".to_string())
            }
            Ok(h) if h.exists && !h.healthy => {
                (true, format!("Volume degraded: {}", h.message))
            }
            Ok(h) if !h.exists => {
                (true, format!("Backing storage not found: {}", h.message))
            }
            Ok(h) if !h.node_reachable => {
                (true, format!("Storage node unreachable: {}", h.message))
            }
            Ok(h) => {
                (true, h.message)
            }
            Err(e) => {
                (true, format!("Health check failed: {}", e))
            }
        };

        // Multi-replica volumes: the raid bdev on this node is the authority
        // on redundancy. A degraded leg must surface as an abnormal volume
        // condition (phase 0 fix — previously invisible to kubelet).
        let (abnormal, message) = match self.driver.check_local_raid_health(&req.volume_id).await {
            Some((true, raid_msg)) => (true, raid_msg),
            Some((false, raid_msg)) if !abnormal => (false, raid_msg),
            _ => (abnormal, message),
        };

        println!("{} [NODE] Volume health: abnormal={}, message={}",
            if abnormal { "⚠️" } else { "✅" },
            abnormal,
            message);

        // Try to get filesystem stats if the volume is mounted.
        //
        // BOUNDED (Phase-3 drill A finding, 2026-07-04 — audit L2 made
        // real): `Path::exists()` and `statvfs` are blocking syscalls that
        // pin a runtime worker in D-state when the path is a dead hard NFS
        // mount (RWX client whose server died). Kubelet polls stats per
        // volume ~every minute, so each call ate one worker until the gRPC
        // liveness probe starved and kubelet SIGKILLed the plugin — a
        // permanent crash loop that also took down the co-located node
        // agent (remote attaches to this node then failed EIO). Both calls
        // now run on a blocking thread under a 5 s timeout; a timeout
        // reports the volume ABNORMAL instead of hanging. The timed-out
        // thread parks in D-state until the mount revives — a bounded leak
        // (one per poll while dead), infinitely cheaper than plugin death.
        let mut usage = Vec::new();
        let mut abnormal = abnormal;
        let mut message = message;

        // A block volume's path is the device itself (block_bind): its size
        // is the whole report -- statvfs there would describe devtmpfs.
        // Kubelet keeps block volumes under `volumeDevices/`; no other path
        // is probed (a dead NFS mount would park another thread).
        let block_total = if !req.volume_path.contains("/volumeDevices/") {
            None
        } else {
            let p = req.volume_path.clone();
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                tokio::task::spawn_blocking(move || {
                    let path = std::path::Path::new(&p);
                    match spdk_csi_driver::block_bind::held(path) {
                        Ok(spdk_csi_driver::block_bind::Held::Device(_)) => {
                            spdk_csi_driver::block_bind::device_bytes(path).ok()
                        }
                        _ => None,
                    }
                }),
            )
            .await
            .ok()
            .and_then(Result::ok)
            .flatten()
        };
        if let Some(total) = block_total {
            usage.push(VolumeUsage {
                unit: Unit::Bytes as i32,
                total: total as i64,
                available: 0,
                used: 0,
            });
        } else if !req.volume_path.is_empty() {
            let stats_path = req.volume_path.clone();
            let fs_stats = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                tokio::task::spawn_blocking(move || {
                    if !std::path::Path::new(&stats_path).exists() {
                        return Ok(None);
                    }
                    nix::sys::statvfs::statvfs(stats_path.as_str()).map(Some)
                }),
            )
            .await;

            match fs_stats {
                Ok(Ok(Ok(Some(stats)))) => {
                    let block_size = stats.block_size() as i64;
                    let total_blocks = stats.blocks() as i64;
                    let free_blocks = stats.blocks_free() as i64;
                    let avail_blocks = stats.blocks_available() as i64;

                    let total_bytes = total_blocks * block_size;
                    let available_bytes = avail_blocks * block_size;
                    let used_bytes = (total_blocks - free_blocks) * block_size;

                    usage.push(VolumeUsage {
                        unit: Unit::Bytes as i32,
                        total: total_bytes,
                        available: available_bytes,
                        used: used_bytes,
                    });

                    // Also report inode stats
                    let total_inodes = stats.files() as i64;
                    let free_inodes = stats.files_free() as i64;
                    let used_inodes = total_inodes - free_inodes;

                    usage.push(VolumeUsage {
                        unit: Unit::Inodes as i32,
                        total: total_inodes,
                        available: free_inodes,
                        used: used_inodes,
                    });

                    println!("📊 [NODE] Volume stats: {} bytes total, {} bytes used, {} bytes available",
                        total_bytes, used_bytes, available_bytes);
                }
                Ok(Ok(Ok(None))) => {
                    // Path absent — not mounted here; health condition alone.
                }
                Ok(Ok(Err(e))) => {
                    println!("⚠️ [NODE] Could not get filesystem stats: {}", e);
                    // Continue - we can still report health condition without usage stats
                }
                Ok(Err(join_err)) => {
                    println!("⚠️ [NODE] Filesystem stats task failed: {}", join_err);
                }
                Err(_elapsed) => {
                    println!(
                        "⚠️ [NODE] Filesystem stats TIMED OUT after 5s for {} — mount unresponsive (dead NFS server?)",
                        req.volume_path
                    );
                    abnormal = true;
                    message = format!(
                        "filesystem stats timed out — mount unresponsive (dead NFS backend?); {}",
                        message
                    );
                }
            }
        }

        Ok(tonic::Response::new(spdk_csi_driver::csi::NodeGetVolumeStatsResponse {
            usage,
            volume_condition: Some(VolumeCondition {
                abnormal,
                message,
            }),
        }))
    }

    async fn node_expand_volume(
        &self,
        request: tonic::Request<spdk_csi_driver::csi::NodeExpandVolumeRequest>,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::NodeExpandVolumeResponse>, tonic::Status> {
        let req = request.into_inner();
        spdk_csi_driver::csi_args::node_expand(&req)?;
        spdk_csi_driver::csi_args::volume_path_exists(&req.volume_path)?;
        println!("🔵 [GRPC] Node.NodeExpandVolume called for volume: {}", req.volume_id);
        println!("   Volume path: {}", req.volume_path);
        println!("   Capacity range: {:?}", req.capacity_range);
        
        // Get the target capacity
        let target_bytes = req.capacity_range
            .as_ref()
            .and_then(|cr| Some(cr.required_bytes))
            .unwrap_or(0);
        
        println!("   Target capacity: {} bytes", target_bytes);
        
        // The volume_path is the mount point (e.g., /var/lib/kubelet/pods/.../volumes/...)
        // We need to find the underlying block device and resize the filesystem
        
        // Find the block device for this mount point
        let findmnt_output = std::process::Command::new("findmnt")
            .args(&["-n", "-o", "SOURCE", &req.volume_path])
            .output()
            .map_err(|e| tonic::Status::internal(format!("Failed to find block device: {}", e)))?;
        
        if !findmnt_output.status.success() {
            return Err(tonic::Status::internal("Failed to find mount source"));
        }
        
        let block_device = String::from_utf8_lossy(&findmnt_output.stdout).trim().to_string();
        println!("   Block device: {}", block_device);

        // Identity contract, audit L3: an RWX/ROX client publishes an NFS
        // mount — no node-side block device exists and there is nothing to
        // grow here (the fs belongs to the server's backing attachment).
        // Succeed as a no-op; the resize path below would otherwise run
        // blkid/nvme-resize against a `host:/export` string, fail, and
        // leave kubelet retrying the expansion forever.
        let fstype_probe = std::process::Command::new("findmnt")
            .args(&["-n", "-o", "FSTYPE", &req.volume_path])
            .output()
            .map_err(|e| tonic::Status::internal(format!("Failed to detect mount fstype: {}", e)))?;
        let mount_fstype = String::from_utf8_lossy(&fstype_probe.stdout).trim().to_string();
        if spdk_csi_driver::mount_util::fstype_is_nfs(&mount_fstype) {
            println!("   NFS client mount ({}) — node-side expansion is a no-op by contract", mount_fstype);
            return Ok(tonic::Response::new(spdk_csi_driver::csi::NodeExpandVolumeResponse {
                capacity_bytes: target_bytes,
            }));
        }

        // v1.21.0 device-size guard: verify the kernel block device already
        // reflects the target BEFORE growing the filesystem. resize2fs on a
        // stale device is a silent success-no-op — the PVC then reports the
        // new capacity over a filesystem that never grew (the ublk backend
        // has no online-resize path until kernel ≥ 6.16 + an SPDK patch,
        // and on the nvmeof backend the AEN-driven rescan may not have
        // landed yet — doc §2.2). A short settle window absorbs the AEN
        // propagation; a genuinely stale device fails LOUDLY so kubelet
        // keeps retrying instead of recording a half-applied expand.
        // Fail-open only when the probe tool itself is unavailable.
        if target_bytes > 0 {
            let mut dev_bytes: Option<u64> = None;
            for attempt in 0..4u32 {
                let probe = std::process::Command::new("blockdev")
                    .args(&["--getsize64", &block_device])
                    .output();
                match probe {
                    Ok(o) if o.status.success() => {
                        match String::from_utf8_lossy(&o.stdout).trim().parse::<u64>() {
                            Ok(sz) => {
                                dev_bytes = Some(sz);
                                if sz >= target_bytes as u64 {
                                    break;
                                }
                                if attempt < 3 {
                                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                                }
                            }
                            Err(_) => break, // unparseable → fail-open
                        }
                    }
                    _ => break, // blockdev missing/failed → fail-open
                }
            }
            match dev_bytes {
                Some(sz) if sz < target_bytes as u64 => {
                    let msg = format!(
                        "block device {} is {} bytes but the expand target is {} — the \
                         kernel device has not grown (ublk has no online resize below \
                         kernel 6.16; an NVMe-oF namespace rescan may still be pending). \
                         Refusing to report success over a stale device; kubelet retries.",
                        block_device, sz, target_bytes
                    );
                    eprintln!("❌ [GRPC] {}", msg);
                    return Err(tonic::Status::failed_precondition(msg));
                }
                Some(sz) => println!("   Device size verified: {} bytes >= target {}", sz, target_bytes),
                None => println!("   Device size unverifiable (blockdev unavailable) — proceeding as before v1.21"),
            }
        }

        // Detect filesystem type
        let blkid_output = std::process::Command::new("blkid")
            .args(&["-o", "value", "-s", "TYPE", &block_device])
            .output()
            .map_err(|e| tonic::Status::internal(format!("Failed to detect filesystem: {}", e)))?;
        
        let fs_type = String::from_utf8_lossy(&blkid_output.stdout).trim().to_string();
        println!("   Detected filesystem type: {}", fs_type);
        
        // Resize based on filesystem type
        // The underlying block device should already be resized by ControllerExpandVolume
        let result = if fs_type == "ext4" || fs_type == "ext3" || fs_type == "ext2" {
            // For ext filesystems, use resize2fs on the block device
            println!("   Running resize2fs on {}", block_device);
            std::process::Command::new("resize2fs")
                .arg(&block_device)
                .output()
        } else if fs_type == "xfs" {
            // For XFS, use xfs_growfs on the mount point
            println!("   Running xfs_growfs on {}", req.volume_path);
            std::process::Command::new("xfs_growfs")
                .arg(&req.volume_path)
                .output()
        } else {
            return Err(tonic::Status::unimplemented(format!("Unsupported filesystem type: {}", fs_type)));
        };
        
        match result {
            Ok(output) if output.status.success() => {
                println!("✅ [GRPC] Filesystem resized successfully");
                println!("   Output: {}", String::from_utf8_lossy(&output.stdout));
                Ok(tonic::Response::new(spdk_csi_driver::csi::NodeExpandVolumeResponse {
                    capacity_bytes: target_bytes,
                }))
            }
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                eprintln!("❌ [GRPC] Filesystem resize failed: {}", stderr);
                Err(tonic::Status::internal(format!("Filesystem resize failed: {}", stderr)))
            }
            Err(e) => {
                eprintln!("❌ [GRPC] Failed to execute resize command: {}", e);
                Err(tonic::Status::internal(format!("Failed to execute resize command: {}", e)))
            }
        }
    }

    async fn node_get_capabilities(
        &self,
        _request: tonic::Request<spdk_csi_driver::csi::NodeGetCapabilitiesRequest>,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::NodeGetCapabilitiesResponse>, tonic::Status> {
        println!("🔵 [GRPC] Node.NodeGetCapabilities called");
        use spdk_csi_driver::csi::{node_service_capability::rpc::Type as RpcType, NodeServiceCapability, node_service_capability::Rpc};

        let capabilities = vec![
            NodeServiceCapability {
                r#type: Some(spdk_csi_driver::csi::node_service_capability::Type::Rpc(Rpc {
                    r#type: RpcType::StageUnstageVolume as i32,
                })),
            },
            NodeServiceCapability {
                r#type: Some(spdk_csi_driver::csi::node_service_capability::Type::Rpc(Rpc {
                    r#type: RpcType::ExpandVolume as i32,
                })),
            },
            NodeServiceCapability {
                r#type: Some(spdk_csi_driver::csi::node_service_capability::Type::Rpc(Rpc {
                    r#type: RpcType::VolumeMountGroup as i32,
                })),
            },
            // Volume health monitoring capabilities
            NodeServiceCapability {
                r#type: Some(spdk_csi_driver::csi::node_service_capability::Type::Rpc(Rpc {
                    r#type: RpcType::GetVolumeStats as i32,
                })),
            },
            NodeServiceCapability {
                r#type: Some(spdk_csi_driver::csi::node_service_capability::Type::Rpc(Rpc {
                    r#type: RpcType::VolumeCondition as i32,
                })),
            },
        ];

        println!("✅ [GRPC] Node.NodeGetCapabilities returning: StageUnstageVolume, ExpandVolume, VolumeMountGroup, GetVolumeStats, VolumeCondition");
        Ok(tonic::Response::new(spdk_csi_driver::csi::NodeGetCapabilitiesResponse { capabilities }))
    }

    async fn node_get_info(
        &self,
        _request: tonic::Request<spdk_csi_driver::csi::NodeGetInfoRequest>,
    ) -> Result<tonic::Response<spdk_csi_driver::csi::NodeGetInfoResponse>, tonic::Status> {
        println!("🔵 [GRPC] Node.NodeGetInfo called");
        // Advertise this node's identity as a topology segment so
        // external-provisioner can steer WaitForFirstConsumer creates to
        // the consuming pod's node (see TOPOLOGY_NODE_KEY). The segment
        // value is NODE_ID (spec.nodeName), matching the names the
        // controller's placement compares against.
        let mut segments = std::collections::HashMap::new();
        segments.insert(
            spdk_csi_driver::TOPOLOGY_NODE_KEY.to_string(),
            self.driver.node_id.clone(),
        );
        Ok(tonic::Response::new(spdk_csi_driver::csi::NodeGetInfoResponse {
            node_id: self.driver.node_id.clone(),
            max_volumes_per_node: 0, // 0 means unlimited
            accessible_topology: Some(spdk_csi_driver::csi::Topology { segments }),
        }))
    }
}
