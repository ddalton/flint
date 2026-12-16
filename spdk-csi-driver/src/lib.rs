// Minimal State SPDK CSI Driver - Library Modules

// The dashboard's warp route chain (spdk_dashboard_backend_minimal) nests one
// filter type per `.or(route)`; at 20+ routes the trait solver overflows the
// default limit of 128 on rustc <=1.92 (E0275 at the /api/nodes addition).
#![recursion_limit = "256"]

/// mimalloc replaces musl's mallocng for every binary in this crate AND
/// for the test harness. Measured on the NFS read path (4 readers,
/// O_DIRECT, splice on): 350 -> 325 cpu-ms/GiB and 4154 -> 4423 MiB/s,
/// with mmap 464 -> 16 and munmap 464 -> 0 while `splice` and `sendto`
/// counts stayed identical -- the same work, less allocator. The server
/// ships as a STATIC MUSL binary, where this matters far more than it
/// would against glibc.
///
/// It lives here rather than in each `main` because a `#[global_allocator]`
/// is process-wide anyway, and 13 binaries copying the same declaration is
/// 13 chances for one to be forgotten. Nothing depends on this crate as a
/// library, so this forces the choice on no one else.
///
/// `--no-default-features` restores musl's allocator; that is how
/// `tests/lima/pnfs/allocator-differential.sh` builds its baseline arm.
#[cfg(feature = "fastalloc")]
#[global_allocator]
static GLOBAL_ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

