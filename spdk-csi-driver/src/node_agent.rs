// node_agent_minimal.rs - Clean Minimal State Node Agent
// FOR NODE AGENTS ONLY - Uses direct Unix socket communication with SPDK
// Replaces all CRD operations with MinimalDiskService

use std::sync::Arc;
use tokio::time::{Duration, interval};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use warp::Filter;
use warp::{Rejection, Reply};
use warp::http::StatusCode;
use tracing::{debug, info, warn, error};

use crate::minimal_disk_service::MinimalDiskService;
use crate::driver::SpdkCsiDriver;
use crate::minimal_models::ReplicaInfo;

// Kubernetes API imports for node UID and PV queries
use kube::Api;
use kube::api::ListParams;
use k8s_openapi::api::core::v1::PersistentVolume;

/// F37 opener probe verdict for a same-bdev ublk stranger (see
/// `ublk_opener_state`). Unknown is handled like Busy: never reap blind.
#[derive(Debug, Clone, Copy, PartialEq)]
enum UblkOpenerState {
    Free,
    Busy,
    Unknown,
}

/// Minimal State Node Agent - Uses direct SPDK queries instead of CRDs
pub struct NodeAgent {
    pub node_name: String,
    pub node_uid: Arc<tokio::sync::RwLock<String>>, // Kubernetes node UID for PV label-based replica discovery
    pub spdk_socket_path: String,
    pub disk_service: MinimalDiskService,
    pub driver: Arc<SpdkCsiDriver>,
    /// §10-14 orphan-sweep strike counts, persisted across sweep cycles
    /// (shared by clone so the monitor task and HTTP handlers see one).
    orphan_strikes: Arc<tokio::sync::Mutex<std::collections::HashMap<String, u32>>>,
    /// Data-path-lost strike counts (attached volume, raid missing),
    /// keyed by PV name — see `detect_lost_data_paths`.
    data_path_strikes: Arc<tokio::sync::Mutex<std::collections::HashMap<String, u32>>>,
    /// PVs whose raid this agent has observed PRESENT (so a later absence
    /// is a collapse, not an in-flight NodeStage) and PVs already warned
    /// this episode — see `raid_collapse_verdict` (7b-3 P1).
    data_path_raid_seen: Arc<tokio::sync::Mutex<std::collections::HashSet<String>>>,
    data_path_warned: Arc<tokio::sync::Mutex<std::collections::HashSet<String>>>,
    /// Dead-controller strike counts (reconnect-looping flint controllers),
    /// keyed by controller name — see `reap_dead_controllers`.
    controller_reap_strikes: Arc<tokio::sync::Mutex<std::collections::HashMap<String, u32>>>,
    /// #1: NVMe-oF targets this node currently exports, keyed by NQN, with
    /// the params needed to RE-create each (recorded on create, dropped on
    /// delete, seeded from live SPDK at startup). The fast loss-detector
    /// diffs the keys against SPDK's live subsystems and re-exports any
    /// missing one directly — covering single-replica volumes (DS/MDS
    /// state.db, plain RWO) that the replica-only periodic reconcile skips.
    exported_targets: Arc<tokio::sync::Mutex<std::collections::HashMap<String, TargetExport>>>,
    /// ublk-backend analog of `exported_targets`: ublk disks this node
    /// should be serving, keyed by ublk id → backing bdev name (recorded on
    /// create, dropped on stop, backfilled by ground-truth rehydration).
    /// The fast loss-detector diffs the keys against `ublk_get_disks` and
    /// recovers/restarts any missing disk — recovery first, because with
    /// UBLK_F_USER_RECOVERY the kernel device (and the mount on top of it)
    /// survives an spdk-tgt death waiting for a new server.
    expected_ublk: Arc<tokio::sync::Mutex<std::collections::HashMap<u32, String>>>,
    /// Remote-chain companions to `expected_ublk`: bdev name → (volume
    /// NQN, storage node) for consumer-side hybrid chains, so the fast
    /// detector can re-drive the SPDK-initiator attach too — not just the
    /// ublk disk — when a roll takes both sides down (1u/1.15: waiting on
    /// 60s monitor ticks lost the race against the liveness bounce).
    expected_remote: Arc<tokio::sync::Mutex<std::collections::HashMap<String, (String, String)>>>,
}

/// #1: the params to reconstruct one NVMe-oF export after spdk-tgt drops it.
#[derive(Debug, Clone)]
struct TargetExport {
    bdev_name: String,
    target_ip: String,
    target_port: u16,
}

/// P4: apply the global dead-target timeouts (`bdev_nvme_set_options`) to a
/// fresh spdk-tgt, with `enable_flush: true` (without it bdev_nvme drops
/// every FLUSH: see `DeadTargetTimeouts::set_options_params`). Must run
/// before the first controller attach; -EPERM means controllers already
/// exist — either this boot already applied them or the target predates the
/// agent (pre-fix window), and the options land on the next tgt restart (the
/// first attach after a restart also applies them, `spdk_native`).
async fn apply_dead_target_timeouts(disk_service: &MinimalDiskService) {
    let timeouts = crate::nvme_recovery::DeadTargetTimeouts::from_env();
    if timeouts.transport_retry_count.is_some()
        && std::env::var("FLINT_SPDK_TRANSPORT_ACK_TIMEOUT_EXP").is_ok()
    {
        warn!(
            "[NODE_AGENT] FLINT_SPDK_TRANSPORT_ACK_TIMEOUT_EXP is TCP's and is ignored on RDMA legs; \
             set {} instead",
            crate::nvme_recovery::RDMA_ACK_TIMEOUT_EXP_ENV
        );
    }
    let params = timeouts.set_options_params();
    let payload = json!({ "method": "bdev_nvme_set_options", "params": params });
    match disk_service.call_spdk_rpc(&payload).await {
        Ok(_) => info!(
            transport_ack_timeout_exp = timeouts.transport_ack_timeout_exp,
            transport_retry_count = ?timeouts.transport_retry_count,
            io_timeout_secs = timeouts.io_timeout_secs,
            tcp_connect_timeout_ms = timeouts.tcp_connect_timeout_ms,
            "[NODE_AGENT] Dead-target timeouts and enable_flush applied (P4: blackholed leg now faults in ~2^exp ms + fast_io_fail; FLUSH reaches bdev_nvme's controllers)"
        ),
        Err(e) if e.to_string().contains("not permitted") => info!(
            "[NODE_AGENT] bdev_nvme_set_options refused — controllers already attached; \
             timeouts apply on the next spdk-tgt restart"
        ),
        Err(e) => warn!(
            error = %e,
            "[NODE_AGENT] bdev_nvme_set_options failed (continuing — detection latency stays pre-P4)"
        ),
    }
}

/// Whether kubelet's `vol_data.json` at `path` names `volume_handle`.
fn vol_data_names(path: &std::path::Path, volume_handle: &str) -> bool {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|c| serde_json::from_str::<serde_json::Value>(&c).ok())
        .and_then(|v| v["volumeHandle"].as_str().map(|h| h == volume_handle))
        .unwrap_or(false)
}

/// One volume's stage on this node, from [`NodeAgent::staged_paths_under`].
#[derive(Debug, Default, PartialEq)]
struct StagedPaths {
    /// Filesystem staging mounts.
    globalmounts: Vec<std::path::PathBuf>,
    /// Raw block staged device files (`block_bind::STAGED_DEVICE`).
    block_devices: Vec<std::path::PathBuf>,
}

/// The membership barrier loop's memory of one raid holding writes, keyed by
/// the raid's uuid (a raid created again under the name starts afresh).
struct BarrierWatch {
    /// first seen holding, for the WritesHeld event
    since: tokio::time::Instant,
    warned: bool,
    /// consecutive passes whose attachment read none
    nowhere: u32,
    backoff: Duration,
    next_try: tokio::time::Instant,
    next_log: tokio::time::Instant,
}

impl BarrierWatch {
    fn new(now: tokio::time::Instant) -> Self {
        BarrierWatch {
            since: now,
            warned: false,
            nowhere: 0,
            backoff: Duration::ZERO,
            next_try: now,
            next_log: now,
        }
    }
}

impl NodeAgent {
    pub fn new(
        node_name: String,
        spdk_socket_path: String,
        driver: Arc<SpdkCsiDriver>,
    ) -> Self {
        let disk_service = MinimalDiskService::new(node_name.clone(), spdk_socket_path.clone());

        Self {
            node_name,
            node_uid: Arc::new(tokio::sync::RwLock::new(String::new())), // Will be fetched asynchronously in start()
            spdk_socket_path,
            disk_service,
            driver,
            orphan_strikes: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            data_path_strikes: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            data_path_raid_seen: Arc::new(tokio::sync::Mutex::new(std::collections::HashSet::new())),
            data_path_warned: Arc::new(tokio::sync::Mutex::new(std::collections::HashSet::new())),
            controller_reap_strikes: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            exported_targets: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            expected_ublk: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            expected_remote: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
        }
    }

    /// Create a new NodeAgent with reserved devices loaded
    pub async fn new_with_reserved_devices(
        node_name: String,
        spdk_socket_path: String,
        driver: Arc<SpdkCsiDriver>,
    ) -> Self {
        let disk_service = MinimalDiskService::new_with_reserved_devices(
            node_name.clone(),
            spdk_socket_path.clone()
        ).await;

        Self {
            node_name,
            node_uid: Arc::new(tokio::sync::RwLock::new(String::new())), // Will be fetched asynchronously in start()
            spdk_socket_path,
            disk_service,
            driver,
            orphan_strikes: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            data_path_strikes: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            data_path_raid_seen: Arc::new(tokio::sync::Mutex::new(std::collections::HashSet::new())),
            data_path_warned: Arc::new(tokio::sync::Mutex::new(std::collections::HashSet::new())),
            controller_reap_strikes: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            exported_targets: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            expected_ublk: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            expected_remote: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
        }
    }

    /// Start the minimal node agent with HTTP API
    pub async fn start(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        info!(node_name = %self.node_name, "[NODE_AGENT] Starting minimal state node agent");

        // Membership barrier (§12, the record shape): spawned first, so a raid
        // holding writes across an agent restart has its loss recorded within
        // a second, not after the startup sequence below (whose cross-node
        // reconcile can take minutes).
        let barrier_agent = Arc::new(self.clone());
        let barrier_task = tokio::spawn(async move { barrier_agent.membership_barrier_loop().await });

        // Fetch node UID from Kubernetes API for replica discovery
        debug!("[NODE_AGENT] Fetching node UID from Kubernetes API");
        match self.driver.get_node_uid(&self.node_name).await {
            Ok(uid) => {
                *self.node_uid.write().await = uid.clone();
                info!(node_uid = %uid, "[NODE_AGENT] Node UID fetched");
            }
            Err(e) => {
                warn!(error = %e, "[NODE_AGENT] Failed to fetch node UID - replica reconciliation will be disabled");
            }
        }

        // P4: bound dead-target detection BEFORE anything attaches an NVMe
        // controller — bdev_nvme_set_options is -EPERM once one exists, and
        // discover_local_disks below attaches the local PCIe controller. On
        // the normal path (tgt + agent start together) this lands on a
        // fresh target; an agent-only restart gets the tolerated -EPERM.
        apply_dead_target_timeouts(&self.disk_service).await;

        // RDMA legs (leg_fabric): create the transport now, so a node whose
        // spdk-tgt sees no RDMA device says so at startup instead of at its
        // first export. ensure_export creates it again after a tgt restart.
        if self.driver.leg_transport() == crate::leg_fabric::LegTransport::Rdma {
            match crate::nvmeof_export::ensure_transport(&self.disk_service, "RDMA").await {
                Ok(()) => info!("[NODE_AGENT] RDMA nvmf transport ready for legs"),
                Err(e) => error!(error = %e, "[NODE_AGENT] RDMA legs cannot be exported from this node"),
            }
        }

        // Initialize ublk subsystem on startup
        debug!("[NODE_AGENT] Initializing ublk subsystem");
        match self.disk_service.call_spdk_rpc(&json!({
            "method": "ublk_create_target",
            "params": {}
        })).await {
            Ok(_) => info!("[NODE_AGENT] ublk subsystem initialized"),
            Err(e) if e.to_string().contains("Method not found") => {
                info!("[NODE_AGENT] SPDK doesn't support ublk - skipping initialization");
            }
            Err(e) if e.to_string().contains("already exists") => {
                debug!("[NODE_AGENT] ublk subsystem already initialized");
            }
            Err(e) => {
                warn!(error = %e, "[NODE_AGENT] ublk initialization failed (continuing anyway)");
            }
        }

        // Run initial disk discovery with auto-recovery at startup
        // This creates bdevs and loads existing LVS stores
        debug!("[NODE_AGENT] Running initial disk discovery with auto-recovery");
        match self.disk_service.discover_local_disks().await {
            Ok(disks) => {
                info!(disk_count = disks.len(), "[NODE_AGENT] Initial discovery completed");
                for disk in &disks {
                    if disk.blobstore_initialized {
                        debug!(
                            device = %disk.device_name,
                            pci = %disk.pci_address,
                            lvs = disk.lvs_name.as_ref().unwrap_or(&"unknown".to_string()),
                            "[NODE_AGENT] LVS initialized"
                        );
                    }
                }
            }
            Err(e) => {
                warn!(error = %e, "[NODE_AGENT] Initial discovery failed (continuing anyway)");
            }
        }

        // Reconcile replica targets for node recovery
        // This sets up NVMe-oF targets for any local replicas so remote RAID members can reconnect
        let node_uid = self.node_uid.read().await.clone();
        if !node_uid.is_empty() {
            debug!("[NODE_AGENT] Running replica target reconciliation");
            if let Err(e) = self.reconcile_replica_targets().await {
                warn!(error = %e, "[NODE_AGENT] Replica reconciliation failed (non-fatal)");
            }
        } else {
            debug!("[NODE_AGENT] Skipping replica reconciliation (no node UID)");
        }

        // spdk-tgt restart wake-ups (bench5 drills 1.9 / 3.3a, 2026-10-22).
        // The collapse check below ran only on the 30 s tick, so after a
        // tgt restart the data disk sat unattached for up to 30 s, and the
        // consumer's kernel initiator had already failed its queued I/O
        // (ext4 remounted read-only; an NFS server lost its backing disk).
        // A restarted target re-creates its RPC socket, so a 1 s stat of
        // that file is a free restart signal: `tgt_restarted` wakes the
        // discovery loop at once, and once the target's disks are back
        // `baseline_back` wakes the export loss-detector instead of leaving
        // it to its 10 s tick, and `replicas_back` wakes the monitor's
        // replica-export reconcile instead of leaving it to its 60 s tick.
        //
        // The second matters to the volumes this node holds a REPLICA of.
        // Their consumers wait for the leg's export for the I/O-fail bound
        // (fast_io_fail_timeout_sec, 20 s) and then drop it from the raid:
        // the replica goes stale and is rebuilt by catch-up. Left to the
        // 60 s tick, the export came back inside that bound only when the
        // restart fell late in the tick's cycle, about one restart in
        // three (kind probe, 2026-12-10: tick 5-14 s after the kill →
        // re-exported, leg kept; 20 s or more → leg already dropped, the
        // tick skips a stale replica, catch-up rebuilds it).
        let tgt_restarted = Arc::new(tokio::sync::Notify::new());
        let baseline_back = Arc::new(tokio::sync::Notify::new());
        let replicas_back = Arc::new(tokio::sync::Notify::new());
        let watch_path = self.spdk_socket_path.trim_start_matches("unix://").to_string();
        let watch_wake = tgt_restarted.clone();
        let restart_watch_task = tokio::spawn(async move {
            let mut watch = crate::nvme_recovery::TgtSocketWatch::default();
            let mut tick = interval(Duration::from_secs(1));
            loop {
                tick.tick().await;
                if watch.observe(crate::nvme_recovery::socket_identity(&watch_path)) {
                    warn!(socket = %watch_path,
                          "[TGT_RESTART] spdk-tgt RPC socket re-created — target restarted; waking disk recovery now");
                    watch_wake.notify_one();
                }
            }
        });

        // Start disk discovery loop (use FAST mode to avoid expensive auto-recovery every 30s)
        // Auto-recovery already ran above during startup
        let disk_service = self.disk_service.clone();
        let discovery_wake = tgt_restarted.clone();
        let discovery_done = baseline_back.clone();
        let discovery_replicas_back = replicas_back.clone();
        let discovery_task = tokio::spawn(async move {
            let mut discovery_interval = interval(Duration::from_secs(30));
            // Storage-baseline reconcile (phase-6 yield): a lone spdk-tgt
            // container restart (liveness kill, OOM, crash) comes back as
            // an empty target — no controllers, no lvstore — because disk
            // attach previously ran only at DRIVER startup, and the driver
            // container didn't restart. Detect the collapse (disks were
            // seen, now none) and re-run full discovery with
            // auto-recovery, which re-attaches initialized disks and
            // reloads the lvstore, then wake both re-export paths.
            let mut last_disk_count: Option<usize> = None;
            loop {
                let woken = tokio::select! {
                    _ = discovery_interval.tick() => false,
                    _ = discovery_wake.notified() => true,
                };
                // Woken by a restart: the new target may not answer RPCs for
                // a few seconds, so poll every 1 s (up to 30 s) rather than
                // fall back to the 30 s tick on the first refusal.
                let attempts = if woken { 30 } else { 1 };
                for attempt in 0..attempts {
                if attempt > 0 {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                // Use FAST discovery (no auto-recovery) to reduce SPDK RPC spam
                // Auto-recovery is expensive (400+ RPC calls) and is triggered
                // below only when the baseline collapses.
                match disk_service.discover_local_disks_fast().await {
                    Ok(disks) => {
                        if disks.is_empty() && last_disk_count.map(|n| n > 0).unwrap_or(false) {
                            warn!(
                                "[DISK_DISCOVERY] Disk baseline collapsed (had {}, now 0) — \
                                 spdk-tgt likely restarted; re-running discovery with auto-recovery",
                                last_disk_count.unwrap_or(0)
                            );
                            // P4: the restarted target is empty — re-apply
                            // the dead-target timeouts before recovery
                            // re-attaches its first controller.
                            apply_dead_target_timeouts(&disk_service).await;
                            match disk_service.discover_local_disks().await {
                                Ok(recovered) => {
                                    info!(
                                        disk_count = recovered.len(),
                                        "[DISK_DISCOVERY] Baseline recovery completed"
                                    );
                                    last_disk_count = Some(recovered.len());
                                    discovery_done.notify_one();
                                    discovery_replicas_back.notify_one();
                                }
                                Err(e) => {
                                    error!(error = %e, "[DISK_DISCOVERY] Baseline recovery failed");
                                }
                            }
                            break;
                        }
                        last_disk_count = Some(disks.len());
                        // A restarted target that came back WITH its disks
                        // (kind mode's entrypoint re-creates its own; a
                        // restart can also outrun the collapse check):
                        // nothing collapsed, but its exports are gone all
                        // the same. Wake both re-export paths now.
                        if woken && !disks.is_empty() {
                            info!(disk_count = disks.len(),
                                  "[TGT_RESTART] restarted target has its disks — waking the re-export paths");
                            discovery_done.notify_one();
                            discovery_replicas_back.notify_one();
                        }
                        debug!(disk_count = disks.len(), "[DISK_DISCOVERY] Found disks on node");
                        for disk in &disks {
                            debug!(
                                device = %disk.device_name,
                                pci = %disk.pci_address,
                                size_bytes = disk.size_bytes,
                                healthy = disk.healthy,
                                initialized = disk.blobstore_initialized,
                                "[DISK_DISCOVERY] Disk status"
                            );
                        }
                        break;
                    }
                    Err(e) => {
                        if attempt + 1 == attempts {
                            error!(error = %e, "[DISK_DISCOVERY] Error");
                        }
                    }
                }
                }
            }
        });

        // Periodic reconcile + raid health monitor (phase 0 fix).
        // Reconcile previously ran only once at startup; an export lost later
        // (or a PV that appears after startup) was never repaired. The health
        // monitor surfaces degraded raids to the PV (annotation + event) —
        // previously a dead raid leg was invisible to the control plane.
        let monitor_agent = Arc::new(self.clone());
        let monitor_replicas_back = replicas_back.clone();
        let monitor_task = tokio::spawn(async move {
            let mut monitor_interval = interval(Duration::from_secs(60));
            // Contract R5: each sub-pass runs under its own budget so one
            // wedged pass (a hung bdev_wait_for_examine, a stuck repair)
            // skips THIS tick instead of stalling the other passes and
            // every future tick — the 60s tier used to be a single stall
            // point.
            //
            // The generous default is sized for the CROSS-NODE passes, whose
            // per-call ceiling is the node-agent HTTP timeout
            // (FLINT_NODE_AGENT_HTTP_TIMEOUT_SECS, also 300s): one
            // unreachable peer can legitimately consume most of a pass, and
            // the pass is idempotent, so it retries next tick.
            let pass_budget = Duration::from_secs(
                std::env::var("FLINT_MONITOR_PASS_TIMEOUT_SECS")
                    .ok()
                    .and_then(|v| v.parse::<u64>().ok())
                    .filter(|&s| s > 0)
                    .unwrap_or(300),
            );
            // ...but the purely-LOCAL passes talk only to this node's
            // spdk-tgt over its unix socket, so 300s there is not a bound at
            // all — it is 300s of the tick handed to a hung local RPC. And a
            // hung local spdk-tgt is precisely the condition these ticks
            // matter in. Tight budget, same skip-and-retry semantics.
            let local_budget = Duration::from_secs(
                std::env::var("FLINT_MONITOR_LOCAL_PASS_TIMEOUT_SECS")
                    .ok()
                    .and_then(|v| v.parse::<u64>().ok())
                    .filter(|&s| s > 0)
                    .unwrap_or(30),
            );
            macro_rules! bounded_pass_with {
                ($budget:expr, $name:literal, $fut:expr) => {
                    match tokio::time::timeout($budget, $fut).await {
                        Err(_) => warn!(
                            pass = $name,
                            budget_secs = $budget.as_secs(),
                            "[MONITOR] Sub-pass exceeded its budget — skipped this tick, next tick retries"
                        ),
                        Ok(Err(e)) => warn!(error = %e, pass = $name, "[MONITOR] Sub-pass failed (non-fatal)"),
                        Ok(Ok(())) => {}
                    }
                };
            }
            macro_rules! bounded_pass {
                ($name:literal, $fut:expr) => {
                    bounded_pass_with!(pass_budget, $name, $fut)
                };
            }
            macro_rules! bounded_local_pass {
                ($name:literal, $fut:expr) => {
                    bounded_pass_with!(local_budget, $name, $fut)
                };
            }
            // F11 store-loss strikes: lvs_name → consecutive missing ticks.
            let mut store_strikes: std::collections::HashMap<String, u32> =
                std::collections::HashMap::new();
            // First tick fires immediately; startup already reconciled.
            monitor_interval.tick().await;
            loop {
                let woken = tokio::select! {
                    _ = monitor_interval.tick() => false,
                    _ = monitor_replicas_back.notified() => true,
                };
                if woken {
                    // A restarted spdk-tgt has its disks back: re-export the
                    // replica legs it serves now, while their consumers are
                    // still holding I/O for them, instead of at the next
                    // tick. Only this pass: the rest of the chain keeps its
                    // cadence. It runs in this loop, never beside the tick's
                    // own run of it, so its phantom-raid hygiene never races
                    // itself. Examine first: the restarted target loads its
                    // lvstore asynchronously, and a leg whose lvol is not
                    // registered yet is skipped ("Local lvol not found").
                    info!("[TGT_RESTART] re-exporting this node's replica legs now, not at the next monitor tick");
                    bounded_local_pass!("wait_for_examine", monitor_agent.wait_for_examine());
                    bounded_pass!("reconcile_replica_targets", monitor_agent.reconcile_replica_targets());
                    continue;
                }
                bounded_pass!("reconcile_replica_targets", monitor_agent.reconcile_replica_targets());
                bounded_local_pass!("check_store_health", monitor_agent.check_store_health(&mut store_strikes));
                bounded_pass!("rehydrate_exports", monitor_agent.rehydrate_exports_from_ground_truth());
                bounded_local_pass!("monitor_raid_health", monitor_agent.monitor_raid_health());
                bounded_pass!("orphan_sweep", monitor_agent.orphan_sweep());
                bounded_pass!("sweep_orphan_nfs_mounts", monitor_agent.sweep_orphan_nfs_mounts());
                // NOTE: detect_lost_data_paths deliberately does NOT run here
                // any more — it has its own task below.  See that comment for
                // why sharing this chain starved it.
                bounded_pass!("reap_dead_controllers", monitor_agent.reap_dead_controllers());
                bounded_pass!("reap_orphan_initiator_sessions", monitor_agent.reap_orphan_initiator_sessions());
            }
        });

        // ===================================================================
        // THE DATA-PATH DETECTOR GETS ITS OWN TASK, and the reason is a
        // starvation path found while auditing why F62 did not self-heal on
        // runao (2026-07-30).
        //
        // It used to be the SEVENTH of nine sequential passes in the loop
        // above, and its in-place repair needs THREE consecutive ticks of
        // strikes before it fires.  Two things compound there:
        //
        //   1. Everything ahead of it had the same 300s budget, and the two
        //      heaviest (reconcile_replica_targets, rehydrate_exports) make
        //      CROSS-NODE RPCs whose own client timeout is also 300s — so
        //      they stall longest exactly when a peer's tgt is dead or
        //      mid-roll, which is exactly when a data path needs repairing.
        //   2. `interval` cannot make the loop reentrant: the next tick
        //      cannot start until all nine passes return.  So the STRIKE
        //      CADENCE was the whole loop's duration, not 60s — and moving
        //      the pass earlier in the chain would not have fixed that.
        //      Three strikes is nominally ~3 minutes; behind a couple of
        //      stalled cross-node passes it is tens of minutes.
        //
        // On its own interval, strike cadence is 60s regardless of what the
        // rest of the agent is doing.  Concurrency is safe on the same terms
        // the HTTP handlers already rely on: `repair_data_path` takes the
        // per-volume lock (`node_volume_locks::acquire`), so it serialises
        // against NodeStage/NodeUnstage rather than racing them, and it
        // refuses outright unless kubelet still has the volume staged here
        // (`is_staged_here`).
        //
        // This does not make the volume-count scaling free: the pass is still
        // serial across volumes within a tick. It removes the coupling to
        // UNRELATED work, which is what was pushing the repair past the point
        // of being useful.
        // ===================================================================
        // The boot-time repair measures its window from here: the moment
        // the detector's clock starts, so it ends before that repair is due.
        let detector_t0 = std::time::Instant::now();
        let detector_agent = Arc::new(self.clone());
        let detector_task = tokio::spawn(async move {
            let mut detector_interval = interval(Duration::from_secs(
                std::env::var("FLINT_DATA_PATH_DETECT_SECS")
                    .ok()
                    .and_then(|v| v.parse::<u64>().ok())
                    .filter(|&s| s > 0)
                    .unwrap_or(60),
            ));
            // A repair is allowed to take a while — the inline nvmeof path is
            // legitimately ~3min — but it must not become an unbounded stall
            // point now that nothing else shares this task.
            let detect_budget = Duration::from_secs(
                std::env::var("FLINT_MONITOR_PASS_TIMEOUT_SECS")
                    .ok()
                    .and_then(|v| v.parse::<u64>().ok())
                    .filter(|&s| s > 0)
                    .unwrap_or(300),
            );
            // The startup rehydrate below seeds the collapse detector; skip
            // the immediate tick so the first real pass sees a seeded set.
            detector_interval.tick().await;
            loop {
                detector_interval.tick().await;
                match tokio::time::timeout(detect_budget, detector_agent.detect_lost_data_paths())
                    .await
                {
                    Err(_) => warn!(
                        budget_secs = detect_budget.as_secs(),
                        "[DATA_PATH] detector exceeded its budget — skipped this tick, next tick retries"
                    ),
                    Ok(Err(e)) => {
                        warn!(error = %e, "[DATA_PATH] detector pass failed (non-fatal)")
                    }
                    Ok(Ok(())) => {}
                }
            }
        });

        // #1 seed: adopt exports this node is already serving (created by a
        // prior node-agent process) so the loss-detector protects them too.
        self.seed_exported_nqns_from_spdk().await;

        // F8: ground-truth rehydration. A pod-level restart (DaemonSet
        // roll) leaves BOTH the registry and the target empty — seeding
        // from live subsystems finds nothing, and without this pass the
        // node's staged volumes hang in reconnect forever.
        if let Err(e) = self.rehydrate_exports_from_ground_truth().await {
            warn!(error = %e, "[NODE_AGENT] Export rehydration failed (non-fatal; monitor loop retries)");
        }

        // The boot-time repair (docs/roll-consumer-nodes.md): off unless
        // FLINT_DATA_PATH_BOOT_REPAIR is enabled. Its own task: it retries
        // for a window and must not hold the startup up.
        if Self::boot_repair_enabled() {
            tokio::spawn(Arc::new(self.clone()).run_boot_repair(detector_t0));
        }

        // #1 fast export loss-detector: a tight (10s) loop that re-exports
        // immediately when spdk-tgt drops a subsystem it should be serving
        // (hard stop/restart), so recovery is seconds not up to a monitor
        // tick. Separate from the 60s monitor so its cadence is independent.
        let loss_agent = Arc::new(self.clone());
        let loss_is_ublk = Self::ublk_backend();
        let loss_task = tokio::spawn(async move {
            let mut loss_interval = interval(Duration::from_secs(10));
            // Contract R5: detector bodies are budgeted like the 60s passes —
            // the fast paths can drive a full in-place repair (~3min on
            // nvmeof), so the budget accommodates that while still bounding a
            // genuine wedge. A timed-out detector body skips to the next tick.
            let detector_budget = Duration::from_secs(
                std::env::var("FLINT_DETECTOR_PASS_TIMEOUT_SECS")
                    .ok()
                    .and_then(|v| v.parse::<u64>().ok())
                    .filter(|&s| s > 0)
                    .unwrap_or(300),
            );
            loss_interval.tick().await; // first tick immediate; skip it
            loop {
                // A restarted target's disk is back: re-export now, not on
                // the next 10 s tick.
                tokio::select! {
                    _ = loss_interval.tick() => {}
                    _ = baseline_back.notified() => {}
                }
                match tokio::time::timeout(detector_budget, loss_agent.reconcile_exports_if_lost()).await {
                    Err(_) => warn!(
                        budget_secs = detector_budget.as_secs(),
                        "[MONITOR] Export loss-detector exceeded its budget — skipped this tick"
                    ),
                    Ok(Err(e)) => debug!(error = %e, "[MONITOR] Export loss-detector failed (non-fatal)"),
                    Ok(Ok(())) => {}
                }
                if loss_is_ublk {
                    match tokio::time::timeout(detector_budget, loss_agent.reconcile_ublk_if_lost()).await {
                        Err(_) => warn!(
                            budget_secs = detector_budget.as_secs(),
                            "[MONITOR] ublk loss-detector exceeded its budget — skipped this tick"
                        ),
                        Ok(Err(e)) => debug!(error = %e, "[MONITOR] ublk loss-detector failed (non-fatal)"),
                        Ok(Ok(())) => {}
                    }
                }
            }
        });

        // pnfs-block session re-establishment: a kernel controller whose
        // ctrl_loss_tmo expired during a long tgt outage is DELETED, and
        // nothing else re-creates it (kubelet re-runs NodeStage only
        // after a reboot). This pass re-runs ensure_session from the
        // durable per-volume records stage wrote. Always armed — with no
        // block volumes ever staged the records dir is absent and each
        // tick is a no-op stat.
        let session_task = tokio::spawn(async move {
            let secs = std::env::var("FLINT_PNFS_SESSION_RECONCILE_SECS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(30);
            if secs == 0 {
                warn!(
                    "[NODE_AGENT] block-session reconcile DISABLED \
                     (FLINT_PNFS_SESSION_RECONCILE_SECS=0) — a controller lost to \
                     ctrl_loss_tmo stays lost until reboot"
                );
                std::future::pending::<()>().await; // keep the select arm alive
            }
            let mut tick = interval(Duration::from_secs(secs));
            tick.tick().await; // skip the immediate tick — stage just ran or will
            loop {
                tick.tick().await;
                let (records, repaired, failed) =
                    crate::pnfs_block_session::reestablish_sessions().await;
                if repaired > 0 || failed > 0 {
                    info!(
                        records, repaired, failed,
                        "[NODE_AGENT] block-session reconcile pass"
                    );
                }
            }
        });

        // Setup HTTP API routes
        let routes = self.setup_routes();

        // Read node agent port from environment variable (default: 9081)
        // Changed from 8081 to 9081 to avoid conflicts with nginx ingress controllers
        let node_agent_port: u16 = std::env::var("NODE_AGENT_PORT")
            .unwrap_or("9081".to_string())
            .parse()
            .unwrap_or(9081);

        info!(port = node_agent_port, "[NODE_AGENT] Starting HTTP server");

        // Start the HTTP server, discovery loop, and reconcile/health monitor
        // ANY arm completing here is a PARTIAL DEATH, never a shutdown, and
        // until 2026-07-30 it was SILENT.
        //
        // The loops are `tokio::spawn` handles, so select! dropping them
        // DETACHES (they keep running); the warp future is NOT spawned, so
        // dropping it CANCELS the HTTP server. So whichever arm wins, the
        // usual outcome is: the node agent's API on 9081 is gone while the
        // loops run on. Nothing observes that. `/healthz` is a DIFFERENT
        // server (main.rs start_health_server) and answers OK unconditionally,
        // so the liveness probe stays green; and the controller reaches this
        // agent ONLY over 9081 (driver.rs get_node_agent_pod_ip), so it simply
        // loses the node while the pod looks perfectly healthy.
        //
        // Returning Ok(()) made that invisible: main.rs logs only the Err arm.
        // Fail loudly instead and let kubelet restart the container — spdk-tgt
        // is a separate native sidecar, so a driver-container restart does not
        // touch the data path, and boot rehydrate is the designed recovery.
        //
        // All eight arms are infinite (`loop { interval.tick().await; ... }`, and
        // warp::serve().run() never returns), so completion here always means a
        // genuine failure — there is no benign path that could crash-loop us.
        let died = tokio::select! {
            _ = warp::serve(routes).run(([0, 0, 0, 0], node_agent_port)) => "http api server",
            _ = discovery_task => "disk discovery loop",
            _ = monitor_task    => "reconcile/health monitor loop",
            _ = detector_task   => "data-path detector loop",
            _ = loss_task       => "export loss-detector loop",
            _ = session_task    => "block-session reconcile loop",
            _ = restart_watch_task => "spdk-tgt restart watch",
            _ = barrier_task => "membership barrier loop",
        };

        error!(
            component = died,
            port = node_agent_port,
            "[NODE_AGENT] component exited — the node agent is now PARTIALLY DEAD \
             and nothing else reports it (/healthz is a separate server and stays \
             green). Failing so kubelet restarts the container."
        );
        Err(format!("node agent component '{died}' exited unexpectedly").into())
    }

    /// Setup HTTP API routes for controller communication
    fn setup_routes(&self) -> impl Filter<Extract = impl Reply, Error = Rejection> + Clone {
        let node_agent = Arc::new(self.clone());

        // GET /api/disks - List all disks
        let list_disks = warp::path!("api" / "disks")
            .and(warp::get())
            .and(self.with_node_agent(node_agent.clone()))
            .and_then(Self::handle_list_disks);

        // POST /api/disks - List all disks (RPC-style for controller)
        let list_disks_post = warp::path!("api" / "disks")
            .and(warp::post())
            .and(warp::body::json())
            .and(self.with_node_agent(node_agent.clone()))
            .and_then(Self::handle_list_disks_post);

        // POST /api/disks/uninitialized - List uninitialized disks (RPC-style)
        let list_uninitialized = warp::path!("api" / "disks" / "uninitialized")
            .and(warp::post())
            .and(warp::body::json())
            .and(self.with_node_agent(node_agent.clone()))
            .and_then(Self::handle_get_uninitialized_disks);

        // POST /api/disks/status - Get disk status (RPC-style)
        let disk_status = warp::path!("api" / "disks" / "status")
            .and(warp::post())
            .and(warp::body::json())
            .and(self.with_node_agent(node_agent.clone()))
            .and_then(Self::handle_get_disk_status);

        // POST /api/disks/initialize_blobstore - Initialize blobstore on disk
        let init_blobstore = warp::path!("api" / "disks" / "initialize_blobstore")
            .and(warp::post())
            .and(warp::body::json())
            .and(self.with_node_agent(node_agent.clone()))
            .and_then(Self::handle_initialize_blobstore);

        // POST /api/disks/setup - Setup multiple disks (dashboard compatibility)
        let setup_disks = warp::path!("api" / "disks" / "setup")
            .and(warp::post())
            .and(warp::body::json())
            .and(self.with_node_agent(node_agent.clone()))
            .and_then(Self::handle_setup_disks);

        // POST /api/disks/initialize - Initialize disks (dashboard compatibility)
        let initialize_disks = warp::path!("api" / "disks" / "initialize")
            .and(warp::post())
            .and(warp::body::json())
            .and(self.with_node_agent(node_agent.clone()))
            .and_then(Self::handle_initialize_disks);

        // POST /api/disks/reset - Reset disk configuration (dashboard compatibility)
        let reset_disks = warp::path!("api" / "disks" / "reset")
            .and(warp::post())
            .and(warp::body::json())
            .and(self.with_node_agent(node_agent.clone()))
            .and_then(Self::handle_reset_disks);

        // POST /api/disks/delete - Delete the LVS from a disk (inverse of
        // initialize; refuses while lvols exist). The dashboard's
        // "Delete SPDK Disk" action proxies here.
        let delete_disk = warp::path!("api" / "disks" / "delete")
            .and(warp::post())
            .and(warp::body::json())
            .and(self.with_node_agent(node_agent.clone()))
            .and_then(Self::handle_delete_disk);

        // POST /api/memory_disks/create - Create a memory (malloc) disk
        let create_memory_disk = warp::path!("api" / "memory_disks" / "create")
            .and(warp::post())
            .and(warp::body::json())
            .and(self.with_node_agent(node_agent.clone()))
            .and_then(Self::handle_create_memory_disk);

        // POST /api/memory_disks/delete - Delete a memory (malloc) disk
        let delete_memory_disk = warp::path!("api" / "memory_disks" / "delete")
            .and(warp::post())
            .and(warp::body::json())
            .and(self.with_node_agent(node_agent.clone()))
            .and_then(Self::handle_delete_memory_disk);

        // POST /api/volumes/create_lvol - Create logical volume
        let create_lvol = warp::path!("api" / "volumes" / "create_lvol")
            .and(warp::post())
            .and(warp::body::json())
            .and(self.with_node_agent(node_agent.clone()))
            .and_then(Self::handle_create_lvol);

        // POST /api/volumes/delete_lvol - Delete logical volume  
        let delete_lvol = warp::path!("api" / "volumes" / "delete_lvol")
            .and(warp::post())
            .and(warp::body::json())
            .and(self.with_node_agent(node_agent.clone()))
            .and_then(Self::handle_delete_lvol);

        // POST /api/volumes/resize_lvol - Resize logical volume
        let resize_lvol = warp::path!("api" / "volumes" / "resize_lvol")
            .and(warp::post())
            .and(warp::body::json())
            .and(self.with_node_agent(node_agent.clone()))
            .and_then(Self::handle_resize_lvol);

        // POST /api/spdk/rpc - Generic SPDK RPC proxy
        let spdk_rpc = warp::path!("api" / "spdk" / "rpc")
            .and(warp::post())
            .and(warp::body::json())
            .and(self.with_node_agent(node_agent.clone()))
            .and_then(Self::handle_spdk_rpc);

        // POST /api/exports/drop_local - Deregister-then-delete a flint
        // volume export on this node (F49): the raw /api/spdk/rpc
        // passthrough deletes the subsystem but cannot touch the
        // loss-detector registry, so a registry-tracked NQN comes back
        // within one 10s tick. NodeStage's local-claim cleanup goes
        // through here instead.
        let drop_local_export = warp::path!("api" / "exports" / "drop_local")
            .and(warp::post())
            .and(warp::body::json())
            .and(self.with_node_agent(node_agent.clone()))
            .and_then(Self::handle_drop_local_export);

        // POST /api/ublk/create_target - Create ublk target
        let ublk_create_target = warp::path!("api" / "ublk" / "create_target")
            .and(warp::post())
            .and(warp::body::json())
            .and(self.with_node_agent(node_agent.clone()))
            .and_then(Self::handle_ublk_create_target);

        // POST /api/ublk/create - Create ublk device
        let ublk_create = warp::path!("api" / "ublk" / "create")
            .and(warp::post())
            .and(warp::body::json())
            .and(self.with_node_agent(node_agent.clone()))
            .and_then(Self::handle_ublk_create);

        // POST /api/ublk/delete - Delete ublk device
        let ublk_delete = warp::path!("api" / "ublk" / "delete")
            .and(warp::post())
            .and(warp::body::json())
            .and(self.with_node_agent(node_agent.clone()))
            .and_then(Self::handle_ublk_delete);

        // POST /api/blockdev/create_nvmeof - Create NVMe-oF block device
        let blockdev_create_nvmeof = warp::path!("api" / "blockdev" / "create_nvmeof")
            .and(warp::post())
            .and(warp::body::json())
            .and(self.with_node_agent(node_agent.clone()))
            .and_then(Self::handle_blockdev_create_nvmeof);

        // POST /api/blockdev/delete_nvmeof - Delete NVMe-oF block device
        let blockdev_delete_nvmeof = warp::path!("api" / "blockdev" / "delete_nvmeof")
            .and(warp::post())
            .and(warp::body::json())
            .and(self.with_node_agent(node_agent.clone()))
            .and_then(Self::handle_blockdev_delete_nvmeof);

        // POST /api/volumes/get_info - Get volume information
        let get_volume_info = warp::path!("api" / "volumes" / "get_info")
            .and(warp::post())
            .and(warp::body::json())
            .and(self.with_node_agent(node_agent.clone()))
            .and_then(Self::handle_get_volume_info);

        // POST /api/volumes/force_unstage - Force unstage volume (defensive cleanup)
        let force_unstage = warp::path!("api" / "volumes" / "force_unstage")
            .and(warp::post())
            .and(warp::body::json())
            .and(self.with_node_agent(node_agent.clone()))
            .and_then(Self::handle_force_unstage);

        // POST /api/volumes/check_health - Check if volume backing storage exists and is healthy
        let check_volume_health = warp::path!("api" / "volumes" / "check_health")
            .and(warp::post())
            .and(warp::body::json())
            .and(self.with_node_agent(node_agent.clone()))
            .and_then(Self::handle_check_volume_health);

        // POST /api/volumes/check_exists - Check if lvol exists (lightweight existence check)
        let check_volume_exists = warp::path!("api" / "volumes" / "check_exists")
            .and(warp::post())
            .and(warp::body::json())
            .and(self.with_node_agent(node_agent.clone()))
            .and_then(Self::handle_check_volume_exists);

        // GET /api/system/memory - Get node memory information
        let system_memory = warp::path!("api" / "system" / "memory")
            .and(warp::get())
            .and_then(Self::handle_system_memory);

        // GET /api/leg-address - this node's address on FLINT_LEG_INTERFACE
        let leg_address = warp::path!("api" / "leg-address")
            .and(warp::get())
            .and_then(Self::handle_leg_address);

        // ============= SNAPSHOT MODULE INTEGRATION =============
        // Register snapshot routes (isolated module - no changes to existing routes)
        use crate::snapshot::{SnapshotService, register_snapshot_routes};
        let snapshot_service = Arc::new(SnapshotService::new(
            self.node_name.clone(),
            self.disk_service.spdk_socket_path.clone(),
        ));
        let snapshot_routes = register_snapshot_routes(snapshot_service);
        // ============= END SNAPSHOT INTEGRATION =============

        // Combine all routes (boxed to avoid type overflow with deep .or() nesting)
        let routes = list_disks
            .or(list_disks_post)
            .or(list_uninitialized)
            .or(disk_status)
            .or(init_blobstore)
            .or(setup_disks)
            .or(initialize_disks)
            .or(reset_disks)
            .or(delete_disk)
            .or(create_memory_disk)
            .or(delete_memory_disk)
            .or(create_lvol)
            .or(delete_lvol)
            .or(resize_lvol)
            .boxed()
            .or(spdk_rpc)
            .or(drop_local_export)
            .or(ublk_create_target)
            .or(ublk_create)
            .or(ublk_delete)
            .or(blockdev_create_nvmeof)
            .or(blockdev_delete_nvmeof)
            .or(get_volume_info)
            .or(force_unstage)
            .or(check_volume_health)
            .or(check_volume_exists)
            .or(system_memory)
            .or(leg_address)
            .or(snapshot_routes);

        routes.with(warp::cors().allow_any_origin())
    }

    fn with_node_agent(&self, node_agent: Arc<NodeAgent>) -> impl Filter<Extract = (Arc<NodeAgent>,), Error = std::convert::Infallible> + Clone {
        warp::any().map(move || node_agent.clone())
    }

    /// Handle GET /api/disks
    async fn handle_list_disks(node_agent: Arc<NodeAgent>) -> Result<impl Reply, Rejection> {
        debug!("[HTTP_API] Handling list disks request");
        
        match node_agent.disk_service.discover_local_disks().await {
            Ok(disks) => {
                let response = json!({
                    "status": "success",
                    "disks": disks
                });
                Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::OK))
            }
            Err(e) => {
                let error_response = json!({
                    "status": "error",
                    "message": e.to_string()
                });
                Ok(warp::reply::with_status(warp::reply::json(&error_response), StatusCode::INTERNAL_SERVER_ERROR))
            }
        }
    }

    /// Handle POST /api/disks (RPC-style for controller)
    async fn handle_list_disks_post(
        _request: serde_json::Value,
        node_agent: Arc<NodeAgent>
    ) -> Result<impl Reply, Rejection> {
        use std::time::Instant;
        let start = Instant::now();
        let request_id = format!("{:08x}", std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_micros() as u32);
        
        debug!(request_id, "[HTTP_API] POST /api/disks - Starting FAST disk discovery");
        
        match node_agent.disk_service.discover_local_disks_fast().await {
            Ok(disks) => {
                let elapsed = start.elapsed();
                debug!(request_id, ?elapsed, disk_count = disks.len(), "[HTTP_API] Discovery completed");

                let response = json!({
                    "disks": disks
                });

                Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::OK))
            }
            Err(e) => {
                let elapsed = start.elapsed();
                error!(request_id, ?elapsed, error = %e, "[HTTP_API] Discovery failed");

                let error_response = json!({
                    "success": false,
                    "error": e.to_string()
                });

                Ok(warp::reply::with_status(warp::reply::json(&error_response), StatusCode::INTERNAL_SERVER_ERROR))
            }
        }
    }

    /// Handle POST /api/disks/initialize_blobstore
    async fn handle_initialize_blobstore(
        request: InitializeBlobstoreRequest,
        node_agent: Arc<NodeAgent>
    ) -> Result<impl Reply, Rejection> {
        debug!(pci_address = %request.pci_address, "[HTTP_API] Handling initialize blobstore request");
        
        match node_agent.disk_service.initialize_blobstore(&request.pci_address).await {
            Ok(lvs_name) => {
                let response = json!({
                    "status": "success",
                    "lvs_name": lvs_name
                });
                Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::OK))
            }
            Err(e) => {
                let error_response = json!({
                    "status": "error", 
                    "message": e.to_string()
                });
                Ok(warp::reply::with_status(warp::reply::json(&error_response), StatusCode::INTERNAL_SERVER_ERROR))
            }
        }
    }

    /// Handle POST /api/volumes/create_lvol
    async fn handle_create_lvol(
        request: CreateLvolRequest,
        node_agent: Arc<NodeAgent>
    ) -> Result<impl Reply, Rejection> {
        debug!(volume_id = %request.volume_id, thin_provision = request.thin_provision, "[HTTP_API] Handling create lvol request");
        
        match node_agent.disk_service.create_lvol(&request.lvs_name, &request.volume_id, request.size_bytes, request.thin_provision).await {
            Ok(lvol_uuid) => {
                let response = json!({
                    "status": "success",
                    "lvol_uuid": lvol_uuid
                });
                Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::OK))
            }
            Err(e) => {
                let error_response = json!({
                    "status": "error",
                    "message": e.to_string()
                });
                Ok(warp::reply::with_status(warp::reply::json(&error_response), StatusCode::INTERNAL_SERVER_ERROR))
            }
        }
    }

    /// Handle POST /api/volumes/delete_lvol
    async fn handle_delete_lvol(
        request: DeleteLvolRequest,
        node_agent: Arc<NodeAgent>
    ) -> Result<impl Reply, Rejection> {
        debug!(lvol_uuid = %request.lvol_uuid, "[HTTP_API] Handling delete lvol request");
        
        match node_agent.disk_service.delete_lvol(&request.lvol_uuid).await {
            Ok(_) => {
                let response = json!({
                    "status": "success"
                });
                Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::OK))
            }
            Err(e) => {
                let error_response = json!({
                    "status": "error",
                    "message": e.to_string()
                });
                Ok(warp::reply::with_status(warp::reply::json(&error_response), StatusCode::INTERNAL_SERVER_ERROR))
            }
        }
    }

    /// Handle POST /api/volumes/resize_lvol - Resize logical volume
    async fn handle_resize_lvol(
        request: ResizeLvolRequest,
        node_agent: Arc<NodeAgent>
    ) -> Result<impl Reply, Rejection> {
        debug!(lvol_uuid = %request.lvol_uuid, new_size_bytes = request.new_size_bytes, "[HTTP_API] Handling resize lvol request");
        
        match node_agent.disk_service.resize_lvol(&request.lvol_uuid, request.new_size_bytes).await {
            Ok(_) => {
                let response = json!({
                    "status": "success",
                    "lvol_uuid": request.lvol_uuid,
                    "new_size_bytes": request.new_size_bytes
                });
                Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::OK))
            }
            Err(e) => {
                let error_response = json!({
                    "status": "error",
                    "message": e.to_string()
                });
                Ok(warp::reply::with_status(warp::reply::json(&error_response), StatusCode::INTERNAL_SERVER_ERROR))
            }
        }
    }

    /// Handle POST /api/disks/uninitialized - List uninitialized disks (RPC-style)
    async fn handle_get_uninitialized_disks(_request: Value, node_agent: Arc<NodeAgent>) -> Result<impl Reply, Rejection> {
        debug!("[HTTP_API] Handling get uninitialized disks request (fast mode)");
        
        // Use fast discovery to avoid timeout - no LVS auto-recovery
        match node_agent.disk_service.discover_local_disks_fast().await {
            Ok(disks) => {
                // Return ALL disks with complete fields so frontend can categorize them
                let all_disks: Vec<NodeDiskListing> = disks.iter()
                    .filter(|d| d.healthy)
                    .map(|d| NodeDiskListing {
                        pci_address: d.pci_address.clone(),
                        device_name: d.device_name.clone(),
                        size_bytes: d.size_bytes,
                        model: d.model.clone(),
                        healthy: d.healthy,
                        vendor_id: "0x0000".to_string(),
                        device_id: "0x0000".to_string(),
                        subsystem_vendor_id: "0x0000".to_string(),
                        subsystem_device_id: "0x0000".to_string(),
                        numa_node: 0,
                        driver: if d.blobstore_initialized { "vfio-pci" } else { "kernel" }.to_string(),
                        serial: String::new(),
                        firmware_version: String::new(),
                        namespace_id: 1,
                        mounted_partitions: d.mounted_partitions.clone(),
                        filesystem_type: None,
                        is_system_disk: d.is_system_disk,
                        spdk_ready: d.blobstore_initialized, // LVS initialized = ready
                        // Memory disks (malloc) are always driver_ready, physical disks need LVS
                        driver_ready: d.pci_address.starts_with("memory:") || d.blobstore_initialized,
                        blobstore_initialized: d.blobstore_initialized,
                        discovered_at: chrono::Utc::now().to_rfc3339(),
                    })
                    .collect();

                let response = UninitializedDisksResponse {
                    success: true,
                    node: node_agent.node_name.clone(),
                    count: all_disks.len(),
                    // Field name kept for compatibility: it carries ALL disks
                    uninitialized_disks: all_disks,
                };
                Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::OK))
            }
            Err(e) => {
                let error_response = NodeAgentError { success: false, error: e.to_string() };
                Ok(warp::reply::with_status(warp::reply::json(&error_response), StatusCode::INTERNAL_SERVER_ERROR))
            }
        }
    }

    /// Handle POST /api/disks/status - Get disk status (RPC-style)
    /// Returns ALL disks with complete fields for Disk Setup tab
    async fn handle_get_disk_status(_request: Value, node_agent: Arc<NodeAgent>) -> Result<impl Reply, Rejection> {
        debug!("[HTTP_API] Handling get disk status request (fast mode)");
        
        // Use fast discovery to avoid timeout - no LVS auto-recovery
        match node_agent.disk_service.discover_local_disks_fast().await {
            Ok(disks) => {
                // Return all disks with complete fields for frontend filtering
                let disk_statuses: Vec<NodeDiskStatus> = disks.iter()
                    .filter(|d| d.healthy)
                    .map(|d| NodeDiskStatus {
                        pci_address: d.pci_address.clone(),
                        device_name: d.device_name.clone(),
                        size_bytes: d.size_bytes,
                        model: d.model.clone(),
                        healthy: d.healthy,
                        vendor_id: "0x0000".to_string(),
                        device_id: "0x0000".to_string(),
                        subsystem_vendor_id: "0x0000".to_string(),
                        subsystem_device_id: "0x0000".to_string(),
                        numa_node: 0,
                        driver: d.driver.clone(),
                        serial: String::new(),
                        firmware_version: String::new(),
                        namespace_id: 1,
                        mounted_partitions: d.mounted_partitions.clone(),
                        filesystem_type: None,
                        is_system_disk: d.is_system_disk,
                        spdk_ready: d.blobstore_initialized,
                        // Memory disks (malloc) are always driver_ready, physical disks need LVS
                        driver_ready: d.pci_address.starts_with("memory:") || d.blobstore_initialized,
                        blobstore_initialized: d.blobstore_initialized,
                        discovered_at: chrono::Utc::now().to_rfc3339(),
                        free_space: d.free_space,
                        temperature: None,
                        error_count: 0,
                    })
                    .collect();

                let response = NodeDisksStatusResponse {
                    node: node_agent.node_name.clone(),
                    disks: disk_statuses,
                    last_updated: chrono::Utc::now().to_rfc3339(),
                };

                Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::OK))
            }
            Err(e) => {
                let error_response = NodeAgentError { success: false, error: e.to_string() };
                Ok(warp::reply::with_status(warp::reply::json(&error_response), StatusCode::INTERNAL_SERVER_ERROR))
            }
        }
    }

    /// Handle POST /api/disks/setup - Setup multiple disks
    async fn handle_setup_disks(
        request: DiskSetupRequest,
        node_agent: Arc<NodeAgent>
    ) -> Result<impl Reply, Rejection> {
        let disks = request.get_disks();
        debug!(disk_count = disks.len(), "[HTTP_API] Handling setup disks request");
        
        let mut setup_disks = Vec::new();
        let mut failed_disks = Vec::new();
        let mut warnings = Vec::new();

        for pci_address in &disks {
            match node_agent.disk_service.initialize_blobstore(pci_address).await {
                Ok(_lvs_name) => {
                    setup_disks.push(pci_address.clone());
                }
                Err(e) => {
                    failed_disks.push(pci_address.clone());
                    warnings.push(format!("Failed to setup {}: {}", pci_address, e));
                }
            }
        }

        let response = DiskSetupResponse {
            success: failed_disks.is_empty(),
            setup_disks,
            failed_disks,
            warnings,
            completed_at: chrono::Utc::now().to_rfc3339(),
        };

        Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::OK))
    }

    /// Handle POST /api/disks/initialize - Alternative name for setup
    async fn handle_initialize_disks(
        request: DiskSetupRequest,
        node_agent: Arc<NodeAgent>
    ) -> Result<impl Reply, Rejection> {
        Self::handle_setup_disks(request, node_agent).await
    }

    /// Handle POST /api/disks/reset - Reset disk configuration
    async fn handle_reset_disks(
        request: DiskSetupRequest,
        _node_agent: Arc<NodeAgent>
    ) -> Result<impl Reply, Rejection> {
        let disks = request.get_disks();
        debug!(disk_count = disks.len(), "[HTTP_API] Handling reset disks request");

        // TODO: Implement actual disk reset
        let response = DiskSetupResponse {
            success: false,
            setup_disks: Vec::new(),
            failed_disks: disks,
            warnings: vec!["Disk reset not yet implemented in minimal state".to_string()],
            completed_at: chrono::Utc::now().to_rfc3339(),
        };

        Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::NOT_IMPLEMENTED))
    }

    /// Handle POST /api/disks/delete - remove the LVS from a disk, returning
    /// it to the uninitialized pool. Refusals (lvols still present) come back
    /// as 409 with success:false so the UI shows the real reason.
    async fn handle_delete_disk(
        request: DeleteDiskRequest,
        node_agent: Arc<NodeAgent>
    ) -> Result<impl Reply, Rejection> {
        debug!(pci_address = %request.pci_address, "[HTTP_API] Handling delete disk request");

        match node_agent.disk_service.delete_blobstore(&request.pci_address).await {
            Ok(lvs_name) => {
                let message = if lvs_name.is_empty() {
                    "No LVS present on the disk (nothing to delete)".to_string()
                } else {
                    format!("Deleted LVS {}", lvs_name)
                };
                let response = DiskDeleteResponse {
                    success: true,
                    message: Some(message),
                    error: None,
                    completed_at: chrono::Utc::now().to_rfc3339(),
                };
                Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::OK))
            }
            Err(e) => {
                let msg = e.to_string();
                let status = if msg.contains("Refusing to delete") {
                    StatusCode::CONFLICT
                } else {
                    StatusCode::INTERNAL_SERVER_ERROR
                };
                let response = DiskDeleteResponse {
                    success: false,
                    message: None,
                    error: Some(msg),
                    completed_at: chrono::Utc::now().to_rfc3339(),
                };
                Ok(warp::reply::with_status(warp::reply::json(&response), status))
            }
        }
    }

    /// Handle POST /api/memory_disks/create - Create a memory (malloc) disk
    async fn handle_create_memory_disk(
        request: CreateMemoryDiskRequest,
        node_agent: Arc<NodeAgent>
    ) -> Result<impl Reply, Rejection> {
        debug!(name = %request.name, size_mb = request.size_mb, "[HTTP_API] Handling create memory disk request");

        match node_agent.disk_service.create_memory_disk(
            &request.name,
            request.size_mb,
            request.block_size
        ).await {
            Ok(bdev_name) => {
                let response = json!({
                    "success": true,
                    "bdev_name": bdev_name,
                    "message": format!("Memory disk '{}' created successfully ({}MB)", bdev_name, request.size_mb),
                    "completed_at": chrono::Utc::now().to_rfc3339()
                });
                Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::OK))
            }
            Err(e) => {
                let response = json!({
                    "success": false,
                    "error": format!("Failed to create memory disk: {}", e),
                    "completed_at": chrono::Utc::now().to_rfc3339()
                });
                Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::INTERNAL_SERVER_ERROR))
            }
        }
    }

    /// Handle POST /api/memory_disks/delete - Delete a memory (malloc) disk
    async fn handle_delete_memory_disk(
        request: DeleteMemoryDiskRequest,
        node_agent: Arc<NodeAgent>
    ) -> Result<impl Reply, Rejection> {
        debug!(name = %request.name, "[HTTP_API] Handling delete memory disk request");

        match node_agent.disk_service.delete_memory_disk(&request.name).await {
            Ok(()) => {
                let response = json!({
                    "success": true,
                    "message": format!("Memory disk '{}' deleted successfully", request.name),
                    "completed_at": chrono::Utc::now().to_rfc3339()
                });
                Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::OK))
            }
            Err(e) => {
                let response = json!({
                    "success": false,
                    "error": format!("Failed to delete memory disk: {}", e),
                    "completed_at": chrono::Utc::now().to_rfc3339()
                });
                Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::INTERNAL_SERVER_ERROR))
            }
        }
    }

    /// Handle GET /api/leg-address (leg_fabric): this node's address on
    /// FLINT_LEG_INTERFACE, read from the interface now. Asked only when the
    /// controller has the interface set too; an agent without it answers an
    /// error, so a setting made on one side only fails where it is used.
    async fn handle_leg_address() -> Result<impl Reply, Rejection> {
        let answer = match crate::leg_fabric::leg_interface() {
            Ok(Some(iface)) => crate::leg_fabric::local_ipv4_of(&iface),
            Ok(None) => Err(format!(
                "{} is not set on this node agent",
                crate::leg_fabric::LEG_INTERFACE_ENV
            )),
            Err(e) => Err(e),
        };
        Ok(match answer {
            Ok(a) => warp::reply::with_status(
                warp::reply::json(&crate::leg_fabric::leg_address_reply(a)),
                StatusCode::OK,
            ),
            Err(e) => warp::reply::with_status(
                warp::reply::json(&json!({ "error": e })),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
        })
    }

    /// Handle GET /api/system/memory - Get node memory information
    async fn handle_system_memory() -> Result<impl Reply, Rejection> {
        debug!("[HTTP_API] Handling system memory request");

        match tokio::fs::read_to_string("/proc/meminfo").await {
            Ok(meminfo) => {
                let mut mem_total_kb = 0u64;
                let mut mem_available_kb = 0u64;

                for line in meminfo.lines() {
                    if line.starts_with("MemTotal:") {
                        mem_total_kb = line.split_whitespace()
                            .nth(1)
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(0);
                    } else if line.starts_with("MemAvailable:") {
                        mem_available_kb = line.split_whitespace()
                            .nth(1)
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(0);
                    }
                }

                let mem_total_mb = mem_total_kb / 1024;
                let mem_available_mb = mem_available_kb / 1024;

                let response = json!({
                    "total_mb": mem_total_mb,
                    "available_mb": mem_available_mb,
                    "total_kb": mem_total_kb,
                    "available_kb": mem_available_kb
                });

                debug!(total_mb = mem_total_mb, available_mb = mem_available_mb, "[HTTP_API] Memory info");
                Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::OK))
            }
            Err(e) => {
                error!(error = %e, "[HTTP_API] Failed to read /proc/meminfo");
                let error_response = json!({
                    "error": format!("Failed to read memory info: {}", e)
                });
                Ok(warp::reply::with_status(warp::reply::json(&error_response), StatusCode::INTERNAL_SERVER_ERROR))
            }
        }
    }

    /// Handle POST /api/spdk/rpc - Generic SPDK RPC proxy
    async fn handle_spdk_rpc(
        rpc_request: serde_json::Value,
        node_agent: Arc<NodeAgent>
    ) -> Result<impl Reply, Rejection> {
        let method = rpc_request["method"].as_str().unwrap_or("unknown");
        debug!(method, "[HTTP_API] Handling SPDK RPC request");

        // ── Contract R3: the destruction boundary ────────────────────────
        // Destructive methods arriving over the wire (controller planners,
        // the dashboard, drop_stale_local_exports posting to its own node)
        // are guarded HERE, where the RPC executes. The live probes run
        // against this node's SPDK; a refusal is a 409 whose text matches
        // no benign classifier, so callers surface it instead of shrugging
        // it off as already-gone.
        if crate::guarded_destroy::GUARDED_METHODS.contains(&method) {
            let params = rpc_request.get("params").cloned().unwrap_or_else(|| json!({}));
            let verdict = if method == crate::guarded_destroy::RPC_UBLK_STOP_DISK {
                // Kernel opener probe (F37): only runnable node-locally —
                // which is here, where the stop executes.
                params
                    .get("ublk_id")
                    .and_then(|v| v.as_u64())
                    .map(|id| Self::guard_ublk_stop(id as u32))
            } else {
                // VolumeAttachment ground truth for volume-class subsystem
                // deletes (C3: zero live controllers ≠ no consumer). The
                // handle→PV-name mapping goes through identity.rs — the
                // RWX backing handle is not a PV name (F32 class).
                let va = if method == crate::guarded_destroy::RPC_NVMF_DELETE_SUBSYSTEM {
                    match params
                        .get("nqn")
                        .and_then(|n| n.as_str())
                        .and_then(crate::identity::classify_subsystem_nqn)
                    {
                        Some(owner) => {
                            let pv_name = crate::identity::pv_name_of_handle(&owner);
                            match node_agent.get_attached_node_checked(&pv_name).await {
                                Ok(owner_node) => Some((owner_node, false)),
                                Err(_) => Some((None, true)),
                            }
                        }
                        None => None,
                    }
                } else {
                    None
                };
                let agent = node_agent.clone();
                let probe = move |req: serde_json::Value| {
                    let agent = agent.clone();
                    async move { agent.disk_service.call_spdk_rpc(&req).await }
                };
                let ctx = crate::guarded_destroy::BoundaryContext {
                    own_host_nqn: &crate::nvmeof_export::flint_host_nqn(&node_agent.node_name),
                    self_node: &node_agent.node_name,
                    va,
                };
                crate::guarded_destroy::boundary_verdict(&probe, method, &params, &ctx).await
            };
            match verdict {
                Some(crate::guarded_destroy::Verdict::Refuse(reason))
                | Some(crate::guarded_destroy::Verdict::Defer(reason)) => {
                    warn!(method, reason = %reason,
                        "[HTTP_API] guarded_destroy blocked a destructive RPC");
                    let error_response = json!({ "success": false, "error": reason });
                    return Ok(warp::reply::with_status(
                        warp::reply::json(&error_response),
                        StatusCode::CONFLICT,
                    ));
                }
                _ => {} // Allow / AllowIdempotentNoop / out of scope
            }
        }

        // ── Contract R3, construction half (F43 doc #7/#8) ──────────────
        // Writer-admitting construction arriving over the wire (NodeStage
        // assembly, hot-rejoin window adds, controller export flows) is
        // guarded HERE too: SPDK silently accepts a raid/namespace over a
        // bdev this node is serving via ublk (two live writers) and
        // silently assembles a raid at min(leg size) (shrink under a grown
        // filesystem). Probes run against this node's SPDK — the only
        // place its ublk table is visible.
        if crate::guarded_destroy::CONSTRUCTION_GUARDED_METHODS.contains(&method) {
            let params = rpc_request.get("params").cloned().unwrap_or_else(|| json!({}));
            let agent = node_agent.clone();
            let probe = move |req: serde_json::Value| {
                let agent = agent.clone();
                async move { agent.disk_service.call_spdk_rpc(&req).await }
            };
            match crate::guarded_destroy::construction_boundary_verdict(&probe, method, &params)
                .await
            {
                Some(crate::guarded_destroy::Verdict::Refuse(reason))
                | Some(crate::guarded_destroy::Verdict::Defer(reason)) => {
                    warn!(method, reason = %reason,
                        "[HTTP_API] guarded_construct blocked a writer-admitting RPC");
                    let error_response = json!({ "success": false, "error": reason });
                    return Ok(warp::reply::with_status(
                        warp::reply::json(&error_response),
                        StatusCode::CONFLICT,
                    ));
                }
                _ => {} // Allow / out of scope / guard disabled
            }
        }

        // Proxy the RPC request directly to SPDK
        match node_agent.disk_service.call_spdk_rpc(&rpc_request).await {
            Ok(response) => {
                debug!(method, "[HTTP_API] SPDK RPC succeeded");
                Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::OK))
            }
            Err(e) => {
                // A lookup or teardown that only found its object absent is
                // the caller's answer, not this agent's failure: hot rejoin's
                // cleanup alone deletes its exports on every in-sync node, so
                // at ERROR these were most of a drill's error lines (67 of
                // 79 in gate166b's final evidence) and hid the real ones.
                if crate::guarded_destroy::rpc_failure_is_absence(method, &e.to_string()) {
                    debug!(method, error = %e, "[HTTP_API] SPDK RPC: object absent");
                } else {
                    error!(method, error = %e, "[HTTP_API] SPDK RPC failed");
                }
                let error_response = json!({
                    "success": false,
                    "error": e.to_string()
                });
                Ok(warp::reply::with_status(warp::reply::json(&error_response), StatusCode::INTERNAL_SERVER_ERROR))
            }
        }
    }

    /// Handle POST /api/ublk/create_target - Create ublk target
    async fn handle_ublk_create_target(
        _request: serde_json::Value,
        node_agent: Arc<NodeAgent>
    ) -> Result<impl Reply, Rejection> {
        debug!("[HTTP_API] Handling ublk target creation");

        let ublk_target_rpc = json!({
            "method": "ublk_create_target",
            "params": {}
        });

        match node_agent.disk_service.call_spdk_rpc(&ublk_target_rpc).await {
            Ok(response) => {
                info!("[HTTP_API] ublk target created successfully");
                Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::OK))
            }
            Err(e) if e.to_string().contains("Method not found") => {
                // SPDK doesn't support ublk - not an error
                let warning_response = json!({
                    "success": true,
                    "message": "SPDK doesn't support ublk - skipping"
                });
                info!("[HTTP_API] SPDK doesn't support ublk - returning success");
                Ok(warp::reply::with_status(warp::reply::json(&warning_response), StatusCode::OK))
            }
            Err(e) => {
                error!(error = %e, "[HTTP_API] ublk target creation failed");
                let error_response = json!({
                    "success": false,
                    "error": e.to_string()
                });
                Ok(warp::reply::with_status(warp::reply::json(&error_response), StatusCode::INTERNAL_SERVER_ERROR))
            }
        }
    }

    /// Handle POST /api/ublk/create - Create ublk device
    async fn handle_ublk_create(
        request: serde_json::Value,
        node_agent: Arc<NodeAgent>
    ) -> Result<impl Reply, Rejection> {
        debug!("[HTTP_API] Handling ublk device creation");

        // Extract method and params from request
        let method = request["method"].as_str().unwrap_or("ublk_start_disk");
        let params = &request["params"];

        // SPDK-aware idempotency (was: device-node existence alone — which
        // reported success on a quiesced orphan whose spdk-tgt had died).
        // ensure_ublk_disk consults live SPDK state, recovers a surviving
        // kernel device, or starts fresh — and registers the disk with the
        // fast loss-detector.
        if let (Some(_requested_id), Some(bdev_name)) =
            (params["ublk_id"].as_u64(), params["bdev_name"].as_str())
        {
            let live = node_agent.snapshot_ublk_disks().await;
            // The requested id is the legacy 20-bit hash — unusable (the
            // kernel bounds ids to ublks_max, default 64). Reuse the id
            // already serving this bdev (idempotent restage), else
            // allocate the smallest free one. The ACTUAL id rides back in
            // the response; the driver stores it in the PV annotation,
            // which unstage and rehydration treat as the authority.
            let ublk_id = match live
                .as_ref()
                .and_then(|l| l.iter().find(|(_, b)| b.as_str() == bdev_name))
                .map(|(id, _)| *id)
            {
                Some(id) => id,
                None => match node_agent.alloc_ublk_id(live.as_ref()).await {
                    Some(id) => id,
                    None => {
                        let error_response = json!({
                            "success": false,
                            "error": "no free ublk id (ublks_max exhausted)"
                        });
                        return Ok(warp::reply::with_status(
                            warp::reply::json(&error_response),
                            StatusCode::INTERNAL_SERVER_ERROR,
                        ));
                    }
                },
            };
            return match node_agent
                .ensure_ublk_disk(ublk_id, bdev_name, live.as_ref())
                .await
            {
                Ok(_) => {
                    let success_response = json!({
                        "result": format!("/dev/ublkb{}", ublk_id),
                        "ublk_id": ublk_id
                    });
                    Ok(warp::reply::with_status(warp::reply::json(&success_response), StatusCode::OK))
                }
                Err(e) => {
                    error!(error = %e, "[HTTP_API] ublk device creation failed");
                    let error_response = json!({
                        "success": false,
                        "error": e.to_string()
                    });
                    Ok(warp::reply::with_status(warp::reply::json(&error_response), StatusCode::INTERNAL_SERVER_ERROR))
                }
            };
        }

        // Params incomplete — legacy passthrough.
        let ublk_rpc = json!({
            "method": method,
            "params": params
        });

        match node_agent.disk_service.call_spdk_rpc(&ublk_rpc).await {
            Ok(response) => {
                debug!("[HTTP_API] ublk device created successfully");
                Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::OK))
            }
            Err(e) => {
                error!(error = %e, "[HTTP_API] ublk device creation failed");
                let error_response = json!({
                    "success": false,
                    "error": e.to_string()
                });
                Ok(warp::reply::with_status(warp::reply::json(&error_response), StatusCode::INTERNAL_SERVER_ERROR))
            }
        }
    }

    /// Handle POST /api/ublk/delete - Delete ublk device
    async fn handle_ublk_delete(
        request: serde_json::Value,
        node_agent: Arc<NodeAgent>
    ) -> Result<impl Reply, Rejection> {
        debug!("[HTTP_API] Handling ublk device deletion");

        // Extract method and params from request
        let method = request["method"].as_str().unwrap_or(crate::guarded_destroy::RPC_UBLK_STOP_DISK);
        let params = &request["params"];

        let requested_id = params["ublk_id"].as_u64().map(|v| v as u32);
        let bdev_name = params["bdev_name"].as_str();

        // F32 hardening: when the caller names the backing bdev (unstage's
        // annotation-less fallback), resolve the ACTUAL serving id from
        // live SPDK state — the caller's id (legacy volume-id hash) never
        // matches the agent-allocated one, so stopping it was a silent
        // no-op that leaked the real disk.
        if bdev_name.is_some() {
            let live = node_agent.snapshot_ublk_disks().await;
            let Some(id) = Self::resolve_ublk_delete_id(requested_id, bdev_name, live.as_ref())
            else {
                info!(bdev = bdev_name.unwrap_or(""),
                    "[HTTP_API] ublk delete: no disk serves this bdev — nothing to stop");
                return Ok(warp::reply::with_status(
                    warp::reply::json(&json!({ "success": true, "result": "no disk serves bdev" })),
                    StatusCode::OK,
                ));
            };
            // Contract R3: opener probe before the stop — and before
            // deregistering the loss-detector (a refused stop must stay
            // protected by the detector).
            if let Some(reason) = Self::guard_ublk_stop(id).blocked() {
                warn!(ublk_id = id, reason = %reason,
                    "[HTTP_API] guarded_destroy blocked ublk stop (by bdev)");
                return Ok(warp::reply::with_status(
                    warp::reply::json(&json!({ "success": false, "error": reason })),
                    StatusCode::CONFLICT,
                ));
            }
            // Deliberate stop: the loss-detector must not resurrect it.
            node_agent.expected_ublk.lock().await.remove(&id);
            let rpc = json!({ "method": crate::guarded_destroy::RPC_UBLK_STOP_DISK, "params": { "ublk_id": id } });
            return match node_agent.disk_service.call_spdk_rpc(&rpc).await {
                Ok(response) => {
                    info!(ublk_id = id, bdev = bdev_name.unwrap_or(""),
                        "[HTTP_API] ublk disk stopped (resolved by bdev)");
                    Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::OK))
                }
                Err(e) => {
                    warn!(error = %e, "[HTTP_API] ublk delete by bdev failed (may not exist)");
                    let success_response = json!({ "success": true, "warning": e.to_string() });
                    Ok(warp::reply::with_status(warp::reply::json(&success_response), StatusCode::OK))
                }
            };
        }

        // Contract R3: opener probe before the stop, before deregistering.
        if let Some(ublk_id) = requested_id {
            if method == crate::guarded_destroy::RPC_UBLK_STOP_DISK {
                if let Some(reason) = Self::guard_ublk_stop(ublk_id).blocked() {
                    warn!(ublk_id, reason = %reason,
                        "[HTTP_API] guarded_destroy blocked ublk stop (by id)");
                    return Ok(warp::reply::with_status(
                        warp::reply::json(&json!({ "success": false, "error": reason })),
                        StatusCode::CONFLICT,
                    ));
                }
            }
            // Deliberate stop: the loss-detector must not resurrect it.
            node_agent.expected_ublk.lock().await.remove(&ublk_id);
        }

        let ublk_rpc = json!({
            "method": method,
            "params": params
        });

        match node_agent.disk_service.call_spdk_rpc(&ublk_rpc).await {
            Ok(response) => {
                debug!("[HTTP_API] ublk device deleted successfully");
                Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::OK))
            }
            Err(e) => {
                warn!(error = %e, "[HTTP_API] ublk device deletion failed (may not exist)");
                // For deletion, we return success even if it fails (cleanup is best effort)
                let success_response = json!({
                    "success": true,
                    "message": "Device deleted or did not exist"
                });
                Ok(warp::reply::with_status(warp::reply::json(&success_response), StatusCode::OK))
            }
        }
    }

    /// Handle POST /api/blockdev/create_nvmeof - Create NVMe-oF block device
    async fn handle_blockdev_create_nvmeof(
        request: serde_json::Value,
        node_agent: Arc<NodeAgent>
    ) -> Result<impl Reply, Rejection> {
        debug!("[HTTP_API] Handling NVMe-oF block device creation");

        let bdev_name = match request["bdev_name"].as_str() {
            Some(name) => name,
            None => {
                let error_response = json!({
                    "success": false,
                    "error": "Missing bdev_name"
                });
                return Ok(warp::reply::with_status(warp::reply::json(&error_response), StatusCode::BAD_REQUEST));
            }
        };
        let nqn = match request["nqn"].as_str() {
            Some(n) => n,
            None => {
                let error_response = json!({
                    "success": false,
                    "error": "Missing nqn"
                });
                return Ok(warp::reply::with_status(warp::reply::json(&error_response), StatusCode::BAD_REQUEST));
            }
        };
        let target_ip = request["target_ip"].as_str().unwrap_or("127.0.0.1");
        let target_port = request["target_port"].as_u64().unwrap_or(4420) as u16;

        // 1. Check if already connected (idempotency) — but ONLY reuse a
        // controller that is actually `live`. #3: after an spdk-tgt hard
        // stop the consumer's controller is wedged (dead/connecting) yet its
        // /dev node lingers; returning it here made NodeStage remount the
        // dead device and CrashLoop the consumer. A non-live controller is
        // disconnected so we fall through to re-create the target and
        // reconnect fresh.
        if let Ok(existing_device) = Self::find_nvme_device_by_nqn(nqn).await {
            let state = Self::nvme_controller_state_for_nqn(nqn).await.unwrap_or_default();
            if crate::nvme_recovery::controller_state_is_live(&state) {
                debug!(device = %existing_device, "[HTTP_API] NVMe device already exists and is live (idempotent)");
                let response = json!({
                    "device_path": existing_device,
                    "nvme_device": Self::extract_nvme_controller(&existing_device),
                    "nqn": nqn
                });
                return Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::OK));
            }
            warn!(
                device = %existing_device, state = %state,
                "[HTTP_API] Stale/wedged NVMe controller for NQN — disconnecting before reconnect (#3)"
            );
            if let Err(e) = Self::kernel_nvme_disconnect(nqn).await {
                warn!(error = %e, "[HTTP_API] Disconnect of stale controller failed (continuing to reconnect)");
            }
        }

        // 2. Create NVMe-oF target on SPDK
        match Self::create_nvmeof_target_local(&node_agent, bdev_name, nqn, target_ip, target_port).await {
            Ok(_) => debug!("[HTTP_API] NVMe-oF target created"),
            Err(e) if e.to_string().contains("already exists") => {
                debug!("[HTTP_API] NVMe-oF target already exists");
            }
            Err(e) => {
                let error_response = json!({
                    "success": false,
                    "error": format!("Failed to create NVMe-oF target: {}", e)
                });
                return Ok(warp::reply::with_status(warp::reply::json(&error_response), StatusCode::INTERNAL_SERVER_ERROR));
            }
        }

        // 3. Execute kernel nvme connect
        if let Err(e) = Self::kernel_nvme_connect(nqn, target_ip, target_port, &node_agent.node_name).await {
            let error_response = json!({
                "success": false,
                "error": format!("Failed to connect NVMe device: {}", e)
            });
            return Ok(warp::reply::with_status(warp::reply::json(&error_response), StatusCode::INTERNAL_SERVER_ERROR));
        }

        // 4. Wait for device to appear and discover it.
        //
        // Phase 0 fix: the previous 3-second wait was too tight when the
        // kernel controller pre-existed (e.g. left over from an earlier
        // stage) — a namespace added to a live subsystem only surfaces after
        // an async AER-triggered rescan, which can exceed 3s. Wait up to 20s
        // and nudge the controller with an explicit ns-rescan every ~2s.
        let mut device_path = String::new();
        for attempt in 1..=100u32 {
            if let Ok(path) = Self::find_nvme_device_by_nqn(nqn).await {
                device_path = path;
                break;
            }
            if attempt % 10 == 0 {
                debug!(attempt, "[HTTP_API] Waiting for NVMe device; triggering ns rescan");
                Self::kernel_nvme_ns_rescan(nqn).await;
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
        }

        if device_path.is_empty() {
            let error_response = json!({
                "success": false,
                "error": "NVMe device did not appear after 20 seconds"
            });
            return Ok(warp::reply::with_status(warp::reply::json(&error_response), StatusCode::INTERNAL_SERVER_ERROR));
        }

        let nvme_device = Self::extract_nvme_controller(&device_path);
        debug!(device_path, "[HTTP_API] NVMe-oF block device created");

        let response = json!({
            "device_path": device_path,
            "nvme_device": nvme_device,
            "nqn": nqn
        });
        Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::OK))
    }

    /// Handle POST /api/exports/drop_local — deregister-then-delete a flint
    /// volume export on this node (F49). Registry removal comes FIRST so
    /// the 10s loss-detector cannot resurrect the subsystem from a stale
    /// entry between the delete and the caller's exclusive claim
    /// (bdev_raid_create). No F9-style cross-node guard on purpose: the
    /// caller is this node's own NodeStage local-claim path, which runs
    /// only while this node is the volume's CSI-authorized consumer — any
    /// live foreign controller on such an export is by definition a stale
    /// consumer the fence already evicted. The only belt is the namespace
    /// check: this endpoint deletes flint volume exports, nothing else.
    async fn handle_drop_local_export(
        request: serde_json::Value,
        node_agent: Arc<NodeAgent>,
    ) -> Result<impl Reply, Rejection> {
        let Some(nqn) = request["nqn"].as_str() else {
            let error_response = json!({ "success": false, "error": "Missing nqn" });
            return Ok(warp::reply::with_status(
                warp::reply::json(&error_response),
                StatusCode::BAD_REQUEST,
            ));
        };
        if !nqn.starts_with(crate::identity::VOLUME_NQN_PREFIX) {
            let error_response = json!({
                "success": false,
                "error": format!("refusing to drop non-flint-volume subsystem {}", nqn),
            });
            return Ok(warp::reply::with_status(
                warp::reply::json(&error_response),
                StatusCode::BAD_REQUEST,
            ));
        }

        let deregistered = node_agent.exported_targets.lock().await.remove(nqn).is_some();

        let delete_params = json!({
            "method": crate::guarded_destroy::RPC_NVMF_DELETE_SUBSYSTEM,
            "params": { "nqn": nqn }
        });
        let deleted = match node_agent.disk_service.call_spdk_rpc(&delete_params).await {
            Ok(_) => true,
            Err(e) => {
                let msg = e.to_string();
                // P3 (the F54 pattern): deleting an ABSENT subsystem is
                // SPDK's "-32602 Invalid parameters" on v26.05 — there is no
                // missing text to match (v26.09 says "not found" under the
                // same code), so probe the live list instead of parsing
                // the message. Reachable when the caller's list races a
                // concurrent teardown; gone is converged.
                let still_present = node_agent
                    .disk_service
                    .call_spdk_rpc(&json!({ "method": "nvmf_get_subsystems", "params": {} }))
                    .await
                    .ok()
                    .and_then(|r| {
                        r.get("result").and_then(|subs| subs.as_array()).map(|a| {
                            a.iter()
                                .any(|s| s.get("nqn").and_then(|n| n.as_str()) == Some(nqn))
                        })
                    })
                    // Probe unreachable → assume present → honest failure.
                    .unwrap_or(true);
                if !still_present {
                    false // already gone — the deregistration was the point
                } else {
                    warn!(nqn = %nqn, error = %msg, "[HTTP_API] drop_local export delete failed");
                    let error_response = json!({
                        "success": false,
                        "deregistered": deregistered,
                        "error": format!("nvmf_delete_subsystem {}: {}", nqn, msg),
                    });
                    return Ok(warp::reply::with_status(
                        warp::reply::json(&error_response),
                        StatusCode::INTERNAL_SERVER_ERROR,
                    ));
                }
            }
        };
        info!(nqn = %nqn, deregistered, deleted, "[HTTP_API] Local export dropped (F49)");
        let response = json!({ "success": true, "deregistered": deregistered, "deleted": deleted });
        Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::OK))
    }

    /// Handle POST /api/blockdev/delete_nvmeof - Delete NVMe-oF block device
    async fn handle_blockdev_delete_nvmeof(
        request: serde_json::Value,
        node_agent: Arc<NodeAgent>
    ) -> Result<impl Reply, Rejection> {
        debug!("[HTTP_API] Handling NVMe-oF block device deletion");

        let nqn = match request["nqn"].as_str() {
            Some(n) => n,
            None => {
                let error_response = json!({
                    "success": false,
                    "error": "Missing nqn"
                });
                return Ok(warp::reply::with_status(warp::reply::json(&error_response), StatusCode::BAD_REQUEST));
            }
        };

        // 1. Execute nvme disconnect
        if let Err(e) = Self::kernel_nvme_disconnect(nqn).await {
            warn!(error = %e, "[HTTP_API] Failed to disconnect NVMe (may not exist)");
            // Don't fail - continue to cleanup target
        }

        // F9 guard (attach/detach campaign): NodeUnstage cleanup is
        // initiator-scoped — deleting the subsystem is only safe while this
        // node is the volume's sole consumer. After a force-detach +
        // cross-node re-attach, a revived node's deferred unstage would
        // otherwise nvmf_delete_subsystem the export actively serving the
        // new consumer (host fencing does not protect the subsystem object
        // itself). Fail closed: on evidence of a foreign consumer, skip the
        // delete — a leaked subsystem is reconciled later (orphan sweep /
        // F8 rehydration); a deleted live one is a cross-node data-plane
        // kill — and just fence this node out.
        let own_host = crate::nvmeof_export::flint_host_nqn(&node_agent.node_name);
        // F47 (§4b): a subsystem whose every listener is loopback has
        // exactly one possible consumer — this node — so its own unstage
        // may delete it regardless of VA ownership. The cross-node
        // reasoning below exists for remote-consumable exports; applying
        // it to the loopback left an empty bare-inner shell (with this
        // node fenced out of it) on every RWX server node that unstaged
        // after a cutover (docs/f47-loopback-export-teardown-domain.md).
        // Only literal loopback addresses qualify: not provably
        // local-only ⇒ the guard stays.
        let mut local_only = false;
        if let Ok(resp) = node_agent
            .disk_service
            .call_spdk_rpc(&json!({ "method": "nvmf_get_subsystems" }))
            .await
        {
            if let Some(sub) = resp.get("result").and_then(|r| r.as_array()).and_then(|subs| {
                subs.iter().find(|s| s.get("nqn").and_then(|n| n.as_str()) == Some(nqn))
            }) {
                local_only = crate::nvmeof_export::subsystem_is_local_only(sub);
                if local_only {
                    debug!(nqn = %nqn,
                        "[HTTP_API] F9 guard bypassed: subsystem listens on loopback only (F47) — this node is its only possible consumer");
                }
            }
        }
        let mut foreign_reason: Option<String> = None;
        // (a) live controllers on the subsystem from another host?
        if !local_only {
        if let Ok(resp) = node_agent
            .disk_service
            .call_spdk_rpc(&json!({
                "method": "nvmf_subsystem_get_controllers",
                "params": { "nqn": nqn }
            }))
            .await
        {
            let foreign: Vec<String> = resp
                .get("result")
                .and_then(|r| r.as_array())
                .map(|cs| {
                    cs.iter()
                        .filter_map(|c| c.get("hostnqn").and_then(|h| h.as_str()))
                        .filter(|h| *h != own_host)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            if !foreign.is_empty() {
                foreign_reason = Some(format!("live foreign controller(s): {}", foreign.join(", ")));
            }
        } // Err ⇒ subsystem likely gone; the delete below is a no-op either way.
        // (b) VolumeAttachment ground truth: volume attached to another node?
        // C4 fail-open fix: a VA lookup ERROR fails closed (skip the delete
        // this attempt; kubelet retries unstage) — it must not read as
        // "unattached" and authorize the delete.
        if foreign_reason.is_none() {
            if let Some(owner) = crate::identity::classify_subsystem_nqn(nqn) {
                match node_agent
                    .get_attached_node_checked(&crate::identity::pv_name_of_handle(&owner))
                    .await
                {
                    Ok(Some(attached)) if attached != node_agent.node_name => {
                        foreign_reason = Some(format!("VolumeAttachment owned by {}", attached));
                    }
                    Ok(_) => {}
                    Err(e) => {
                        warn!(nqn = %nqn, error = %e,
                            "[HTTP_API] F9 guard: VolumeAttachment lookup failed — failing closed, skipping delete this attempt");
                        let error_response = json!({
                            "success": false,
                            "error": format!(
                                "guarded_destroy: VolumeAttachment lookup errored ({}) — cannot \
                                 rule out a foreign consumer; retry",
                                e
                            ),
                        });
                        return Ok(warp::reply::with_status(
                            warp::reply::json(&error_response),
                            StatusCode::CONFLICT,
                        ));
                    }
                }
            }
        }
        } // !local_only (F47)
        if let Some(reason) = foreign_reason {
            warn!(nqn = %nqn, reason = %reason,
                "[HTTP_API] F9 guard: subsystem is serving another consumer — skipping delete, fencing this node out");
            let _ = node_agent
                .disk_service
                .call_spdk_rpc(&json!({
                    "method": "nvmf_subsystem_remove_host",
                    "params": { "nqn": nqn, "host": own_host }
                }))
                .await;
            node_agent.exported_targets.lock().await.remove(nqn);
            let response = json!({
                "success": true,
                "message": "initiator cleanup done; subsystem retained (in use by another consumer)"
            });
            return Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::OK));
        }

        // 2. Remove SPDK target
        let delete_params = json!({
            "method": crate::guarded_destroy::RPC_NVMF_DELETE_SUBSYSTEM,
            "params": {
                "nqn": nqn
            }
        });

        match node_agent.disk_service.call_spdk_rpc(&delete_params).await {
            Ok(_) => debug!("[HTTP_API] NVMe-oF subsystem deleted"),
            Err(e) => warn!(error = %e, "[HTTP_API] Failed to delete subsystem (may not exist)"),
        }

        // #1: stop tracking this export so the loss-detector doesn't try to
        // re-create a deliberately-deleted subsystem.
        node_agent.exported_targets.lock().await.remove(nqn);

        let response = json!({
            "success": true,
            "message": "NVMe-oF device deleted"
        });
        Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::OK))
    }

    /// Helper: Create NVMe-oF target on local SPDK
    async fn create_nvmeof_target_local(
        node_agent: &Arc<NodeAgent>,
        bdev_name: &str,
        nqn: &str,
        target_ip: &str,
        target_port: u16,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        node_agent
            .ensure_export_for(nqn, bdev_name, target_ip, target_port)
            .await
    }

    /// Convergent local NVMe-oF export for one volume + registry tracking
    /// (#1). Completes whatever subset of {subsystem, namespace, listener}
    /// is missing (phase 0 fix) — so it is equally the CREATE path and the
    /// RE-CREATE path the loss-detector calls after spdk-tgt drops the
    /// subsystem. Records the export params so the detector can rebuild it.
    async fn ensure_export_for(
        &self,
        nqn: &str,
        bdev_name: &str,
        target_ip: &str,
        target_port: u16,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        // Fencing: this export is consumed by the local kernel initiator.
        let allowed = vec![crate::nvmeof_export::flint_host_nqn(&self.node_name)];
        // Kernel-facing namespace: pin a deterministic identity so an
        // in-place rebuild after spdk-tgt restart presents the SAME
        // namespace and the initiator reattaches (phase-6 layer 2).
        let volume_id = nqn.rsplit(':').next().unwrap_or(nqn);
        let (ns_uuid, ns_nguid) = crate::nvmeof_export::stable_ns_identity(volume_id);
        let spec = crate::nvmeof_export::ExportSpec {
            nqn,
            bdev_name,
            bdev_aliases: &[],
            trtype: "TCP",
            traddr: target_ip,
            trsvcid: target_port,
            allowed_hosts: crate::nvmeof_export::fencing_enabled().then_some(allowed.as_slice()),
            ns_identity: Some((&ns_uuid, &ns_nguid)),
            ptpl_file: None,
            cntlid_band: None,
        };
        crate::nvmeof_export::ensure_export(&self.disk_service, &spec).await?;

        // #1: remember this export so the fast loss-detector can notice if
        // spdk-tgt later drops it (restart) and re-create it directly.
        self.exported_targets.lock().await.insert(
            nqn.to_string(),
            TargetExport {
                bdev_name: bdev_name.to_string(),
                target_ip: target_ip.to_string(),
                target_port,
            },
        );

        Ok(())
    }

    /// Helper: Execute kernel nvme connect
    async fn kernel_nvme_connect(
        nqn: &str,
        target_ip: &str,
        target_port: u16,
        node_name: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        // Stable per-node host NQN so the target's host fencing can admit
        // exactly this node (doc §3); matches the SPDK initiator identity.
        let hostnqn = crate::nvmeof_export::flint_host_nqn(node_name);
        // #2 survivable reconnect: hold the controller reconnecting across an
        // spdk-tgt bounce (with #1 re-exporting the subsystem) so I/O
        // auto-restores instead of the kernel default giving up. #4: a
        // same-node target gets the state-driven policy (no fail-fast clock,
        // ctrl_loss_tmo as the backstop); a remote one keeps the fixed bound.
        let same_node = crate::nvme_recovery::target_is_same_node(target_ip);
        let policy = crate::nvme_recovery::ReconnectPolicy::for_target(target_ip);
        let mut args: Vec<String> = vec![
            "connect".into(),
            "-t".into(), "tcp".into(),
            "-a".into(), target_ip.to_string(),
            "-s".into(), target_port.to_string(),
            "-n".into(), nqn.to_string(),
            // The hostid travels with the NQN: the kernel keys a host on the
            // PAIR and refuses a second connect that reuses the NQN under a
            // different id. Without this, a csi-node restart broke every
            // subsequent attach on the node (identity::host_id_for_nqn).
            "-I".into(), crate::identity::host_id_for_nqn(&hostnqn),
            // Cloned rather than moved: the failure path below needs the
            // NQN again to name whoever else is holding this node's host
            // identity, and that diagnosis is the difference between a
            // bare EINVAL and an instruction.
            "-q".into(), hostnqn.clone(),
        ];
        args.extend(policy.connect_args());
        let output = tokio::process::Command::new("nvme")
            .args(&args)
            .output()
            .await?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            // Ignore "already connected" errors
            if !stderr.contains("already connected") {
                // The same incumbent-hostid trap the block lane hit on
                // runbr reaches here too: the kernel's rule is about the
                // NODE's identity, so an ordinary volume attach fails
                // exactly as opaquely once something else holds the NQN
                // under another id. Same wording, one source.
                return Err(match crate::pnfs_block_session::host_identity_conflict_hint(&hostnqn) {
                    Some(hint) => format!("nvme connect failed: {}\n  {hint}", stderr),
                    None => format!("nvme connect failed: {}", stderr),
                }
                .into());
            }
        }

        // Bound queued I/O on the freshly-connected controller. Applied here
        // and not as a connect flag because nvme-cli 2.8 has no such option —
        // see ReconnectPolicy::fast_io_fail_sysfs for the D-state hang this
        // exists to prevent.
        Self::kernel_nvme_apply_fast_io_fail(nqn, policy.fast_io_fail_sysfs_for(same_node));

        Ok(())
    }

    /// Write `fast_io_fail_tmo` to every controller serving `nqn`.
    ///
    /// Best-effort by design: a failure here degrades to the old unbounded
    /// behaviour, which must not fail the attach. It is logged loudly instead
    /// — a silently-unbounded controller is exactly what made the runay wedge
    /// so hard to see.
    fn kernel_nvme_apply_fast_io_fail(nqn: &str, value: Option<String>) {
        let Some(value) = value else { return };
        let nvme_path = std::path::Path::new("/sys/class/nvme");
        let Ok(entries) = std::fs::read_dir(nvme_path) else { return };
        for entry in entries.flatten() {
            let Ok(subsys) = std::fs::read_to_string(entry.path().join("subsysnqn")) else {
                continue;
            };
            if subsys.trim() != nqn {
                continue;
            }
            let attr = entry.path().join("fast_io_fail_tmo");
            match std::fs::write(&attr, &value) {
                Ok(()) if value == "-1" => println!(
                    "🧯 [NODE_AGENT] {} fast_io_fail_tmo=off (same-node target: a restart is \
                     waited out; ctrl_loss_tmo is the backstop)",
                    entry.file_name().to_string_lossy()
                ),
                Ok(()) => println!(
                    "🧯 [NODE_AGENT] {} fast_io_fail_tmo={}s (queued I/O now faults \
                     instead of hanging a consumer in D-state)",
                    entry.file_name().to_string_lossy(),
                    value
                ),
                Err(e) => eprintln!(
                    "⚠️  [NODE_AGENT] could not set fast_io_fail_tmo on {}: {e} — \
                     this controller will QUEUE I/O for the full ctrl_loss_tmo if \
                     its target dies",
                    entry.file_name().to_string_lossy()
                ),
            }
        }
    }

    /// Helper: Trigger a namespace rescan on the kernel controller connected
    /// to `nqn` (no-op if none). A namespace added to an already-connected
    /// subsystem only appears after a rescan; AER delivery can lag.
    async fn kernel_nvme_ns_rescan(nqn: &str) {
        let nvme_path = std::path::Path::new("/sys/class/nvme");
        let Ok(entries) = std::fs::read_dir(nvme_path) else { return };
        for entry in entries.flatten() {
            let subsysnqn_path = entry.path().join("subsysnqn");
            if let Ok(subsys_nqn) = std::fs::read_to_string(&subsysnqn_path) {
                if subsys_nqn.trim() == nqn {
                    let rescan = entry.path().join("rescan_controller");
                    let _ = std::fs::write(&rescan, "1");
                }
            }
        }
    }

    /// Helper: Execute kernel nvme disconnect
    async fn kernel_nvme_disconnect(nqn: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let output = tokio::process::Command::new("nvme")
            .args(&["disconnect", "-n", nqn])
            .output()
            .await?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("nvme disconnect failed: {}", stderr).into());
        }

        Ok(())
    }

    /// Helper: Find NVMe device by NQN via sysfs
    async fn find_nvme_device_by_nqn(nqn: &str) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        let nvme_path = std::path::Path::new("/sys/class/nvme");
        if !nvme_path.exists() {
            return Err("NVMe sysfs path does not exist".into());
        }

        for entry in std::fs::read_dir(nvme_path)? {
            let entry = entry?;
            let subsysnqn_path = entry.path().join("subsysnqn");

            if let Ok(subsys_nqn) = std::fs::read_to_string(&subsysnqn_path) {
                if subsys_nqn.trim() == nqn {
                    let ctrl_name = entry.file_name().to_string_lossy().to_string();
                    // Find namespace (usually nvme0n1)
                    let device_path = format!("/dev/{}n1", ctrl_name);
                    if std::path::Path::new(&device_path).exists() {
                        return Ok(device_path);
                    }
                }
            }
        }

        Err(format!("No NVMe device found for NQN: {}", nqn).into())
    }

    /// Helper (#3): the kernel controller state for `nqn`, from
    /// `/sys/class/nvme/nvmeX/state` (e.g. `live`, `connecting`, `resetting`,
    /// `deleting`). `None` if no controller for this NQN exists. Used to tell
    /// a REUSABLE (`live`) controller from a stale/wedged one that must be
    /// disconnected before reconnecting.
    async fn nvme_controller_state_for_nqn(nqn: &str) -> Option<String> {
        let nvme_path = std::path::Path::new("/sys/class/nvme");
        let entries = std::fs::read_dir(nvme_path).ok()?;
        for entry in entries.flatten() {
            let subsysnqn_path = entry.path().join("subsysnqn");
            if let Ok(subsys_nqn) = std::fs::read_to_string(&subsysnqn_path) {
                if subsys_nqn.trim() == nqn {
                    let state = std::fs::read_to_string(entry.path().join("state"))
                        .ok()
                        .map(|s| s.trim().to_string())
                        .unwrap_or_default();
                    return Some(state);
                }
            }
        }
        None
    }

    /// All kernel NVMe-oF (fabrics/tcp) initiator sessions on this node:
    /// `(controller, subsysnqn, state)` from `/sys/class/nvme/nvmeX/`.
    /// Local PCIe controllers (transport `pcie`) are excluded — only
    /// fabrics sessions can orphan (their subsystem can vanish
    /// server-side).
    fn list_kernel_initiator_sessions() -> Vec<(String, String, String)> {
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir("/sys/class/nvme") else {
            return out;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let ctrl = entry.file_name().to_string_lossy().to_string();
            let read = |f: &str| {
                std::fs::read_to_string(p.join(f))
                    .map(|s| s.trim().to_string())
                    .ok()
            };
            let (Some(transport), Some(nqn), Some(state)) =
                (read("transport"), read("subsysnqn"), read("state"))
            else {
                continue;
            };
            if transport == "tcp" {
                out.push((ctrl, nqn, state));
            }
        }
        out
    }

    /// Stale DUPLICATE controllers: non-`live` controllers whose NQN is
    /// ALSO served by a live sibling. Found on runy2 nvmeof 3.3b
    /// (2026-07-21): after an abrupt spdk-tgt restart the kernel
    /// initiator reconnects on a fresh controller while the pre-restart
    /// controller lingers in `connecting` forever — flagging every
    /// subsequent leak check. The live sibling is what makes the
    /// disconnect safe: I/O rides it, the stale one carries nothing. A
    /// LONE non-live controller is never touched here — that is either
    /// a normal reconnect window (PV alive) or an orphan
    /// ([`Self::orphan_initiator_sessions`] owns that case, PV-gated).
    fn stale_duplicate_controllers(sessions: &[(String, String, String)]) -> Vec<String> {
        use std::collections::HashSet;
        let live_nqns: HashSet<&str> = sessions
            .iter()
            .filter(|(_, _, state)| state == "live")
            .map(|(_, nqn, _)| nqn.as_str())
            .collect();
        sessions
            .iter()
            .filter(|(_, nqn, state)| state != "live" && live_nqns.contains(nqn.as_str()))
            .map(|(ctrl, _, _)| ctrl.clone())
            .collect()
    }

    /// Disconnect ONE controller by device (`nvme disconnect -d`). The
    /// NQN form disconnects every controller for the subsystem — wrong
    /// for stale-duplicate reaping, where a live sibling must survive.
    async fn kernel_nvme_disconnect_device(
        ctrl: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let output = tokio::process::Command::new("nvme")
            .args(&["disconnect", "-d", &format!("/dev/{}", ctrl)])
            .output()
            .await?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("nvme disconnect -d {} failed: {}", ctrl, stderr).into());
        }
        Ok(())
    }

    /// Which kernel initiator sessions are orphans to disconnect. A
    /// session is reaped only when ALL of:
    ///  (a) its NQN parses as a flint volume export (foreign/PCIe/
    ///      hotrejoin NQNs never match);
    ///  (b) no PV backs it any more — resolved via `pv_name_of_handle`,
    ///      so a backing-handle NQN (`…:volume:nfs-server-<id>`) checks
    ///      the synthetic `flint-nfs-pv-<id>` PV;
    ///  (c) the controller is NOT `live` — a live session for a
    ///      just-deleted PV is deletion-in-flight (NodeUnstage owns it);
    ///      once the subsystem drops, the state degrades to `connecting`
    ///      and the next tick reaps it.
    ///
    /// Root cause this closes (phase-3 nvmeof A/B, 2026-07-20): a volume
    /// deleted after its consumer was force-deleted never runs
    /// NodeUnstage — the only path that disconnected kernel initiators —
    /// so the session reconnect-looped `connecting` forever
    /// (ctrl_loss_tmo=-1 loopback), tripping every subsequent drill's
    /// leak check.
    fn orphan_initiator_sessions(
        sessions: &[(String, String, String)],
        pv_exists: impl Fn(&str) -> bool,
    ) -> Vec<String> {
        sessions
            .iter()
            .filter_map(|(_, nqn, state)| {
                if state == "live" {
                    return None;
                }
                let owner = crate::identity::classify_subsystem_nqn(nqn)?;
                let pv_name = crate::identity::pv_name_of_handle(&owner);
                (!pv_exists(&pv_name)).then(|| nqn.clone())
            })
            .collect()
    }

    /// One pass of the kernel-initiator orphan reaper — the nvmeof
    /// backend's analog of the ublk loss-detector's diff, in reverse:
    /// instead of re-creating disks that SHOULD exist, disconnect
    /// sessions that shouldn't. Runs from the 60s monitor loop; sysfs is
    /// scanned first so ticks with no fabrics sessions never touch the
    /// API server.
    async fn reap_orphan_initiator_sessions(
        &self,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let sessions = Self::list_kernel_initiator_sessions();
        if sessions.is_empty() {
            return Ok(());
        }
        // Stale duplicates first: purely local decision (a live sibling
        // proves the volume is fine), no API call needed.
        for ctrl in Self::stale_duplicate_controllers(&sessions) {
            warn!(ctrl = %ctrl,
                "[INITIATOR-REAPER] disconnecting stale duplicate controller (live sibling serves the subsystem)");
            if let Err(e) = Self::kernel_nvme_disconnect_device(&ctrl).await {
                warn!(ctrl = %ctrl, error = %e,
                    "[INITIATOR-REAPER] duplicate disconnect failed (next tick retries)");
            }
        }
        let pvs: Api<PersistentVolume> = Api::all(self.driver.kube_client.clone());
        let names: std::collections::HashSet<String> = pvs
            .list(&ListParams::default())
            .await?
            .items
            .into_iter()
            .filter_map(|pv| pv.metadata.name)
            .collect();
        for nqn in Self::orphan_initiator_sessions(&sessions, |name| names.contains(name)) {
            warn!(nqn = %nqn,
                "[INITIATOR-REAPER] disconnecting orphaned kernel nvme session (volume gone)");
            if let Err(e) = Self::kernel_nvme_disconnect(&nqn).await {
                warn!(nqn = %nqn, error = %e,
                    "[INITIATOR-REAPER] disconnect failed (next tick retries)");
            }
        }
        Ok(())
    }

    /// Helper: Extract NVMe controller name from device path
    fn extract_nvme_controller(device_path: &str) -> String {
        // Extract nvme0 from /dev/nvme0n1
        if let Some(name) = device_path.strip_prefix("/dev/") {
            if let Some(ctrl) = name.strip_suffix("n1") {
                return ctrl.to_string();
            }
        }
        "unknown".to_string()
    }

    /// Handle POST /api/volumes/get_info - Get volume information
    async fn handle_get_volume_info(
        request: serde_json::Value,
        node_agent: Arc<NodeAgent>
    ) -> Result<impl Reply, Rejection> {
        let volume_id = match request["volume_id"].as_str() {
            Some(id) => id,
            None => {
                let error_response = json!({
                    "success": false,
                    "error": "Missing volume_id in request"
                });
                return Ok(warp::reply::with_status(warp::reply::json(&error_response), StatusCode::BAD_REQUEST));
            }
        };

        debug!(volume_id, "[HTTP_API] Getting info for volume");

        // Query all lvstores to find the volume
        let lvstores_response = match node_agent.disk_service.call_spdk_rpc(&json!({
            "method": "bdev_lvol_get_lvstores"
        })).await {
            Ok(resp) => resp,
            Err(e) => {
                let error_response = json!({
                    "success": false,
                    "error": format!("Failed to query lvstores: {}", e)
                });
                return Ok(warp::reply::with_status(warp::reply::json(&error_response), StatusCode::INTERNAL_SERVER_ERROR));
            }
        };

        // Look for the volume in all lvstores using bdev_lvol_get_lvols
        if let Some(lvstores) = lvstores_response["result"].as_array() {
            for lvstore in lvstores {
                let lvs_name = lvstore["name"].as_str().unwrap_or("");
                
                // Get all lvols in this lvstore
                let lvols_response = match node_agent.disk_service.call_spdk_rpc(&json!({
                    "method": "bdev_lvol_get_lvols",
                    "params": {
                        "lvs_name": lvs_name
                    }
                })).await {
                    Ok(resp) => resp,
                    Err(e) => {
                        warn!(lvs_name, error = %e, "[HTTP_API] Failed to get lvols for LVS");
                        continue;
                    }
                };

                if let Some(lvols) = lvols_response["result"].as_array() {
                    for lvol in lvols {
                        let lvol_name = lvol["name"].as_str().unwrap_or("");
                        
                        // Check if this lvol matches our volume
                        if lvol_name == crate::identity::lvol_name(volume_id) {
                            let size_bytes = lvol["num_blocks"].as_u64().unwrap_or(0) * 
                                           lvol["block_size"].as_u64().unwrap_or(512);
                            let lvol_uuid = lvol["uuid"].as_str().unwrap_or("").to_string();
                            
                            let response = json!({
                                "success": true,
                                "volume_id": volume_id,
                                "lvol_uuid": lvol_uuid,
                                "lvs_name": lvs_name,
                                "size_bytes": size_bytes
                            });
                            
                            debug!(volume_id, lvol_name, lvol_uuid, "[HTTP_API] Found volume");
                            return Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::OK));
                        }
                    }
                }
            }
        }

        // Volume not found
        let error_response = json!({
            "success": false,
            "error": format!("Volume {} not found", volume_id)
        });
        warn!(volume_id, "[HTTP_API] Volume not found");
        Ok(warp::reply::with_status(warp::reply::json(&error_response), StatusCode::NOT_FOUND))
    }

    /// Handle POST /api/volumes/force_unstage - Force unstage volume (defensive cleanup)
    /// This is called by DeleteVolume when NodeUnstageVolume wasn't called by kubelet
    async fn handle_force_unstage(
        request: serde_json::Value,
        node_agent: Arc<NodeAgent>
    ) -> Result<impl Reply, Rejection> {
        let volume_id = match request["volume_id"].as_str() {
            Some(id) => id,
            None => {
                let error_response = json!({
                    "success": false,
                    "error": "Missing volume_id in request"
                });
                return Ok(warp::reply::with_status(warp::reply::json(&error_response), StatusCode::BAD_REQUEST));
            }
        };

        let ublk_id = request["ublk_id"].as_u64().unwrap_or(0) as u32;
        let force = request["force"].as_bool().unwrap_or(false);

        debug!(volume_id, ublk_id, force, "[HTTP_API] Force unstage request");

        // Contract R2: force-unstage is controller-driven (DeleteVolume
        // defensive cleanup), never reached from a locked CSI path —
        // serialize it against stage/unstage/repair on this volume.
        let _volume_guard = match crate::node_volume_locks::acquire(
            &crate::identity::StorageId::of_handle(volume_id),
        )
        .await
        {
            Ok(g) => g,
            Err(e) => {
                warn!(volume_id, error = %e, "[FORCE_UNSTAGE] volume lock busy — retry later");
                return Ok(warp::reply::with_status(
                    warp::reply::json(&json!({ "success": false, "error": e })),
                    StatusCode::CONFLICT,
                ));
            }
        };

        let mut was_staged = false;
        let mut operations_performed = Vec::new();

        // Step 1: this volume's stage on this node, as kubelet recorded it
        // (see `staged_paths_under`). This once unmounted EVERY mounted
        // globalmount under the driver's dir, so each single-replica
        // DeleteVolume unstaged every filesystem volume on its storage
        // node, and it never saw a raw block volume's staged device, which
        // it left bound to a number the ublk stop below frees for the next
        // volume. The staged device is unbound first, as NodeUnstage does.
        let staged = Self::staged_paths_under(
            std::path::Path::new("/var/lib/kubelet/plugins/kubernetes.io/csi"),
            volume_id,
        );
        for device in &staged.block_devices {
            match crate::block_bind::held(device) {
                Ok(crate::block_bind::Held::Missing) => continue,
                Ok(crate::block_bind::Held::Device(_)) => was_staged = true,
                _ => {}
            }
            match crate::block_bind::unbind_device(device).await {
                Ok(()) => operations_performed.push(format!("Unbound {}", device.display())),
                Err(e) if !force => {
                    let error_response = json!({
                        "success": false,
                        "error": format!("Failed to unbind {}: {e}", device.display()),
                        "was_staged": was_staged,
                        "operations": operations_performed
                    });
                    return Ok(warp::reply::with_status(
                        warp::reply::json(&error_response),
                        StatusCode::INTERNAL_SERVER_ERROR,
                    ));
                }
                Err(e) => {
                    warn!(error = %e, "[FORCE_UNSTAGE] Failed to unbind the staged block device")
                }
            }
        }
        for globalmount in &staged.globalmounts {
            if globalmount.exists() {
                // Check if this path is mounted
                let is_mounted = std::process::Command::new("mountpoint")
                    .arg("-q")
                    .arg(globalmount)
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);

                if is_mounted {
                    debug!(path = %globalmount.display(), "[FORCE_UNSTAGE] Found mounted staging path");
                    was_staged = true;

                    // Bounded unmount (mount_util): a plain umount
                    // on a mount whose backing device is gone blocks
                    // in D-state and would wedge the agent (same
                    // hazard as the NodeUnstage hang found by the
                    // 1.2.0 release gate, 2026-06-12).
                    debug!("[FORCE_UNSTAGE] Attempting bounded unmount");
                    let globalmount_str = globalmount.display().to_string();
                    let mut unmounted =
                        crate::mount_util::bounded_umount(&globalmount_str, false, 10).await;
                    if unmounted {
                        debug!("[FORCE_UNSTAGE] Unmounted");
                        operations_performed.push(format!("Unmounted {}", globalmount.display()));
                    }

                    // If normal unmount failed, try lazy unmount
                    if !unmounted {
                        warn!("[FORCE_UNSTAGE] Normal unmount failed, trying lazy unmount");
                        let result =
                            crate::mount_util::bounded_umount(&globalmount_str, true, 10).await;

                        if result {
                            debug!("[FORCE_UNSTAGE] Lazy unmount succeeded");
                            operations_performed
                                .push(format!("Lazy unmounted {}", globalmount.display()));
                            unmounted = true;
                        }
                    }

                    if !unmounted && !force {
                        let error_response = json!({
                            "success": false,
                            "error": format!("Failed to unmount {}", globalmount.display()),
                            "was_staged": was_staged,
                            "operations": operations_performed
                        });
                        return Ok(warp::reply::with_status(
                            warp::reply::json(&error_response),
                            StatusCode::INTERNAL_SERVER_ERROR,
                        ));
                    }
                }
            }
        }

        // Step 2: Delete ublk device if it exists
        let device_path = format!("/dev/ublkb{}", ublk_id);
        if std::path::Path::new(&device_path).exists() {
            debug!(device_path, "[FORCE_UNSTAGE] Found ublk device");
            was_staged = true;

            // Contract R3: even the force path never stops a device with
            // live openers — that is destroy-while-consumed, the incident
            // class itself. A refused stop leaves the disk for the
            // ghost-mount sweep to unmount first; the retry then passes.
            if let Some(reason) = Self::guard_ublk_stop(ublk_id).blocked() {
                warn!(ublk_id, reason = %reason,
                    "[FORCE_UNSTAGE] guarded_destroy blocked the ublk stop");
                let error_response = json!({ "success": false, "error": reason });
                return Ok(warp::reply::with_status(
                    warp::reply::json(&error_response),
                    StatusCode::CONFLICT,
                ));
            }

            // Stop the ublk device via SPDK
            let result = node_agent.disk_service.call_spdk_rpc(&json!({
                "method": crate::guarded_destroy::RPC_UBLK_STOP_DISK,
                "params": {
                    "ublk_id": ublk_id
                }
            })).await;

            match result {
                Ok(_) => {
                    debug!("[FORCE_UNSTAGE] ublk device stopped");
                    node_agent.expected_ublk.lock().await.remove(&ublk_id);
                    operations_performed.push(format!("Stopped ublk device {}", ublk_id));
                }
                Err(e) => {
                    warn!(error = %e, "[FORCE_UNSTAGE] Failed to stop ublk device");
                    if !force {
                        let error_response = json!({
                            "success": false,
                            "error": format!("Failed to stop ublk device: {}", e),
                            "was_staged": was_staged,
                            "operations": operations_performed
                        });
                        return Ok(warp::reply::with_status(warp::reply::json(&error_response), StatusCode::INTERNAL_SERVER_ERROR));
                    }
                }
            }
        }

        // Step 3: Disconnect from NVMe-oF if this was a remote volume
        let nqn = crate::identity::volume_nqn(volume_id);
        
        // Try to disconnect (best effort - may not be connected)
        let result = node_agent.disk_service.call_spdk_rpc(&json!({
            "method": crate::guarded_destroy::RPC_BDEV_NVME_DETACH_CONTROLLER,
            "params": {
                "name": nqn
            }
        })).await;
        
        match result {
            Ok(_) => {
                debug!(nqn, "[FORCE_UNSTAGE] Disconnected from NVMe-oF");
                operations_performed.push("Disconnected NVMe-oF".to_string());
            }
            Err(_) => {
                // Ignore - volume may not be remote
                debug!("[FORCE_UNSTAGE] No NVMe-oF connection to disconnect (volume may be local)");
            }
        }

        // Return success response
        let response = json!({
            "success": true,
            "was_staged": was_staged,
            "operations": operations_performed,
            "message": if was_staged {
                "Volume was staged and has been unstaged"
            } else {
                "Volume was not staged - no action needed"
            }
        });

        debug!(volume_id, was_staged, "[FORCE_UNSTAGE] Completed");
        Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::OK))
    }

    /// Handle POST /api/volumes/check_health - Check volume health status
    /// Returns detailed health information about a volume's backing storage
    async fn handle_check_volume_health(
        request: serde_json::Value,
        node_agent: Arc<NodeAgent>
    ) -> Result<impl Reply, Rejection> {
        let lvol_uuid = match request["lvol_uuid"].as_str() {
            Some(uuid) => uuid,
            None => {
                let error_response = json!({
                    "success": false,
                    "error": "Missing lvol_uuid in request"
                });
                return Ok(warp::reply::with_status(warp::reply::json(&error_response), StatusCode::BAD_REQUEST));
            }
        };

        debug!(lvol_uuid, "[HTTP_API] Checking health for lvol");

        match node_agent.disk_service.get_lvol_health(lvol_uuid).await {
            Ok(health_status) => {
                let response = json!({
                    "success": true,
                    "exists": health_status.exists,
                    "healthy": health_status.healthy,
                    "message": health_status.message,
                    "lvs_healthy": health_status.lvs_healthy,
                    "disk_healthy": health_status.disk_healthy
                });

                debug!(exists = health_status.exists, healthy = health_status.healthy, "[HTTP_API] Health check result");

                Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::OK))
            }
            Err(e) => {
                // SPDK query failed entirely - node agent unreachable or SPDK down
                error!(error = %e, "[HTTP_API] Health check failed");
                let error_response = json!({
                    "success": false,
                    "exists": false,
                    "healthy": false,
                    "message": format!("Health check failed: {}", e),
                    "error": e.to_string()
                });
                Ok(warp::reply::with_status(warp::reply::json(&error_response), StatusCode::INTERNAL_SERVER_ERROR))
            }
        }
    }

    /// Handle POST /api/volumes/check_exists - Lightweight check if lvol exists
    /// Used for graceful deletion when backing storage may be missing
    async fn handle_check_volume_exists(
        request: serde_json::Value,
        node_agent: Arc<NodeAgent>
    ) -> Result<impl Reply, Rejection> {
        let lvol_uuid = match request["lvol_uuid"].as_str() {
            Some(uuid) => uuid,
            None => {
                let error_response = json!({
                    "success": false,
                    "error": "Missing lvol_uuid in request"
                });
                return Ok(warp::reply::with_status(warp::reply::json(&error_response), StatusCode::BAD_REQUEST));
            }
        };

        debug!(lvol_uuid, "[HTTP_API] Checking existence for lvol");

        match node_agent.disk_service.check_lvol_exists(lvol_uuid).await {
            Ok(exists) => {
                let response = json!({
                    "success": true,
                    "exists": exists,
                    "lvol_uuid": lvol_uuid
                });

                debug!(lvol_uuid, exists, "[HTTP_API] Lvol existence check");

                Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::OK))
            }
            Err(e) => {
                // SPDK query failed - this is different from "lvol doesn't exist"
                // Return exists: false but also indicate the error
                warn!(error = %e, "[HTTP_API] Existence check failed (treating as not exists)");
                let response = json!({
                    "success": true,  // Operation succeeded (we got an answer)
                    "exists": false,  // Treat unreachable as "storage gone"
                    "lvol_uuid": lvol_uuid,
                    "warning": format!("Could not verify - assuming storage unavailable: {}", e)
                });
                Ok(warp::reply::with_status(warp::reply::json(&response), StatusCode::OK))
            }
        }
    }

    // ==================== REPLICA RECONCILIATION ====================
    // These functions handle node recovery by setting up NVMe-oF targets
    // for local replicas so remote RAID members can reconnect.

    /// Reconcile replica targets on node startup
    /// Queries PVs with labels matching this node's UID and sets up NVMe-oF targets
    /// for any local replicas, enabling RAID bdevs on other nodes to reconnect.
    /// #1: seed the exported-NQN registry from SPDK's current flint volume
    /// subsystems at startup, so the loss-detector protects exports this
    /// node is already serving (created by a PREVIOUS node-agent process —
    /// e.g. after a driver update / node-DS roll), not only ones this
    /// process staged. Best-effort: on any RPC failure the registry stays as
    /// is and the 60s PV-based reconcile remains the backstop.
    async fn seed_exported_nqns_from_spdk(&self) {
        const FLINT_VOLUME_NQN_PREFIX: &str = "nqn.2024-11.com.flint:volume:";
        let resp = match self
            .disk_service
            .call_spdk_rpc(&serde_json::json!({ "method": "nvmf_get_subsystems" }))
            .await
        {
            Ok(r) => r,
            Err(e) => {
                debug!(error = %e, "[NVME-RECOVERY #1] seed: nvmf_get_subsystems failed (backstop reconcile still runs)");
                return;
            }
        };
        let subs = resp.get("result").and_then(|r| r.as_array()).cloned().unwrap_or_default();
        let mut seeded = 0usize;
        let mut reg = self.exported_targets.lock().await;
        let (local_ip, _) = Self::local_export_endpoint();
        for s in &subs {
            let Some(nqn) = s.get("nqn").and_then(|n| n.as_str()) else { continue };
            if !nqn.starts_with(FLINT_VOLUME_NQN_PREFIX) {
                continue;
            }
            // F49: the registry's domain is kernel-facing LOOPBACK exports
            // only. Replica-family exports are pass-owned (see the note in
            // setup_nvmeof_target_for_replica); adopting one here turns the
            // 10s detector into a resurrection loop against NodeStage's
            // local-claim cleanup (drop_stale_local_exports), wedging RWX
            // assembly at EPERM forever. The listener check keeps out the
            // OTHER pass-owned family with the same hazard shape:
            // storage-side exports for cross-node consumers listen on the
            // node IP, and the detector would re-create them with stable-ns
            // loopback semantics that are wrong for them (rehydrate-pass
            // note at the storage_node branch).
            if crate::identity::is_replica_export_nqn(nqn) {
                continue;
            }
            // Reconstruct the re-export params from the live subsystem.
            let bdev_name = s
                .get("namespaces")
                .and_then(|n| n.as_array())
                .and_then(|nss| nss.first())
                .and_then(|ns| ns.get("bdev_name"))
                .and_then(|b| b.as_str());
            let listener = s
                .get("listen_addresses")
                .and_then(|l| l.as_array())
                .and_then(|ls| ls.first());
            // Listener may be flat or nested under "address" (SPDK version).
            let addr = listener.map(|l| l.get("address").unwrap_or(l));
            let traddr = addr.and_then(|a| a.get("traddr")).and_then(|t| t.as_str());
            let trsvcid = addr
                .and_then(|a| a.get("trsvcid"))
                .and_then(|t| t.as_str())
                .and_then(|t| t.parse::<u16>().ok());
            if let (Some(bdev_name), Some(traddr), Some(trsvcid)) = (bdev_name, traddr, trsvcid) {
                if traddr != local_ip {
                    continue; // non-loopback listener: pass-owned, never registry
                }
                reg.insert(
                    nqn.to_string(),
                    TargetExport {
                        bdev_name: bdev_name.to_string(),
                        target_ip: traddr.to_string(),
                        target_port: trsvcid,
                    },
                );
                seeded += 1;
            }
        }
        if seeded > 0 {
            info!(count = seeded, "[NVME-RECOVERY #1] seeded export registry from live SPDK subsystems");
        }
    }

    /// Stage-time kernel-facing endpoint (mirrors the driver's
    /// create_nvmeof_block_device): loopback unless NVMEOF_LOCAL_TARGET_IP
    /// overrides, port from NVMEOF_TARGET_PORT.
    fn local_export_endpoint() -> (String, u16) {
        let ip = std::env::var("NVMEOF_LOCAL_TARGET_IP").unwrap_or_else(|_| "127.0.0.1".to_string());
        let port = std::env::var("NVMEOF_TARGET_PORT")
            .ok()
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(4420);
        (ip, port)
    }

    /// Kernel-facing block exposure backend. MUST mirror
    /// `create_block_device`'s dispatch rule: anything except "nvmeof"
    /// selects ublk.
    fn backend_is_ublk_value(val: Option<&str>) -> bool {
        val != Some("nvmeof")
    }

    fn ublk_backend() -> bool {
        Self::backend_is_ublk_value(std::env::var("BLOCK_DEVICE_BACKEND").ok().as_deref())
    }

    /// Parse an `ublk_get_disks` result array into ublk id → bdev name.
    /// Accepts both the RPC's `id` field and the config-dump `ublk_id`
    /// spelling.
    fn parse_ublk_disks(result: Option<&serde_json::Value>) -> std::collections::HashMap<u32, String> {
        result
            .and_then(|r| r.as_array())
            .map(|disks| {
                disks
                    .iter()
                    .filter_map(|d| {
                        let id = d
                            .get("id")
                            .or_else(|| d.get("ublk_id"))
                            .and_then(|i| i.as_u64())? as u32;
                        let bdev = d.get("bdev_name").and_then(|b| b.as_str())?;
                        Some((id, bdev.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// One live snapshot of SPDK's ublk disks. `None` when the RPC itself
    /// fails (no ublk support, or no ublk target yet) — callers treat that
    /// as "state unknown", not "no disks".
    async fn snapshot_ublk_disks(&self) -> Option<std::collections::HashMap<u32, String>> {
        self.disk_service
            .call_spdk_rpc(&json!({ "method": "ublk_get_disks" }))
            .await
            .ok()
            .map(|resp| Self::parse_ublk_disks(resp.get("result")))
    }

    /// Idempotent `ublk_create_target` — required once per spdk-tgt
    /// process before any disk can be started or recovered. Startup does
    /// this too, but a tgt that restarted UNDER a live agent needs it
    /// re-issued from the reconcile paths.
    async fn ensure_ublk_target(&self) {
        match self
            .disk_service
            .call_spdk_rpc(&json!({ "method": "ublk_create_target", "params": {} }))
            .await
        {
            Ok(_) => {}
            Err(e) => {
                let msg = e.to_string();
                if !msg.contains("already exists") && !msg.contains("File exists") {
                    debug!(error = %msg, "[UBLK] ublk_create_target failed (will retry on next pass)");
                }
            }
        }
    }

    /// ublk id for a staged volume: the stage-time PV annotation is the
    /// authority (`chert.us/ublk-id`, written by store_block_device_info);
    /// the stable volume-id hash is the fallback for PVs staged before the
    /// annotation existed or whose patch was lost.
    fn resolve_ublk_id(&self, pv: &PersistentVolume, volume_handle: &str) -> u32 {
        pv.metadata
            .annotations
            .as_ref()
            .and_then(|a| a.get("chert.us/ublk-id"))
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or_else(|| {
                self.driver
                    .generate_ublk_id(crate::identity::storage_id_of_handle(volume_handle))
            })
    }

    /// Converge one ublk disk toward "served by this spdk-tgt". Recovery
    /// first: with UBLK_F_USER_RECOVERY (kernel 6.18+, SPDK v26.05) the
    /// kernel device survives an spdk-tgt death in quiesced state — the
    /// filesystem mounted on it lives — and `ublk_recover_disk` re-binds
    /// it without a consumer bounce. A fresh `ublk_start_disk` is the
    /// fallback when no kernel device exists. Registers the disk in
    /// `expected_ublk` on success so the fast loss-detector owns it.
    /// Returns true when a mutation (recover or start) happened.
    /// F37: ids OTHER than `ublk_id` currently serving `bdev_name`. A
    /// same-node fast recreate racing the previous consumer's NodeUnstage
    /// leaves the old ublk id parked on the very bdev the new stage is
    /// about to serve (drill 3.2, 2026-07-21). One bdev never legitimately
    /// backs two ublk devices, so a same-bdev stranger is always residue —
    /// and NO reaper owns it (the rehydrate pass skips ids whose bdev is
    /// desired, and raid bdevs are non-attributable there). Sorted for a
    /// deterministic reap order.
    fn ublk_same_bdev_strangers(
        ublk_id: u32,
        bdev_name: &str,
        live: &std::collections::HashMap<u32, String>,
    ) -> Vec<u32> {
        let mut strangers: Vec<u32> = live
            .iter()
            .filter(|(id, bdev)| **id != ublk_id && bdev.as_str() == bdev_name)
            .map(|(id, _)| *id)
            .collect();
        strangers.sort_unstable();
        strangers
    }

    /// F37 safety probe: a stranger may be stopped ONLY when nothing holds
    /// it open. Absence from /proc/mounts is NOT sufficient — a lazy
    /// `umount -l` (the F29 replay's own move) leaves an invisible mounted
    /// fs holding the device, and ublk_stop_disk under it EIOs the live
    /// consumer. O_EXCL open is the same probe mkfs uses: the kernel
    /// refuses (EBUSY) while any filesystem or exclusive holder has the
    /// device; /sys holders covers dm stacking on top.
    fn ublk_opener_state(ublk_id: u32) -> UblkOpenerState {
        let dev = format!("/dev/ublkb{}", ublk_id);
        if !std::path::Path::new(&dev).exists() {
            // No kernel node: nothing can hold it open. SPDK-side state
            // still wants the stop, so this reads as free, not absent.
            return UblkOpenerState::Free;
        }
        if let Ok(mut holders) =
            std::fs::read_dir(format!("/sys/block/ublkb{}/holders", ublk_id))
        {
            if holders.next().is_some() {
                return UblkOpenerState::Busy;
            }
        }
        use std::os::unix::fs::OpenOptionsExt;
        match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_EXCL)
            .open(&dev)
        {
            Ok(_) => UblkOpenerState::Free,
            Err(e) if e.raw_os_error() == Some(libc::EBUSY) => UblkOpenerState::Busy,
            Err(e) => {
                warn!(ublk_id, error = %e,
                    "[UBLK] F37: opener probe inconclusive — treating as busy (never reap blind)");
                UblkOpenerState::Unknown
            }
        }
    }

    async fn ensure_ublk_disk(
        &self,
        ublk_id: u32,
        bdev_name: &str,
        live: Option<&std::collections::HashMap<u32, String>>,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        // ── F37: same-bdev stranger reap ─────────────────────────────────
        // Runs on every ensure (fresh stage, rehydrate, detector) so the
        // residue clears no matter which path finds it first. Racing the
        // in-flight NodeUnstage's own stop is expected — both sides
        // tolerate "No such device". A stranger that still has openers
        // means the unstage's umount has not landed (or a lazy-unmounted
        // consumer lives on): never stop it — refuse the fresh start and
        // let the next tick retry, or, if our own id already serves, log
        // for the runbook and leave both alone.
        if let Some(l) = live {
            for sid in Self::ublk_same_bdev_strangers(ublk_id, bdev_name, l) {
                match Self::ublk_opener_state(sid) {
                    UblkOpenerState::Free => {
                        warn!(ublk_id, stranger = sid, bdev = %bdev_name,
                            "[UBLK] F37: reaping same-bdev stranger id (unmounted dup from a raced unstage)");
                        match self
                            .disk_service
                            .call_spdk_rpc(&json!({
                                "method": crate::guarded_destroy::RPC_UBLK_STOP_DISK,
                                "params": { "ublk_id": sid }
                            }))
                            .await
                        {
                            Ok(_) => {}
                            Err(e) if e.to_string().contains("No such device") => {
                                debug!(stranger = sid,
                                    "[UBLK] F37: stranger already gone (unstage won the race)");
                            }
                            Err(e) => {
                                // No worse than the pre-F37 leak: keep the
                                // stage available, keep the dup loudly
                                // visible.
                                warn!(stranger = sid, bdev = %bdev_name, error = %e,
                                    "[UBLK] F37: stranger reap failed — duplicate id persists (manual: ublk_stop_disk)");
                            }
                        }
                        self.expected_ublk.lock().await.remove(&sid);
                    }
                    UblkOpenerState::Busy | UblkOpenerState::Unknown => {
                        let own_live = l.get(&ublk_id).map(|b| b == bdev_name).unwrap_or(false);
                        if own_live {
                            warn!(ublk_id, stranger = sid, bdev = %bdev_name,
                                "[UBLK] F37: same-bdev stranger still has openers while our id serves — \
                                 NOT reaping (split consumer; manual: ublk_stop_disk on the non-serving id)");
                        } else {
                            return Err(format!(
                                "F37: ublk id {} still holds {} with open consumers (unstage in \
                                 flight?) — refusing to start duplicate id {}; retrying next tick",
                                sid, bdev_name, ublk_id
                            )
                            .into());
                        }
                    }
                }
            }
        }

        if let Some(live_bdev) = live.and_then(|l| l.get(&ublk_id)) {
            if live_bdev == bdev_name {
                // Already served — just make sure the detector owns it.
                self.expected_ublk
                    .lock()
                    .await
                    .insert(ublk_id, bdev_name.to_string());
                return Ok(false);
            }
            // Same id serving a different bdev: a 20-bit hash collision or
            // foreign disk. Never stomp it.
            return Err(format!(
                "ublk id {} already serves bdev {} (wanted {}) — refusing to replace",
                ublk_id, live_bdev, bdev_name
            )
            .into());
        }

        self.ensure_ublk_target().await;

        let device_exists = std::path::Path::new(&format!("/dev/ublkb{}", ublk_id)).exists();
        let mut recover_err: Option<String> = None;
        if device_exists {
            match self
                .disk_service
                .call_spdk_rpc(&json!({
                    "method": "ublk_recover_disk",
                    "params": { "bdev_name": bdev_name, "ublk_id": ublk_id }
                }))
                .await
            {
                Ok(_) => {
                    warn!(ublk_id, bdev = %bdev_name,
                        "[UBLK] recovered quiesced kernel device (mount preserved)");
                    self.expected_ublk
                        .lock()
                        .await
                        .insert(ublk_id, bdev_name.to_string());
                    return Ok(true);
                }
                Err(e) => {
                    // Not recoverable (old kernel without USER_RECOVERY, or
                    // a stale node) — fall through to a fresh start, which
                    // the kernel rejects while the old device lingers; the
                    // error surfaces to the caller for the next tick. The
                    // recover error rides along in the start error so the
                    // DEAD-device classifier can see both.
                    debug!(ublk_id, error = %e, "[UBLK] recover failed — trying fresh start");
                    recover_err = Some(e.to_string());
                }
            }
        }

        // The kernel EINVALs ADD_DEV when nr_hw_queues exceeds the CPU
        // count (found live on runv: chart numQueues=8 vs 4 vCPUs), so
        // clamp the tuning knob to the host.
        let host_cpus = std::thread::available_parallelism()
            .map(|n| n.get() as u32)
            .unwrap_or(1);
        let num_queues = std::env::var("UBLK_NUM_QUEUES")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(4)
            .clamp(1, host_cpus);
        let queue_depth = std::env::var("UBLK_QUEUE_DEPTH")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(256);
        self.disk_service
            .call_spdk_rpc(&json!({
                "method": "ublk_start_disk",
                "params": {
                    "bdev_name": bdev_name,
                    "ublk_id": ublk_id,
                    "num_queues": num_queues,
                    "queue_depth": queue_depth
                }
            }))
            .await
            .map_err(|e| match &recover_err {
                Some(rec) => format!(
                    "ublk_start_disk {} ({}): {} [recover: {}]",
                    ublk_id, bdev_name, e, rec
                ),
                None => format!("ublk_start_disk {} ({}): {}", ublk_id, bdev_name, e),
            })?;
        warn!(ublk_id, bdev = %bdev_name, "[UBLK] started ublk disk");
        self.expected_ublk
            .lock()
            .await
            .insert(ublk_id, bdev_name.to_string());
        Ok(true)
    }

    /// Smallest usable ublk id. The kernel bounds ADD_DEV ids to
    /// `ublks_max` (default 64; SPDK sizes its control ring from the same
    /// sysfs knob), so the legacy 20-bit volume-id hash is unusable as an
    /// id — the kernel EINVALs it. Skips ids SPDK serves, ids this agent
    /// has promised (registry), and ids with a lingering kernel device
    /// node (a quiesced stranger from a previous life must not be
    /// adopted by an unrelated volume).
    async fn alloc_ublk_id(
        &self,
        live: Option<&std::collections::HashMap<u32, String>>,
    ) -> Option<u32> {
        let max = std::fs::read_to_string("/sys/module/ublk_drv/parameters/ublks_max")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .filter(|v| *v > 0)
            .unwrap_or(64);
        let reserved = self.expected_ublk.lock().await;
        (0..max).find(|id| {
            live.map_or(true, |l| !l.contains_key(id))
                && !reserved.contains_key(id)
                && !std::path::Path::new(&format!("/dev/ublkb{}", id)).exists()
        })
    }

    /// DEAD-device classifier (found live on runy2, 2026-07-21): a
    /// kernel ublk device whose daemon was SIGKILLed under a wedged
    /// containerd lands DEAD rather than quiesced — `ublk_recover_disk`
    /// answers ENODEV (nothing to recover) and `ublk_start_disk` on the
    /// same id ALSO answers ENODEV (the corpse still occupies the id).
    /// SPDK's RPC surface can never converge from here; classification
    /// hands the id to the `ublk_ctrl::del_dev` escape hatch (uring_cmd
    /// UBLK_U_CMD_DEL_DEV on /dev/ublk-control), which frees it for a
    /// fresh start next tick. The classification must stay precise:
    /// DEL_DEV on a live device would rip a mounted filesystem apart.
    /// Matches the combined error shape ensure_ublk_disk produces:
    /// "ublk_start_disk …: … No such device [recover: … No such device]".
    /// Two shapes are "dead", both needing the DEL_DEV escape:
    ///   1. recover AND start both ENODEV (No such device ×2) — the
    ///      original runy2 corpse.
    ///   2. recover answers EPERM ("Operation not permitted") while start
    ///      ENODEVs — the variant seen on runz after an in-flight-roll
    ///      force delete: the kernel device is in a state that rejects
    ///      re-attach outright. Either way SPDK can never converge and
    ///      the id must be reclaimed.
    fn is_dead_ublk_device_error(err: &str) -> bool {
        if !err.contains("[recover: ") {
            return false;
        }
        let double_enodev = err.matches("No such device").count() >= 2;
        let eperm_recover = err.contains("[recover: ")
            && err.contains("Operation not permitted")
            && err.contains("No such device");
        double_enodev || eperm_recover
    }

    /// Which ublk id should a delete request stop? A caller-supplied
    /// `bdev_name` beats the caller-supplied id: ids are agent-allocated
    /// (kernel-bounded to ublks_max), so an id a caller derived from an
    /// annotation — or worse, the legacy volume-id hash (F32) — may not
    /// be the serving id. With a live snapshot the bdev match is
    /// authoritative: `Some(id)` when a disk serves the bdev, `None` when
    /// nothing does (nothing to stop — never fall back to stopping an id
    /// that may belong to an unrelated volume). Without a snapshot (RPC
    /// failed), fall back to the requested id, best effort.
    fn resolve_ublk_delete_id(
        requested_id: Option<u32>,
        bdev_name: Option<&str>,
        live: Option<&std::collections::HashMap<u32, String>>,
    ) -> Option<u32> {
        match (bdev_name, live) {
            (Some(bdev), Some(l)) => {
                l.iter().find(|(_, b)| b.as_str() == bdev).map(|(id, _)| *id)
            }
            (Some(_), None) => requested_id,
            (None, _) => requested_id,
        }
    }

    /// Backfill the PV's `chert.us/ublk-id` annotation with the ACTUAL
    /// serving id. Volumes staged before the F32 fix (or whose stage-time
    /// patch was lost) have no annotation, so an abrupt restart re-minted
    /// the device under the hash fallback instead of recovering the real
    /// id in place. Runs from the rehydrate walk (startup + every monitor
    /// tick); no-op when the annotation already matches. Fire-and-forget:
    /// a failed patch retries on the next pass.
    async fn persist_ublk_annotation(&self, pv: &PersistentVolume, handle: &str, ublk_id: u32) {
        let want = ublk_id.to_string();
        let current = pv
            .metadata
            .annotations
            .as_ref()
            .and_then(|a| a.get("chert.us/ublk-id"))
            .map(String::as_str);
        if current == Some(want.as_str()) {
            return;
        }
        let info = crate::driver::BlockDeviceInfo {
            device_path: format!("/dev/ublkb{}", ublk_id),
            backend_type: crate::driver::BlockDeviceBackend::Ublk,
            cleanup_data: crate::driver::CleanupData::Ublk { ublk_id },
        };
        match self.driver.store_block_device_info(handle, &info).await {
            Ok(()) => info!(ublk_id, volume = %handle,
                "[REHYDRATE] backfilled ublk-id annotation (was {:?})", current),
            Err(e) => debug!(ublk_id, volume = %handle, error = %e,
                "[REHYDRATE] ublk-id annotation backfill failed (next pass retries)"),
        }
    }

    /// This node's leg address (leg_fabric). With no FLINT_LEG_INTERFACE it
    /// is the node's InternalIP, as before. With one, it is read from the
    /// interface here and now: the node agent runs in the node's network
    /// namespace, so it is the one process that can read it.
    async fn own_leg_ip(&self) -> Result<String, String> {
        match crate::leg_fabric::leg_interface()? {
            None => self.driver.get_node_ip(&self.node_name).await.map_err(|e| e.to_string()),
            Some(iface) => crate::leg_fabric::local_ipv4_of(&iface).map(|a| a.to_string()),
        }
    }

    /// Whether `sub` (an `nvmf_get_subsystems` entry) already serves the
    /// desired export: a namespace (optionally backed by `want_bdev`), a
    /// listener of `want_trtype` on `want_traddr`, and — when a host is
    /// required — that host admitted. Used by rehydration to make the common
    /// nothing-to-do pass free of mutation RPCs.
    fn export_satisfied(
        sub: Option<&serde_json::Value>,
        want_bdev: Option<&str>,
        want_trtype: &str,
        want_traddr: &str,
        want_host: Option<&str>,
    ) -> bool {
        let Some(sub) = sub else { return false };
        let ns_ok = sub
            .get("namespaces")
            .and_then(|n| n.as_array())
            .map(|nss| {
                !nss.is_empty()
                    && want_bdev
                        .map(|b| {
                            nss.iter().any(|ns| {
                                ns.get("bdev_name").and_then(|v| v.as_str()) == Some(b)
                                    || ns.get("uuid").and_then(|v| v.as_str()) == Some(b)
                            })
                        })
                        .unwrap_or(true)
            })
            .unwrap_or(false);
        let listener_ok = sub
            .get("listen_addresses")
            .and_then(|l| l.as_array())
            .map(|ls| {
                ls.iter().any(|l| {
                    let addr = l.get("address").unwrap_or(l);
                    // A leg that moved to RDMA is not served by the TCP
                    // listener on the same address it had before.
                    addr.get("traddr").and_then(|t| t.as_str()) == Some(want_traddr)
                        && addr
                            .get("trtype")
                            .and_then(|t| t.as_str())
                            .is_some_and(|t| t.eq_ignore_ascii_case(want_trtype))
                })
            })
            .unwrap_or(false);
        let host_ok = match want_host {
            None => true,
            Some(h) => {
                sub.get("hosts")
                    .and_then(|hs| hs.as_array())
                    .map(|hs| hs.iter().any(|e| e.get("nqn").and_then(|n| n.as_str()) == Some(h)))
                    .unwrap_or(false)
                    || sub
                        .get("allow_any_host")
                        .and_then(|a| a.as_bool())
                        .unwrap_or(false)
            }
        };
        ns_ok && listener_ok && host_ok
    }

    /// F8 (attach/detach campaign): rebuild this node's exports from
    /// PERSISTENT ground truth — PVs + VolumeAttachments — not just live
    /// SPDK state. `seed_exported_nqns_from_spdk` can only adopt exports
    /// that still exist in the target; after a csi-node POD restart
    /// (agent + spdk-tgt die together, e.g. a DaemonSet roll) the target
    /// comes back BARE and the registry starts empty, so the loss-detector
    /// protects nothing and every staged volume hangs in reconnect forever
    /// (drills 1.9b/1.15). The durable truth outlives the pod: an attached
    /// VolumeAttachment plus the PV's volumeAttributes say exactly which
    /// exports this node must serve. Convergent and idempotent; runs at
    /// startup and from the 60s monitor loop.
    ///
    /// The VA says which node CONSUMES a volume, not that the volume is
    /// staged there now: it stays attached through NodeUnstage, until the
    /// attach/detach controller runs ControllerUnpublish after the unstage
    /// returns. A pass that rebuilt the consumer side on the VA alone
    /// raced the unstage it overlapped and rebuilt the chain the unstage
    /// had just torn down — for a remote volume an SPDK initiator still
    /// connected to the storage node's export, whose live controller made
    /// guarded_destroy refuse the volume's delete for good (the PV stayed
    /// Released; kind 2026-12-11, the volume rwo-pvc-migration hands from
    /// one node to another). Consumer-side rebuilds therefore pass
    /// [`Self::consumer_rebuild_gate`]: the volume's lock, free now, and a
    /// live stage of it here. Multi-replica exports are
    /// owned by reconcile_replica_targets; RWX PVs by the NFS liveness
    /// reconciler (their block export belongs to the synthetic backing PV,
    /// which this pass handles like any other single-replica PV).
    async fn rehydrate_exports_from_ground_truth(
        &self,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use k8s_openapi::api::storage::v1::VolumeAttachment;

        // VA ground truth: PV name → consumer node, attached only.
        let vas: Api<VolumeAttachment> = Api::all(self.driver.kube_client.clone());
        let va_map: std::collections::HashMap<String, String> = vas
            .list(&ListParams::default())
            .await?
            .items
            .into_iter()
            .filter_map(|va| {
                let attached = va.status.as_ref().map(|s| s.attached).unwrap_or(false);
                let pv = va.spec.source.persistent_volume_name.clone()?;
                attached.then(|| (pv, va.spec.node_name))
            })
            .collect();
        if va_map.is_empty() {
            return Ok(());
        }

        // One snapshot of live subsystems for all satisfied-checks.
        let subsystems: std::collections::HashMap<String, serde_json::Value> = self
            .disk_service
            .call_spdk_rpc(&serde_json::json!({ "method": "nvmf_get_subsystems" }))
            .await?
            .get("result")
            .and_then(|r| r.as_array())
            .map(|subs| {
                subs.iter()
                    .filter_map(|s| {
                        s.get("nqn")
                            .and_then(|n| n.as_str())
                            .map(|n| (n.to_string(), s.clone()))
                    })
                    .collect()
            })
            .unwrap_or_default();

        let (local_ip, local_port) = Self::local_export_endpoint();
        let own_host = crate::nvmeof_export::flint_host_nqn(&self.node_name);
        let fencing = crate::nvmeof_export::fencing_enabled();
        let mut node_ip: Option<String> = None; // lazy; only cross-node exports need it
        // ublk backend: one live-disk snapshot for the satisfied-checks
        // (analog of the subsystems snapshot above). None ⇒ the RPC failed
        // (fresh tgt without a ublk target object) ⇒ state unknown, every
        // disk goes through ensure_ublk_disk.
        let is_ublk = Self::ublk_backend();
        let ublk_disks = if is_ublk { self.snapshot_ublk_disks().await } else { None };

        let pvs: Api<PersistentVolume> = Api::all(self.driver.kube_client.clone());
        let mut rebuilt = 0usize;
        // ublk reaper bookkeeping: which live disks SHOULD exist on this
        // node (desired), and which bdev names are attributable to flint
        // single-replica volumes at all (lvol uuid → pv). A disk that is
        // attributable but not desired is a leak — e.g. the local disk a
        // stale VA made us rebuild after the consumer moved away — and
        // the fast detector would otherwise resurrect it forever.
        let mut desired_ublk: std::collections::HashSet<String> = Default::default();
        let mut attributable_lvols: std::collections::HashSet<String> = Default::default();
        let pv_items = pvs.list(&ListParams::default()).await?.items;
        let nfs_backed: std::collections::HashSet<String> = pv_items
            .iter()
            .filter_map(crate::replica_sync::nfs_backing_parent)
            .collect();
        for pv in pv_items {
            let Some(pv_name) = pv.metadata.name.clone() else { continue };
            let Some(csi) = pv.spec.as_ref().and_then(|s| s.csi.as_ref()) else { continue };
            if csi.driver != "disk.csi.chert.us" {
                continue;
            }
            // NFS-served PVs (RWX and ROX) are NFS-mounted; their block
            // export belongs to the synthetic backing PV's own PV/VA pair.
            // Their own VAs are NFS CLIENTS: taking one for a block consumer
            // fences the export to a reader's node and removes the NFS
            // server's own host — the ROX cut of 2026-12-08, when this
            // skipped RWX only. A backing PV is the second signal.
            match crate::replica_sync::nfs_served_by(&pv, &nfs_backed) {
                Some(crate::replica_sync::NfsServedBy::AccessModes) => continue,
                Some(crate::replica_sync::NfsServedBy::BackingPv) => {
                    warn!(volume_id = %pv_name,
                          "[REHYDRATE] PV has an NFS backing PV but its access modes read as block — \
                           treating it as NFS-served (its VAs are NFS clients); its export is the backing PV's");
                    continue;
                }
                None => {}
            }
            let Some(attrs) = csi.volume_attributes.as_ref() else { continue };
            // Replica volumes: export ownership lives with
            // reconcile_replica_targets (alias NQNs, raid semantics).
            let replica_count = attrs
                .get("disk.chert.us/replica-count")
                .and_then(|c| c.parse::<u32>().ok())
                .unwrap_or(1);
            if replica_count > 1 {
                // …but the CONSUMER-side ublk chain (raid → ublk disk) is
                // seeded here, or an agent restart forgets it entirely
                // (2u/2.2b: csi-node pod delete on the RAID host left the
                // volume dead until the 60s monitor's 3-strike repair,
                // ~3.4min; seeded, the detector's repair path takes it in
                // seconds). Serving disks backfill by raid-bdev match;
                // missing ones seed the expected pair for rebuild.
                // F62a: seed the COLLAPSE detector too, on the same
                // predicate and for the same reason. The neighbouring seed
                // above dates from 2u/2.2b — "csi-node pod delete on the
                // RAID host left the volume dead" — and it fixed the ublk
                // half of that while `data_path_raid_seen` was left a fresh
                // empty HashSet. That set is the ONLY thing standing between
                // a vanished raid and CollapseEvent::Lost (cutover.rs
                // raid_collapse_verdict wants `previously_seen`), so a raid
                // destroyed BY the restart can never be reported by the
                // process that comes back: the guard is disabled exactly
                // when the hazard fires. Found live on runao 2026-07-30 —
                // the raid gone on both nodes, 9 lvol bdevs alive, the sync
                // record still reading 2/2 in_sync, and nothing self-healing
                // for the >5 minutes we watched.
                //
                // Seeding is what makes the escalation ladder reachable at
                // all: strike → flag → the controller's data-path arm →
                // BounceNfsPod → NodeStage → a rebuilt raid. Note the ublk
                // seed alone CANNOT recover this case, which is why runao
                // stayed down: it maps an id to a raid bdev that no longer
                // exists, and no code re-creates the raid.
                //
                // Ground truth, deliberately NOT live SPDK. Seeding from the
                // raid list would read empty in precisely the situation that
                // matters and be a no-op exactly when needed — the same
                // lesson F8 already learned for exports ("a pod-level
                // restart leaves BOTH the registry and the target empty").
                // The VA-attached-to-me predicate is the one this function
                // already trusts for detector state one line below.
                if va_map.get(&pv_name) == Some(&self.node_name) {
                    if self.data_path_raid_seen.lock().await.insert(pv_name.clone()) {
                        debug!(volume_id = %pv_name,
                               "[REHYDRATE] seeded raid-collapse detector (a raid is owed on this node)");
                    }
                }
                if is_ublk {
                    if va_map.get(&pv_name) == Some(&self.node_name) {
                        let raid_bdev = crate::identity::raid_name(&crate::identity::StagedHandle::new(csi.volume_handle.clone()));
                        if let Some((id, bdev)) = ublk_disks
                            .as_ref()
                            .and_then(|l| l.iter().find(|(_, b)| b.as_str() == raid_bdev.as_str()))
                        {
                            self.expected_ublk.lock().await.insert(*id, bdev.clone());
                            self.persist_ublk_annotation(&pv, &csi.volume_handle, *id).await;
                        } else {
                            let ublk_id = self.resolve_ublk_id(&pv, &csi.volume_handle);
                            warn!(ublk_id, volume_id = %pv_name,
                                  "[REHYDRATE] seeding r2 raid chain for the fast detector");
                            self.expected_ublk.lock().await.insert(ublk_id, raid_bdev);
                        }
                    }
                }
                continue;
            }
            let Some(storage_node) = attrs.get("disk.chert.us/node-name") else { continue };
            let Some(lvol_uuid) = attrs.get("disk.chert.us/lvol-uuid") else { continue };
            if is_ublk {
                attributable_lvols.insert(lvol_uuid.clone());
            }
            let Some(consumer) = va_map.get(&pv_name) else { continue };
            // The loopback family is INNER-minted at stage (the storage id,
            // F47), so an NFS backing handle `nfs-server-<id>` is served as
            // `…:volume:<id>`. Deriving the NQN from the handle itself made
            // this pass see the RWX backing export as missing forever and
            // try to add the lvol to a second subsystem every minute
            // ("already claimed", bench5 drill 3.2, 2026-10-22).
            let nqn = crate::identity::loopback_export_nqn(&csi.volume_handle);
            let sub = subsystems.get(&nqn);

            if storage_node == &self.node_name && consumer == &self.node_name {
                if is_ublk {
                    // ublk backend: the kernel consumes /dev/ublkb<id> on
                    // the lvol bdev directly — no loopback export exists.
                    // Ids are agent-allocated (kernel bounds them to
                    // ublks_max), so match live disks by BACKING BDEV; the
                    // PV annotation is the id's persistent record.
                    desired_ublk.insert(lvol_uuid.clone());
                    let Some(_rebuild_guard) = Self::consumer_rebuild_gate(&pv_name, &csi.volume_handle) else {
                        continue;
                    };
                    if let Some((id, bdev)) = ublk_disks
                        .as_ref()
                        .and_then(|l| l.iter().find(|(_, b)| b.as_str() == lvol_uuid.as_str()))
                    {
                        // Serving — backfill detector ownership (covers
                        // agent-only restarts, like the seed pass does for
                        // loopback exports) and the id annotation (heals
                        // pre-F32-fix stages so a later abrupt restart
                        // recovers this id instead of re-minting).
                        self.expected_ublk.lock().await.insert(*id, bdev.clone());
                        self.persist_ublk_annotation(&pv, &csi.volume_handle, *id).await;
                        continue;
                    }
                    let ublk_id = self.resolve_ublk_id(&pv, &csi.volume_handle);
                    let bdev = match self.verify_local_lvol(lvol_uuid).await {
                        Ok(b) => b,
                        Err(e) => {
                            warn!(volume_id = %pv_name, error = %e,
                                  "[REHYDRATE] lvol not loaded yet — seeding fast detector");
                            // Ride the 10s loop, not the 60s monitor:
                            // ensure_ublk_disk fails benignly until the
                            // lvol loads, then recovers/starts.
                            self.expected_ublk
                                .lock()
                                .await
                                .insert(ublk_id, lvol_uuid.clone());
                            continue;
                        }
                    };
                    match self.ensure_ublk_disk(ublk_id, &bdev, ublk_disks.as_ref()).await {
                        Ok(mutated) => {
                            if mutated {
                                warn!(ublk_id, volume_id = %pv_name,
                                      "[REHYDRATE] rebuilt local ublk disk from ground truth");
                                rebuilt += 1;
                            }
                            self.persist_ublk_annotation(&pv, &csi.volume_handle, ublk_id).await;
                        }
                        Err(e) => warn!(ublk_id, error = %e, "[REHYDRATE] ublk rebuild failed"),
                    }
                    continue;
                }
                // Loopback export consumed by the local kernel initiator.
                let Some(_rebuild_guard) = Self::consumer_rebuild_gate(&pv_name, &csi.volume_handle) else {
                    continue;
                };
                if Self::export_satisfied(sub, None, "tcp", &local_ip, fencing.then_some(&own_host)) {
                    // Healthy — just make sure the loss-detector owns it
                    // (covers agent-only restarts where seed already ran,
                    // and backfills registry entries lost mid-flight).
                    let mut reg = self.exported_targets.lock().await;
                    if !reg.contains_key(&nqn) {
                        if let Some(bdev) = sub
                            .and_then(|s| s.get("namespaces"))
                            .and_then(|n| n.as_array())
                            .and_then(|nss| nss.first())
                            .and_then(|ns| ns.get("bdev_name"))
                            .and_then(|b| b.as_str())
                        {
                            reg.insert(
                                nqn.clone(),
                                TargetExport {
                                    bdev_name: bdev.to_string(),
                                    target_ip: local_ip.clone(),
                                    target_port: local_port,
                                },
                            );
                        }
                    }
                    continue;
                }
                // The lvol must be back before we can export it — disk
                // auto-recovery reloads the lvstore at startup; converge on
                // a later tick if it hasn't landed yet.
                let bdev = match self.verify_local_lvol(lvol_uuid).await {
                    Ok(b) => b,
                    Err(e) => {
                        warn!(volume_id = %pv_name, error = %e,
                              "[REHYDRATE] lvol not loaded yet — retrying next tick");
                        continue;
                    }
                };
                match self.ensure_export_for(&nqn, &bdev, &local_ip, local_port).await {
                    Ok(()) => {
                        warn!(nqn = %nqn, "[REHYDRATE] rebuilt loopback export from ground truth");
                        rebuilt += 1;
                    }
                    Err(e) => warn!(nqn = %nqn, error = %e, "[REHYDRATE] loopback re-export failed"),
                }
            } else if storage_node == &self.node_name {
                // Storage-side export for a cross-node consumer — mirror
                // setup_nvmeof_target_on_node: listener on the node IP,
                // fenced to the consumer. NOT registry-tracked (the
                // loss-detector re-creates with kernel-facing loopback
                // semantics, wrong here); this pass owns it, like replica
                // exports.
                if node_ip.is_none() {
                    match self.own_leg_ip().await {
                        Ok(ip) => node_ip = Some(ip),
                        Err(e) => {
                            warn!(error = %e, "[REHYDRATE] leg address lookup failed");
                            continue;
                        }
                    }
                }
                let ip = node_ip.as_deref().unwrap();
                let consumer_host = crate::nvmeof_export::flint_host_nqn(consumer);
                if Self::export_satisfied(sub, None, &self.driver.nvmeof_transport, ip, fencing.then_some(&consumer_host)) {
                    continue;
                }
                let bdev = match self.verify_local_lvol(lvol_uuid).await {
                    Ok(b) => b,
                    Err(e) => {
                        warn!(volume_id = %pv_name, error = %e,
                              "[REHYDRATE] lvol not loaded yet — retrying next tick");
                        continue;
                    }
                };
                let allowed = vec![consumer_host];
                let spec = crate::nvmeof_export::ExportSpec {
                    nqn: &nqn,
                    bdev_name: &bdev,
                    bdev_aliases: &[],
                    trtype: &self.driver.nvmeof_transport,
                    traddr: ip,
                    trsvcid: self.driver.nvmeof_target_port,
                    allowed_hosts: fencing.then_some(allowed.as_slice()),
                    ns_identity: None,
                    ptpl_file: None,
                    cntlid_band: None,
                };
                match crate::nvmeof_export::ensure_export(&self.disk_service, &spec).await {
                    Ok(()) => {
                        warn!(nqn = %nqn, consumer = %consumer,
                              "[REHYDRATE] rebuilt storage-side export for cross-node consumer");
                        rebuilt += 1;
                    }
                    Err(e) => {
                        warn!(nqn = %nqn, error = %e, "[REHYDRATE] storage-side re-export failed")
                    }
                }
            } else if consumer == &self.node_name {
                if is_ublk {
                    // Hybrid path: NVMe-oF between nodes (SPDK initiator),
                    // ublk for the kernel-facing exposure. Chain-liveness =
                    // the nvme bdev exists (a dead remote attach drops it)
                    // AND the ublk disk is served.
                    let controller_name = crate::identity::initiator_controller_name(&nqn);
                    let expected_bdev = format!("{}n1", controller_name);
                    desired_ublk.insert(expected_bdev.clone());
                    let Some(_rebuild_guard) = Self::consumer_rebuild_gate(&pv_name, &csi.volume_handle) else {
                        continue;
                    };
                    let served = ublk_disks
                        .as_ref()
                        .and_then(|l| l.iter().find(|(_, b)| b.as_str() == expected_bdev))
                        .map(|(id, _)| *id);
                    if let Some(id) = served {
                        if self.bdev_exists(&expected_bdev).await {
                            self.expected_ublk.lock().await.insert(id, expected_bdev);
                            continue;
                        }
                    }
                    let ublk_id = self.resolve_ublk_id(&pv, &csi.volume_handle);
                    let outcome = match self.ensure_remote_attach(&nqn, storage_node).await {
                        Ok(bdev) => self.ensure_ublk_disk(ublk_id, &bdev, ublk_disks.as_ref()).await,
                        Err(e) => Err(e),
                    };
                    match outcome {
                        Ok(true) => {
                            warn!(nqn = %nqn, storage_node = %storage_node, ublk_id,
                                  "[REHYDRATE] rebuilt remote-consumer ublk chain from ground truth");
                            rebuilt += 1;
                        }
                        Ok(false) => {}
                        Err(e) => {
                            warn!(nqn = %nqn, error = %e,
                              "[REHYDRATE] remote ublk chain rebuild failed — seeding fast detector");
                            self.expected_remote.lock().await.insert(
                                expected_bdev.clone(),
                                (nqn.clone(), storage_node.clone()),
                            );
                            self.expected_ublk
                                .lock()
                                .await
                                .insert(ublk_id, expected_bdev.clone());
                        }
                    }
                    continue;
                }
                // Staged here, stored remotely: rebuild the SPDK initiator
                // chain (remote attach) + the loopback re-export the
                // surviving kernel session is reconnect-looping toward.
                // (A dead chain drops the nvme bdev, which drops the
                // namespace, so satisfied-ness tracks chain liveness.)
                if Self::export_satisfied(sub, None, "tcp", &local_ip, fencing.then_some(&own_host)) {
                    continue;
                }
                let Some(_rebuild_guard) = Self::consumer_rebuild_gate(&pv_name, &csi.volume_handle) else {
                    continue;
                };
                match self.rehydrate_remote_consumer_chain(&nqn, storage_node).await {
                    Ok(()) => {
                        warn!(nqn = %nqn, storage_node = %storage_node,
                              "[REHYDRATE] rebuilt remote-consumer chain from ground truth");
                        rebuilt += 1;
                    }
                    Err(e) => warn!(nqn = %nqn, storage_node = %storage_node, error = %e,
                          "[REHYDRATE] remote consumer chain rebuild failed (will retry)"),
                }
            }
        }
        if is_ublk {
            if let Some(live) = &ublk_disks {
                for (id, bdev) in live {
                    if desired_ublk.contains(bdev) {
                        continue;
                    }
                    // Only reap what we can attribute to a flint
                    // single-replica volume: a local disk on a known lvol,
                    // or a remote-chain disk (nvme_…_volume_…n1). Raid,
                    // malloc, and unknown bdevs are not ours to stop.
                    let attributable = attributable_lvols.contains(bdev)
                        || (bdev.starts_with("nvme_nqn") && bdev.contains("_volume_"));
                    if !attributable {
                        continue;
                    }
                    // Contract R3: opener probe before the reap — a stale-
                    // LOOKING disk with a live holder (lazy unmount, slow
                    // teardown) must not be stopped under its consumer.
                    if let Some(reason) = Self::guard_ublk_stop(*id).blocked() {
                        warn!(ublk_id = id, bdev = %bdev, reason = %reason,
                            "[REHYDRATE] guarded_destroy blocked stale-ublk reap — leaving disk and detector registration");
                        continue;
                    }
                    warn!(ublk_id = id, bdev = %bdev,
                        "[REHYDRATE] reaping stale ublk disk (volume no longer consumed on this node)");
                    let _ = self
                        .disk_service
                        .call_spdk_rpc(&json!({
                            "method": crate::guarded_destroy::RPC_UBLK_STOP_DISK,
                            "params": { "ublk_id": id }
                        }))
                        .await;
                    self.expected_ublk.lock().await.remove(id);
                }
            }
        }
        if rebuilt > 0 {
            info!(rebuilt, "[REHYDRATE] exports rebuilt from ground truth (PVs + VolumeAttachments)");
        }
        Ok(())
    }

    /// Rebuild the consumer-side data chain for a volume staged on this
    /// node but stored on `storage_node`: SPDK initiator re-attach to the
    /// remote export, then the loopback re-export. The storage side is
    /// rebuilt by that node's own rehydration; until it lands the attach
    /// fails and we converge on a later tick.
    async fn rehydrate_remote_consumer_chain(
        &self,
        nqn: &str,
        storage_node: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let expected_bdev = self.ensure_remote_attach(nqn, storage_node).await?;
        let (ip, port) = Self::local_export_endpoint();
        self.ensure_export_for(nqn, &expected_bdev, &ip, port).await
    }

    async fn bdev_exists(&self, name: &str) -> bool {
        self.disk_service
            .call_spdk_rpc(&json!({
                "method": "bdev_get_bdevs",
                "params": { "name": name }
            }))
            .await
            .ok()
            .and_then(|r| r.get("result").and_then(|v| v.as_array()).map(|a| !a.is_empty()))
            .unwrap_or(false)
    }

    /// Ensure the SPDK-initiator attach to `storage_node`'s export for
    /// `nqn` is alive; returns the namespace bdev name (`nvme_…n1`) both
    /// backends layer their kernel exposure on.
    async fn ensure_remote_attach(
        &self,
        nqn: &str,
        storage_node: &str,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        let controller_name = crate::identity::initiator_controller_name(nqn);
        let expected_bdev = format!("{}n1", controller_name);

        let have_bdev = self.bdev_exists(&expected_bdev).await;
        if !have_bdev {
            // A controller without its bdev is dead weight from a previous
            // life — replace it (mirrors connect_to_nvmeof_target).
            let ctrlr_exists = self
                .disk_service
                .call_spdk_rpc(&json!({
                    "method": "bdev_nvme_get_controllers",
                    "params": { "name": controller_name }
                }))
                .await
                .ok()
                .and_then(|r| r.get("result").and_then(|v| v.as_array()).map(|a| !a.is_empty()))
                .unwrap_or(false);
            if ctrlr_exists {
                let _ = self
                    .disk_service
                    .call_spdk_rpc(&json!({
                        "method": crate::guarded_destroy::RPC_BDEV_NVME_DETACH_CONTROLLER,
                        "params": { "name": controller_name }
                    }))
                    .await;
            }
            let remote_ip = self
                .driver
                .get_leg_ip(storage_node)
                .await
                .map_err(|e| format!("leg address of {}: {}", storage_node, e))?;
            // Survivable reconnect + bounded I/O — see the policy doc on
            // LegTransportPolicy (B3: never drop the bdev; F42: fail queued
            // I/O after a bound so a dead leg faults instead of stalling).
            let mut attach = json!({
                "method": "bdev_nvme_attach_controller",
                "params": {
                    "name": controller_name,
                    "trtype": self.driver.nvmeof_transport.to_uppercase(),
                    "traddr": remote_ip,
                    "trsvcid": self.driver.nvmeof_target_port.to_string(),
                    "subnqn": nqn,
                    "adrfam": "IPv4",
                    "hostnqn": crate::nvmeof_export::flint_host_nqn(&self.node_name)
                }
            });
            crate::nvme_recovery::LegTransportPolicy::from_env().apply(&mut attach["params"]);
            self.disk_service
                .call_spdk_rpc(&attach)
                .await
                .map_err(|e| format!("remote attach {}: {}", nqn, e))?;
        }
        Ok(expected_bdev)
    }

    /// #1 fast loss-detector: if SPDK is missing any NQN this node believes
    /// it exports (spdk-tgt restarted or dropped a subsystem), re-export
    /// everything IMMEDIATELY instead of waiting out the 60s periodic
    /// reconcile — so the client's held-open controller (#2) reconnects
    /// within seconds. Cheap: one `nvmf_get_subsystems` + a set diff; a noop
    /// (no reconcile) whenever every tracked export is present.
    async fn reconcile_exports_if_lost(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let targets = self.exported_targets.lock().await.clone();
        if targets.is_empty() {
            return Ok(());
        }
        let resp = self
            .disk_service
            .call_spdk_rpc(&serde_json::json!({ "method": "nvmf_get_subsystems" }))
            .await?;
        // A subsystem counts as present only when COMPLETE (has a namespace
        // AND a listener). A post-restart re-export that created the
        // subsystem but couldn't add_ns yet (lvol bdev not reloaded) is
        // NOT satisfied → it stays in `missing` and the convergent
        // ensure_export runs again next tick until the namespace lands.
        let satisfied: std::collections::HashSet<String> = resp
            .get("result")
            .and_then(|r| r.as_array())
            .map(|subs| {
                subs.iter()
                    .filter_map(|s| {
                        let nqn = s.get("nqn").and_then(|n| n.as_str())?;
                        let has_ns = s
                            .get("namespaces")
                            .and_then(|n| n.as_array())
                            .map(|a| !a.is_empty())
                            .unwrap_or(false);
                        let has_listener = s
                            .get("listen_addresses")
                            .and_then(|l| l.as_array())
                            .map(|a| !a.is_empty())
                            .unwrap_or(false);
                        crate::nvme_recovery::subsystem_is_satisfied(has_ns, has_listener)
                            .then(|| nqn.to_string())
                    })
                    .collect()
            })
            .unwrap_or_default();
        let registered: std::collections::HashSet<String> = targets.keys().cloned().collect();
        let missing = crate::nvme_recovery::missing_exports(&registered, &satisfied);
        if missing.is_empty() {
            return Ok(());
        }
        warn!(
            missing_count = missing.len(),
            missing = format!("{:?}", missing),
            "[NVME-RECOVERY #1] SPDK missing exported subsystem(s) — spdk-tgt likely restarted; re-creating directly"
        );
        // Re-create each missing subsystem DIRECTLY from the recorded params
        // (covers single-replica volumes the replica-only periodic reconcile
        // skips). Idempotent + stable ns identity, so the client's held-open
        // controller (#2) reattaches to the same namespace.
        for nqn in &missing {
            if let Some(rec) = targets.get(nqn) {
                // Parity with the ublk detector fast path: a REGISTERED
                // export whose backing RAID bdev is missing is always a
                // post-stage loss (entries only exist after a successful
                // serve), so this tick may drive the full in-place repair
                // directly — without it, ensure_export_for retries add_ns
                // against a bdev that never comes back until the 60s
                // 3-strike monitor finally repairs (~3min on nvmeof vs
                // ~30s on ublk for the same kill).
                if !self.bdev_exists(&rec.bdev_name).await {
                    if let Some(volume_id) = crate::identity::parse_raid_name(&rec.bdev_name) {
                        let pv_name = crate::identity::storage_id_of_handle(volume_id);
                        let pvs: Api<PersistentVolume> =
                            Api::all(self.driver.kube_client.clone());
                        match pvs.get(&pv_name).await {
                            Ok(pv) => {
                                let handle = pv
                                    .spec
                                    .as_ref()
                                    .and_then(|s| s.csi.as_ref())
                                    .map(|c| c.volume_handle.clone())
                                    .unwrap_or_else(|| volume_id.to_string());
                                match self
                                .repair_data_path(&pv, &handle, crate::driver::AssemblyMode::Degradable)
                                .await
                            {
                                    Ok(()) => {
                                        info!(nqn = %nqn, bdev = %rec.bdev_name,
                                            "[NVME-RECOVERY #1] raid chain rebuilt in place (detector fast path)");
                                        continue; // repair re-exported it
                                    }
                                    Err(e) => {
                                        debug!(nqn = %nqn, bdev = %rec.bdev_name, error = %e,
                                            "[NVME-RECOVERY #1] raid rebuild not ready (will retry)");
                                        continue; // re-export cannot succeed without the bdev
                                    }
                                }
                            }
                            Err(_) => { /* PV gone or API blip — fall through to re-export */ }
                        }
                    }
                }
                // Both outcomes are logged with the nqn: a failure followed
                // by a re-export on a later tick was transient (typically
                // the lvol's lvstore still loading after the restart), one
                // with no re-export after it is not. The restart gate's log
                // scan (tests/chaos/verify-drill.sh) tells them apart by it.
                match self
                    .ensure_export_for(nqn, &rec.bdev_name, &rec.target_ip, rec.target_port)
                    .await
                {
                    Ok(()) => info!(nqn = %nqn, bdev = %rec.bdev_name, "[NVME-RECOVERY #1] re-exported"),
                    Err(e) => warn!(nqn = %nqn, error = %e, "[NVME-RECOVERY #1] re-export failed (retry next tick)"),
                }
            }
        }
        Ok(())
    }

    /// Returns once this node's spdk-tgt has finished examining its bdevs,
    /// so an lvstore it is loading has registered its lvols.
    async fn wait_for_examine(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.disk_service
            .call_spdk_rpc(&serde_json::json!({ "method": "bdev_wait_for_examine" }))
            .await
            .map(|_| ())
    }

    async fn reconcile_replica_targets(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let node_uid = self.node_uid.read().await.clone();
        debug!(node_name = %self.node_name, node_uid, "[RECONCILE] Starting replica target reconciliation");

        // Fast path: PVs labeled disk.chert.us/replica-{node_uid}=true
        let pvs: Api<PersistentVolume> = Api::all(self.driver.kube_client.clone());
        let label_key = format!("disk.chert.us/replica-{}", node_uid);
        let lp = ListParams::default().labels(&format!("{}=true", label_key));

        let mut pv_items = match pvs.list(&lp).await {
            Ok(list) => list.items,
            Err(e) => {
                error!(error = %e, "[RECONCILE] Failed to query PVs");
                return Err(format!("Failed to query PVs: {}", e).into());
            }
        };

        // Fallback (phase 0 fix, repro bug 4): nothing ever applies that
        // label — CreateVolume cannot, because the external-provisioner only
        // creates the PV object after CreateVolume returns. Without this
        // scan the reconcile matched zero PVs and post-reboot replica
        // re-export never ran. Scan this driver's PVs by volumeAttributes
        // and label the matches so the fast path works on later cycles.
        let labeled_names: std::collections::HashSet<String> = pv_items
            .iter()
            .filter_map(|pv| pv.metadata.name.clone())
            .collect();
        match pvs.list(&ListParams::default()).await {
            Ok(all) => {
                for pv in all.items {
                    let Some(name) = pv.metadata.name.clone() else { continue };
                    if labeled_names.contains(&name) {
                        continue;
                    }
                    let is_local_replica = self
                        .get_replicas_from_pv(&pv)
                        .ok()
                        .flatten()
                        .map(|replicas| {
                            replicas
                                .iter()
                                .any(|r| r.node_uid == node_uid || r.node_name == self.node_name)
                        })
                        .unwrap_or(false);
                    if !is_local_replica {
                        continue;
                    }
                    // Best-effort label so future cycles take the fast path.
                    let patch = serde_json::json!({
                        "metadata": { "labels": { &label_key: "true" } }
                    });
                    use kube::api::{Patch, PatchParams};
                    if let Err(e) = pvs.patch(&name, &PatchParams::default(), &Patch::Merge(&patch)).await {
                        debug!(volume_id = %name, error = %e, "[RECONCILE] Could not label PV (continuing)");
                    }
                    pv_items.push(pv);
                }
            }
            Err(e) => {
                warn!(error = %e, "[RECONCILE] Fallback PV scan failed; only labeled PVs reconciled");
            }
        }

        debug!(pv_count = pv_items.len(), "[RECONCILE] Found PVs with local replicas");

        let mut success_count = 0;
        let mut skip_count = 0;
        let mut error_count = 0;

        for pv in pv_items {
            let volume_id = match &pv.metadata.name {
                Some(name) => name.clone(),
                None => {
                    warn!("[RECONCILE] PV has no name, skipping");
                    skip_count += 1;
                    continue;
                }
            };

            debug!(volume_id, "[RECONCILE] Processing volume");

            // NFS-shared PVs (RWX and ROX) are NFS-mounted; their replica
            // exports belong to the synthetic backing PV's entry (same
            // replicas, handle-named). Reconciling both creates a second,
            // alias-named export that claims the lvol and starves the real
            // one (-32602 forever).
            if crate::replica_sync::is_nfs_shared_pv(&pv) {
                debug!(volume_id, "[RECONCILE] NFS-shared PV — exports owned by its nfs-server backing PV, skipping");
                skip_count += 1;
                continue;
            }

            // SPDK object names (export NQNs, raid names) derive from the
            // volumeHandle, which differs from the PV name for synthetic
            // NFS backing PVs (flint-nfs-pv-X / nfs-server-X). K8s lookups
            // (VolumeAttachments) stay keyed on the PV name.
            let spdk_id = pv
                .spec
                .as_ref()
                .and_then(|s| s.csi.as_ref())
                .map(|c| c.volume_handle.clone())
                .unwrap_or_else(|| volume_id.clone());

            // Extract replica info from PV volumeAttributes
            let replicas = match self.get_replicas_from_pv(&pv) {
                Ok(Some(r)) => r,
                Ok(None) => {
                    debug!(volume_id, "[RECONCILE] Volume has no replica info (single replica?), skipping");
                    skip_count += 1;
                    continue;
                }
                Err(e) => {
                    warn!(volume_id, error = %e, "[RECONCILE] Failed to parse replicas");
                    error_count += 1;
                    continue;
                }
            };

            // Find the local replica for this node (match by node_uid or node_name)
            let (replica_index, local_replica) = match replicas.iter().enumerate()
                .find(|(_, r)| r.node_uid == node_uid || r.node_name == self.node_name) {
                Some((i, r)) => (i, r),
                None => {
                    warn!(volume_id, "[RECONCILE] No local replica found (label mismatch?)");
                    skip_count += 1;
                    continue;
                }
            };

            debug!(replica_index, lvol_uuid = %local_replica.lvol_uuid, "[RECONCILE] Found local replica");

            // Sync-state awareness (incremental-rebuild phase 4): a stale or
            // standby replica's export belongs to the catch-up orchestrator
            // (fenced to the copy source) — re-exporting it here would
            // trample that fence every cycle. And after a catch-up revert
            // the live head has a new uuid (`active_lvol_uuid`); the
            // identity uuid addresses nothing.
            // §3 hygiene MUST precede the sync-state skip (F36, runz 3.6):
            // after a node kill the local leg is typically stale-marked,
            // and the old ordering made this hygiene unreachable — the
            // dead raid's exclusive_write claim then blocked the leg's
            // re-export forever, forcing the resurrect onto the OTHER
            // (stale) leg. A raid for this volume on a node that is not
            // the volume's consumer is a phantom regardless of the local
            // leg's sync state; its claim serves nobody.
            // C4 fail-open fix: a VA lookup ERROR must not read as "not
            // attached here" — that fired the phantom delete on every k8s
            // API blip. On error: skip the destructive hygiene this tick
            // (fail closed); the export fence below stays default-closed
            // with attached_node = None, which is the safe direction.
            let (attached_node, va_errored) = match self.get_attached_node_checked(&volume_id).await
            {
                Ok(owner) => (owner, false),
                Err(e) => {
                    warn!(volume_id, error = %e,
                        "[RECONCILE] VolumeAttachment lookup failed — skipping phantom-raid hygiene this tick (fail closed)");
                    (None, true)
                }
            };
            if !va_errored && attached_node.as_deref() != Some(self.node_name.as_str()) {
                if let Err(e) = self.delete_phantom_raid_local(&spdk_id).await {
                    error!(volume_id, error = %e, "[RECONCILE] Failed to delete phantom raid");
                    error_count += 1;
                    continue;
                }
            }

            let sync_rec = pv
                .metadata
                .annotations
                .as_ref()
                .and_then(|a| a.get(crate::replica_sync::SYNC_STATE_ANNOTATION))
                .and_then(|s| crate::replica_sync::VolumeSyncRecord::from_annotation(s).ok())
                .and_then(|r| r.get(&local_replica.lvol_uuid).cloned());
            if let Some(rec) = &sync_rec {
                if rec.sync_state != crate::replica_sync::SyncState::InSync {
                    debug!(
                        volume_id,
                        state = rec.sync_state.as_str(),
                        "[RECONCILE] Replica not in_sync — its export is owned by the catch-up orchestrator, skipping"
                    );
                    skip_count += 1;
                    continue;
                }
            }
            let live_uuid = sync_rec
                .as_ref()
                .map(|r| r.live_lvol_uuid().to_string())
                .unwrap_or_else(|| local_replica.lvol_uuid.clone());

            // F49: when this node is ALSO the volume's consumer, the raid
            // claims the leg lvol directly (attach_replica_base's LOCAL
            // branch) — no leg export may exist. Minting one here (fenced
            // to ourselves — a local consumer uses the raw bdev, never
            // nvme-tcp to self) parks a write-mode namespace claim on the
            // lvol that fails bdev_raid_create with EPERM, and re-minting
            // it every tick turns NodeStage's stale-export drop into a
            // permanent assembly wedge (post-cutover server-on-leg-node,
            // docs/f49-local-leg-export-squatter.md). Tear down any
            // squatter instead. VA errors fail closed above (attached_node
            // = None): that tick neither mints nor tears down.
            if attached_node.as_deref() == Some(self.node_name.as_str()) {
                // spdk_id is the STAGED handle; the leg-export family is
                // inner-domain — the crossing happens here, visibly.
                match self
                    .teardown_local_leg_export(
                        &crate::identity::StorageId::of_handle(&spdk_id),
                        replica_index,
                    )
                    .await
                {
                    Ok(0) => {}
                    Ok(n) => {
                        warn!(volume_id, replica_index, removed = n,
                            "[RECONCILE] Removed consumer-local leg export(s) (F49) — the raid consumes this leg directly");
                    }
                    Err(e) => {
                        error!(volume_id, error = %e,
                            "[RECONCILE] Failed to remove consumer-local leg export (F49)");
                        error_count += 1;
                        continue;
                    }
                }
                skip_count += 1;
                continue;
            }

            // Verify the lvol exists locally
            match self.verify_local_lvol(&live_uuid).await {
                Ok(bdev_name) => {
                    debug!(bdev_name, "[RECONCILE] Local lvol verified");
                }
                Err(e) => {
                    warn!(lvol_uuid = %live_uuid, error = %e, "[RECONCILE] Local lvol not found");
                    skip_count += 1;
                    continue;
                }
            }

            // (§3 phantom-raid hygiene runs ABOVE, before the sync-state
            // skip — see the F36 note there.)

            // Setup NVMe-oF target for this replica (idempotent)
            match self.setup_nvmeof_target_for_replica(&spdk_id, replica_index, local_replica, &live_uuid, attached_node.as_deref()).await {
                Ok(_) => {
                    debug!(replica_index, "[RECONCILE] NVMe-oF target set up");
                    success_count += 1;
                }
                Err(e) => {
                    error!(error = %e, "[RECONCILE] Failed to setup NVMe-oF target");
                    error_count += 1;
                }
            }
        }

        info!(success_count, skip_count, error_count, "[RECONCILE] Reconciliation complete");

        Ok(())
    }

    /// Surface the health of node-local raid bdevs to the control plane
    /// (phase 0 fix, repro bug 6). For every `raid_{volume_id}` on this node:
    /// degraded → patch the PV annotation
    /// `disk.chert.us/replica-health` and emit a Warning event;
    /// healthy → clear the annotation. volumeAttributes are immutable, so
    /// the mutable annotation is the channel (same pattern as
    /// `filesystem-initialized`).
    /// ublk analog of `reconcile_exports_if_lost`: if SPDK is missing a
    /// ublk disk this node believes it serves (spdk-tgt restarted), recover
    /// or restart it IMMEDIATELY — the quiesced kernel device is holding
    /// the mounted filesystem open waiting for a new server, and every
    /// second in that state is application I/O stall.
    async fn reconcile_ublk_if_lost(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let expected = self.expected_ublk.lock().await.clone();
        if expected.is_empty() {
            return Ok(());
        }
        let live = match self.snapshot_ublk_disks().await {
            Some(l) => l,
            None => {
                // RPC failed — a fresh tgt has no ublk target object yet.
                self.ensure_ublk_target().await;
                std::collections::HashMap::new()
            }
        };
        for (id, bdev) in &expected {
            if live.contains_key(id) {
                continue;
            }
            // Hybrid chains: the ublk disk sits on an SPDK-initiator bdev
            // that may itself be gone — re-drive the remote attach first.
            let remote = self.expected_remote.lock().await.get(bdev).cloned();
            if let Some((nqn, storage_node)) = remote {
                if !self.bdev_exists(bdev).await {
                    if let Err(e) = self.ensure_remote_attach(&nqn, &storage_node).await {
                        debug!(nqn = %nqn, error = %e,
                            "[UBLK-DETECTOR] remote attach not ready (will retry)");
                        continue;
                    }
                }
            }
            // r2 chains: a REGISTERED raid bdev that's missing is always a
            // post-stage loss (entries only exist after a successful
            // serve), so the 10s tick can drive the full in-place repair
            // without the 3-strike monitor's in-flight-NodeStage guard —
            // dropping RAID-host tgt-kill recovery from ~4min to seconds.
            // The 60s monitor stays as the backstop for unregistered
            // chains (fresh agent restarts rebuild the registry lazily).
            if !self.bdev_exists(bdev).await {
                if let Some(volume_id) = crate::identity::parse_raid_name(bdev) {
                    let pv_name = crate::identity::storage_id_of_handle(volume_id);
                    let pvs: Api<PersistentVolume> =
                        Api::all(self.driver.kube_client.clone());
                    match pvs.get(&pv_name).await {
                        Ok(pv) => {
                            let handle = pv
                                .spec
                                .as_ref()
                                .and_then(|s| s.csi.as_ref())
                                .map(|c| c.volume_handle.clone())
                                .unwrap_or_else(|| volume_id.to_string());
                            match self
                                .repair_data_path(&pv, &handle, crate::driver::AssemblyMode::Degradable)
                                .await
                            {
                                Ok(()) => {
                                    info!(ublk_id = id, bdev = %bdev,
                                        "[UBLK-DETECTOR] r2 raid chain rebuilt in place");
                                    continue;
                                }
                                Err(e) => {
                                    debug!(ublk_id = id, bdev = %bdev, error = %e,
                                        "[UBLK-DETECTOR] r2 raid rebuild not ready (will retry)");
                                    continue;
                                }
                            }
                        }
                        Err(_) => { /* PV gone/API blip — reaper or next tick */ }
                    }
                }
            }
            match self.ensure_ublk_disk(*id, bdev, Some(&live)).await {
                Ok(_) => {}
                Err(e) => {
                    // A registry entry can outlive its volume (teardown
                    // racing a DS roll leaves the in-memory map stale) —
                    // then the rebuild ENODEVs forever. Reap the entry
                    // when its bdev is gone AND no live PV claims the id.
                    if !self.bdev_exists(bdev).await
                        && !self.ublk_id_claimed_by_any_pv(*id).await
                    {
                        self.expected_ublk.lock().await.remove(id);
                        self.expected_remote.lock().await.remove(bdev);
                        info!(ublk_id = id, bdev = %bdev,
                            "[UBLK-DETECTOR] reaped stale registry entry (no live PV claims this id)");
                        continue;
                    }
                    if Self::is_dead_ublk_device_error(&e.to_string()) {
                        if crate::ublk_ctrl::escape_enabled() {
                            let dev_id = *id;
                            // Blocking uring_cmd; the kernel can stall the
                            // teardown, so bound it — a leaked waiter thread
                            // beats a wedged detector loop.
                            let del = tokio::time::timeout(
                                std::time::Duration::from_secs(10),
                                tokio::task::spawn_blocking(move || {
                                    crate::ublk_ctrl::del_dev(dev_id)
                                }),
                            )
                            .await;
                            match del {
                                Ok(Ok(Ok(()))) => {
                                    warn!(ublk_id = id, bdev = %bdev,
                                        "[UBLK-DETECTOR] DEAD ublk device: DEL_DEV \
                                         escape hatch reclaimed the id — fresh \
                                         start on the next tick");
                                    continue;
                                }
                                Ok(Ok(Err(del_err))) => {
                                    error!(ublk_id = id, bdev = %bdev, error = %e,
                                        del_dev_error = %del_err,
                                        "[UBLK-DETECTOR] DEAD ublk device and \
                                         DEL_DEV failed. RUNBOOK: reboot the node \
                                         (instance-store survives a reboot).");
                                }
                                Ok(Err(join_err)) => {
                                    error!(ublk_id = id, bdev = %bdev, error = %e,
                                        del_dev_error = %join_err,
                                        "[UBLK-DETECTOR] DEAD ublk device and the \
                                         DEL_DEV task died. RUNBOOK: reboot the \
                                         node (instance-store survives a reboot).");
                                }
                                Err(_) => {
                                    error!(ublk_id = id, bdev = %bdev, error = %e,
                                        "[UBLK-DETECTOR] DEAD ublk device: DEL_DEV \
                                         timed out after 10s (kernel holding the \
                                         teardown). RUNBOOK: reboot the node \
                                         (instance-store survives a reboot).");
                                }
                            }
                        } else {
                            error!(ublk_id = id, bdev = %bdev, error = %e,
                                "[UBLK-DETECTOR] DEAD ublk device: recover AND \
                                 start both ENODEV — DEL_DEV escape disabled \
                                 (FLINT_UBLK_DEL_DEV=0). RUNBOOK: reboot the \
                                 node (instance-store survives a reboot) or \
                                 delete the device via ublk ctrl DEL_DEV; the \
                                 detector then re-creates it.");
                        }
                    } else {
                        warn!(ublk_id = id, bdev = %bdev, error = %e,
                            "[UBLK-DETECTOR] disk rebuild failed (will retry)");
                    }
                }
            }
        }
        Ok(())
    }

    /// Does any live flint PV claim this ublk id? Checks the stage-time
    /// annotation first, then the stable-hash fallback (mirrors
    /// resolve_ublk_id). Errs on the side of "claimed" when the API is
    /// unreachable — never reap on a blind tick.
    async fn ublk_id_claimed_by_any_pv(&self, id: u32) -> bool {
        let pvs: Api<PersistentVolume> = Api::all(self.driver.kube_client.clone());
        let list = match pvs.list(&Default::default()).await {
            Ok(l) => l,
            Err(_) => return true,
        };
        for pv in &list.items {
            let Some(csi) = pv.spec.as_ref().and_then(|s| s.csi.as_ref()) else {
                continue;
            };
            if csi.driver != "disk.csi.chert.us" {
                continue;
            }
            if self.resolve_ublk_id(pv, &csi.volume_handle) == id {
                return true;
            }
        }
        false
    }

    /// F11 — store-loss detection + guarded self-heal. A blobstore that
    /// fails to load after a dirty tgt restart (`blob_parse: Blobid
    /// mismatch` class) presents as an UNINITIALIZED disk: the node
    /// silently reports zero capacity while PVs still expect replica lvols
    /// in the named store. Detection is ground truth (PVs whose replica
    /// identities name this node's lvstores) vs live lvstores, confirmed
    /// over 3 consecutive 60s ticks so a booting tgt / settling examine
    /// never trips it; an RPC failure never counts (tgt-down ≠ store-lost).
    ///
    /// Self-heal: when FLINT_STORE_REINIT != "disabled" AND every volume
    /// expecting the store is multi-replica (its data is rebuildable from
    /// surviving legs — the r2/r3 value proposition), the store is
    /// re-initialized in place over the corrupt remains (the live-validated
    /// F11 remediation; lvs_name derives from node+PCI so the re-created
    /// store gets the exact name the identities expect) and catch-up
    /// full-builds the legs back. ANY single-replica expectation blocks
    /// re-init — never destroy the only, possibly-recoverable copy.
    async fn check_store_health(
        &self,
        strikes: &mut std::collections::HashMap<String, u32>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let node_uid = self.node_uid.read().await.clone();
        let pvs: Api<PersistentVolume> = Api::all(self.driver.kube_client.clone());
        // lvs_name → (PVs expecting it here, any single-replica expectation)
        let mut expected: std::collections::HashMap<String, (Vec<String>, bool)> =
            std::collections::HashMap::new();
        for pv in pvs.list(&ListParams::default()).await?.items {
            let Some(pv_name) = pv.metadata.name.clone() else { continue };
            let Some(csi) = pv.spec.as_ref().and_then(|s| s.csi.as_ref()) else { continue };
            if csi.driver != "disk.csi.chert.us" {
                continue;
            }
            match crate::replica_sync::replicas_from_pv(&pv) {
                Ok(Some(replicas)) => {
                    for r in replicas.iter().filter(|r| {
                        (!r.node_uid.is_empty() && r.node_uid == node_uid)
                            || r.node_name == self.node_name
                    }) {
                        let e = expected.entry(r.lvs_name.clone()).or_default();
                        e.0.push(pv_name.clone());
                    }
                }
                _ => {
                    let Some(attrs) = csi.volume_attributes.as_ref() else { continue };
                    if attrs.get("disk.chert.us/node-name").map(String::as_str)
                        != Some(self.node_name.as_str())
                    {
                        continue;
                    }
                    if let Some(lvs) = attrs.get("disk.chert.us/lvs-name") {
                        let e = expected.entry(lvs.clone()).or_default();
                        e.0.push(pv_name.clone());
                        e.1 = true; // single replica: the only copy lives here
                    }
                }
            }
        }
        if expected.is_empty() {
            strikes.clear();
            return Ok(());
        }

        let resp = self
            .disk_service
            .call_spdk_rpc(&json!({ "method": "bdev_lvol_get_lvstores" }))
            .await?; // Err propagates: tgt unreachable is NOT store loss
        let live: std::collections::HashSet<String> = resp
            .get("result")
            .and_then(|r| r.as_array())
            .map(|stores| {
                stores
                    .iter()
                    .filter_map(|s| s.get("name").and_then(|n| n.as_str()).map(String::from))
                    .collect()
            })
            .unwrap_or_default();

        strikes.retain(|lvs, _| expected.contains_key(lvs) && !live.contains(lvs));
        for (lvs, (pv_names, has_single)) in &expected {
            if live.contains(lvs) {
                continue;
            }
            let n = strikes.entry(lvs.clone()).or_insert(0);
            *n += 1;
            if *n < 3 {
                debug!(lvs = %lvs, strikes = *n, "[STORE-HEALTH] Expected lvstore missing (settling)");
                continue;
            }
            error!(
                lvs = %lvs,
                pvs = ?pv_names,
                "[STORE-HEALTH] F11: expected lvstore is missing — store lost or unloadable \
                 (dirty-restart metadata corruption presents as an uninitialized disk)"
            );
            let reinit_enabled = std::env::var("FLINT_STORE_REINIT")
                .map(|v| v != "disabled")
                .unwrap_or(true);
            if *has_single || !reinit_enabled {
                for pv_name in pv_names {
                    crate::replica_sync::emit_pv_event(
                        &self.driver.kube_client,
                        &self.node_name,
                        pv_name,
                        "Warning",
                        "ReplicaStoreLost",
                        &format!(
                            "lvstore {} on {} is missing/unloadable; automatic re-init is {} — \
                             manual remediation: bdev_lvol_create_lvstore over the disk (F11 recipe)",
                            lvs,
                            self.node_name,
                            if *has_single { "blocked (single-replica volume expects its only copy here)" } else { "disabled" },
                        ),
                    )
                    .await;
                }
                continue;
            }
            // Re-init target: the uninitialized disk whose derived lvs name
            // matches. Ambiguity or a missing base bdev → events only.
            let target = match self.disk_service.discover_local_disks_fast().await {
                Ok(disks) => disks.into_iter().find(|d| {
                    !d.blobstore_initialized
                        && crate::identity::lvs_name(&self.node_name, &d.pci_address) == *lvs
                }),
                Err(e) => {
                    warn!(lvs = %lvs, error = %e, "[STORE-HEALTH] Disk discovery failed — retry next tick");
                    continue;
                }
            };
            let Some(disk) = target else {
                for pv_name in pv_names {
                    crate::replica_sync::emit_pv_event(
                        &self.driver.kube_client,
                        &self.node_name,
                        pv_name,
                        "Warning",
                        "ReplicaStoreLost",
                        &format!(
                            "lvstore {} on {} is missing and no matching uninitialized disk was \
                             found — base device gone or renamed; manual intervention required",
                            lvs, self.node_name
                        ),
                    )
                    .await;
                }
                continue;
            };
            match self.disk_service.initialize_blobstore(&disk.pci_address).await {
                Ok(created) => {
                    warn!(
                        lvs = %created,
                        pci = %disk.pci_address,
                        "[STORE-HEALTH] F11 self-heal: re-initialized lost store in place — \
                         catch-up rebuilds the replica legs"
                    );
                    for pv_name in pv_names {
                        crate::replica_sync::emit_pv_event(
                            &self.driver.kube_client,
                            &self.node_name,
                            pv_name,
                            "Warning",
                            "ReplicaStoreReinitialized",
                            &format!(
                                "lvstore {} on {} was lost (dirty-restart corruption) and has been \
                                 re-initialized empty; replica legs rebuild via catch-up",
                                created, self.node_name
                            ),
                        )
                        .await;
                    }
                    strikes.remove(lvs);
                }
                Err(e) => {
                    error!(lvs = %lvs, pci = %disk.pci_address, error = %e,
                        "[STORE-HEALTH] Store re-init failed — retry next tick");
                }
            }
        }
        Ok(())
    }

    async fn monitor_raid_health(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let payload = json!({
            "method": "bdev_raid_get_bdevs",
            "params": { "category": "all" }
        });
        let response = self.disk_service.call_spdk_rpc(&payload).await?;
        let raids = response
            .get("result")
            .and_then(|r| r.as_array())
            .cloned()
            .unwrap_or_default();
        if raids.is_empty() {
            return Ok(());
        }
        // One VolumeAttachment list per tick, not one per raid.
        let attached_here = self.volumes_attached_here().await;
        if let Err(e) = &attached_here {
            warn!(error = %e,
                "[MONITOR] VolumeAttachment lookup failed — reading every local raid as the consumer's this tick");
        }

        for raid in raids {
            let Some(raid_name) = raid.get("name").and_then(|n| n.as_str()) else { continue };
            let Some(volume_id) = crate::identity::parse_raid_name(raid_name) else { continue };
            // Only the consumer's raid speaks for the volume's replicas,
            // and the VolumeAttachment names the consumer. A raid left on a
            // node the volume has moved away from (a zombie whose unstage
            // never ran) has lost its remote legs to the new consumer's
            // export fence: marking them stale would demote the legs the
            // consumer serves from, and its degraded/healthy reading would
            // fight the consumer's over the PV annotation. An RWX backing
            // raid's consumer is the NFS server's attachment of the backing
            // PV, not the clients' of the user PV. A failed lookup reads as
            // ours, as before: skipping would also hold back the consumer's
            // own stale marks, the direction that loses writes.
            if let Ok(attached) = &attached_here {
                if !attached.contains(&crate::identity::pv_name_of_handle(volume_id)) {
                    warn!(volume_id, node = %self.node_name,
                        "[MONITOR] Raid on a node the volume is not attached to — not the consumer's, recording nothing for it");
                    continue;
                }
            }
            // RWX volumes stage under the synthetic "nfs-server-<vol>"
            // handle; PV reads/patches must target the user PV.
            let pv_name = crate::identity::storage_id_of_handle(volume_id);

            let state = raid.get("state").and_then(|s| s.as_str()).unwrap_or("unknown");
            let total = raid.get("num_base_bdevs").and_then(|n| n.as_u64()).unwrap_or(0);
            let bases: Vec<Value> = raid
                .get("base_bdevs_list")
                .and_then(|b| b.as_array())
                .cloned()
                .unwrap_or_default();
            let configured: Vec<&Value> = bases
                .iter()
                .filter(|b| b.get("is_configured").and_then(|c| c.as_bool()).unwrap_or(false))
                .collect();
            let degraded = state != "online" || (configured.len() as u64) < total;

            let pvs: Api<PersistentVolume> = Api::all(self.driver.kube_client.clone());
            use kube::api::{Patch, PatchParams};

            if degraded {
                let health = json!({
                    "state": state,
                    "configured": configured.len(),
                    "total": total,
                    "observed_by": self.node_name,
                })
                .to_string();
                let patch = json!({
                    "metadata": {
                        "annotations": { "disk.chert.us/replica-health": health }
                    }
                });
                match pvs.patch(pv_name, &PatchParams::default(), &Patch::Merge(&patch)).await {
                    Ok(_) => {
                        warn!(
                            volume_id, state,
                            configured = configured.len(),
                            total,
                            "[MONITOR] RAID degraded — PV annotated"
                        );
                    }
                    Err(e) => warn!(volume_id, error = %e, "[MONITOR] Failed to annotate PV"),
                }
                self.emit_pv_event(
                    volume_id,
                    "Warning",
                    "VolumeDegraded",
                    &format!(
                        "RAID for volume {} is {} with {}/{} base bdevs configured on node {}",
                        volume_id, state, configured.len(), total, self.node_name
                    ),
                )
                .await;
            } else {
                // Tier-2 7b: a hot-rejoin-marked replica may be serving in
                // this raid while its chain is still remote (localization
                // backfill in flight) — the volume is NOT fully redundant
                // yet. Report that instead of clearing (the same read idiom
                // KubeStore::load uses).
                let localizing = crate::replica_sync::update_sync_record(
                    &self.driver.kube_client,
                    volume_id,
                    |_| {},
                )
                .await
                .ok()
                .flatten()
                .map(|r| r.replicas.iter().filter(|x| x.hot_rejoin.is_some()).count())
                .unwrap_or(0);
                if localizing > 0 {
                    let health = json!({
                        "state": "localizing",
                        "configured": configured.len(),
                        "total": total,
                        "localizing_replicas": localizing,
                        "observed_by": self.node_name,
                    })
                    .to_string();
                    let patch = json!({
                        "metadata": {
                            "annotations": { "disk.chert.us/replica-health": health }
                        }
                    });
                    let _ =
                        pvs.patch(pv_name, &PatchParams::default(), &Patch::Merge(&patch)).await;
                } else {
                    // Clear a previously-set annotation (merge-patch null
                    // deletes)
                    let patch = json!({
                        "metadata": {
                            "annotations": { "disk.chert.us/replica-health": null }
                        }
                    });
                    let _ =
                        pvs.patch(pv_name, &PatchParams::default(), &Patch::Merge(&patch)).await;
                }
            }

            // Phase 1 (incremental-rebuild §9-1): an online raid serves
            // writes, so a replica not backed by a configured base is
            // missing acknowledged data — record the in_sync → stale
            // transition on the PV. Non-online raids (phantoms, leftovers)
            // imply nothing about replica data and are left alone. Note
            // this also catches replicas the raid was *created without*
            // (degraded assembly), which num_base_bdevs above cannot see.
            if state == "online" {
                self.record_stale_replicas(volume_id, &raid).await;
            }
        }

        Ok(())
    }

    /// Mark replicas missing from an online raid as stale in the PV sync
    /// record (incremental-rebuild phase 1). Best effort; runs every monitor
    /// tick, so a lost write converges one minute later.
    async fn record_stale_replicas(&self, volume_id: &str, raid: &Value) {
        use crate::replica_sync;

        let now = replica_sync::now_rfc3339();
        let mut newly_stale: Vec<String> = Vec::new();
        let result =
            replica_sync::update_sync_record(&self.driver.kube_client, volume_id, |record| {
                // The closure may run more than once on write conflicts.
                newly_stale.clear();
                let Some(missing) =
                    replica_sync::replicas_missing_from_raid(raid, volume_id, record)
                else {
                    return;
                };
                for uuid in missing {
                    let why = format!(
                        "raid leg failed or missing while raid online on {}",
                        self.node_name
                    );
                    if record.mark_stale(&uuid, &why, &now) {
                        newly_stale.push(uuid);
                    }
                }
            })
            .await;

        match result {
            Ok(_) => {
                for uuid in &newly_stale {
                    warn!(
                        volume_id,
                        lvol_uuid = %uuid,
                        "[MONITOR] Replica marked stale (not backed by a configured base of the online raid)"
                    );
                    replica_sync::emit_pv_event(
                        &self.driver.kube_client,
                        &self.node_name,
                        volume_id,
                        "Warning",
                        "ReplicaStale",
                        &format!(
                            "Replica {} of volume {} is not backed by a configured base of the online raid on {} — it is no longer receiving writes",
                            uuid, volume_id, self.node_name
                        ),
                    )
                    .await;
                }
            }
            Err(e) => {
                warn!(volume_id, error = %e, "[MONITOR] Failed to update replica sync record");
            }
        }
    }

    /// Best-effort Kubernetes Warning/Normal event attached to a PV.
    async fn emit_pv_event(&self, pv_name: &str, event_type: &str, reason: &str, message: &str) {
        crate::replica_sync::emit_pv_event(
            &self.driver.kube_client,
            &self.node_name,
            pv_name,
            event_type,
            reason,
            message,
        )
        .await
    }

    /// The membership barrier's loop (§12, the record shape;
    /// `crate::membership_barrier`): every second, each raid on this node
    /// that holds writes for an unrecorded leg loss is recorded and confirmed
    /// when the volume's attachment names this node, and failed when it names
    /// another or none. Its own SPDK client, not `call_spdk_rpc` (which logs
    /// every call), and a pass with nothing pending makes one SPDK call and no
    /// Kubernetes call.
    async fn membership_barrier_loop(&self) {
        let socket = self.spdk_socket_path.trim_start_matches("unix://").to_string();
        let mut spdk: Option<crate::spdk_native::SpdkNative> = None;
        let mut watch = std::collections::HashMap::new();
        let mut tick = interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if spdk.is_none() {
                // spdk-tgt not up yet: the next tick asks again
                spdk = crate::spdk_native::SpdkNative::new(Some(socket.clone())).await.ok();
            }
            let Some(client) = spdk.as_ref() else { continue };
            let pass = self.membership_barrier_pass(client, &mut watch);
            if tokio::time::timeout(Duration::from_secs(30), pass).await.is_err() {
                warn!("[BARRIER] membership barrier pass exceeded 30s — skipped this tick");
            }
        }
    }

    async fn membership_barrier_pass(
        &self,
        spdk: &crate::spdk_native::SpdkNative,
        watch: &mut std::collections::HashMap<String, BarrierWatch>,
    ) {
        use crate::membership_barrier::{self as mb, Attachment, Barrier, Step};
        struct Socket<'a>(&'a crate::spdk_native::SpdkNative);
        #[async_trait::async_trait]
        impl mb::Spdk for Socket<'_> {
            async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
                self.0
                    .call_method_with_deadline(method, Some(params), Duration::from_secs(5))
                    .await
                    .map_err(|e| e.to_string())
            }
        }

        let socket = Socket(spdk);
        let raids = match mb::Spdk::call(&socket, "bdev_raid_get_bdevs", json!({ "category": "all" })).await {
            Ok(raids) => raids,
            Err(_) => return, // spdk-tgt restarting: the next tick asks again
        };
        let now = tokio::time::Instant::now();
        let mut seen = std::collections::HashSet::new();
        for raid in raids.as_array().map(|r| r.as_slice()).unwrap_or_default() {
            let Some(barrier) = Barrier::of_raid(raid) else { continue };
            if !barrier.pending && !barrier.failed {
                continue;
            }
            let name = raid.get("name").and_then(|n| n.as_str()).unwrap_or_default().to_string();
            let key = raid.get("uuid").and_then(|u| u.as_str()).unwrap_or(&name).to_string();
            seen.insert(key.clone());
            let w = watch.entry(key.clone()).or_insert_with(|| BarrierWatch::new(now));
            if now < w.next_try {
                continue;
            }
            let handle = crate::identity::parse_raid_name(&name).unwrap_or(&name).to_string();

            let out = mb::step(&socket, &self.driver.kube_client, &self.node_name, raid, w.nowhere).await;
            w.nowhere = if out.attachment == Some(Attachment::Nowhere) { w.nowhere + 1 } else { 0 };
            match out.step {
                Step::Idle => {}
                Step::Confirmed { seq, newly_stale } => {
                    info!(raid = %name, seq, stale = ?newly_stale, held = barrier.held,
                          "[BARRIER] losses recorded, held writes released");
                    for uuid in &newly_stale {
                        self.emit_pv_event(&handle, "Warning", "ReplicaStale", &format!(
                            "Replica {uuid} lost from the serving raid on {}: recorded stale before the \
                             writes it missed were acknowledged (membership barrier seq {seq})",
                            self.node_name
                        )).await;
                    }
                    if w.warned {
                        self.emit_pv_event(&handle, "Normal", "WritesReleased", &format!(
                            "Held writes on {} released: the leg loss is recorded (membership barrier \
                             seq {seq})",
                            self.node_name
                        )).await;
                    }
                    seen.remove(&key); // done with: the watch forgets it
                    continue;
                }
                Step::Failed(why) => {
                    warn!(raid = %name, reason = %why, "[BARRIER] held writes failed");
                    self.emit_pv_event(&handle, "Warning", "WritesFailed", &format!(
                        "Held writes of raid {name} on {} failed: {why}; this node no longer serves the \
                         volume",
                        self.node_name
                    )).await;
                    // failing stays in force; look again only now and then
                    w.next_try = now + Duration::from_secs(30);
                    continue;
                }
                Step::Waiting(why) => {
                    debug!(raid = %name, reason = %why, "[BARRIER] writes held");
                    w.backoff = Duration::ZERO;
                }
                Step::Error(why) => {
                    w.backoff = (w.backoff * 2).clamp(Duration::from_secs(1), Duration::from_secs(5));
                    w.next_try = now + w.backoff;
                    if now >= w.next_log {
                        warn!(raid = %name, reason = %why, "[BARRIER] losses not recorded yet; writes stay held");
                        w.next_log = now + Duration::from_secs(60);
                    }
                }
            }
            if barrier.pending && !w.warned && now.duration_since(w.since) >= Duration::from_secs(5) {
                w.warned = true;
                self.emit_pv_event(&handle, "Warning", "WritesHeld", &format!(
                    "Writes on {} are held: raid {name} lost a leg and the loss is not recorded yet. \
                     They are released once the volume's sync record marks the leg stale.",
                    self.node_name
                )).await;
            }
        }
        watch.retain(|k, _| seen.contains(k));
    }

    /// §10-14 orphan sweep — reap flint lvols/exports whose PV is gone.
    /// See `crate::orphan_sweep` for the safety model (strict parsers,
    /// PV-absence authority, ordered candidacy, strike confirmation).
    /// Runs on the 60s monitor tick. `FLINT_ORPHAN_SWEEP=disabled` turns
    /// it off; `FLINT_ORPHAN_SWEEP_STRIKES` (default 3) is how many
    /// consecutive condemned cycles precede deletion.
    /// F22: force-unmount NFS client mounts whose server Service no longer
    /// exists. A flint RWX mount left behind by an unhappy teardown keeps a
    /// kernel nfs_client alive against a ClusterIP that now blackholes
    /// (endpoint-less service under Cilium = dropped, no RST). That orphan
    /// client's eternal lease-check/timeout cycles run on the node's SHARED
    /// SUNRPC workqueues and periodically freeze every LIVE NFS mount on
    /// the node (phase-3 bulk-load wedge: live writes at 1s+ RTT with an
    /// idle server, lease misses, CLAIM_PREVIOUS dead end). MNT_FORCE
    /// aborts in-flight RPCs; lazy unmount is exactly the wrong tool — it
    /// detaches the mount but leaves the poisoned client running forever
    /// (measured: use-count-pinned superblock, zero wire traffic,
    /// ETIMEDOUT every ~10s until reboot). Scope guard: only mountpoints
    /// under kubelet's csi dirs (ours by construction), and only when the
    /// Service listing SUCCEEDED (never unmount on an API blip).
    async fn sweep_orphan_nfs_mounts(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if std::env::var("FLINT_NFS_ORPHAN_MOUNT_SWEEP")
            .is_ok_and(|v| v.eq_ignore_ascii_case("disabled"))
        {
            return Ok(());
        }
        let mounts = tokio::fs::read_to_string("/proc/mounts").await?;
        let candidates: Vec<(String, String)> = mounts
            .lines()
            .filter_map(|l| {
                let mut f = l.split_whitespace();
                let (src, mp, fstype) = (f.next()?, f.next()?, f.next()?);
                if fstype != "nfs4" && fstype != "nfs" {
                    return None;
                }
                if !mp.contains("kubernetes.io~csi/") {
                    return None;
                }
                let ip = src.split(':').next()?.to_string();
                Some((ip, mp.to_string()))
            })
            .collect();
        if candidates.is_empty() {
            return Ok(());
        }

        use k8s_openapi::api::core::v1::Service;
        let svcs: Api<Service> = Api::all(self.driver.kube_client.clone());
        let lp = kube::api::ListParams::default().labels("app=flint-nfs-server");
        let live: std::collections::HashSet<String> = svcs
            .list(&lp)
            .await? // API failure → propagate → skip pass, unmount nothing
            .items
            .iter()
            .filter_map(|s| s.spec.as_ref()?.cluster_ip.clone())
            .collect();

        for (ip, mp) in candidates {
            if live.contains(&ip) {
                continue;
            }
            warn!(
                "[MONITOR] F22: NFS mount {} points at {} which is no live flint-nfs Service — force-unmounting",
                mp, ip
            );
            let out = tokio::process::Command::new("umount")
                .arg("-f")
                .arg(&mp)
                .output()
                .await?;
            if out.status.success() {
                info!("[MONITOR] F22: orphan NFS mount {} force-unmounted", mp);
            } else {
                // Busy is expected while a consumer still holds files: keep
                // hitting it with MNT_FORCE each tick (each call aborts the
                // in-flight RPCs, so the holder's syscalls fail out and the
                // next attempt can succeed). NEVER fall back to lazy.
                warn!(
                    "[MONITOR] F22: force-unmount of {} failed ({}); retrying next tick",
                    mp,
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
        }
        Ok(())
    }

    async fn orphan_sweep(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if std::env::var("FLINT_ORPHAN_SWEEP").is_ok_and(|v| v.eq_ignore_ascii_case("disabled")) {
            return Ok(());
        }
        let threshold: u32 = std::env::var("FLINT_ORPHAN_SWEEP_STRIKES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(3)
            .max(1);

        // PV absence is the only condemnation authority, and only a
        // successful full list proves it — any error skips the cycle.
        let pvs_api: Api<PersistentVolume> = Api::all(self.driver.kube_client.clone());
        let pv_items = pvs_api.list(&ListParams::default()).await?.items;
        let existing_pvs: std::collections::HashSet<String> =
            pv_items.iter().filter_map(|pv| pv.metadata.name.clone()).collect();
        // Stranded-placeholder rule input: per-volume KNOWN replica uuids —
        // identity list ∪ sync-record live/active/reverted uuids. A volume
        // with no readable replica info is left out (exempt: never guess).
        let mut pv_known_replica_uuids: std::collections::HashMap<
            String,
            std::collections::HashSet<String>,
        > = std::collections::HashMap::new();
        for pv in &pv_items {
            let Some(name) = pv.metadata.name.clone() else { continue };
            let Ok(Some(replicas)) = crate::replica_sync::replicas_from_pv(pv) else { continue };
            let mut known: std::collections::HashSet<String> =
                replicas.iter().map(|r| r.lvol_uuid.clone()).collect();
            if let Some(rec) = pv
                .metadata
                .annotations
                .as_ref()
                .and_then(|a| a.get(crate::replica_sync::SYNC_STATE_ANNOTATION))
                .and_then(|s| crate::replica_sync::VolumeSyncRecord::from_annotation(s).ok())
            {
                for r in &rec.replicas {
                    known.insert(r.lvol_uuid.clone());
                    known.insert(r.live_lvol_uuid().to_string());
                    if let Some(rv) = &r.reverted_to {
                        known.insert(rv.clone());
                    }
                }
            }
            pv_known_replica_uuids.insert(name, known);
        }

        let mut lvols = Vec::new();
        let lvstores = self
            .disk_service
            .call_spdk_rpc(&json!({"method": "bdev_lvol_get_lvstores"}))
            .await?;
        for lvs in lvstores["result"].as_array().cloned().unwrap_or_default() {
            let Some(lvs_name) = lvs["name"].as_str() else { continue };
            let resp = self
                .disk_service
                .call_spdk_rpc(&json!({
                    "method": "bdev_lvol_get_lvols",
                    "params": {"lvs_name": lvs_name}
                }))
                .await?;
            for l in resp["result"].as_array().cloned().unwrap_or_default() {
                let Some(name) = l["name"].as_str() else { continue };
                lvols.push(crate::orphan_sweep::LvolEntry {
                    lvs: lvs_name.to_string(),
                    name: name.to_string(),
                    uuid: l["uuid"].as_str().unwrap_or_default().to_string(),
                });
            }
        }

        let subs_resp = self
            .disk_service
            .call_spdk_rpc(&json!({"method": "nvmf_get_subsystems", "params": {}}))
            .await?;
        let mut subsystems = Vec::new();
        for s in subs_resp["result"].as_array().cloned().unwrap_or_default() {
            let Some(nqn) = s["nqn"].as_str() else { continue };
            let ns_bdevs = s["namespaces"]
                .as_array()
                .map(|nss| {
                    nss.iter()
                        .filter_map(|n| n["bdev_name"].as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            subsystems.push(crate::orphan_sweep::SubsystemEntry {
                nqn: nqn.to_string(),
                ns_bdevs,
            });
        }

        let bdevs_resp = self
            .disk_service
            .call_spdk_rpc(&json!({"method": "bdev_get_bdevs", "params": {}}))
            .await?;
        let mut all_bdevs = std::collections::HashSet::new();
        for b in bdevs_resp["result"].as_array().cloned().unwrap_or_default() {
            if let Some(n) = b["name"].as_str() {
                all_bdevs.insert(n.to_string());
            }
            if let Some(u) = b["uuid"].as_str() {
                all_bdevs.insert(u.to_string());
            }
            for a in b["aliases"].as_array().cloned().unwrap_or_default() {
                if let Some(a) = a.as_str() {
                    all_bdevs.insert(a.to_string());
                }
            }
        }

        // Ephemeral lvols can only be verified idle against the ublk
        // frontend list. In ublk mode (the BLOCK_DEVICE_BACKEND default)
        // a failed listing means unverifiable → eph skipped; in nvmf
        // mode a failure just means the ublk target was never created.
        let ublk_mode = std::env::var("BLOCK_DEVICE_BACKEND")
            .unwrap_or("ublk".to_string())
            .eq_ignore_ascii_case("ublk");
        let ublk_bdevs = match self
            .disk_service
            .call_spdk_rpc(&json!({"method": "ublk_get_disks"}))
            .await
        {
            Ok(resp) => resp["result"].as_array().map(|disks| {
                disks
                    .iter()
                    .filter_map(|d| d["bdev_name"].as_str().map(str::to_string))
                    .collect::<Vec<_>>()
            }),
            Err(_) if !ublk_mode => Some(Vec::new()),
            Err(_) => None,
        };

        let mut input = crate::orphan_sweep::SweepInput {
            lvols,
            subsystems,
            ublk_bdevs,
            all_bdevs,
            existing_pvs,
            pv_known_replica_uuids,
            unbound_pvc_volumes: Default::default(),
            snapshot_handles: None,
        };
        // A user snapshot belongs to its VolumeSnapshotContent, not its
        // source PV (SweepInput::snapshot_handles). Read only when some
        // user snapshot has no PV; any error -- RBAC, no snapshot CRDs --
        // leaves None, which spares them all.
        if input.needs_snapshot_handles() {
            use kube::api::{ApiResource, DynamicObject, GroupVersionKind};
            let ar = ApiResource::from_gvk(&GroupVersionKind::gvk(
                "snapshot.storage.k8s.io",
                "v1",
                "VolumeSnapshotContent",
            ));
            let contents: Api<DynamicObject> = Api::all_with(self.driver.kube_client.clone(), &ar);
            match contents.list(&ListParams::default()).await {
                Ok(list) => {
                    input.snapshot_handles =
                        Some(crate::orphan_sweep::snapshot_handles(list.items.iter().map(|o| &o.data)))
                }
                Err(e) => debug!(error = %e,
                    "[ORPHAN_SWEEP] VolumeSnapshotContents unreadable: every user snapshot spared this cycle"),
            }
        }
        // A volume whose PVC is still unbound is being created, PV or not
        // (a thick replica is zeroed for minutes). Read only when needed;
        // an error skips the cycle, as for the PV list.
        if input.needs_unbound_pvcs() {
            let pvcs: Api<k8s_openapi::api::core::v1::PersistentVolumeClaim> =
                Api::all(self.driver.kube_client.clone());
            let items = pvcs.list(&ListParams::default()).await?.items;
            input.unbound_pvc_volumes = crate::orphan_sweep::unbound_pvc_volumes(&items);
        }
        let plan = {
            let mut strikes = self.orphan_strikes.lock().await;
            crate::orphan_sweep::plan_sweep(&input, &mut strikes, threshold)
        };
        if plan.eph_skipped_unverifiable > 0 {
            debug!(
                count = plan.eph_skipped_unverifiable,
                "[ORPHAN_SWEEP] ephemeral lvols skipped: ublk frontends unverifiable"
            );
        }
        if plan.delete_subsystem_nqns.is_empty() && plan.delete_lvol_aliases.is_empty() {
            return Ok(());
        }
        info!(
            subsystems = plan.delete_subsystem_nqns.len(),
            lvols = plan.delete_lvol_aliases.len(),
            "[ORPHAN_SWEEP] reaping orphans of absent PVs"
        );

        // Contract R3: the sweep's condemnation authority is PV absence,
        // but its EXECUTION still passes the live-consumer chokepoint — a
        // leaked export with a live admitted consumer stays refused (fail
        // closed, strikes retry) rather than killed cross-node.
        let sweep_probe = {
            let ds = self.disk_service.clone();
            move |req: serde_json::Value| {
                let ds = ds.clone();
                async move { ds.call_spdk_rpc(&req).await }
            }
        };
        let own_host = crate::nvmeof_export::flint_host_nqn(&self.node_name);
        let sweep_ctx = crate::guarded_destroy::BoundaryContext {
            own_host_nqn: &own_host,
            self_node: &self.node_name,
            // The owning PV is absent (that IS the condemnation), so there
            // is no VolumeAttachment to consult.
            va: None,
        };

        // Subsystems first: their write-opens block lvol deletion.
        for nqn in &plan.delete_subsystem_nqns {
            if let Some(crate::guarded_destroy::Verdict::Refuse(reason))
            | Some(crate::guarded_destroy::Verdict::Defer(reason)) =
                crate::guarded_destroy::boundary_verdict(
                    &sweep_probe,
                    crate::guarded_destroy::RPC_NVMF_DELETE_SUBSYSTEM,
                    &json!({ "nqn": nqn }),
                    &sweep_ctx,
                )
                .await
            {
                warn!(nqn = %nqn, reason = %reason,
                    "[ORPHAN_SWEEP] guarded_destroy blocked subsystem delete — stays condemned, retried next cycle");
                continue;
            }
            match self
                .disk_service
                .call_spdk_rpc(&json!({"method": crate::guarded_destroy::RPC_NVMF_DELETE_SUBSYSTEM, "params": {"nqn": nqn}}))
                .await
            {
                Ok(_) => info!(nqn = %nqn, "[ORPHAN_SWEEP] deleted orphan subsystem"),
                Err(e) => {
                    debug!(nqn = %nqn, error = %e, "[ORPHAN_SWEEP] subsystem delete deferred")
                }
            }
        }

        // Lvols in retry passes: leaf-first order emerges because a
        // snapshot with clones refuses deletion until its clones are
        // gone (the campaign's manual sweep needed the same order).
        // Whatever a cycle can't delete (e.g. a copy pinned by a live
        // restore clone) stays condemned and is retried next cycle —
        // at debug level, so a long-lived pin doesn't spam warnings the
        // way the epoch GC did.
        let mut remaining = plan.delete_lvol_aliases;
        for _pass in 0..5 {
            if remaining.is_empty() {
                break;
            }
            let before = remaining.len();
            let mut next = Vec::new();
            for alias in std::mem::take(&mut remaining) {
                if let Some(crate::guarded_destroy::Verdict::Refuse(reason))
                | Some(crate::guarded_destroy::Verdict::Defer(reason)) =
                    crate::guarded_destroy::boundary_verdict(
                        &sweep_probe,
                        crate::guarded_destroy::RPC_BDEV_LVOL_DELETE,
                        &json!({ "name": alias }),
                        &sweep_ctx,
                    )
                    .await
                {
                    warn!(lvol = %alias, reason = %reason,
                        "[ORPHAN_SWEEP] guarded_destroy blocked lvol delete — retried next cycle");
                    next.push(alias);
                    continue;
                }
                match self
                    .disk_service
                    .call_spdk_rpc(&json!({"method": crate::guarded_destroy::RPC_BDEV_LVOL_DELETE, "params": {"name": alias}}))
                    .await
                {
                    Ok(_) => info!(lvol = %alias, "[ORPHAN_SWEEP] deleted orphan lvol"),
                    Err(e) if e.to_string().contains("No such device") => {}
                    Err(e) => {
                        debug!(lvol = %alias, error = %e, "[ORPHAN_SWEEP] lvol delete deferred");
                        next.push(alias);
                    }
                }
            }
            remaining = next;
            if remaining.len() == before {
                break; // no progress; next cycle retries
            }
        }
        if !remaining.is_empty() {
            info!(
                deferred = remaining.len(),
                "[ORPHAN_SWEEP] orphan lvols deferred to next cycle (likely clone-pinned)"
            );
        }
        Ok(())
    }

    /// In-place data-path repair (phase-6 layer 2): rebuild the raid
    /// (same sync-state-aware assembly NodeStage uses) and re-export the
    /// loopback subsystem with its pinned namespace identity — the kernel
    /// initiator, still retrying inside its reconnect window, reattaches
    /// and queued I/O completes. Zero workload disruption. Refuses ublk
    /// frontends (the device node died with spdk-tgt; only a restage
    /// helps) and tears its raid back down if the attachment vanished
    /// mid-repair (a zombie consumer raid is the §3 hazard).
    /// Whether kubelet currently has `volume_handle` (PersistentVolume
    /// `pv_name`) STAGED on this node. The VA can linger mid-detach during
    /// a consumer handover; kubelet's staging record is the truth about
    /// whether a mount on this node still expects the data path. Observed
    /// live (layer-2 validation): the previous consumer's agent repaired
    /// against a detaching VA and kubelet's in-flight unstage immediately
    /// tore it down — harmless there, but the repair could steal replica
    /// fences for a tick.
    ///
    /// The record has two shapes. A filesystem volume's is its
    /// `vol_data.json` under the driver's dir. A raw block volume's is
    /// kubelet's `volumeDevices/staging/<pv>` directory, made at stage and
    /// removed once NodeUnstageVolume succeeds, with the volume's
    /// `vol_data.json` under `volumeDevices/<pv>/data/`. Reading only the
    /// first refused every block volume's repair after a raid-host
    /// spdk-tgt restart, so its raid never came back (1.61.3 gate cluster,
    /// 2026-10-31).
    fn is_staged_here(pv_name: &str, volume_handle: &str) -> bool {
        Self::is_staged_under(
            std::path::Path::new("/var/lib/kubelet/plugins/kubernetes.io/csi"),
            pv_name,
            volume_handle,
        )
    }

    /// The rehydration pass's gate for rebuilding `volume_handle`'s
    /// CONSUMER side on this node (its loopback export, its remote
    /// initiator chain, its ublk disk, and the registry entries that make
    /// the fast detectors rebuild them): the volume's lock, taken without
    /// waiting and held across the rebuild, and a live stage of the volume
    /// here ([`Self::stage_is_live`]). `None` = leave the volume this tick.
    ///
    /// The lock keeps the pass out of a NodeStage or NodeUnstage in
    /// flight. The live stage covers the time after an unstage returns and
    /// before its VolumeAttachment goes: the stage's mount is gone from the
    /// moment NodeUnstage unmounts it, while kubelet's `vol_data.json`
    /// record ([`Self::is_staged_here`]) is still on disk until kubelet
    /// removes it after the unstage returns. What the pass exists for
    /// still passes: after a csi-node pod restart the kernel keeps the
    /// stage's mount (its session reconnect-looping toward the export this
    /// pass rebuilds), and nothing holds the lock.
    fn consumer_rebuild_gate(
        volume_id: &str,
        volume_handle: &str,
    ) -> Option<crate::node_volume_locks::VolumeGuard> {
        let Some(guard) = crate::node_volume_locks::try_acquire(
            &crate::identity::StorageId::of_handle(volume_handle),
        ) else {
            info!(volume_id, "[REHYDRATE] a stage or unstage holds the volume — leaving its consumer side to it this tick");
            return None;
        };
        if !Self::stage_is_live(volume_id, volume_handle) {
            info!(volume_id,
                  "[REHYDRATE] the VolumeAttachment names this node but no stage of the volume is mounted here — \
                   not rebuilding its consumer side");
            return None;
        }
        Some(guard)
    }

    /// Whether `volume_handle` has a LIVE stage on this node: a path
    /// kubelet records for its stage ([`Self::staged_paths_under`]: a
    /// filesystem volume's `globalmount`, a raw block volume's staged
    /// device file) is a mount in this process's mount table. Read from
    /// `/proc/self/mountinfo`, which never touches the mounted filesystem,
    /// so a dead device cannot hang the pass. A table that cannot be read
    /// counts as no live stage, loudly: the rebuild waits for a tick that
    /// can see.
    fn stage_is_live(volume_id: &str, volume_handle: &str) -> bool {
        let mountinfo = match std::fs::read_to_string("/proc/self/mountinfo") {
            Ok(m) => m,
            Err(e) => {
                warn!(volume_id, error = %e, "[REHYDRATE] mount table unreadable — treating the volume as not staged here");
                return false;
            }
        };
        Self::stage_is_live_under(
            std::path::Path::new("/var/lib/kubelet/plugins/kubernetes.io/csi"),
            &mountinfo,
            volume_handle,
        )
    }

    /// [`Self::stage_is_live`] under kubelet's CSI plugin dir `csi_dir`,
    /// against the mount table text `mountinfo`.
    fn stage_is_live_under(csi_dir: &std::path::Path, mountinfo: &str, volume_handle: &str) -> bool {
        let staged = Self::staged_paths_under(csi_dir, volume_handle);
        staged
            .globalmounts
            .iter()
            .chain(&staged.block_devices)
            .filter_map(|p| p.to_str())
            .any(|p| crate::mount_util::mount_at_in(mountinfo, p).is_some())
    }

    /// [`Self::is_staged_here`] under kubelet's CSI plugin dir `csi_dir`.
    fn is_staged_under(csi_dir: &std::path::Path, pv_name: &str, volume_handle: &str) -> bool {
        let names_handle = |vol_data: &std::path::Path| vol_data_names(vol_data, volume_handle);
        let filesystem = std::fs::read_dir(csi_dir.join("disk.csi.chert.us"))
            .map(|entries| entries.flatten().any(|e| names_handle(&e.path().join("vol_data.json"))))
            .unwrap_or(false);
        let block = csi_dir.join("volumeDevices").join("staging").join(pv_name).is_dir()
            && names_handle(
                &csi_dir.join("volumeDevices").join(pv_name).join("data").join("vol_data.json"),
            );
        filesystem || block
    }

    /// Where `volume_handle` is staged under kubelet's CSI plugin dir
    /// `csi_dir`, read from the same records as [`Self::is_staged_under`]
    /// and only from those, so another volume's stage is never named: a
    /// filesystem volume's `globalmount` beside a `vol_data.json` naming
    /// the handle, and a raw block volume's staged device file in
    /// `volumeDevices/staging/<pv>/`, for each `<pv>` whose
    /// `volumeDevices/<pv>/data/vol_data.json` names it and whose staging
    /// dir is still there.
    fn staged_paths_under(csi_dir: &std::path::Path, volume_handle: &str) -> StagedPaths {
        let mine = |dir: &std::path::Path| -> Vec<std::path::PathBuf> {
            let mut v: Vec<_> = std::fs::read_dir(dir)
                .map(|entries| entries.flatten().map(|e| e.path()).collect())
                .unwrap_or_default();
            v.sort();
            v
        };
        let globalmounts = mine(&csi_dir.join("disk.csi.chert.us"))
            .into_iter()
            .filter(|d| vol_data_names(&d.join("vol_data.json"), volume_handle))
            .map(|d| d.join("globalmount"))
            .collect();
        let devices = csi_dir.join("volumeDevices");
        let block_devices = mine(&devices)
            .into_iter()
            .filter(|d| vol_data_names(&d.join("data").join("vol_data.json"), volume_handle))
            .filter_map(|d| d.file_name().map(|pv| devices.join("staging").join(pv)))
            .filter(|staging| staging.is_dir())
            .map(|staging| staging.join(crate::block_bind::STAGED_DEVICE))
            .collect();
        StagedPaths { globalmounts, block_devices }
    }

    async fn repair_data_path(
        &self,
        pv: &PersistentVolume,
        volume_handle: &str,
        mode: crate::driver::AssemblyMode,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        // Contract R2: the repair is a probe→mutate window over the same
        // chain NodeStage/NodeUnstage mutate — serialize with them. A busy
        // lock means a stage/unstage is mid-flight; skip this tick (the
        // detector re-strikes).
        let _volume_guard = crate::node_volume_locks::acquire(
            &crate::identity::StorageId::of_handle(volume_handle),
        )
        .await
        .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.into() })?;
        let pv_name = pv.metadata.name.as_deref().unwrap_or(volume_handle);
        // ublk frontend: with UBLK_F_USER_RECOVERY (kernel 6.18+, SPDK
        // v26.05) the kernel device SURVIVES spdk-tgt death quiesced and
        // the mount lives — the raid chain beneath it is what needs
        // rebuilding, then ublk_recover_disk re-binds in place. (The old
        // blanket "restage required" refusal predates USER_RECOVERY and
        // left r2 ublk volumes dead forever while the 10s detector
        // retried against a raid bdev nobody was rebuilding — 2u/2.2a.)
        let ublk_id = pv
            .metadata
            .annotations
            .as_ref()
            .and_then(|a| a.get("chert.us/ublk-id"))
            .and_then(|v| v.parse::<u32>().ok());
        if !Self::is_staged_here(pv_name, volume_handle) {
            return Err(
                "volume not staged on this node per kubelet (VA lingering mid-detach?) — \
                 repair refused"
                    .into(),
            );
        }
        let replicas = self
            .get_replicas_from_pv(pv)?
            .ok_or("no replica list on the PV")?;

        // Reassemble exactly as NodeStage would (sync-record-aware
        // admission, fenced replica attaches, §3 hygiene).
        let raid_bdev = self
            .driver
            .create_raid_from_replicas_mode(volume_handle, &replicas, mode)
            .await?;

        // Anti-zombie guard: if the attachment left while we rebuilt
        // (concurrent unstage), tear the raid back down and bail.
        if self.get_attached_node(pv_name).await.as_deref() != Some(self.node_name.as_str()) {
            let _ = self
                .disk_service
                .call_spdk_rpc(&json!({
                    "method": crate::guarded_destroy::RPC_BDEV_RAID_DELETE,
                    "params": { "name": crate::identity::raid_name(&crate::identity::StagedHandle::new(volume_handle)) }
                }))
                .await;
            return Err("attachment left this node mid-repair — raid torn back down".into());
        }

        if let Some(id) = ublk_id {
            // ublk frontend: no export to rebuild — recover the quiesced
            // kernel device onto the reassembled raid (start is the
            // fallback inside ensure_ublk_disk for a truly fresh node).
            let live = self.snapshot_ublk_disks().await;
            self.ensure_ublk_disk(id, &raid_bdev, live.as_ref()).await?;
            return Ok(());
        }

        // Re-export the loopback subsystem: same NQN/listener/serial and
        // the PINNED namespace identity, listener-last via the convergent
        // module — the partial-rebuild hazard from the layer-2 experiment
        // (listener over a namespace-less subsystem makes the kernel
        // conclude the namespace was deleted) cannot recur.
        let nqn = crate::identity::volume_nqn(volume_handle);
        let target_ip =
            std::env::var("NVMEOF_LOCAL_TARGET_IP").unwrap_or("127.0.0.1".to_string());
        let target_port = std::env::var("NVMEOF_TARGET_PORT")
            .ok()
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(4420);
        let allowed = vec![crate::nvmeof_export::flint_host_nqn(&self.node_name)];
        let (ns_uuid, ns_nguid) = crate::nvmeof_export::stable_ns_identity(volume_handle);
        let spec = crate::nvmeof_export::ExportSpec {
            nqn: &nqn,
            bdev_name: &raid_bdev,
            bdev_aliases: &[],
            trtype: "TCP",
            traddr: &target_ip,
            trsvcid: target_port,
            allowed_hosts: crate::nvmeof_export::fencing_enabled().then_some(allowed.as_slice()),
            ns_identity: Some((&ns_uuid, &ns_nguid)),
            ptpl_file: None,
            cntlid_band: None,
        };
        crate::nvmeof_export::ensure_export(&self.disk_service, &spec).await?;
        Ok(())
    }

    /// Consumer-blindness detection (phase-6 yield, bug 1): a volume
    /// ATTACHED to this node whose raid bdev does not exist here has a
    /// dead data path the health monitor cannot see (its stale predicate
    /// requires an online raid). After 3 consecutive 60s observations
    /// (an in-flight NodeStage legitimately has VA-before-raid for up to
    /// the stage-delta budget), attempt the in-place repair (layer 2)
    /// first; only when it fails, flag the PV with the data-path-lost
    /// annotation + a Warning event. Clear our own flag (+ Normal event)
    /// when the raid reappears or the attachment leaves this node.
    /// Detach flint controllers that reconnect-loop against exports that
    /// now reject them (INVALID HOST flood after a replica node's spdk-tgt
    /// recreation + re-fence — the tier-2 spike's operational finding).
    /// Decision logic and safety model live in [`crate::controller_reap`];
    /// this gathers state and executes the plan.
    async fn reap_dead_controllers(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if std::env::var("FLINT_CONTROLLER_REAP").is_ok_and(|v| v.eq_ignore_ascii_case("disabled")) {
            return Ok(());
        }
        let threshold: u32 = std::env::var("FLINT_CONTROLLER_REAP_STRIKES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(3)
            .max(1);

        let ctrl_resp = self
            .disk_service
            .call_spdk_rpc(&json!({"method": "bdev_nvme_get_controllers"}))
            .await?;
        let controllers: Vec<crate::controller_reap::ControllerEntry> = ctrl_resp["result"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(|c| {
                let name = c["name"].as_str()?.to_string();
                let states = c["ctrlrs"]
                    .as_array()
                    .map(|paths| {
                        paths
                            .iter()
                            .filter_map(|p| p["state"].as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                Some(crate::controller_reap::ControllerEntry { name, states })
            })
            .collect();

        let raids_resp = self
            .disk_service
            .call_spdk_rpc(&json!({"method": "bdev_raid_get_bdevs", "params": {"category": "all"}}))
            .await?;
        let mut raid_base_bdevs: std::collections::HashSet<String> = raids_resp["result"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .flat_map(|r| {
                r["base_bdevs_list"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            })
            .filter_map(|b| b["name"].as_str().map(str::to_string))
            .collect();
        // Degraded-direct chains serve a ublk disk straight off an initiator
        // bdev with NO raid above it — protect those controllers exactly
        // like raid legs, or a transient reconnect gets them reaped and the
        // sole surviving leg torn down. Contract R3 (C4): the protection is
        // derived from LIVE ublk_get_disks, never the in-memory registry
        // alone — a restarted agent's empty registry must not unprotect a
        // live chain. Probe failure skips the whole reap pass (fail closed).
        if Self::ublk_backend() {
            let live_resp = self
                .disk_service
                .call_spdk_rpc(&json!({"method": "ublk_get_disks"}))
                .await?;
            for d in live_resp["result"].as_array().cloned().unwrap_or_default() {
                if let Some(bdev) = d["bdev_name"].as_str() {
                    raid_base_bdevs.insert(bdev.to_string());
                }
            }
        }
        // Registry entries stay as ADDITIONAL protection (a disk mid-recover
        // may be absent from the live list for a tick).
        for bdev in self.expected_ublk.lock().await.values() {
            raid_base_bdevs.insert(bdev.clone());
        }

        let input = crate::controller_reap::ReapInput {
            controllers,
            raid_base_bdevs,
        };
        let plan = {
            let mut strikes = self.controller_reap_strikes.lock().await;
            crate::controller_reap::plan_reap(&input, &mut strikes, threshold)
        };
        if plan.is_empty() {
            return Ok(());
        }

        info!(
            count = plan.len(),
            "[CONTROLLER_REAP] detaching dead reconnect-looping controllers"
        );
        for name in &plan {
            match self
                .disk_service
                .call_spdk_rpc(
                    &json!({"method": crate::guarded_destroy::RPC_BDEV_NVME_DETACH_CONTROLLER, "params": {"name": name}}),
                )
                .await
            {
                Ok(_) => info!(controller = %name, "[CONTROLLER_REAP] detached dead controller"),
                Err(e) => {
                    debug!(controller = %name, error = %e, "[CONTROLLER_REAP] detach deferred")
                }
            }
        }
        Ok(())
    }

    /// The boot-time repair's switch (`FLINT_DATA_PATH_BOOT_REPAIR`, default
    /// off), under the repair's own kill switch.
    fn boot_repair_enabled() -> bool {
        let repair_enabled = !std::env::var("FLINT_DATA_PATH_REPAIR")
            .map(|v| v.eq_ignore_ascii_case("disabled"))
            .unwrap_or(false);
        repair_enabled
            && crate::cutover::boot_repair(
                std::env::var("FLINT_DATA_PATH_BOOT_REPAIR").ok().as_deref(),
            )
    }

    /// THE BOOT-TIME REPAIR (docs/roll-consumer-nodes.md). After this
    /// process starts, a raid it owes — a volume attached here and staged
    /// here whose raid is absent, which is every consumer on the node after
    /// its csi-node pod restarted — is rebuilt on the nvmeof backend only
    /// once the detector has seen it missing on two passes, two minutes on:
    /// the 10 s export detector repairs REGISTERED exports, and a new
    /// process has none for a replicated volume. (On ublk the rehydrate
    /// seeds the consumer chain and that backend's detector already takes
    /// it in seconds.) The repair itself takes under a second (gate 1.67.0
    /// rc2, drill 2.11: agent up 00:48:04, repaired 00:50:14). This tries it
    /// straight away and every few seconds after.
    ///
    /// It asks for a COMPLETE assembly or nothing (`AssemblyMode`), because
    /// seconds after a restart is when legs on nodes that restarted with
    /// this one do not answer yet, and an ordinary assembly would build the
    /// raid without them. And it stops before the detector's repair is due,
    /// so that path is reached exactly as it is today: the worst this can do
    /// is nothing.
    async fn run_boot_repair(self: Arc<Self>, started: std::time::Instant) {
        const INTERVAL: Duration = Duration::from_secs(5);
        const MARGIN_SECS: u64 = 10;
        let env_u64 = |name: &str, default: u64| {
            std::env::var(name)
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|&s| s > 0)
                .unwrap_or(default)
        };
        let window = Duration::from_secs(crate::cutover::boot_repair_window_secs(
            env_u64("FLINT_DATA_PATH_DETECT_SECS", 60),
            env_u64("FLINT_DATA_PATH_REPAIR_STRIKES", 2) as u32,
            MARGIN_SECS,
        ));
        if window.is_zero() {
            return;
        }
        // The last reason given per volume, so a wait is logged once and
        // again only when it changes.
        let mut told: std::collections::HashMap<String, String> = Default::default();
        info!(
            window_secs = window.as_secs(),
            "[DATA_PATH] Boot repair: rebuilding the raids this node owes, as complete assemblies only, until the detector's repair is due"
        );
        while started.elapsed() < window {
            match self.boot_repair_pass(started, &mut told).await {
                Ok(0) => {
                    info!(
                        after_secs = started.elapsed().as_secs(),
                        "[DATA_PATH] Boot repair: nothing owed is missing — done"
                    );
                    return;
                }
                Ok(_) => {}
                Err(e) => {
                    debug!(error = %e, "[DATA_PATH] Boot repair: pass could not run yet (target or API not answering)")
                }
            }
            tokio::time::sleep(INTERVAL).await;
        }
        info!(
            window_secs = window.as_secs(),
            "[DATA_PATH] Boot repair: window over with raid(s) still owed — left to the detector's repair"
        );
    }

    /// One pass of [`Self::run_boot_repair`]: every volume the detector's
    /// repair would look at (the same exclusions, in the same order — keep
    /// the two in step) that is attached here with no raid. Returns how many
    /// are still owed after the pass.
    async fn boot_repair_pass(
        &self,
        started: std::time::Instant,
        told: &mut std::collections::HashMap<String, String>,
    ) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
        use k8s_openapi::api::storage::v1::VolumeAttachment;

        let raids_resp = self
            .disk_service
            .call_spdk_rpc(&json!({"method": "bdev_raid_get_bdevs", "params": {"category": "all"}}))
            .await?;
        let raids: std::collections::HashSet<String> = raids_resp["result"]
            .as_array()
            .ok_or("bdev_raid_get_bdevs returned no result")?
            .iter()
            .filter_map(|r| r["name"].as_str().map(str::to_string))
            .collect();

        let vas: Api<VolumeAttachment> = Api::all(self.driver.kube_client.clone());
        let attached_here: std::collections::HashSet<String> = vas
            .list(&ListParams::default())
            .await?
            .items
            .into_iter()
            .filter(|va| {
                va.spec.node_name == self.node_name
                    && va.status.as_ref().map(|s| s.attached).unwrap_or(false)
            })
            .filter_map(|va| va.spec.source.persistent_volume_name)
            .collect();
        if attached_here.is_empty() {
            return Ok(0);
        }

        let pvs: Api<PersistentVolume> = Api::all(self.driver.kube_client.clone());
        let pv_items = pvs.list(&ListParams::default()).await?.items;
        let degraded_direct_homes: std::collections::HashSet<String> = pv_items
            .iter()
            .filter(|p| {
                p.metadata
                    .annotations
                    .as_ref()
                    .and_then(|a| a.get("chert.us/degraded-direct"))
                    .is_some()
            })
            .filter_map(|p| p.metadata.name.clone())
            .collect();
        let mut owed = 0usize;
        for pv in pv_items {
            let Some(pv_name) = pv.metadata.name.clone() else { continue };
            let Some(csi) = pv.spec.as_ref().and_then(|s| s.csi.as_ref()) else { continue };
            if csi.driver != "disk.csi.chert.us" {
                continue;
            }
            if !matches!(crate::replica_sync::replicas_from_pv(&pv), Ok(Some(_))) {
                continue;
            }
            if crate::replica_sync::is_nfs_shared_pv(&pv) {
                continue;
            }
            let record_home =
                crate::identity::storage_id_of_handle(csi.volume_handle.as_str()).to_string();
            if degraded_direct_homes.contains(&record_home)
                || degraded_direct_homes.contains(&pv_name)
            {
                continue;
            }
            if !attached_here.contains(&pv_name) {
                continue;
            }
            let raid = crate::identity::raid_name(&crate::identity::StagedHandle::new(
                csi.volume_handle.clone(),
            ));
            if raids.contains(&raid) {
                continue;
            }
            match self
                .repair_data_path(&pv, &csi.volume_handle, crate::driver::AssemblyMode::CompleteOnly)
                .await
            {
                Ok(()) => {
                    info!(
                        volume_id = %pv_name,
                        after_secs = started.elapsed().as_secs(),
                        "[DATA_PATH] Boot repair succeeded — raid rebuilt with every replica, export restored, kernel reattaches"
                    );
                    self.emit_pv_event(
                        &pv_name,
                        "Normal",
                        "VolumeDataPathRepaired",
                        &format!(
                            "Raid rebuilt with every replica and loopback export restored in \
                             place on {} {}s after the node agent started; the kernel initiator \
                             reattaches within its reconnect window — no workload restart needed",
                            self.node_name,
                            started.elapsed().as_secs()
                        ),
                    )
                    .await;
                    self.data_path_raid_seen.lock().await.insert(pv_name.clone());
                    told.remove(&pv_name);
                }
                Err(e) => {
                    owed += 1;
                    let why = e.to_string();
                    if told.get(&pv_name) != Some(&why) {
                        info!(
                            volume_id = %pv_name,
                            reason = %why,
                            "[DATA_PATH] Boot repair: not yet — retrying; the detector's repair takes over when its strikes are in"
                        );
                        told.insert(pv_name.clone(), why);
                    }
                }
            }
        }
        Ok(owed)
    }

    async fn detect_lost_data_paths(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use crate::cutover::{
            data_path_verdict, raid_collapse_verdict, CollapseEvent, DataPathAction,
            DATA_PATH_LOST_ANNOTATION,
        };
        use k8s_openapi::api::storage::v1::VolumeAttachment;

        // Raids present locally (one RPC).
        let raids_resp = self
            .disk_service
            .call_spdk_rpc(&json!({"method": "bdev_raid_get_bdevs", "params": {"category": "all"}}))
            .await?;
        let raids: std::collections::HashSet<String> = raids_resp["result"]
            .as_array()
            .map(|rs| {
                rs.iter()
                    .filter_map(|r| r["name"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();

        // Volumes attached to THIS node.
        let vas: Api<VolumeAttachment> = Api::all(self.driver.kube_client.clone());
        let attached_here: std::collections::HashSet<String> = vas
            .list(&ListParams::default())
            .await?
            .items
            .into_iter()
            .filter(|va| {
                va.spec.node_name == self.node_name
                    && va.status.as_ref().map(|s| s.attached).unwrap_or(false)
            })
            .filter_map(|va| va.spec.source.persistent_volume_name)
            .collect();

        let pvs: Api<PersistentVolume> = Api::all(self.driver.kube_client.clone());
        let mut strikes = self.data_path_strikes.lock().await;
        let mut still_missing: std::collections::HashSet<String> = Default::default();
        let pv_items = pvs.list(&ListParams::default()).await?.items;
        // Annotation homing (C5): the degraded-direct exemption lives on the
        // volume's RECORD-HOME PV (the user PV — one canonical location,
        // identity-resolved). The set is built from the same list this loop
        // walks, so consulting the home costs zero extra API calls. The
        // examined-PV fallback below tolerates mid-upgrade clusters whose
        // markers were written by the rc3 dual-write.
        let degraded_direct_homes: std::collections::HashSet<String> = pv_items
            .iter()
            .filter(|p| {
                p.metadata
                    .annotations
                    .as_ref()
                    .and_then(|a| a.get("chert.us/degraded-direct"))
                    .is_some()
            })
            .filter_map(|p| p.metadata.name.clone())
            .collect();
        for pv in pv_items {
            let Some(pv_name) = pv.metadata.name.clone() else { continue };
            let Some(csi) = pv.spec.as_ref().and_then(|s| s.csi.as_ref()) else { continue };
            if csi.driver != "disk.csi.chert.us" {
                continue;
            }
            // Single-replica volumes have no raid by design.
            if !matches!(crate::replica_sync::replicas_from_pv(&pv), Ok(Some(_))) {
                continue;
            }
            // NFS-shared consumers (RWX and ROX) NFS-mount the volume: they
            // hold an attachment but never a raid, so "attached here + raid
            // missing" is the steady state on every workload node — a
            // permanent false positive that drives endless layer-3 bounces.
            // The synthetic backing PV (handle nfs-server-…) carries the
            // real raid coverage on the NFS server's node.
            if crate::replica_sync::is_nfs_shared_pv(&pv) {
                continue;
            }
            // Single-survivor DIRECT serve (permanent node loss dropped the
            // volume to one in-sync leg; SPDK raid1 refuses a single-base
            // create): there is no raid BY DESIGN, so the raid-missing
            // predicate is vacuous — striking would repair-churn forever.
            // Cleared by the next >=2-leg assembly (replica re-placement).
            let record_home =
                crate::identity::storage_id_of_handle(csi.volume_handle.as_str()).to_string();
            if degraded_direct_homes.contains(&record_home)
                || degraded_direct_homes.contains(&pv_name)
            {
                continue;
            }
            let flagged_by_me = pv
                .metadata
                .annotations
                .as_ref()
                .and_then(|a| a.get(DATA_PATH_LOST_ANNOTATION))
                .map(|v| v.split('|').next() == Some(self.node_name.as_str()))
                .unwrap_or(false);
            let attached = attached_here.contains(&pv_name);
            let raid_present = raids.contains(&crate::identity::raid_name(&crate::identity::StagedHandle::new(csi.volume_handle.clone())));

            // Collapse visibility (7b-3 P1): a raid previously observed
            // present that vanishes under a live attachment is announced
            // on the FIRST strike — the 3-strike cadence below only gates
            // repair and layer-3 flagging, and layer-2 repair winning that
            // race used to make a total outage silent.
            {
                let mut seen = self.data_path_raid_seen.lock().await;
                let mut warned = self.data_path_warned.lock().await;
                match raid_collapse_verdict(
                    attached,
                    raid_present,
                    seen.contains(&pv_name),
                    warned.contains(&pv_name),
                ) {
                    CollapseEvent::Lost => {
                        warned.insert(pv_name.clone());
                        warn!(volume_id = %pv_name, "[DATA_PATH] Raid bdev vanished under a live attachment — data path lost, in-place repair pending confirmation");
                        self.emit_pv_event(
                            &pv_name,
                            "Warning",
                            "VolumeDataPathLost",
                            &format!(
                                "The raid bdev for this attached volume vanished on {} — the \
                                 mounted filesystem is failing I/O. In-place repair runs after \
                                 confirmation strikes; if the workload keeps erroring after \
                                 VolumeDataPathRepaired, bounce it to remount.",
                                self.node_name
                            ),
                        )
                        .await;
                    }
                    CollapseEvent::Restored => {
                        warned.remove(&pv_name);
                        if !flagged_by_me {
                            self.emit_pv_event(
                                &pv_name,
                                "Normal",
                                "VolumeDataPathRestored",
                                &format!(
                                    "The raid bdev for this volume is back on {} (repaired or \
                                     reassembled before escalation)",
                                    self.node_name
                                ),
                            )
                            .await;
                        }
                    }
                    CollapseEvent::None => {}
                }
                if raid_present {
                    seen.insert(pv_name.clone());
                } else if !attached {
                    // Unstaged: a later re-stage legitimately precedes its
                    // raid again — forget, or we would false-positive.
                    seen.remove(&pv_name);
                    warned.remove(&pv_name);
                }
            }

            let strikes_with_this = if attached && !raid_present {
                still_missing.insert(pv_name.clone());
                let n = strikes.entry(pv_name.clone()).or_insert(0);
                *n = n.saturating_add(1);
                *n
            } else {
                0
            };

            // Layer 2 first: once the loss is confirmed (3 strikes), try
            // the in-place repair every tick — including while flagged,
            // so a repair blocked transiently (replica node down) heals
            // later. Flag only when repair fails.
            // FLINT_DATA_PATH_REPAIR=disabled skips straight to flagging
            // (operational escape hatch; also used to exercise layer 3).
            let repair_enabled = !std::env::var("FLINT_DATA_PATH_REPAIR")
                .map(|v| v.eq_ignore_ascii_case("disabled"))
                .unwrap_or(false);
            // REPAIR threshold is deliberately LOWER than the FLAG threshold
            // below (2 vs 3), because the two actions cost different things.
            // This one rebuilds the raid chain in place: idempotent, no
            // consumer disruption, serialised against NodeStage/NodeUnstage by
            // the per-volume lock inside repair_data_path, and refused
            // outright unless kubelet still has the volume staged here
            // (is_staged_here — which is what makes a lingering mid-detach VA
            // safe). Flagging, by contrast, hands the volume to the
            // controller's data-path arm and can end in a pod bounce, so it
            // keeps the extra confirmation tick.
            //
            // One strike would be the in-flight-stage race (raid not created
            // yet); the lock makes that safe rather than corrupting, but the
            // repair would be pointless work, so hold one tick.
            let repair_strikes: u32 = std::env::var("FLINT_DATA_PATH_REPAIR_STRIKES")
                .ok()
                .and_then(|v| v.parse::<u32>().ok())
                .filter(|&s| s > 0)
                .unwrap_or(2);
            if repair_enabled
                && crate::cutover::repair_due(
                    attached,
                    raid_present,
                    strikes_with_this,
                    repair_strikes,
                )
            {
                match self
                    .repair_data_path(&pv, &csi.volume_handle, crate::driver::AssemblyMode::Degradable)
                    .await
                {
                    Ok(()) => {
                        info!(volume_id = %pv_name, "[DATA_PATH] In-place repair succeeded — raid rebuilt, export restored, kernel reattaches");
                        self.emit_pv_event(
                            &pv_name,
                            "Normal",
                            "VolumeDataPathRepaired",
                            &format!(
                                "Raid rebuilt and loopback export restored in place on {}; the \
                                 kernel initiator reattaches within its reconnect window — no \
                                 workload restart needed",
                                self.node_name
                            ),
                        )
                        .await;
                        strikes.remove(&pv_name);
                        still_missing.remove(&pv_name);
                        // Repaired closes the warned episode too — without
                        // this the next tick tacks on a redundant
                        // VolumeDataPathRestored (observed in the live
                        // validation).
                        self.data_path_warned.lock().await.remove(&pv_name);
                        if flagged_by_me {
                            use kube::api::{Patch, PatchParams};
                            let patch = serde_json::json!({
                                "metadata": { "annotations": { DATA_PATH_LOST_ANNOTATION: null } }
                            });
                            let _ = pvs
                                .patch(&pv_name, &PatchParams::default(), &Patch::Merge(&patch))
                                .await;
                        }
                        continue;
                    }
                    Err(e) => {
                        warn!(volume_id = %pv_name, error = %e, "[DATA_PATH] In-place repair failed — falling back to flagging");
                    }
                }
            }
            match data_path_verdict(attached, raid_present, flagged_by_me, strikes_with_this, 3) {
                DataPathAction::Flag => {
                    use kube::api::{Patch, PatchParams};
                    // R4 episode: value = "node|since" — the escalation
                    // clock survives agent AND controller restarts (the old
                    // in-memory debounce reset on every restart, restarting
                    // the starvation). Written once per episode: the Flag
                    // verdict only fires while not yet flagged_by_me.
                    let patch = serde_json::json!({
                        "metadata": { "annotations": { DATA_PATH_LOST_ANNOTATION:
                            format!("{}|{}", self.node_name, crate::replica_sync::now_rfc3339()) } }
                    });
                    if let Err(e) =
                        pvs.patch(&pv_name, &PatchParams::default(), &Patch::Merge(&patch)).await
                    {
                        warn!(volume_id = %pv_name, error = %e, "[DATA_PATH] Failed to annotate PV");
                        continue;
                    }
                    warn!(volume_id = %pv_name, "[DATA_PATH] Volume attached here but its raid is gone — data path lost");
                    self.emit_pv_event(
                        &pv_name,
                        "Warning",
                        "VolumeDataPathLost",
                        &format!(
                            "Volume is attached to {} but its raid bdev is missing there — the \
                             mounted filesystem is failing I/O. Likely an spdk-tgt restart; \
                             bounce the workload pod to restage (or enable rejoin-bounce).",
                            self.node_name
                        ),
                    )
                    .await;
                }
                DataPathAction::Clear => {
                    use kube::api::{Patch, PatchParams};
                    let patch = serde_json::json!({
                        "metadata": { "annotations": { DATA_PATH_LOST_ANNOTATION: null } }
                    });
                    if let Err(e) =
                        pvs.patch(&pv_name, &PatchParams::default(), &Patch::Merge(&patch)).await
                    {
                        warn!(volume_id = %pv_name, error = %e, "[DATA_PATH] Failed to clear annotation");
                        continue;
                    }
                    info!(volume_id = %pv_name, "[DATA_PATH] Data path restored (or attachment left)");
                    self.emit_pv_event(
                        &pv_name,
                        "Normal",
                        "VolumeDataPathRestored",
                        &format!(
                            "Data-path-lost flag cleared by {}: the raid is back (or the \
                             attachment moved)",
                            self.node_name
                        ),
                    )
                    .await;
                }
                DataPathAction::Hold => {}
            }
        }
        strikes.retain(|k, _| still_missing.contains(k));
        Ok(())
    }

    /// Extract replica info from PV volumeAttributes
    fn get_replicas_from_pv(&self, pv: &PersistentVolume) -> Result<Option<Vec<ReplicaInfo>>, Box<dyn std::error::Error + Send + Sync>> {
        crate::replica_sync::replicas_from_pv(pv)
    }

    /// Verify that a local lvol exists and return its bdev name
    async fn verify_local_lvol(&self, lvol_uuid: &str) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        let rpc = json!({
            "method": "bdev_get_bdevs",
            "params": {
                "name": lvol_uuid
            }
        });

        match self.disk_service.call_spdk_rpc(&rpc).await {
            Ok(response) => {
                if let Some(result) = response.get("result") {
                    if let Some(bdevs) = result.as_array() {
                        if !bdevs.is_empty() {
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

    /// Setup NVMe-oF target for a local replica
    /// Creates subsystem, adds namespace, and adds listener (all idempotent)
    /// Delete a phantom raid bdev for `volume_id` on this node, if present
    /// (§3 hygiene). Waits for in-flight examine first so the phantom can't
    /// re-create itself mid-delete; clears on-disk superblocks when the
    /// local SPDK supports it (v26.05+).
    async fn delete_phantom_raid_local(
        &self,
        volume_id: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        // Contract R1: capture the chain generation at decision time (the
        // caller just read the VA); re-checked immediately before the
        // destructive commit below. A bump in between means an attach was
        // granted mid-decision — the raid is about to stop being a phantom.
        let gen_at_decision = match crate::replica_sync::read_chain_generation(
            &self.driver.kube_client,
            volume_id,
        )
        .await
        {
            Ok(g) => g,
            Err(e) => {
                warn!(volume_id, error = %e,
                    "[RECONCILE] chain-gen read failed — skipping phantom hygiene this tick (fail closed)");
                return Ok(());
            }
        };
        let raid_name =
            crate::identity::raid_name(&crate::identity::StagedHandle::new(volume_id));
        let list = json!({ "method": "bdev_raid_get_bdevs", "params": { "category": "all" } });
        let response = self.disk_service.call_spdk_rpc(&list).await?;
        let exists = response
            .get("result")
            .and_then(|r| r.as_array())
            .map(|raids| {
                raids
                    .iter()
                    .any(|r| r.get("name").and_then(|n| n.as_str()) == Some(raid_name.as_str()))
            })
            .unwrap_or(false);
        if !exists {
            return Ok(());
        }

        // Settle async examine before deleting.
        let _ = self
            .disk_service
            .call_spdk_rpc(&json!({ "method": "bdev_wait_for_examine" }))
            .await;

        // clear_sb requires SPDK v26.05+
        let version = self
            .disk_service
            .call_spdk_rpc(&json!({ "method": "spdk_get_version" }))
            .await?;
        let major = version["result"]["fields"]["major"].as_i64().unwrap_or(0);
        let minor = version["result"]["fields"]["minor"].as_i64().unwrap_or(0);
        let clear_sb = major > 26 || (major == 26 && minor >= 5);

        // Contract R3: consumer probe before the delete. A raid with a live
        // frontend here (ublk disk over it, or an export with live
        // controllers) is NOT a phantom whatever the VA says — deleting it
        // hot-removes the block device under a mounted filesystem (D2).
        let agent_probe = {
            let ds = self.disk_service.clone();
            move |req: serde_json::Value| {
                let ds = ds.clone();
                async move { ds.call_spdk_rpc(&req).await }
            }
        };
        let forms = vec![raid_name.clone()];
        let ublk = crate::guarded_destroy::ublk_consumer_of(&agent_probe, &forms)
            .await
            .ok()
            .flatten();
        let exports =
            match crate::guarded_destroy::exports_with_live_controllers(&agent_probe, &forms).await
            {
                Ok(x) => x,
                Err(e) => {
                    warn!(volume_id, error = %e,
                        "[RECONCILE] phantom-raid consumer probe inconclusive — failing closed this tick");
                    return Ok(());
                }
            };
        if let Some(reason) =
            crate::guarded_destroy::raid_delete_verdict(true, ublk, &exports).blocked()
        {
            warn!(volume_id, reason = %reason,
                "[RECONCILE] guarded_destroy blocked phantom-raid delete");
            return Ok(());
        }

        // Contract R1 pre-commit re-check: refuse when the generation moved.
        match crate::replica_sync::read_chain_generation(&self.driver.kube_client, volume_id).await
        {
            Ok(g) if g == gen_at_decision => {}
            Ok(g) => {
                warn!(volume_id, ?gen_at_decision, current = ?g,
                    "[RECONCILE] chain-gen changed mid-decision — attach granted; phantom delete refused this tick");
                return Ok(());
            }
            Err(e) => {
                warn!(volume_id, error = %e,
                    "[RECONCILE] chain-gen re-read failed — phantom delete refused this tick (fail closed)");
                return Ok(());
            }
        }

        let mut params = json!({ "name": raid_name });
        if clear_sb {
            params["clear_sb"] = json!(true);
        }
        self.disk_service
            .call_spdk_rpc(&json!({ "method": crate::guarded_destroy::RPC_BDEV_RAID_DELETE, "params": params }))
            .await?;
        warn!(
            volume_id, clear_sb,
            "[RECONCILE] Deleted phantom raid claiming local replica (§3 hygiene)"
        );
        Ok(())
    }

    /// F49: delete this node's leg export for `volume_id`/`replica_index`
    /// in BOTH id domains (canonical inner + pre-F46 legacy wrapper),
    /// deregistering each NQN from the loss-detector registry FIRST so the
    /// 10s detector cannot re-mint it from a stale entry. The registry
    /// should never hold leg NQNs at all (`seed_exported_nqns_from_spdk`
    /// filters them), but a process that adopted one before that filter
    /// existed may still be mid-flight. Returns the number of subsystems
    /// actually deleted.
    async fn teardown_local_leg_export(
        &self,
        volume_id: &crate::identity::StorageId,
        replica_index: usize,
    ) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
        let candidates = [
            crate::identity::replica_export_nqn(volume_id, replica_index),
            crate::identity::legacy_replica_export_nqn(volume_id, replica_index),
        ];
        let resp = self
            .disk_service
            .call_spdk_rpc(&json!({ "method": "nvmf_get_subsystems" }))
            .await?;
        let live: std::collections::HashSet<&str> = resp
            .get("result")
            .and_then(|r| r.as_array())
            .map(|subs| {
                subs.iter().filter_map(|s| s.get("nqn").and_then(|n| n.as_str())).collect()
            })
            .unwrap_or_default();
        let mut removed = 0usize;
        for nqn in candidates {
            // Deregister unconditionally — a registry entry can outlive its
            // subsystem — but delete only what exists.
            self.exported_targets.lock().await.remove(&nqn);
            if !live.contains(nqn.as_str()) {
                continue;
            }
            self.disk_service
                .call_spdk_rpc(&json!({
                    "method": crate::guarded_destroy::RPC_NVMF_DELETE_SUBSYSTEM,
                    "params": { "nqn": nqn }
                }))
                .await?;
            removed += 1;
        }
        Ok(removed)
    }

    /// `bdev_name` is the live head to export — the identity uuid unless a
    /// catch-up revert recorded an `active_lvol_uuid` override (phase 4).
    async fn setup_nvmeof_target_for_replica(
        &self,
        volume_id: &str,
        replica_index: usize,
        replica: &ReplicaInfo,
        bdev_name: &str,
        attached_node: Option<&str>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        // Same mint as the driver's leg-attach path: inner-domain
        // `replica_export_nqn` (normalizes the wrapper volumeHandle this
        // reconcile is keyed on — pre-F46 this site resurrected the
        // wrapper shape while catch-up admitted legs under the inner one,
        // F45 S3), resolved through the transition belt so a leg still
        // served by a pre-unification export is adopted, not re-minted
        // against its own claim.
        let nqn = crate::nvmeof_export::resolve_replica_export_nqn(
            &self.disk_service,
            volume_id,
            replica_index,
            bdev_name,
            &[&replica.lvol_name],
        )
        .await
        .map_err(|e| format!("leg-export NQN resolve failed: {}", e))?;

        debug!(nqn, "[RECONCILE] Setting up NVMe-oF target");

        // This node's leg address, for the listener
        let node_ip = self.own_leg_ip().await
            .map_err(|e| format!("Failed to get this node's leg address: {}", e))?;

        let target_port = self.driver.nvmeof_target_port;
        let transport = &self.driver.nvmeof_transport;

        // Convergent export: completes any partial state (subsystem without
        // ns, ns without listener, ...) instead of bailing out or failing on
        // duplicates. The old early-return on "subsystem exists" left empty
        // subsystems unexported forever (phase 0 fix).
        //
        // Fencing: the VolumeAttachment is the authority on which node may
        // consume this volume right now (resolved by the caller). Unattached
        // → default-closed (empty host list); the next NodeStage admits
        // itself.
        let allowed: Option<Vec<String>> = if crate::nvmeof_export::fencing_enabled() {
            let hosts = match attached_node {
                Some(consumer) => vec![crate::nvmeof_export::flint_host_nqn(consumer)],
                None => vec![],
            };
            Some(hosts)
        } else {
            None
        };
        let spec = crate::nvmeof_export::ExportSpec {
            nqn: &nqn,
            bdev_name,
            bdev_aliases: &[&replica.lvol_name],
            trtype: transport,
            traddr: &node_ip,
            trsvcid: target_port,
            allowed_hosts: allowed.as_deref(),
            ns_identity: None,
            ptpl_file: None,
            cntlid_band: None,
        };
        crate::nvmeof_export::ensure_export(&self.disk_service, &spec)
            .await
            .map_err(|e| format!("Failed to ensure NVMe-oF export for {}: {}", nqn, e))?;

        // NOTE: this is the MULTI-replica export path (ns_identity: None,
        // consumed by a remote SPDK raid bdev). It is NOT tracked in the #1
        // registry — the loss-detector re-exports with kernel-facing
        // stable-ns semantics, wrong here; the 60s reconcile_replica_targets
        // owns re-export for replica volumes.

        debug!(nqn, "[RECONCILE] NVMe-oF target ready");
        Ok(())
    }

    /// Node currently attached to this volume per its VolumeAttachment, if any.
    /// NOTE: collapses API errors into "unattached" — convergence paths that
    /// treat None as retry-later may use it, but DESTRUCTIVE decisions must
    /// use [`Self::get_attached_node_checked`] (an API error reading as
    /// "unattached" was the delete_phantom_raid_local fail-open, C4).
    async fn get_attached_node(&self, volume_id: &str) -> Option<String> {
        self.get_attached_node_checked(volume_id).await.ok().flatten()
    }

    /// VolumeAttachment owner with the error surfaced: Ok(None) means
    /// verifiably unattached; Err means the lookup FAILED and no destructive
    /// conclusion may be drawn from it.
    async fn get_attached_node_checked(&self, volume_id: &str) -> Result<Option<String>, String> {
        use k8s_openapi::api::storage::v1::VolumeAttachment;
        let vas: Api<VolumeAttachment> = Api::all(self.driver.kube_client.clone());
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

    /// PV names (VolumeAttachment sources) attached to THIS node, from one
    /// list. Err means the lookup FAILED: the set is unknown, not empty.
    async fn volumes_attached_here(&self) -> Result<std::collections::HashSet<String>, String> {
        use k8s_openapi::api::storage::v1::VolumeAttachment;
        let vas: Api<VolumeAttachment> = Api::all(self.driver.kube_client.clone());
        let list = vas
            .list(&ListParams::default())
            .await
            .map_err(|e| format!("VolumeAttachment list failed: {e}"))?;
        Ok(list
            .items
            .into_iter()
            .filter(|va| va.spec.node_name == self.node_name)
            .filter(|va| va.status.as_ref().map(|s| s.attached).unwrap_or(false))
            .filter_map(|va| va.spec.source.persistent_volume_name)
            .collect())
    }

    /// Contract R3: node-local ublk-stop guard — the F37 kernel opener probe
    /// ("never reap blind") applied to EVERY stop path. A missing /dev node
    /// reads Free deliberately: SPDK-side cleanup of a DEAD device must
    /// proceed so the DEL_DEV ladder rung stays reachable.
    fn guard_ublk_stop(ublk_id: u32) -> crate::guarded_destroy::Verdict {
        use crate::guarded_destroy::Verdict;
        match Self::ublk_opener_state(ublk_id) {
            UblkOpenerState::Free => Verdict::Allow,
            UblkOpenerState::Busy => Verdict::Refuse(format!(
                "guarded_destroy: ublk disk {} has live opener(s) — stopping it EIOs the \
                 consumer above; unmount first (ghost-mount sweep) or let unstage order it",
                ublk_id
            )),
            UblkOpenerState::Unknown => Verdict::Defer(format!(
                "guarded_destroy: ublk disk {} opener probe inconclusive — failing closed \
                 (never reap blind)",
                ublk_id
            )),
        }
    }
}

// Request/Response types for dashboard compatibility
#[derive(Debug, serde::Serialize, serde::Deserialize, utoipa::ToSchema)]
pub struct DiskSetupRequest {
    pub disks: Option<Vec<String>>,           // For /api/disks/setup
    pub pci_addresses: Option<Vec<String>>,   // For /api/disks/initialize
    pub force_unmount: Option<bool>,
    pub backup_data: Option<bool>,
}

/// Disk row served by POST /api/disks/status — the Disk Setup tab's source.
/// Several fields are fixed compatibility values the agent fabricates for the
/// frontend (vendor ids, empty serial, numa 0); typed here so the generated
/// OpenAPI spec documents what is actually sent.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct NodeDiskStatus {
    pub pci_address: String,
    pub device_name: String,
    pub size_bytes: u64,
    pub model: String,
    pub healthy: bool,
    pub vendor_id: String,
    pub device_id: String,
    pub subsystem_vendor_id: String,
    pub subsystem_device_id: String,
    pub numa_node: u32,
    pub driver: String,
    pub serial: String,
    pub firmware_version: String,
    pub namespace_id: u32,
    pub mounted_partitions: Vec<String>,
    pub filesystem_type: Option<String>,
    pub is_system_disk: bool,
    pub spdk_ready: bool,
    pub driver_ready: bool,
    pub blobstore_initialized: bool,
    pub discovered_at: String,
    pub free_space: u64,
    pub temperature: Option<f64>,
    pub error_count: u64,
}

/// Disk row served by POST /api/disks/uninitialized — same compatibility
/// shape minus the status-only telemetry fields.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct NodeDiskListing {
    pub pci_address: String,
    pub device_name: String,
    pub size_bytes: u64,
    pub model: String,
    pub healthy: bool,
    pub vendor_id: String,
    pub device_id: String,
    pub subsystem_vendor_id: String,
    pub subsystem_device_id: String,
    pub numa_node: u32,
    pub driver: String,
    pub serial: String,
    pub firmware_version: String,
    pub namespace_id: u32,
    pub mounted_partitions: Vec<String>,
    pub filesystem_type: Option<String>,
    pub is_system_disk: bool,
    pub spdk_ready: bool,
    pub driver_ready: bool,
    pub blobstore_initialized: bool,
    pub discovered_at: String,
}

#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct NodeDisksStatusResponse {
    pub node: String,
    pub disks: Vec<NodeDiskStatus>,
    pub last_updated: String,
}

#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct UninitializedDisksResponse {
    pub success: bool,
    pub node: String,
    pub uninitialized_disks: Vec<NodeDiskListing>,
    pub count: usize,
}

/// Per-disk outcome shape for setup/initialize/reset. `failed_disks` holds
/// PCI addresses only — human-readable causes ride in `warnings`.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct DiskSetupResponse {
    pub success: bool,
    pub setup_disks: Vec<String>,
    pub failed_disks: Vec<String>,
    pub warnings: Vec<String>,
    pub completed_at: String,
}

/// Agent-level failure envelope (also produced by the dashboard proxy when
/// an agent is unreachable).
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct NodeAgentError {
    pub success: bool,
    pub error: String,
}

impl DiskSetupRequest {
    pub fn get_disks(&self) -> Vec<String> {
        self.disks.clone()
            .or_else(|| self.pci_addresses.clone())
            .unwrap_or_default()
    }
}

// Make MinimalNodeAgent cloneable for use in warp handlers
impl Clone for NodeAgent {
    fn clone(&self) -> Self {
        Self {
            node_name: self.node_name.clone(),
            node_uid: self.node_uid.clone(),
            spdk_socket_path: self.spdk_socket_path.clone(),
            disk_service: self.disk_service.clone(),
            driver: self.driver.clone(),
            orphan_strikes: self.orphan_strikes.clone(),
            data_path_strikes: self.data_path_strikes.clone(),
            data_path_raid_seen: self.data_path_raid_seen.clone(),
            data_path_warned: self.data_path_warned.clone(),
            controller_reap_strikes: self.controller_reap_strikes.clone(),
            exported_targets: self.exported_targets.clone(),
            expected_ublk: self.expected_ublk.clone(),
            expected_remote: self.expected_remote.clone(),
        }
    }
}

// Request/Response types for HTTP API
#[derive(Debug, Serialize, Deserialize)]
pub struct InitializeBlobstoreRequest {
    pub pci_address: String,
}

#[derive(Debug, Serialize, Deserialize, utoipa::ToSchema)]
pub struct DeleteDiskRequest {
    pub pci_address: String,
}

/// Outcome of deleting a disk's LVS (the inverse of setup/initialize).
/// A refusal while lvols still exist comes back as 409 with the reason in
/// `error`; deleting an uninitialized disk is a successful no-op.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct DiskDeleteResponse {
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub completed_at: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CreateLvolRequest {
    pub lvs_name: String,
    pub volume_id: String,
    pub size_bytes: u64,
    #[serde(default = "default_thin_provision")]
    pub thin_provision: bool,
}

fn default_thin_provision() -> bool {
    true
}

#[derive(Debug, Serialize, Deserialize)] 
pub struct DeleteLvolRequest {
    pub lvol_uuid: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ResizeLvolRequest {
    pub lvol_uuid: String,
    pub new_size_bytes: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CreateMemoryDiskRequest {
    pub name: String,
    pub size_mb: u64,
    #[serde(default)]
    pub block_size: Option<u32>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DeleteMemoryDiskRequest {
    pub name: String,
}

#[cfg(test)]
mod f37_tests {
    use super::NodeAgent;
    use std::collections::HashMap;

    fn live(entries: &[(u32, &str)]) -> HashMap<u32, String> {
        entries.iter().map(|(id, b)| (*id, b.to_string())).collect()
    }

    #[test]
    fn stranger_on_same_bdev_is_found() {
        // The drill 3.2 shape: old id 0 lingers on the raid bdev the new
        // id 1 serves.
        let l = live(&[(0, "raid_pvc_x"), (1, "raid_pvc_x")]);
        assert_eq!(NodeAgent::ublk_same_bdev_strangers(1, "raid_pvc_x", &l), vec![0]);
    }

    #[test]
    fn own_id_is_never_a_stranger() {
        let l = live(&[(1, "raid_pvc_x")]);
        assert!(NodeAgent::ublk_same_bdev_strangers(1, "raid_pvc_x", &l).is_empty());
    }

    #[test]
    fn other_bdevs_are_not_ours_to_touch() {
        let l = live(&[(0, "raid_pvc_OTHER"), (2, "lvol_y")]);
        assert!(NodeAgent::ublk_same_bdev_strangers(1, "raid_pvc_x", &l).is_empty());
    }

    #[test]
    fn multiple_strangers_reap_in_deterministic_order() {
        let l = live(&[(7, "raid_pvc_x"), (3, "raid_pvc_x"), (1, "raid_pvc_x")]);
        assert_eq!(
            NodeAgent::ublk_same_bdev_strangers(1, "raid_pvc_x", &l),
            vec![3, 7]
        );
    }

    #[test]
    fn empty_live_map_is_a_no_op() {
        let l = live(&[]);
        assert!(NodeAgent::ublk_same_bdev_strangers(1, "raid_pvc_x", &l).is_empty());
    }
}

#[cfg(test)]
mod rehydrate_tests {
    use super::NodeAgent;
    use serde_json::json;

    fn sub(ns_bdev: Option<&str>, traddr: Option<&str>, hosts: &[&str], any_host: bool) -> serde_json::Value {
        json!({
            "nqn": "nqn.2024-11.com.flint:volume:pvc-x",
            "namespaces": ns_bdev.map(|b| vec![json!({"nsid": 1, "bdev_name": b, "uuid": "u"})]).unwrap_or_default(),
            "listen_addresses": traddr.map(|a| vec![json!({"trtype": "TCP", "traddr": a, "trsvcid": "4420"})]).unwrap_or_default(),
            "hosts": hosts.iter().map(|h| json!({"nqn": h})).collect::<Vec<_>>(),
            "allow_any_host": any_host,
        })
    }

    #[test]
    fn absent_subsystem_is_not_satisfied() {
        assert!(!NodeAgent::export_satisfied(None, None, "tcp", "127.0.0.1", None));
    }

    #[test]
    fn complete_export_is_satisfied() {
        let s = sub(Some("lvol1"), Some("127.0.0.1"), &["hostA"], false);
        assert!(NodeAgent::export_satisfied(Some(&s), None, "tcp", "127.0.0.1", Some("hostA")));
        assert!(NodeAgent::export_satisfied(Some(&s), Some("lvol1"), "tcp", "127.0.0.1", Some("hostA")));
    }

    #[test]
    fn missing_namespace_or_listener_fails() {
        let no_ns = sub(None, Some("127.0.0.1"), &["hostA"], false);
        assert!(!NodeAgent::export_satisfied(Some(&no_ns), None, "tcp", "127.0.0.1", Some("hostA")));
        let no_listener = sub(Some("lvol1"), None, &["hostA"], false);
        assert!(!NodeAgent::export_satisfied(Some(&no_listener), None, "tcp", "127.0.0.1", Some("hostA")));
    }

    #[test]
    fn wrong_listener_addr_fails() {
        // A loopback-only export does NOT satisfy a cross-node consumer
        // that needs the node-IP listener (and vice versa).
        let s = sub(Some("lvol1"), Some("127.0.0.1"), &["hostA"], false);
        assert!(!NodeAgent::export_satisfied(Some(&s), None, "tcp", "172.31.3.30", Some("hostA")));
    }

    /// A leg moved to RDMA is not served by the TCP listener it had on the
    /// same address: the rehydrate pass must converge it, not skip it.
    #[test]
    fn wrong_listener_transport_fails() {
        let s = sub(Some("lvol1"), Some("192.168.50.1"), &["hostA"], false);
        assert!(NodeAgent::export_satisfied(Some(&s), None, "tcp", "192.168.50.1", Some("hostA")));
        assert!(!NodeAgent::export_satisfied(Some(&s), None, "rdma", "192.168.50.1", Some("hostA")));
        let mut r = s.clone();
        r["listen_addresses"][0]["trtype"] = json!("RDMA");
        assert!(NodeAgent::export_satisfied(Some(&r), None, "rdma", "192.168.50.1", Some("hostA")));
    }

    #[test]
    fn wrong_fence_fails_but_any_host_passes() {
        // Fence still pointing at the previous consumer must trigger a
        // converge (the F8 cross-node move case).
        let s = sub(Some("lvol1"), Some("127.0.0.1"), &["hostOld"], false);
        assert!(!NodeAgent::export_satisfied(Some(&s), None, "tcp", "127.0.0.1", Some("hostNew")));
        let open = sub(Some("lvol1"), Some("127.0.0.1"), &[], true);
        assert!(NodeAgent::export_satisfied(Some(&open), None, "tcp", "127.0.0.1", Some("hostNew")));
    }

    #[test]
    fn wrong_bdev_fails() {
        // The namespace exists but points at a stale bdev (lvol was
        // re-created) — not satisfied, ensure_export must converge it.
        let s = sub(Some("stale"), Some("127.0.0.1"), &["hostA"], false);
        assert!(!NodeAgent::export_satisfied(Some(&s), Some("lvol1"), "tcp", "127.0.0.1", Some("hostA")));
    }

    #[test]
    fn backend_selector_mirrors_create_block_device() {
        // create_block_device: "nvmeof" is the ONLY value selecting the
        // loopback backend; unset/anything-else means ublk.
        assert!(NodeAgent::backend_is_ublk_value(None));
        assert!(NodeAgent::backend_is_ublk_value(Some("ublk")));
        assert!(NodeAgent::backend_is_ublk_value(Some("garbage")));
        assert!(!NodeAgent::backend_is_ublk_value(Some("nvmeof")));
    }

    #[test]
    fn parse_ublk_disks_reads_rpc_shape() {
        // Real `ublk_get_disks` items carry `id` + `bdev_name` (+ extras).
        let r = json!([
            {"ublk_device": "/dev/ublkb7", "id": 7, "queue_depth": 512, "num_queues": 4, "bdev_name": "lvolA"},
            {"ublk_device": "/dev/ublkb9", "id": 9, "bdev_name": "nvme_x_n1"}
        ]);
        let m = NodeAgent::parse_ublk_disks(Some(&r));
        assert_eq!(m.len(), 2);
        assert_eq!(m.get(&7).map(String::as_str), Some("lvolA"));
        assert_eq!(m.get(&9).map(String::as_str), Some("nvme_x_n1"));
    }

    #[test]
    fn parse_ublk_disks_accepts_config_dump_spelling_and_skips_partials() {
        // Config-dump entries say `ublk_id`; entries missing an id or bdev
        // must be skipped, not panic or map to junk.
        let r = json!([
            {"ublk_id": 3, "bdev_name": "b3"},
            {"id": 4},
            {"bdev_name": "orphan"}
        ]);
        let m = NodeAgent::parse_ublk_disks(Some(&r));
        assert_eq!(m.len(), 1);
        assert_eq!(m.get(&3).map(String::as_str), Some("b3"));
    }

    #[test]
    fn parse_ublk_disks_tolerates_absent_or_non_array() {
        assert!(NodeAgent::parse_ublk_disks(None).is_empty());
        let not_array = json!({"unexpected": true});
        assert!(NodeAgent::parse_ublk_disks(Some(&not_array)).is_empty());
    }

    // -- resolve_ublk_delete_id: the F32 unstage-leak fix ------------------

    fn live(pairs: &[(u32, &str)]) -> std::collections::HashMap<u32, String> {
        pairs.iter().map(|(id, b)| (*id, b.to_string())).collect()
    }

    /// F32 reproduction: the drill-3.3b shape. The disk serves at the
    /// agent-allocated id 0; the caller's id is the 20-bit volume-id hash
    /// (638946). The old code stopped the hash id — a silent no-op that
    /// leaked the real disk. The bdev match must win.
    #[test]
    fn f32_bdev_match_beats_the_stale_hash_id() {
        let l = live(&[(0, "0ed42595-c545-403b-819d-fafc78252a26")]);
        assert_eq!(
            NodeAgent::resolve_ublk_delete_id(
                Some(638946),
                Some("0ed42595-c545-403b-819d-fafc78252a26"),
                Some(&l)
            ),
            Some(0),
            "must stop the SERVING id, not the caller's hash id"
        );
    }

    /// When nothing serves the bdev, there is nothing to stop — the
    /// caller's id must NOT be used as a fallback (it may belong to an
    /// unrelated volume's disk; a hash collision away from a wrong kill).
    #[test]
    fn no_serving_disk_means_nothing_to_stop() {
        let l = live(&[(1, "some-other-lvol")]);
        assert_eq!(
            NodeAgent::resolve_ublk_delete_id(Some(638946), Some("gone-lvol"), Some(&l)),
            None
        );
        // Empty snapshot: same answer.
        let empty = live(&[]);
        assert_eq!(
            NodeAgent::resolve_ublk_delete_id(Some(7), Some("gone-lvol"), Some(&empty)),
            None
        );
    }

    /// Snapshot unavailable (RPC failed / fresh tgt): best-effort fall
    /// back to the requested id — refusing entirely would leak on the
    /// only path where we genuinely cannot know better.
    #[test]
    fn snapshot_unavailable_falls_back_to_requested_id() {
        assert_eq!(
            NodeAgent::resolve_ublk_delete_id(Some(4), Some("lvolX"), None),
            Some(4)
        );
    }

    /// Legacy id-only requests are untouched by the hardening.
    #[test]
    fn id_only_requests_pass_through() {
        let l = live(&[(2, "lvolY")]);
        assert_eq!(NodeAgent::resolve_ublk_delete_id(Some(2), None, Some(&l)), Some(2));
        assert_eq!(NodeAgent::resolve_ublk_delete_id(None, None, Some(&l)), None);
    }

    // -- orphan_initiator_sessions: the nvmeof `connecting` leak -----------

    fn sess(triples: &[(&str, &str, &str)]) -> Vec<(String, String, String)> {
        triples
            .iter()
            .map(|(c, n, s)| (c.to_string(), n.to_string(), s.to_string()))
            .collect()
    }

    /// Reproduction of the phase-3 leak (artifact: `pvc-ca414215…` stuck
    /// `connecting` two drills after its volume was deleted): a fabrics
    /// session whose PV is gone and whose controller is reconnect-looping
    /// must be reaped.
    #[test]
    fn leak_shape_connecting_and_pv_gone_is_reaped() {
        let nqn = crate::identity::volume_nqn("pvc-ca414215-3370-4094-bed9-cf6fdcd95a09");
        let s = sess(&[("nvme1", nqn.as_str(), "connecting")]);
        let reaped = NodeAgent::orphan_initiator_sessions(&s, |_| false);
        assert_eq!(reaped, vec![nqn]);
    }

    /// A live session is NEVER reaped, even when the PV lookup says gone —
    /// deletion-in-flight belongs to NodeUnstage; the reaper only takes
    /// over once the subsystem drops and the state degrades.
    #[test]
    fn live_session_is_left_alone_even_without_pv() {
        let nqn = crate::identity::volume_nqn("pvc-x");
        let s = sess(&[("nvme1", nqn.as_str(), "live")]);
        assert!(NodeAgent::orphan_initiator_sessions(&s, |_| false).is_empty());
    }

    /// A `connecting` session whose PV still exists is a normal reconnect
    /// window (spdk-tgt restart) — not a leak.
    #[test]
    fn reconnect_window_with_live_pv_is_not_a_leak() {
        let nqn = crate::identity::volume_nqn("pvc-x");
        let s = sess(&[("nvme1", nqn.as_str(), "connecting")]);
        assert!(NodeAgent::orphan_initiator_sessions(&s, |_| true).is_empty());
    }

    /// Foreign NQNs (non-flint) are never candidates, whatever their
    /// state — the reaper must not touch sessions it does not own.
    #[test]
    fn foreign_nqns_are_never_reaped() {
        let s = sess(&[
            ("nvme1", "nqn.2019-08.org.qemu:whatever", "connecting"),
            ("nvme2", "nqn.2024-11.com.flint:hotrejoin:pvc-x", "connecting"),
        ]);
        assert!(NodeAgent::orphan_initiator_sessions(&s, |_| false).is_empty());
    }

    /// Backing-handle NQNs (`…:volume:nfs-server-<id>` — the RWX local
    /// hop) must be judged by the SYNTHETIC PV's name, not the handle:
    /// judging by handle would 404 on every live backing volume and reap
    /// its session (the F32 identity bug all over again).
    #[test]
    fn backing_handle_sessions_judge_the_synthetic_pv() {
        let handle = crate::identity::backing_handle("pvc-e13acd1b");
        let nqn = crate::identity::volume_nqn(&handle);
        let s = sess(&[("nvme1", nqn.as_str(), "connecting")]);
        // PV set contains ONLY the synthetic name: session must survive.
        let alive = NodeAgent::orphan_initiator_sessions(&s, |pv| pv == "flint-nfs-pv-pvc-e13acd1b");
        assert!(alive.is_empty(), "live backing volume's session must not be reaped");
        // Synthetic PV gone → reap.
        let reaped = NodeAgent::orphan_initiator_sessions(&s, |_| false);
        assert_eq!(reaped, vec![nqn]);
    }

    // -- stale_duplicate_controllers: the nvmeof 3.3b post-restart wart ----

    /// Reproduction of the runy2 nvmeof 3.3b shape: after the tgt
    /// restart the initiator reconnected on a fresh controller while the
    /// old one lingered `connecting` for the SAME subsystem. The stale
    /// duplicate must be disconnected; the live sibling must survive.
    #[test]
    fn stale_duplicate_next_to_live_sibling_is_reaped() {
        let nqn = crate::identity::volume_nqn("pvc-2e26b8cd-c749-45ff-9ebf-700660c0a9fe");
        let s = sess(&[
            ("nvme2", nqn.as_str(), "connecting"),
            ("nvme3", nqn.as_str(), "live"),
        ]);
        assert_eq!(NodeAgent::stale_duplicate_controllers(&s), vec!["nvme2".to_string()]);
    }

    /// A LONE non-live controller is never a duplicate — that's either a
    /// normal reconnect window or the orphan pass's PV-gated business.
    /// Duplicate reaping without a live sibling would cut the only path.
    #[test]
    fn lone_connecting_controller_is_not_a_duplicate() {
        let nqn = crate::identity::volume_nqn("pvc-x");
        let s = sess(&[("nvme2", nqn.as_str(), "connecting")]);
        assert!(NodeAgent::stale_duplicate_controllers(&s).is_empty());
    }

    /// Two live controllers (multipath) are healthy — nothing to reap;
    /// and a non-live controller for a DIFFERENT subsystem is untouched
    /// by another volume's live sibling.
    #[test]
    fn live_pairs_and_cross_subsystem_states_are_untouched() {
        let a = crate::identity::volume_nqn("pvc-a");
        let b = crate::identity::volume_nqn("pvc-b");
        let s = sess(&[
            ("nvme1", a.as_str(), "live"),
            ("nvme2", a.as_str(), "live"),
            ("nvme3", b.as_str(), "connecting"),
        ]);
        assert!(NodeAgent::stale_duplicate_controllers(&s).is_empty());
    }

    // -- is_dead_ublk_device_error: the runy2 DEAD-device edge -------------

    /// The live incident shape: recover AND start both ENODEV — must
    /// classify as a dead device so the detector escalates with the
    /// runbook instead of warn-looping forever.
    #[test]
    fn dead_ublk_device_error_is_classified() {
        let e = "ublk_start_disk 2 (ba42e504-f66d-43d3-b113-a27ef811dce8): \
                 SPDK RPC call 'ublk_start_disk' failed: SPDK RPC error: \
                 Code=-19 Msg=No such device [recover: SPDK RPC call \
                 'ublk_recover_disk' failed: SPDK RPC error: Code=-19 \
                 Msg=No such device]";
        assert!(NodeAgent::is_dead_ublk_device_error(e));
    }

    /// A fresh-start ENODEV alone (no recover attempt — device node
    /// absent) is the ordinary lvol-not-loaded-yet race, NOT a dead
    /// device; same for a recover-tail with a non-ENODEV start error.
    #[test]
    fn single_enodev_or_mixed_errors_are_not_dead_device() {
        assert!(!NodeAgent::is_dead_ublk_device_error(
            "ublk_start_disk 2 (b): SPDK RPC error: Code=-19 Msg=No such device"
        ));
        assert!(!NodeAgent::is_dead_ublk_device_error(
            "ublk_start_disk 2 (b): Code=-17 Msg=File exists [recover: \
             Code=-19 Msg=No such device]"
        ));
    }

    /// F-residual (runz 2026-07-21): the EPERM-recover variant — recover
    /// answers "Operation not permitted" while start ENODEVs. Same dead
    /// device, must still route to the DEL_DEV escape.
    #[test]
    fn eperm_recover_variant_is_dead_device() {
        let e = "ublk_start_disk 0 (raid_nfs-server-x): SPDK RPC call \
                 'ublk_start_disk' failed: SPDK RPC error: Code=-19 \
                 Msg=No such device [recover: SPDK RPC call \
                 'ublk_recover_disk' failed: SPDK RPC error: Code=-1 \
                 Msg=Operation not permitted]";
        assert!(NodeAgent::is_dead_ublk_device_error(e));
        // But EPERM WITHOUT a start-ENODEV (e.g. a transient permission
        // blip on an otherwise-fine device) is not classified dead.
        assert!(!NodeAgent::is_dead_ublk_device_error(
            "ublk_start_disk 0 (b): Code=-17 Msg=File exists [recover: \
             Code=-1 Msg=Operation not permitted]"
        ));
    }
}

#[cfg(test)]
mod monitor_gate_tests {
    // The raid-health monitor records only for the consumer's raid, the one
    // on the node its VolumeAttachment names. Driven end to end through
    // monitor_raid_health: a fake SPDK socket serves the raid, a fake API
    // server serves the PV and the attachments and keeps every PV write.
    use super::NodeAgent;
    use crate::replica_sync::{
        SyncState, VolumeSyncRecord, REPLICAS_ATTRIBUTE, REPLICA_COUNT_ATTRIBUTE,
        SYNC_STATE_ANNOTATION,
    };
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    pub(super) const ME: &str = "node-a";

    /// SPDK answering every call with `raids` (the monitor's one call is
    /// bdev_raid_get_bdevs).
    fn fake_spdk(dir: &std::path::Path, raids: Value) -> String {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let sock = dir.join("spdk.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let raids = raids.clone();
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut line = String::new();
                    // The client's connect probe closes without a request.
                    if BufReader::new(r).read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let id = serde_json::from_str::<Value>(&line).unwrap()["id"].clone();
                    let reply = json!({"jsonrpc": "2.0", "id": id, "result": raids});
                    let _ = w.write_all(format!("{reply}\n").as_bytes()).await;
                });
            }
        });
        sock.to_string_lossy().into_owned()
    }

    pub(super) fn status(code: u16) -> Value {
        json!({"kind": "Status", "apiVersion": "v1", "metadata": {}, "status": "Failure",
               "message": "fake", "reason": "fake", "code": code})
    }

    /// An API server holding `pvs`; the attachment list is `vas`, or a 500
    /// when None. Every PV PATCH body lands in the returned log.
    fn fake_api(
        pvs: Vec<Value>,
        vas: Option<Vec<Value>>,
    ) -> (kube::Client, Arc<Mutex<Vec<Value>>>) {
        let (client, api) = fake_api_with(pvs, vas, 200);
        (client, api.writes)
    }

    /// What [`fake_api_with`] saw: the PV PATCH bodies it took, the events
    /// posted, and how many requests came at all.
    #[derive(Clone)]
    pub(super) struct ApiLog {
        pub writes: Arc<Mutex<Vec<Value>>>,
        pub events: Arc<Mutex<Vec<Value>>>,
        pub requests: Arc<std::sync::atomic::AtomicUsize>,
    }

    /// [`fake_api`], answering a PV PATCH with `patch_code` (a failed write
    /// is not logged).
    pub(super) fn fake_api_with(
        pvs: Vec<Value>,
        vas: Option<Vec<Value>>,
        patch_code: u16,
    ) -> (kube::Client, ApiLog) {
        use http_body_util::BodyExt;
        let api = ApiLog {
            writes: Arc::new(Mutex::new(Vec::new())),
            events: Arc::new(Mutex::new(Vec::new())),
            requests: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };
        let seen = api.clone();
        let svc = tower::service_fn(move |req: http::Request<kube::client::Body>| {
            let (pvs, vas, seen) = (pvs.clone(), vas.clone(), seen.clone());
            async move {
                seen.requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let log = seen.writes;
                let (method, path) = (req.method().to_string(), req.uri().path().to_string());
                let body = req.into_body().collect().await.unwrap().to_bytes();
                let pv = path
                    .strip_prefix("/api/v1/persistentvolumes/")
                    .and_then(|name| pvs.iter().find(|p| p["metadata"]["name"] == name).cloned());
                let (code, out) = match (method.as_str(), path.as_str(), pv) {
                    ("GET", "/apis/storage.k8s.io/v1/volumeattachments", _) => match vas {
                        Some(items) => {
                            let list = json!({"apiVersion": "storage.k8s.io/v1",
                                "kind": "VolumeAttachmentList", "metadata": {}, "items": items});
                            (200, list)
                        }
                        None => (500, status(500)),
                    },
                    ("GET", _, Some(pv)) => (200, pv),
                    ("PATCH", _, Some(_)) if patch_code != 200 => (patch_code, status(patch_code)),
                    ("PATCH", _, Some(pv)) => {
                        log.lock().unwrap().push(serde_json::from_slice(&body).unwrap());
                        (200, pv)
                    }
                    ("POST", p, _) if p.ends_with("/events") => {
                        let event: Value = serde_json::from_slice(&body).unwrap();
                        seen.events.lock().unwrap().push(event.clone());
                        (201, event)
                    }
                    _ => (404, status(404)),
                };
                Ok::<_, std::convert::Infallible>(
                    http::Response::builder()
                        .status(code)
                        .header("content-type", "application/json")
                        .body(http_body_util::Full::new(bytes::Bytes::from(out.to_string())))
                        .unwrap(),
                )
            }
        });
        (kube::Client::new(svc, "default"), api)
    }

    fn replica(node: &str, uuid: &str) -> Value {
        json!({"node_name": node, "node_uid": "", "disk_pci_address": "", "lvol_uuid": uuid,
               "lvol_name": format!("lvol-{uuid}"), "lvs_name": "lvs", "nqn": null,
               "target_ip": null, "target_port": null, "health": "online"})
    }

    /// A three-replica user PV with no sync record yet: every leg seeds
    /// in_sync.
    pub(super) fn pv(name: &str) -> Value {
        let replicas =
            json!([replica("node-a", "u-a"), replica("node-b", "u-b"), replica("node-c", "u-c")]);
        json!({"apiVersion": "v1", "kind": "PersistentVolume",
               "metadata": {"name": name, "resourceVersion": "7"},
               "spec": {"accessModes": ["ReadWriteOnce"], "csi": {
                   "driver": "disk.csi.chert.us", "volumeHandle": name,
                   "volumeAttributes": {REPLICA_COUNT_ATTRIBUTE: "3",
                                        REPLICAS_ATTRIBUTE: replicas.to_string()}}}})
    }

    /// Online on node-a's local leg alone, the two remote legs gone: a
    /// consumer's raid after two leg failures, or a zombie's after the new
    /// consumer's export fence shut it out.
    fn raid(handle: &str) -> Value {
        json!([{"name": format!("raid_{handle}"), "state": "online", "num_base_bdevs": 3,
                "base_bdevs_list": [
                    {"name": "u-a", "uuid": "u-a", "is_configured": true},
                    {"name": null, "uuid": null, "is_configured": false},
                    {"name": null, "uuid": null, "is_configured": false}]}])
    }

    pub(super) fn va(pv: &str, node: &str, attached: bool) -> Value {
        json!({"apiVersion": "storage.k8s.io/v1", "kind": "VolumeAttachment",
               "metadata": {"name": format!("csi-{pv}-{node}")},
               "spec": {"attacher": "disk.csi.chert.us", "nodeName": node,
                        "source": {"persistentVolumeName": pv}},
               "status": {"attached": attached}})
    }

    /// One monitor tick on node-a; every PV write it made.
    async fn tick(raids: Value, pvs: Vec<Value>, vas: Option<Vec<Value>>) -> Vec<Value> {
        let dir = tempfile::tempdir().unwrap();
        let sock = fake_spdk(dir.path(), raids);
        let (client, writes) = fake_api(pvs, vas);
        let driver = crate::driver::SpdkCsiDriver::new(
            client,
            "default".into(),
            ME.into(),
            String::new(),
            "tcp".into(),
            4420,
        );
        let agent = NodeAgent::new(ME.into(), sock, Arc::new(driver));
        agent.monitor_raid_health().await.expect("the tick runs");
        let writes = writes.lock().unwrap().clone();
        writes
    }

    /// The sync record a PV write carries, if it is a record write.
    pub(super) fn record_of(write: &Value) -> Option<VolumeSyncRecord> {
        let s = write["metadata"]["annotations"][SYNC_STATE_ANNOTATION].as_str()?;
        Some(VolumeSyncRecord::from_annotation(s).unwrap())
    }

    pub(super) fn state(rec: &VolumeSyncRecord, uuid: &str) -> SyncState {
        rec.get(uuid).unwrap().sync_state
    }

    #[tokio::test]
    async fn the_consumers_raid_marks_its_missing_legs_stale() {
        // The positive control: attached here, the two missing legs are
        // recorded stale and the PV is annotated degraded.
        let vas = vec![va("pvc-1", ME, true)];
        let writes = tick(raid("pvc-1"), vec![pv("pvc-1")], Some(vas)).await;
        let rec = writes.iter().find_map(record_of).expect("a sync record write");
        assert_eq!(state(&rec, "u-a"), SyncState::InSync);
        assert_eq!(state(&rec, "u-b"), SyncState::Stale);
        assert_eq!(state(&rec, "u-c"), SyncState::Stale);
        let health =
            |w: &Value| !w["metadata"]["annotations"]["disk.chert.us/replica-health"].is_null();
        assert!(writes.iter().any(health), "{writes:?}");
    }

    #[tokio::test]
    async fn a_raid_on_a_node_the_volume_has_left_records_nothing() {
        // The zombie: the volume is attached to node-b now, and the legs
        // this raid lost are the ones node-b serves from.
        let vas = vec![va("pvc-1", "node-b", true)];
        let writes = tick(raid("pvc-1"), vec![pv("pvc-1")], Some(vas)).await;
        assert!(writes.is_empty(), "{writes:?}");
    }

    #[tokio::test]
    async fn a_raid_whose_volume_is_attached_nowhere_records_nothing() {
        // The attachment here no longer reads attached: nobody's raid.
        let vas = vec![va("pvc-1", ME, false)];
        let writes = tick(raid("pvc-1"), vec![pv("pvc-1")], Some(vas)).await;
        assert!(writes.is_empty(), "{writes:?}");
    }

    #[tokio::test]
    async fn a_failed_attachment_lookup_still_records() {
        // A lookup that failed reads as ours: holding back the consumer's
        // stale marks is the direction that loses writes.
        let writes = tick(raid("pvc-1"), vec![pv("pvc-1")], None).await;
        let rec = writes.iter().find_map(record_of).expect("a sync record write");
        assert_eq!(state(&rec, "u-b"), SyncState::Stale);
    }

    #[tokio::test]
    async fn an_rwx_backing_raid_follows_the_nfs_servers_attachment() {
        // The backing raid serves on the NFS server's node; the user PV's
        // attachments are its NFS clients. A client's attachment here does
        // not make this node's backing raid the consumer's...
        let handle = crate::identity::backing_handle("pvc-1");
        let backing = crate::identity::backing_pv_name("pvc-1");
        let client_here = vec![va("pvc-1", ME, true), va(&backing, "node-b", true)];
        let writes = tick(raid(&handle), vec![pv("pvc-1")], Some(client_here)).await;
        assert!(writes.is_empty(), "{writes:?}");
        // ...the server's attachment of the backing PV does, and the record
        // it writes is the user PV's.
        let server_here = vec![va("pvc-1", "node-b", true), va(&backing, ME, true)];
        let writes = tick(raid(&handle), vec![pv("pvc-1")], Some(server_here)).await;
        let rec = writes.iter().find_map(record_of).expect("a sync record write");
        assert_eq!(state(&rec, "u-b"), SyncState::Stale);
    }
}

#[cfg(test)]
mod barrier_step_tests {
    // The membership barrier's step (§12, the record shape) end to end: a fake
    // API server holds the PV, the attachments and every write; a fake SPDK
    // records the confirm and the fail. The step records before it confirms,
    // confirms only the consumer's raid, and fails a raid the volume left.
    use super::monitor_gate_tests::{fake_api_with, pv, record_of, state, va, ApiLog, ME};
    use crate::membership_barrier::{self as mb, Attachment, Step};
    use crate::replica_sync::SyncState;
    use serde_json::{json, Value};
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex};

    /// SPDK as the step sees it: every call logged, with how many record
    /// writes the API had taken when it came.
    struct FakeSpdk {
        calls: Mutex<Vec<(String, Value, usize)>>,
        writes: Arc<Mutex<Vec<Value>>>,
    }

    #[async_trait::async_trait]
    impl mb::Spdk for FakeSpdk {
        async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
            let written = self.writes.lock().unwrap().len();
            self.calls.lock().unwrap().push((method.to_string(), params, written));
            Ok(json!(true))
        }
    }

    fn remote(index: usize) -> String {
        crate::replica_sync::expected_remote_base_bdev(&crate::identity::StorageId::of_handle("pvc-1"), index)
    }

    /// pvc-1's raid on node-a holding writes for the loss of slot 1 (u-b),
    /// whose removal waits on them: it still reads configured.
    fn held_raid(handle: &str, settled: bool) -> Value {
        json!({"name": format!("raid_{handle}"), "uuid": "r-1", "state": "online", "num_base_bdevs": 3,
               "base_bdevs_list": [
                   {"name": "u-a", "uuid": "u-a", "is_configured": true},
                   {"name": remote(1), "uuid": "u-b", "is_configured": true},
                   {"name": remote(2), "uuid": "u-c", "is_configured": true}],
               "membership_barrier": {"hold_ms": 0, "seq": 1, "confirmed_seq": 0, "pending": true,
                   "held": 2, "expired": 0, "failed": false, "settled": settled,
                   "lost": [{"slot": 1, "name": remote(1), "uuid": "u-b", "seq": 1, "confirmed": false}]}})
    }

    async fn run(raid: Value, pvs: Vec<Value>, vas: Option<Vec<Value>>, patch: u16, nowhere: u32)
        -> (mb::Outcome, Vec<(String, Value, usize)>, ApiLog)
    {
        let (client, api) = fake_api_with(pvs, vas, patch);
        let spdk = FakeSpdk { calls: Mutex::new(Vec::new()), writes: api.writes.clone() };
        let out = mb::step(&spdk, &client, ME, &raid, nowhere).await;
        let calls = spdk.calls.lock().unwrap().clone();
        (out, calls, api)
    }

    #[tokio::test]
    async fn the_consumer_records_the_loss_then_confirms_it() {
        let (out, calls, api) =
            run(held_raid("pvc-1", true), vec![pv("pvc-1")], Some(vec![va("pvc-1", ME, true)]), 200, 0).await;
        assert_eq!(out.step, Step::Confirmed { seq: 1, newly_stale: vec!["u-b".into()] });
        assert_eq!(out.attachment, Some(Attachment::Here));
        let writes = api.writes.lock().unwrap().clone();
        let rec = writes.iter().find_map(record_of).expect("a sync record write");
        assert_eq!(state(&rec, "u-a"), SyncState::InSync);
        assert_eq!(state(&rec, "u-b"), SyncState::Stale);
        assert_eq!(state(&rec, "u-c"), SyncState::InSync);
        // one confirm, of this raid's uuid and the seq read, after the write
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0].0, mb::CONFIRM);
        assert_eq!(calls[0].1, json!({"name": "raid_pvc-1", "uuid": "r-1", "seq": 1}));
        assert_eq!(calls[0].2, 1, "the confirm came before the record write");
    }

    #[tokio::test]
    async fn a_failed_record_write_confirms_nothing() {
        let (out, calls, _) =
            run(held_raid("pvc-1", true), vec![pv("pvc-1")], Some(vec![va("pvc-1", ME, true)]), 500, 0).await;
        assert!(matches!(out.step, Step::Error(_)), "{:?}", out.step);
        assert!(calls.is_empty(), "{calls:?}");
    }

    #[tokio::test]
    async fn a_failed_attachment_lookup_holds() {
        // Unlike the monitor, the barrier draws nothing from a failed lookup.
        let (out, calls, api) = run(held_raid("pvc-1", true), vec![pv("pvc-1")], None, 200, 0).await;
        assert!(matches!(out.step, Step::Waiting(_)), "{:?}", out.step);
        assert!(calls.is_empty() && api.writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_raid_the_volume_left_fails_its_held_writes() {
        let (out, calls, api) =
            run(held_raid("pvc-1", true), vec![pv("pvc-1")], Some(vec![va("pvc-1", "node-b", true)]), 200, 0)
                .await;
        assert_eq!(out.step, Step::Failed("the volume is attached to node-b".into()));
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0].0, mb::FAIL);
        assert_eq!(calls[0].1, json!({"name": "raid_pvc-1", "uuid": "r-1"}));
        assert!(api.writes.lock().unwrap().is_empty(), "a zombie never writes the record");
    }

    #[tokio::test]
    async fn attached_nowhere_fails_on_the_second_read() {
        let detached = Some(vec![va("pvc-1", ME, false)]);
        let (out, calls, _) = run(held_raid("pvc-1", true), vec![pv("pvc-1")], detached.clone(), 200, 0).await;
        assert!(matches!(out.step, Step::Waiting(_)), "{:?}", out.step);
        assert_eq!(out.attachment, Some(Attachment::Nowhere));
        assert!(calls.is_empty());
        let (out, calls, _) = run(held_raid("pvc-1", true), vec![pv("pvc-1")], detached, 200, 1).await;
        assert_eq!(out.step, Step::Failed("the volume is attached nowhere".into()));
        assert_eq!(calls[0].0, mb::FAIL);
    }

    #[tokio::test]
    async fn an_unsettled_report_and_an_idle_raid_touch_nothing() {
        let (out, calls, api) =
            run(held_raid("pvc-1", false), vec![pv("pvc-1")], Some(vec![va("pvc-1", ME, true)]), 200, 0).await;
        assert!(matches!(out.step, Step::Waiting(_)), "{:?}", out.step);
        assert!(calls.is_empty());
        assert_eq!(api.requests.load(Ordering::SeqCst), 0, "no Kubernetes call");

        let mut idle = held_raid("pvc-1", true);
        idle["membership_barrier"]["confirmed_seq"] = json!(1);
        idle["membership_barrier"]["pending"] = json!(false);
        let (out, calls, api) = run(idle, vec![pv("pvc-1")], Some(vec![va("pvc-1", ME, true)]), 200, 0).await;
        assert_eq!(out.step, Step::Idle);
        assert!(calls.is_empty());
        assert_eq!(api.requests.load(Ordering::SeqCst), 0, "no Kubernetes call");
    }

    #[tokio::test]
    async fn a_volume_whose_pv_is_gone_fails_its_held_writes() {
        let (out, calls, _) = run(held_raid("pvc-1", true), vec![], Some(vec![va("pvc-1", ME, true)]), 200, 0).await;
        assert!(matches!(out.step, Step::Failed(_)), "{:?}", out.step);
        assert_eq!(calls[0].0, mb::FAIL);
    }

    #[tokio::test]
    async fn a_raid_the_record_cannot_explain_is_not_confirmed() {
        let mut raid = held_raid("pvc-1", true);
        raid["base_bdevs_list"][2] = json!({"name": "stranger", "uuid": "u-x", "is_configured": true});
        let (out, calls, _) = run(raid, vec![pv("pvc-1")], Some(vec![va("pvc-1", ME, true)]), 200, 0).await;
        assert!(matches!(&out.step, Step::Error(e) if e.contains("stranger")), "{:?}", out.step);
        assert!(calls.is_empty(), "{calls:?}");
    }

    /// SPDK on a socket: `bdev_raid_get_bdevs` answers `raids`, anything
    /// else true; every request is logged.
    fn dispatching_spdk(dir: &std::path::Path, raids: Value) -> (String, Arc<Mutex<Vec<Value>>>) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let sock = dir.join("spdk.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let seen = log.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (raids, seen) = (raids.clone(), seen.clone());
                tokio::spawn(async move {
                    let (r, mut w) = stream.into_split();
                    let mut line = String::new();
                    if BufReader::new(r).read_line(&mut line).await.unwrap_or(0) == 0 {
                        return; // the client's connect probe
                    }
                    let req: Value = serde_json::from_str(&line).unwrap();
                    seen.lock().unwrap().push(req.clone());
                    let result =
                        if req["method"] == "bdev_raid_get_bdevs" { raids } else { json!(true) };
                    let reply = json!({"jsonrpc": "2.0", "id": req["id"], "result": result});
                    let _ = w.write_all(format!("{reply}\n").as_bytes()).await;
                });
            }
        });
        (sock.to_string_lossy().into_owned(), log)
    }

    #[tokio::test]
    async fn the_node_agents_pass_confirms_over_its_socket_and_reports_the_stale_leg() {
        let dir = tempfile::tempdir().unwrap();
        let (sock, rpcs) = dispatching_spdk(dir.path(), json!([held_raid("pvc-1", true)]));
        let (client, api) = fake_api_with(vec![pv("pvc-1")], Some(vec![va("pvc-1", ME, true)]), 200);
        let driver =
            crate::driver::SpdkCsiDriver::new(client, "default".into(), ME.into(), String::new(), "tcp".into(), 4420);
        let agent = super::NodeAgent::new(ME.into(), sock.clone(), Arc::new(driver));
        let spdk = crate::spdk_native::SpdkNative::new(Some(sock)).await.unwrap();
        let mut watch = std::collections::HashMap::new();
        agent.membership_barrier_pass(&spdk, &mut watch).await;

        let rpcs = rpcs.lock().unwrap().clone();
        let methods: Vec<&str> = rpcs.iter().map(|r| r["method"].as_str().unwrap()).collect();
        assert_eq!(methods, vec!["bdev_raid_get_bdevs", mb::CONFIRM], "{rpcs:?}");
        assert_eq!(rpcs[1]["params"], json!({"name": "raid_pvc-1", "uuid": "r-1", "seq": 1}));
        let events = api.events.lock().unwrap().clone();
        assert!(
            events.iter().any(|e| e["reason"] == "ReplicaStale"
                && e["message"].as_str().unwrap_or("").contains("u-b")),
            "{events:?}"
        );
        assert!(watch.is_empty(), "a confirmed raid leaves the watch");
    }

    #[tokio::test]
    async fn an_rwx_backing_raid_follows_the_nfs_servers_attachment() {
        // The backing raid is the NFS server's; its record is the user PV's.
        let handle = crate::identity::backing_handle("pvc-1");
        let backing = crate::identity::backing_pv_name("pvc-1");
        let vas = Some(vec![va("pvc-1", "node-b", true), va(&backing, ME, true)]);
        let (out, calls, api) = run(held_raid(&handle, true), vec![pv("pvc-1")], vas, 200, 0).await;
        assert_eq!(out.step, Step::Confirmed { seq: 1, newly_stale: vec!["u-b".into()] });
        assert_eq!(calls[0].1["name"], format!("raid_{handle}"));
        let writes = api.writes.lock().unwrap().clone();
        let rec = writes.iter().find_map(record_of).expect("a sync record write");
        assert_eq!(state(&rec, "u-b"), SyncState::Stale);
    }
}

#[cfg(test)]
mod staged_here_tests {
    // The data-path repair runs only while kubelet has the volume staged on
    // this node. Each test lays out kubelet's CSI plugin dir as kubelet
    // does for one volume mode; the PV name and the volume handle differ
    // so a check reading the wrong one fails.
    use super::{NodeAgent, StagedPaths};
    use std::path::Path;

    fn vol_data(path: &Path, handle: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!(r#"{{"driverName":"disk.csi.chert.us","specVolID":"pv-a","volumeHandle":"{handle}"}}"#))
            .unwrap();
    }

    #[test]
    fn a_filesystem_volume_is_staged_by_its_vol_data() {
        let dir = tempfile::tempdir().unwrap();
        vol_data(&dir.path().join("disk.csi.chert.us/0f3c9a/vol_data.json"), "handle-a");
        assert!(NodeAgent::is_staged_under(dir.path(), "pv-a", "handle-a"));
        assert!(
            !NodeAgent::is_staged_under(dir.path(), "pv-b", "handle-b"),
            "another volume's record"
        );
    }

    /// The 1.61.3 gate cluster's case: a raw block volume on the raid
    /// host, whose spdk-tgt restarted. Its repair was refused because only
    /// the filesystem record was read.
    #[test]
    fn a_block_volume_is_staged_by_kubelets_volume_devices_record() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("volumeDevices/staging/pv-a")).unwrap();
        vol_data(&dir.path().join("volumeDevices/pv-a/data/vol_data.json"), "handle-a");
        assert!(NodeAgent::is_staged_under(dir.path(), "pv-a", "handle-a"));
    }

    /// NodeUnstageVolume done: kubelet removes the staging dir, and the
    /// data record may outlive it; and a record naming another handle is
    /// not this volume's.
    #[test]
    fn a_block_volume_kubelet_unstaged_is_not_staged() {
        let dir = tempfile::tempdir().unwrap();
        vol_data(&dir.path().join("volumeDevices/pv-a/data/vol_data.json"), "handle-a");
        assert!(!NodeAgent::is_staged_under(dir.path(), "pv-a", "handle-a"), "no staging dir");
        std::fs::create_dir_all(dir.path().join("volumeDevices/staging/pv-a")).unwrap();
        assert!(
            !NodeAgent::is_staged_under(dir.path(), "pv-a", "handle-b"),
            "the record names another handle"
        );
        assert!(
            !NodeAgent::is_staged_under(dir.path(), "pv-b", "handle-a"),
            "another PV's staging dir"
        );
    }

    // Force-unstage (DeleteVolume's defensive cleanup on the volume's
    // storage node) acts on the paths `staged_paths_under` names. It used
    // to unmount every mounted globalmount under the driver's dir, and
    // never looked at the block layout.

    /// Two filesystem volumes staged on one node: deleting one names only
    /// its own globalmount, never its neighbour's.
    #[test]
    fn force_unstage_names_only_this_volumes_filesystem_stage() {
        let dir = tempfile::tempdir().unwrap();
        vol_data(&dir.path().join("disk.csi.chert.us/0f3c9a/vol_data.json"), "handle-a");
        vol_data(&dir.path().join("disk.csi.chert.us/7be210/vol_data.json"), "handle-b");
        assert_eq!(
            NodeAgent::staged_paths_under(dir.path(), "handle-a"),
            StagedPaths {
                globalmounts: vec![dir.path().join("disk.csi.chert.us/0f3c9a/globalmount")],
                block_devices: vec![],
            }
        );
    }

    /// A raw block volume's stage is the device NodeStage bound into
    /// kubelet's staging dir; another block volume's is not named.
    #[test]
    fn force_unstage_names_a_block_volumes_staged_device() {
        let dir = tempfile::tempdir().unwrap();
        for (pv, handle) in [("pv-a", "handle-a"), ("pv-b", "handle-b")] {
            std::fs::create_dir_all(dir.path().join("volumeDevices/staging").join(pv)).unwrap();
            vol_data(&dir.path().join("volumeDevices").join(pv).join("data/vol_data.json"), handle);
        }
        assert_eq!(
            NodeAgent::staged_paths_under(dir.path(), "handle-a"),
            StagedPaths {
                globalmounts: vec![],
                block_devices: vec![dir
                    .path()
                    .join("volumeDevices/staging/pv-a/flint-block-device")],
            }
        );
    }

    /// NodeUnstageVolume done (the staging dir gone, the data record
    /// left), or never staged here: nothing is named.
    #[test]
    fn force_unstage_names_nothing_for_a_volume_not_staged_here() {
        let dir = tempfile::tempdir().unwrap();
        vol_data(&dir.path().join("volumeDevices/pv-a/data/vol_data.json"), "handle-a");
        assert_eq!(NodeAgent::staged_paths_under(dir.path(), "handle-a"), StagedPaths::default());
        assert_eq!(NodeAgent::staged_paths_under(dir.path(), "handle-z"), StagedPaths::default());
    }

    // The rehydration pass rebuilds a volume's consumer side only while
    // its stage is LIVE: a path from `staged_paths_under` is a mount.

    /// One `/proc/self/mountinfo` line mounting a filesystem at `at`.
    fn mounted(at: &Path) -> String {
        format!("812 29 259:7 / {} rw,relatime shared:401 - ext4 /dev/nvme3n1 rw\n", at.display())
    }

    /// The leaked volume of 2026-12-11: NodeUnstage has unmounted the
    /// globalmount while kubelet's record of the stage is still on disk
    /// (kubelet removes it after the unstage returns), and the
    /// VolumeAttachment is still attached. Staged by the record, not live.
    #[test]
    fn a_stage_whose_globalmount_is_unmounted_is_not_live() {
        let dir = tempfile::tempdir().unwrap();
        vol_data(&dir.path().join("disk.csi.chert.us/0f3c9a/vol_data.json"), "handle-a");
        let gm = dir.path().join("disk.csi.chert.us/0f3c9a/globalmount");
        assert!(NodeAgent::is_staged_under(dir.path(), "pv-a", "handle-a"), "kubelet's record is there");
        assert!(!NodeAgent::stage_is_live_under(dir.path(), "", "handle-a"), "nothing is mounted");
        assert!(NodeAgent::stage_is_live_under(dir.path(), &mounted(&gm), "handle-a"), "mounted, it is live");
    }

    /// Another volume's mounted stage does not make this one live.
    #[test]
    fn a_neighbours_mounted_stage_is_not_this_volumes() {
        let dir = tempfile::tempdir().unwrap();
        vol_data(&dir.path().join("disk.csi.chert.us/0f3c9a/vol_data.json"), "handle-a");
        vol_data(&dir.path().join("disk.csi.chert.us/7be210/vol_data.json"), "handle-b");
        let table = mounted(&dir.path().join("disk.csi.chert.us/7be210/globalmount"));
        assert!(!NodeAgent::stage_is_live_under(dir.path(), &table, "handle-a"));
        assert!(NodeAgent::stage_is_live_under(dir.path(), &table, "handle-b"));
    }

    /// A raw block volume's stage is live while NodeStage's bind of the
    /// device onto the staged device file is in place.
    #[test]
    fn a_block_stage_is_live_while_its_device_is_bound() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("volumeDevices/staging/pv-a")).unwrap();
        vol_data(&dir.path().join("volumeDevices/pv-a/data/vol_data.json"), "handle-a");
        let dev = dir.path().join("volumeDevices/staging/pv-a/flint-block-device");
        assert!(!NodeAgent::stage_is_live_under(dir.path(), "", "handle-a"), "no bind");
        assert!(NodeAgent::stage_is_live_under(dir.path(), &mounted(&dev), "handle-a"), "bound");
    }

    /// A mount at a volume's old globalmount path is not a stage once
    /// kubelet's record of it is gone: the record names the volume.
    #[test]
    fn a_mount_without_kubelets_record_is_not_a_stage() {
        let dir = tempfile::tempdir().unwrap();
        let gm = dir.path().join("disk.csi.chert.us/0f3c9a/globalmount");
        std::fs::create_dir_all(&gm).unwrap();
        assert!(!NodeAgent::stage_is_live_under(dir.path(), &mounted(&gm), "handle-a"));
    }
}