pub mod identity;  // Canonical volume identity: VolumeRef + naming + parsers (identity-unification Phase 0)
pub mod csi_args;  // Argument checks every CSI RPC runs first (INVALID_ARGUMENT before any work; csi-sanity 2026-10-28)
pub mod spdk_native;
pub mod nvmeof_utils;
pub mod nvmeof_export;  // Convergent NVMe-oF export (phase 0 idempotency fix)
pub mod nvme_recovery;  // Graceful recovery from spdk-tgt hard stop/restart (#1 reconcile-on-loss, #2 survivable reconnect, #3 disconnect-before-reuse)
pub mod replica_sync;  // Persistent per-replica sync state on the PV (incremental-rebuild phase 1)
pub mod epoch_scheduler;  // Common-epoch snapshot scheduler (incremental-rebuild phase 2)
pub mod catchup;  // Replica catch-up orchestrator / warm standby + reassembly admission (incremental-rebuild phases 3/4)
pub mod replica_replace;  // U11: replica re-placement after permanent node loss (pre-pass of the catch-up task)
pub mod cutover;  // Reassembly cutover: RWX NFS-pod bounce + RWO policy knob (incremental-rebuild phase 4)
pub mod mount_opts;  // Driver-default / operator-mountOptions merge. runax 2026-08-02: class mountOptions could not override ANY default the driver emitted — the RWX path never read them at all, and the pNFS path emitted both values and bet on the kernel's last-one-wins parse.
pub mod driver;
pub mod minimal_models;
pub mod minimal_disk_service;
pub mod node_agent;
pub mod mount_util;  // Bounded unmount (D-state hang containment, 2026-06-12)
pub mod block_bind;  // volumeMode Block: stage binds the connected device into the staging dir, publish binds that (2026-10-22)
pub mod ublk_ctrl;  // UBLK_U_CMD_DEL_DEV escape hatch (DEAD-device reclaim, runy2 2026-07-21)
pub mod orphan_sweep;  // §10-14 node-local reaping of lvols/exports keyed by absent PVs
pub mod controller_reap;  // Dead NVMe-oF controller reaping (Tier-2 7b-0 spike finding)
pub mod hot_rejoin;  // Tier-2 7b-1/7b-2: hot rejoin into a live raid (skip_rebuild window + localization + trigger loop)
pub mod volume_claims;  // Tier-2 7b-2: per-volume single-operation claim shared by catch-up/cutover/hot-rejoin
pub mod maint_roll;  // The csi-node roll landmine fix: drain-before-restart roller (docs/maintenance-drain-csi-node-roll.md; formal maintenance tranche)
pub mod membership_barrier;  // The raid1 membership barrier's driver side: a write that missed a lost leg is released only once the sync record marks the leg stale (§12, the record shape; series patch 0014)
pub mod raid_empty_slot;  // NodeStage names "" for each member it left out, so a returning leg rejoins the live raid (series patch 0016; fallback for a target without it)
pub mod expand;  // Replicated volume expansion fan-out core (v1.21.0; extracted for the F56 sim tier)
pub mod orchestrator_role;  // F53: which PROCESS may run the orchestrators (volume_claims is in-process, so two that do serialize nothing)
pub mod orchestrator_lease; // the MECHANISM behind that decision: kube-Lease leader election among the granted candidates
pub mod freshness_gate;  // F36c: last-writer-set degraded-assembly gate (docs/f36c-assembly-freshness-gate.md)
pub mod guarded_destroy;  // Contract R3: the destruction chokepoint (docs/attach-detach-robustness-contract.md)
pub mod leg_size_guard;  // F43 doc item #8: leg-size precondition on raid admission (silent-shrink guard; kill switch FLINT_LEG_SIZE_GUARD)
pub mod node_volume_locks;  // Contract R2: per-volume node-local lock (probe→mutate serialization; kill switch FLINT_VOLUME_LOCK)
pub mod spdk_dashboard_backend_minimal;
pub mod dashboard_auth;  // Bearer-token auth for the dashboard backend (frontend Phase 0)
pub mod snapshot;  // Volume snapshot support (isolated module)
pub mod capacity_cache;  // Capacity caching for scalability
pub mod single_flight;  // CreateVolume as one detached flight per name: a CO deadline cancels the RPC, not the (thick-zeroing) create; the retry joins it
pub mod raid;  // RAID support for multi-replica volumes
pub mod httpserve;  // warp 0.4 serving: a bind that reports its port, and TLS (tokio-rustls + hyper-util)
pub mod leg_fabric;  // FLINT_LEG_TRANSPORT / FLINT_LEG_INTERFACE: the fabric and address of node-to-node SPDK legs (tcp default, rdma)
pub mod netaddr;  // host:port joining that brackets IPv6 literals — the derived `status.address` path had no bracketing while the CRD's CEL rule demanded it
pub mod nfs;  // NFSv4.2 server for RWX volume support
pub mod rwx_nfs;  // ReadWriteMany (RWX) support via NFS pods (isolated module - zero regression)
pub mod nfs_dir_mode;  // nfs.chert.us/dirMode: the permission bits of a per-volume NFS server's export root
pub mod pnfs;  // pNFS (Parallel NFS) support - metadata/data server separation (experimental)
pub mod pnfs_csi;  // CSI driver-side client to the pNFS MDS (used by main.rs when layout: pnfs)
pub mod pnfs_block_session;  // csi-node nvme session management for pnfs-block volumes (§5)
pub mod reserved_devices;  // Device reservation for direct SPDK access (device plugin use)
pub mod state_backend;  // Persistence trait + impls for NFSv4/pNFS server state (Phase B)
pub mod tier;  // S3 cold tier (L2) — design of record: docs/plans/s3-tier-l2-design-review.md
pub mod lite_operator;  // flint-lite operator: the FlintShare CRD + its reconcile (docs/plans/flint-lite-operator-plan.md)
pub mod lean_operator;  // flint-lean: FlintLeanWorkspace CRD + claim/adopt reconcile + the syncer env the CSI plugin launches with (docs/plans/flint-lean-plan.md §2.4); separate controller, shared image
pub mod passthrough;  // flint-passthrough: the FlintPassthroughMount CR and the mount-s3 argv the CSI plugin's worker execs. No controller: a passthrough mount owns no state to converge.
pub mod s3csi;  // s3.csi.chert.us: the CSI node driver that delivers both (docs/plans/csi-node-mount-design.md)
pub mod forge_operator;  // flint forge: the FlintRepo CRD (docs/plans/flint-forge-design.md)
pub mod nfs_proxy;  // flint-nfs-proxy: many lite hubs behind one NFS port (docs/plans/flint-lite-nfs-proxy-design.md)
pub mod nfs_krb5;  // sec=krb5* RWX mounts: the server keytab (krb5-operator) and the node hosts entry rpc.gssd needs
pub mod nfs_client_identity;  // the per-node tlshd certificate agent for xprtsec=mtls clients (§6a)
pub mod lite_gateway;  // flint-hub-gateway: one door in front of every hub's file API (docs/flint-hub-gateway.md)

/// Install the process-wide rustls crypto provider. **Call this first
/// in every binary that opens a TLS connection through rustls** — in
/// practice, everything that builds a `kube::Client`.
///
/// # The bug this exists to prevent (it shipped, in 1.26.0 and 1.27.0)
///
/// rustls 0.23 picks a provider from ITS OWN crate features, and
/// refuses to guess when more than one is enabled. Until v1.26.0 only
/// `ring` was in the tree (via hyper-rustls), so the default resolved
/// silently. v1.26.0 added the AWS SDK for the S3 tier, which brings
/// `aws-lc-rs` — and from that commit on, the FIRST rustls client
/// config any binary built PANICKED:
///
/// ```text
/// Could not automatically determine the process-level CryptoProvider
/// from Rustls crate features.
/// ```
///
/// `Client::try_default()` is the second statement in the CSI driver's
/// `main`, so the driver could not start at all. Nothing caught it:
/// the S3 tier is unaffected (the AWS SDK passes its provider
/// EXPLICITLY and never consults the process default — which is why
/// every tier drill and the real-S3 L4 run stayed green), the hub
/// binary does not use kube, and the kind lanes exercised by the two
/// releases were the lite ones.
///
/// Installing a default is safe for the SDK's users too, precisely
/// because the SDK ignores it.
pub fn install_crypto_provider() {
    // Err = someone already installed one. That is a fine outcome:
    // this function's contract is "a provider is installed after this
    // returns", not "I installed it".
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

/// The Kubernetes client every flint binary builds: `kube::Client::try_default()`
/// with kube 3's two client defaults put back. Nothing in flint calls
/// `try_default` itself (a test below holds every source file to that).
///
/// 1.65.0 moved kube from 3.0.0 to 4.2.1 for RUSTSEC-2026-0600: kube's
/// `openssl-tls` connector trusted OpenSSL's default CA store beside the
/// configured cluster CA. flint builds kube with rustls only and never
/// compiled that connector, but no 3.x release carries the fix, so the move
/// to 4.2.1 is what clears the advisory. kube 4 also changed two client
/// defaults, and fixing an advisory in code flint never ran should not change
/// how flint talks to the API server. So both go back to what kube 3.0.0 did:
///
/// * `read_timeout`: kube 3 gave up on a response that stalled for 295 s.
///   kube 4 sets none and guards watch streams with a watcher-level idle
///   timeout instead, so a one-shot call to an API server that stopped
///   answering without closing the connection would block its caller for good.
/// * `default_retry`: kube 4 retries a 429, 503 or 504 inside the call, up to
///   15 times with a backoff that grows to 1000 s. flint's loops retry on
///   their own tick and log each failure; a call that silently retries for
///   minutes would stall the loop that made it instead.
///
/// Connect (30 s) and write (295 s) timeouts did not change between the two.
/// The rustls provider is installed here too, before the client is built
/// (see `install_crypto_provider`): a binary that forgets it still cannot
/// reach the panic through this function.
pub async fn kube_client() -> Result<kube::Client, kube::Error> {
    install_crypto_provider();
    let config = kube::Config::infer().await.map_err(kube::Error::InferConfig)?;
    kube::Client::try_from(with_kube3_client_defaults(config))
}

/// kube-client 3.0.0's `DEFAULT_READ_TIMEOUT`, which 4.0 removed.
pub const KUBE3_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(295);

/// The two kube 3 defaults `kube_client` restores, apart so a test can see them.
pub fn with_kube3_client_defaults(mut config: kube::Config) -> kube::Config {
    config.read_timeout = Some(KUBE3_READ_TIMEOUT);
    config.default_retry = false;
    config
}

#[cfg(test)]
mod kube_client_tests {
    /// The control: kube 4.2.1's own defaults are the ones changed back. If a
    /// kube upgrade restores them upstream, this fails and the override can go.
    #[test]
    fn kube4_defaults_differ_from_kube3_in_read_timeout_and_retry() {
        let c = kube::Config::new("http://127.0.0.1:9".parse().unwrap());
        assert_eq!(c.read_timeout, None, "kube's default read timeout changed again");
        assert!(c.default_retry, "kube's default retry layer changed again");
    }

    // A tokio test: building a client spawns its tower buffer task.
    #[tokio::test]
    async fn a_flint_kube_client_keeps_kube3s_read_timeout_and_no_retry_layer() {
        let base = kube::Config::new("http://127.0.0.1:9".parse().unwrap());
        let (connect, write) = (base.connect_timeout, base.write_timeout);
        let c = super::with_kube3_client_defaults(base);
        assert_eq!(c.read_timeout, Some(std::time::Duration::from_secs(295)));
        assert!(!c.default_retry);
        assert_eq!((c.connect_timeout, c.write_timeout), (connect, write), "only the two kube 3 defaults move");
        super::install_crypto_provider();
        kube::Client::try_from(c).expect("a client builds from the restored config");
    }

    /// Every client goes through `kube_client`: a `Client::try_default()` call
    /// anywhere else would quietly get kube 4's defaults back. Comment lines
    /// are skipped (the history above names the call); lib.rs is skipped
    /// because `kube_client` documents it.
    #[test]
    fn nothing_but_kube_client_builds_a_default_kube_client() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut stack = vec![src.clone()];
        let (mut scanned, mut offenders) = (0, Vec::new());
        while let Some(dir) = stack.pop() {
            for e in std::fs::read_dir(&dir).expect("src dir").flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                    continue;
                }
                if p.extension().and_then(|x| x.to_str()) != Some("rs") || p == src.join("lib.rs") {
                    continue;
                }
                scanned += 1;
                let text = std::fs::read_to_string(&p).unwrap_or_default();
                for (i, line) in text.lines().enumerate() {
                    let t = line.trim_start();
                    if !t.starts_with("//") && line.contains("Client::try_default(") {
                        offenders.push(format!("{}:{}", p.display(), i + 1));
                    }
                }
            }
        }
        assert!(scanned > 100, "scanned only {scanned} files: the walk broke and this checks nothing");
        assert!(offenders.is_empty(), "build kube clients with crate::kube_client(), not try_default: {offenders:?}");
    }
}

#[cfg(test)]
mod crypto_provider_tests {
    /// The call that panicked in the field. `ClientConfig::builder()`
    /// resolves the process-level provider, so this reproduces the
    /// exact failure — and passes only because the installer ran.
    #[test]
    fn a_rustls_client_config_can_actually_be_built() {
        super::install_crypto_provider();
        assert!(
            rustls::crypto::CryptoProvider::get_default().is_some(),
            "no process-level rustls provider — every kube client would panic"
        );
        let _ = rustls::ClientConfig::builder();
        // Idempotent: a second call must not panic or unset anything.
        super::install_crypto_provider();
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());
    }

    /// The guard with teeth. A unit test can only prove the installer
    /// WORKS; what shipped broken was a binary that never called it.
    /// So this reads the entry points themselves — the same
    /// source-is-the-schema idiom as the chart knob-list test.
    ///
    /// It enumerates `[[bin]]` from Cargo.toml rather than naming
    /// files. The hand-written list this replaced covered two of the
    /// nine binaries that actually build, so the guard's own doc
    /// comment ("what shipped broken was a binary that never called
    /// it") described a gap the guard still had: the next binary to
    /// grow a kube client would have shipped unchecked, which is the
    /// exact shape of the 1.26.0/1.27.0 regression.
    #[test]
    fn every_binary_that_builds_a_kube_client_installs_the_provider() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let manifest = std::fs::read_to_string(root.join("Cargo.toml")).expect("Cargo.toml");

        // Hand-rolled rather than pulling in a toml dev-dependency:
        // the shape is `[[bin]]` then `path = "..."`, and commented-out
        // targets (a real case — `controller_operator.rs`) are not
        // compiled and so cannot panic. Ignoring them is the point.
        let mut paths = Vec::new();
        let mut in_bin = false;
        for line in manifest.lines() {
            let t = line.trim();
            if t.starts_with('#') {
                continue;
            }
            if t.starts_with("[[") || t.starts_with('[') {
                in_bin = t == "[[bin]]";
                continue;
            }
            if in_bin {
                if let Some(rest) = t.strip_prefix("path") {
                    if let Some(v) = rest.split('=').nth(1) {
                        paths.push(v.trim().trim_matches('"').to_string());
                    }
                }
            }
        }
        assert!(
            paths.len() >= 8,
            "parsed only {} [[bin]] targets from Cargo.toml — the parser has drifted from the \
             manifest and this guard is no longer guarding anything",
            paths.len()
        );

        let mut checked = 0;
        for path in &paths {
            let src = match std::fs::read_to_string(root.join(path)) {
                Ok(s) => s,
                // A [[bin]] whose file is missing is a broken manifest,
                // but that is cargo's complaint to make, not ours.
                Err(_) => continue,
            };
            // Since 1.65.0 a binary builds its client with
            // `spdk_csi_driver::kube_client()`, which installs the provider
            // itself; the order is still held here for the binary's own
            // earlier TLS use.
            if !src.contains("::kube_client()") {
                continue;
            }
            checked += 1;
            let install = src.find("install_crypto_provider()").unwrap_or_else(|| {
                panic!(
                    "{path} builds a kube client but never calls install_crypto_provider() — \
                     it will PANIC at startup on 'could not automatically determine the \
                     process-level CryptoProvider' (the 1.26.0/1.27.0 regression)"
                )
            });
            let client = src.find("::kube_client()").expect("checked above");
            assert!(
                install < client,
                "{path} installs the crypto provider AFTER building its kube client — the panic \
                 happens during construction, so the order is the whole fix"
            );
        }
        assert!(
            checked >= 2,
            "no [[bin]] target appears to build a kube client — either the walk broke or the \
             detection string did; a guard that checks nothing passes silently"
        );
    }
}

// Include generated CSI protobuf types (generated by tonic-build)
pub mod csi {
    #![allow(non_camel_case_types)]
    #![allow(clippy::all)]
    // tonic-build generates files based on package name: csi.v1 -> csi.v1.rs
    include!(concat!(env!("OUT_DIR"), "/csi.v1.rs"));
}

// Export minimal models instead of CRD models
pub use minimal_models::*;

/// CSI topology segment key advertised by every node (NodeGetInfo) and
/// consumed by the controller's single-replica placement. The segment
/// value is the k8s node name (== NODE_ID == the names get_all_nodes()
/// returns), so a `preferred` topology from a WaitForFirstConsumer bind
/// names the node the consuming pod scheduled onto. Placement honors it
/// so a single-replica volume's lvol lands on the same node as its pod
/// (data locality; and it lets anti-affinity-spread pods — e.g. sharded
/// MDS shards — pull their state.db disks onto distinct nodes). Absent /
/// unparseable topology degrades to the historical max-free placement.
pub const TOPOLOGY_NODE_KEY: &str = "topology.disk.chert.us/node";

/// Extract the ordered list of preferred node names from a CreateVolume
/// request's `accessibility_requirements`. Reads the [`TOPOLOGY_NODE_KEY`]
/// segment out of each `preferred` topology, preserving the CO's order
/// (the CO lists the selected node first for WaitForFirstConsumer binds).
/// Returns empty when there is no requirement or no recognizable segment —
/// which the placement path treats as "no hint, use max-free".
pub fn preferred_nodes_from_topology(
    accessibility: Option<&csi::TopologyRequirement>,
) -> Vec<String> {
    accessibility
        .map(|tr| {
            tr.preferred
                .iter()
                .filter_map(|t| t.segments.get(TOPOLOGY_NODE_KEY).cloned())
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod topology_tests {
    use super::*;
    use csi::{Topology, TopologyRequirement};
    use std::collections::HashMap;

    fn topo(node: &str) -> Topology {
        let mut segments = HashMap::new();
        segments.insert(TOPOLOGY_NODE_KEY.to_string(), node.to_string());
        Topology { segments }
    }

    #[test]
    fn none_requirement_yields_empty() {
        assert!(preferred_nodes_from_topology(None).is_empty());
    }

    #[test]
    fn reads_preferred_in_order() {
        let req = TopologyRequirement {
            requisite: vec![topo("node-a"), topo("node-b")],
            preferred: vec![topo("node-b"), topo("node-a")],
        };
        assert_eq!(
            preferred_nodes_from_topology(Some(&req)),
            vec!["node-b".to_string(), "node-a".to_string()]
        );
    }

    #[test]
    fn ignores_foreign_segment_keys() {
        let mut segments = HashMap::new();
        segments.insert("topology.kubernetes.io/zone".to_string(), "us-west-1a".to_string());
        let req = TopologyRequirement {
            requisite: vec![],
            preferred: vec![Topology { segments }],
        };
        assert!(preferred_nodes_from_topology(Some(&req)).is_empty());
    }
}
