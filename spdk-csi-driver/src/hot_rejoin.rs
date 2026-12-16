//! Tier-2 phase 7b-1: the hot-rejoin mechanism library.
//!
//! Rejoins one stale replica into a LIVE raid1 without a consumer restart:
//! a leased quiesce bounds a window in which a final epoch `E_f` is cut on
//! the survivors, exported, esnap-cloned into a fresh head on the rejoin
//! target, and admitted with `bdev_raid_add_base_bdev --skip-rebuild`
//! (carried SPDK patch, v3 lease semantics). Afterwards the head's parent
//! is still the REMOTE `E_f` export — the backfill replays the §5 chain
//! onto the old head (the "landing pad"), snapshots it as the local `E_f`,
//! and `bdev_lvol_set_parent` re-roots the esnap head onto it
//! (localization). See `docs/UnansweredOn7b.md` and
//! `docs/incremental-replica-rebuild.md` §7.
//!
//! Crash discipline: a `hot_rejoin` marker (the E_f name) is written on the
//! replica's record as INTENT before the window opens and survives until
//! localization completes (`mark_in_sync` clears it). Every crash point
//! resolves by inspecting reality against the marker:
//!
//! * record `stale` + marker, head leg live in the raid → the window
//!   committed but the flip was lost: adopt (re-flip).
//! * record `stale` + marker, no live leg → the window died uncommitted:
//!   scrub the stranded artifacts (head clone, E_f export subsystem,
//!   unrecorded E_f snapshots) and clear the marker.
//! * record `standby` + marker, leg live → resume localization.
//! * record `standby` + marker, leg gone → the head localized already →
//!   promote to a plain standby (phase-4 admission owns it); otherwise
//!   demote to stale (the esnap parent may be gone — never admit directly).
//!
//! While the marker is set the replica belongs exclusively to this
//! reconciler: the chase and the bulk catch-up skip it (their export-swap /
//! revert choreography would fight the live leg), and reassembly excludes
//! it (revert-first).
//!
//! The E_f export uses `nqn.2024-11.com.flint:hotrejoin:<volume>` —
//! deliberately OUTSIDE the `:volume:` prefix so the node agent's
//! dead-controller reaper (7b-0) can never condemn the esnap parent's
//! controller while the source is merely restarting.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::json;
use tracing::{debug, info, warn};

use crate::catchup::{
    copy_chain_to, detach_controller, get_bdev, get_raids, in_sync_sources, list_lvol_names,
    pick_source, reap_epochs_newer_than_base, reap_retained_epochs_for_full_build, revert_head,
    revert_head_to_empty, select_base_epoch, select_covering_source_among, CatchupConfig,
    CatchupRpc, CatchupStore, CoveringSource, RpcError,
};
use crate::driver::SpdkCsiDriver;
use crate::epoch_scheduler::{is_already_exists, is_missing};
use crate::identity::StorageId;
use crate::minimal_models::ReplicaInfo;
use crate::nvmeof_export::flint_host_nqn;
use crate::replica_sync::{
    self, epoch_name, epoch_seq, expected_remote_base_bdev, ReplicaSyncRecord, SyncState,
    VolumeSyncRecord,
};

// ---------------------------------------------------------------------------
// Transport
// ---------------------------------------------------------------------------

/// Everything the window needs beyond `CatchupRpc`: the E_f export's
/// listener is created on a raw NQN (not via `export_replica`), which needs
/// the source node's leg address and the cluster's leg transport.
#[async_trait]
pub trait HotRejoinRpc: CatchupRpc {
    /// Where `node`'s legs listen (`SpdkCsiDriver::get_leg_ip`).
    async fn leg_ip(&self, node: &str) -> Result<String, RpcError>;
    /// The transport of every leg, as the driver spells it (`"tcp"`/`"rdma"`).
    fn leg_transport(&self) -> String;
}

#[async_trait]
impl HotRejoinRpc for SpdkCsiDriver {
    async fn leg_ip(&self, node: &str) -> Result<String, RpcError> {
        self.get_leg_ip(node).await.map_err(|e| -> RpcError {
            format!("failed to resolve the leg address of node {}: {}", node, e).into()
        })
    }

    fn leg_transport(&self) -> String {
        self.nvmeof_transport.clone()
    }
}

/// One node's spdk-tgt as `nvmeof_export` sees an RPC path, over the
/// window's own (`CatchupRpc::spdk_rpc`).
struct NodeRpc<'a> {
    rpc: &'a dyn HotRejoinRpc,
    node: &'a str,
}

#[async_trait]
impl crate::nvmeof_export::SpdkRpcTransport for NodeRpc<'_> {
    async fn rpc(&self, payload: &serde_json::Value) -> Result<serde_json::Value, RpcError> {
        self.rpc.spdk_rpc(self.node, payload).await
    }
}

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct HotRejoinConfig {
    /// Quiesce lease per acquisition (renewed immediately before the add —
    /// hard invariant). FLINT_HOT_REJOIN_LEASE_MS, default 10s.
    pub lease_ms: u64,
    /// Budget for an AER-driven namespace change to surface as a bdev on
    /// the initiator side. FLINT_HOT_REJOIN_AER_WAIT_MS, default 3s.
    pub aer_wait: Duration,
    /// Poll cadence inside `aer_wait`.
    pub aer_poll: Duration,
    /// Retries for `-EBUSY` from the pinned add (lease expiry racing the
    /// add defers to it; the RPC surfaces EBUSY on the release path).
    pub add_retries: u32,
    /// Shallow-copy poll cadence for the localization backfill.
    pub poll_interval: Duration,
    /// The window-duration target (§7 / the eval's ~2 s bar). A committed
    /// window that took longer emits a Warning event — the eval's fallback
    /// trigger (reconsider the atomic-add variant if p99 cannot hold it).
    /// FLINT_HOT_REJOIN_WINDOW_TARGET_MS, default 2s.
    pub window_target: Duration,
    /// 7b-4 adaptive dual-path: a standby whose un-chased delta is
    /// estimated at or below this many BYTES is rejoined by the inline
    /// fenced-final-delta window (the leg itself is equalized to E_f under
    /// the quiesce and added — no esnap head, no localization, no exposure
    /// window). Larger/unestimable deltas take the O(1) esnap window.
    /// FLINT_HOT_REJOIN_INLINE_DELTA_MAX_MIB, default 64; 0 disables the
    /// inline path entirely.
    pub inline_delta_max: u64,
    /// Which staging domain the volume's SERVING raid lives under (S2):
    /// `User` for RWO (the default — every existing path unchanged),
    /// `NfsBacking` for an RWX volume's raid on its NFS server node
    /// (`raid_nfs-server-<id>`). Set per volume by the orchestrator tick;
    /// not an env knob.
    pub staged_domain: crate::identity::StagedDomain,
    /// The §5 back-off the localization pad's base honours, with the
    /// stale episode's floor (formal/FlintCatchupN.tla, HotFix "pad"):
    /// catch-up's `t_back`, FLINT_CATCHUP_TBACK_SECS, default 120 s.
    pub t_back: Duration,
}

impl Default for HotRejoinConfig {
    fn default() -> Self {
        HotRejoinConfig {
            lease_ms: 10_000,
            aer_wait: Duration::from_secs(3),
            aer_poll: Duration::from_millis(25),
            add_retries: 3,
            poll_interval: Duration::from_millis(500),
            window_target: Duration::from_secs(2),
            inline_delta_max: 64 * 1024 * 1024,
            staged_domain: crate::identity::StagedDomain::User,
            t_back: Duration::from_secs(120),
        }
    }
}

impl HotRejoinConfig {
    pub fn from_env() -> Self {
        let d = HotRejoinConfig::default();
        let ms = |k: &str, dv: Duration| {
            std::env::var(k)
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .map(Duration::from_millis)
                .unwrap_or(dv)
        };
        HotRejoinConfig {
            lease_ms: std::env::var("FLINT_HOT_REJOIN_LEASE_MS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(d.lease_ms),
            aer_wait: ms("FLINT_HOT_REJOIN_AER_WAIT_MS", d.aer_wait),
            aer_poll: d.aer_poll,
            add_retries: d.add_retries,
            poll_interval: d.poll_interval,
            window_target: ms("FLINT_HOT_REJOIN_WINDOW_TARGET_MS", d.window_target),
            inline_delta_max: std::env::var("FLINT_HOT_REJOIN_INLINE_DELTA_MAX_MIB")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .map(|mib| mib * 1024 * 1024)
                .unwrap_or(d.inline_delta_max),
            staged_domain: d.staged_domain,
            t_back: std::env::var("FLINT_CATCHUP_TBACK_SECS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .map(Duration::from_secs)
                .unwrap_or(d.t_back),
        }
    }
}

/// S2 kill switch — pure core (the F43 lesson: env-free logic + a thin
/// wrapper, so tests never mutate process env). Default ON: only an
/// explicit disabled/false/0 turns in-place RWX admission off and returns
/// admission to the Tier-1 NFS bounce.
pub fn rwx_inplace_admission(setting: Option<&str>) -> bool {
    !setting
        .map(|v| {
            v.eq_ignore_ascii_case("disabled") || v.eq_ignore_ascii_case("false") || v == "0"
        })
        .unwrap_or(false)
}

/// Thin env wrapper over [`rwx_inplace_admission`].
pub fn rwx_inplace_admission_enabled() -> bool {
    rwx_inplace_admission(std::env::var("FLINT_RWX_INPLACE_ADMISSION").ok().as_deref())
}

// ---------------------------------------------------------------------------
// Drill-only fault injection
// ---------------------------------------------------------------------------

/// Abort the controller process when FLINT_HOT_REJOIN_FAULT names this
/// point — SIGABRT semantics: no unwind, no cleanup, exactly a controller
/// death at that instant. Exists because the quiesced sub-span is ~150 ms
/// wide with ±100 ms tick-phase drift: no external kill can land inside it
/// deterministically, and the §9-8 adversarial set re-runs per SPDK bump.
/// Never set in production; the env is read per call so removing it from
/// the deployment disarms the next pod. Points:
///   `abort_after_quiesce` — right after W1 succeeds in either window
///   path, leaving the quiesce lease orphaned (the auto-release drill).
///   `abort_after_flip` — right after the esnap record flip: a committed,
///   flipped, un-localized window (the B1 resume drill).
fn fault_point(point: &str) {
    if std::env::var("FLINT_HOT_REJOIN_FAULT").is_ok_and(|v| v == point) {
        eprintln!("[HOT_REJOIN] FAULT INJECTION '{point}' — aborting the controller process NOW");
        std::process::abort();
    }
}

// ---------------------------------------------------------------------------
// Deterministic names — crash recovery and the scrub find artifacts by shape
// ---------------------------------------------------------------------------

/// The E_f export subsystem on the source survivor. NOT under `:volume:`
/// (see module note on the dead-controller reaper).
pub fn ef_export_nqn(volume_id: &StorageId) -> String {
    crate::identity::hotrejoin_export_nqn(volume_id)
}

/// The controller name the rejoin target attaches the E_f export under
/// (`bdev_nvme_attach_controller` name → bdevs `{name}n<nsid>`).
pub fn ef_controller_name(volume_id: &StorageId) -> String {
    format!("nvme_{}", ef_export_nqn(volume_id).replace(':', "_").replace('.', "_"))
}

/// The E_f bdev as seen on the rejoin target (the esnap clone's source).
pub fn ef_bdev_on_dst(volume_id: &StorageId) -> String {
    format!("{}n1", ef_controller_name(volume_id))
}

/// Stamp the shared transport bounds (B3 survivable reconnect + F42
/// fast-io-fail) onto an attach RPC built here. Every hot-rejoin attach is
/// either copy plumbing (a dead peer must fail the copy, not hang it — the
/// stall detector then compensates) or a future serving leg (a dead node
/// must fault out of the raid, not stall it).
fn bound_attach_transport(attach: &mut serde_json::Value) {
    crate::nvme_recovery::LegTransportPolicy::from_env().apply(&mut attach["params"]);
}

/// The esnap-clone head's lvol name on the rejoin target. Distinct from the
/// replica lvol name — the old head stays behind as the backfill landing
/// pad until localization disposes of it.
pub fn head_lvol_name(volume_id: &StorageId, replica_index: usize) -> String {
    crate::identity::hr_head_lvol_name(volume_id, replica_index)
}

/// Export id for the landing pad during the backfill (the pad is attached
/// on the SOURCE node as the shallow-copy destination). Distinct from the
/// replica export `{volume}_{index}`, which the live head leg owns.
pub fn pad_export_volume_id(volume_id: &StorageId, replica_index: usize) -> String {
    crate::identity::hrpad_export_id(volume_id, replica_index)
}

/// The replica export NQN (`export_replica` convention) — the subsystem
/// whose namespace the window swaps from the pad to the esnap head.
pub fn replica_export_nqn(volume_id: &StorageId, replica_index: usize) -> String {
    crate::identity::replica_export_nqn(volume_id, replica_index)
}

// ---------------------------------------------------------------------------
// Outcome
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum HotRejoinOutcome {
    /// The window committed and the record flipped. `localized` reports
    /// whether the backfill also completed in this call (a failure there is
    /// not fatal — the marker keeps the reconciler resuming it).
    Rejoined { window_ms: u128, localized: bool },
    /// Nothing to do / preconditions unmet (reason is operator-facing).
    NotEligible(&'static str),
    /// The 7b-4 inline window was attempted and unwound (budget overrun or
    /// a step failure). Node state and the marker are already cleaned; the
    /// caller should deny the inline path for a while and let the next
    /// attempt take the esnap window — this is NOT the 300 s failure
    /// back-off (nothing consumer-visible broke beyond one bounded
    /// quiesce).
    InlineAborted { reason: String },
    /// The source tie broke (formal/FlintCatchupN.tla, HotRefuse): a copy
    /// source of this leg is no longer an in-sync, unchanged, configured
    /// member of the live raid. The leg was taken out of the raid if it was
    /// in it, and demoted to stale with a forced re-revert; catch-up owns
    /// it from here.
    Refused { reason: String },
}

// ---------------------------------------------------------------------------
// Topology resolution
// ---------------------------------------------------------------------------

struct Topology<'a> {
    volume_id: &'a str,
    /// The inner-domain identity — the one wrapper→inner conversion for the
    /// whole window path (every deterministic-name mint keys on this).
    sid: StorageId,
    raid_name: String,
    consumer: &'a str,
    /// The stale replica being rejoined.
    rec: &'a ReplicaSyncRecord,
    idx: usize,
    identity: &'a ReplicaInfo,
    /// The E_f export host and the inline window's copy source: an in-sync
    /// configured base of the live raid (HotFix "win").
    src: &'a ReplicaInfo,
    /// `src`'s replica index and record entry, for the in-window
    /// membership re-check.
    src_idx: usize,
    src_rec: &'a ReplicaSyncRecord,
    /// Every in-sync replica (E_f must be cut on all of them to be a
    /// common epoch).
    survivors: Vec<Survivor<'a>>,
}

/// An in-sync survivor plus the bdev name addressing its LIVE head for the
/// E_f cut — the record's live uuid, exactly the epoch scheduler's
/// `snapshot_source`. The canonical `{lvs}/{lvol_name}` alias is NOT
/// authoritative for a survivor that itself hot-rejoined (its live head is
/// the promoted `_hr` clone): cutting by name fails with "No such device",
/// unwinds the window, demotes the rejoiner to stale, and the cycle repeats
/// — a livelock. Third instance of the name-vs-uuid aliasing class
/// (3-replica drill, 2026-07-03).
struct Survivor<'a> {
    info: &'a ReplicaInfo,
    /// `bdev_lvol_snapshot` target for the E_f cut.
    snapshot_source: String,
}

fn resolve<'a>(
    volume_id: &'a str,
    record: &'a VolumeSyncRecord,
    replicas: &'a [ReplicaInfo],
    consumer: &'a str,
    staged_domain: crate::identity::StagedDomain,
) -> Result<Topology<'a>, &'static str> {
    // One rejoin per volume at a time: the E_f export NQN is per-VOLUME, so
    // a second concurrent window would collide with the first's transport
    // (and its reconciler owns the marked replica anyway).
    if record.replicas.iter().any(|r| r.hot_rejoin.is_some()) {
        return Err("a hot rejoin is already in progress on this volume");
    }
    // Target preference: the most-converged standby (the 7b-2 trigger's
    // class — Tier-1's chase already did the bulk copy, so localization
    // replays the least), else the first stale replica (manual/drill path;
    // its cold chain makes localization long but never incorrect).
    // A leg under a LIVE maintenance-drain mark belongs to the roll: its
    // node's tgt is fair game for a planned restart, so it is not a
    // rejoin candidate until the roller clears the mark (or the mark's
    // lease expires — an expired mark reads as absent).
    let maint_now = crate::replica_sync::now_rfc3339();
    let rec = record
        .replicas
        .iter()
        .filter(|r| r.sync_state == SyncState::Standby && !r.maint_drain_live(&maint_now))
        .max_by_key(|r| {
            r.last_epoch
                .as_deref()
                .and_then(|e| epoch_seq(volume_id, e))
                .unwrap_or(0)
        })
        .or_else(|| {
            record
                .replicas
                .iter()
                .find(|r| r.sync_state == SyncState::Stale && !r.maint_drain_live(&maint_now))
        })
        .ok_or("no stale or standby replica to rejoin")?;
    let (idx, identity) = replicas
        .iter()
        .enumerate()
        .find(|(_, ri)| ri.lvol_uuid == rec.lvol_uuid)
        .ok_or("stale replica's identity is not in the replica list")?;
    let survivors: Vec<Survivor> = record
        .replicas
        .iter()
        .filter(|r| r.sync_state == SyncState::InSync)
        .filter_map(|r| {
            replicas.iter().find(|ri| ri.lvol_uuid == r.lvol_uuid).map(|ri| Survivor {
                info: ri,
                snapshot_source: r.live_lvol_uuid().to_string(),
            })
        })
        .collect();
    if survivors.is_empty() {
        return Err("no in-sync survivor to cut E_f on");
    }
    let src = pick_source(record, replicas, Some(consumer)).ok_or("no in-sync source")?;
    let (src_idx, src_rec) = record
        .replicas
        .iter()
        .enumerate()
        .find(|(_, r)| r.lvol_uuid == src.lvol_uuid)
        .ok_or("the source has no record entry")?;
    let sid = StorageId::of_handle(volume_id);
    Ok(Topology {
        volume_id,
        // The serving raid's name comes from the domain it was STAGED
        // under — the user handle for RWO, the backing handle for an RWX
        // volume's raid on its NFS server node (S2 in-place admission).
        raid_name: crate::identity::raid_name(&staged_domain.handle_for(&sid)),
        sid,
        consumer,
        rec,
        idx,
        identity,
        src,
        src_idx,
        src_rec,
        survivors,
    })
}

// ---------------------------------------------------------------------------
// The mechanism: pre-stage → window → flip → localize
// ---------------------------------------------------------------------------

/// Hot-rejoin the volume's (first) stale replica into its live raid.
/// `consumer` must be the node currently holding the raid. The record flip
/// is the commit point: after it, a localization failure leaves the marker
/// for the reconciler and is NOT an error of this call.
/// Can SPDK add a base to this ONLINE raid? v26.09 `raid_bdev_add_base_bdev`
/// takes only an EMPTY slot, name and uuid both null: the shape a member the
/// raid lost leaves (`raid_bdev_free_base_bdev_resource` nulls both outside
/// CONFIGURING; the info JSON prints a null uuid as all zeros). With none it
/// fails "no empty slot found in raid bdev" (-EINVAL). NodeStage names ""
/// for each member it leaves out, which an spdk-tgt with series patch 0016
/// creates as an empty slot of this shape (`raid_empty_slot`); one without
/// 0016 refuses "", and a raid that stage created from the legs it could
/// reach has a slot for each of them and no other.
fn raid_has_empty_slot(raid: &serde_json::Value) -> bool {
    raid.get("base_bdevs_list").and_then(|b| b.as_array()).is_some_and(|slots| {
        slots.iter().any(|slot| {
            slot.get("name").is_none_or(serde_json::Value::is_null)
                && slot
                    .get("uuid")
                    .and_then(|u| u.as_str())
                    .is_none_or(|u| u.bytes().all(|c| c == b'0' || c == b'-'))
        })
    })
}

/// After an unwound window: the consumer's pre-connect to the replica export
/// backs no raid slot. Left attached it is an F48 zombie on the leg's head:
/// catch-up's next tick severs it and defers that tick's rebuild. Detach it
/// now, unless a raid on the consumer names it as a base (an add that landed
/// despite its error): never pull a member.
async fn release_consumer_preconnect(rpc: &dyn HotRejoinRpc, topo: &Topology<'_>) {
    let expected = expected_remote_base_bdev(&topo.sid, topo.idx);
    let ctrl = expected.strip_suffix("n1").unwrap_or(&expected).to_string();
    match get_raids(rpc, topo.consumer).await {
        Ok(raids) => {
            let member = raids.iter().any(|r| {
                r.get("base_bdevs_list").and_then(|b| b.as_array()).is_some_and(|slots| {
                    slots
                        .iter()
                        .any(|slot| slot.get("name").and_then(|n| n.as_str()) == Some(expected.as_str()))
                })
            });
            if member {
                warn!(volume_id = topo.volume_id, controller = %ctrl,
                    "[HOT_REJOIN] The unwound window's consumer controller backs a raid base: kept");
            } else {
                detach_controller(rpc, topo.consumer, &ctrl).await;
            }
        }
        Err(e) => {
            debug!(volume_id = topo.volume_id, error = %e,
                "[HOT_REJOIN] Raid probe failed after the unwind: the consumer controller is left to catch-up's F48 sever");
        }
    }
}

pub async fn hot_rejoin_volume(
    rpc: &dyn HotRejoinRpc,
    store: &dyn CatchupStore,
    volume_id: &str,
    replicas: &[ReplicaInfo],
    consumer: &str,
    cfg: &HotRejoinConfig,
) -> Result<HotRejoinOutcome, RpcError> {
    let Some(record) = store.load(volume_id).await? else {
        return Ok(HotRejoinOutcome::NotEligible("single-replica volume"));
    };
    if record.epochs.is_empty() {
        // E_f seeds the head by itself, but localization needs a §5 base
        // lineage — and a volume with no epoch history yet has bigger
        // problems than a fast rejoin.
        return Ok(HotRejoinOutcome::NotEligible("no epoch history"));
    }
    let mut topo = match resolve(volume_id, &record, replicas, consumer, cfg.staged_domain) {
        Ok(t) => t,
        Err(why) => return Ok(HotRejoinOutcome::NotEligible(why)),
    };

    // The raid must be online on the consumer for a live add.
    let raids = get_raids(rpc, consumer).await?;
    let Some(raid) = raids.iter().find(|r| {
        r.get("name").and_then(|n| n.as_str()) == Some(topo.raid_name.as_str())
            && r.get("state").and_then(|s| s.as_str()) == Some("online")
    }) else {
        return Ok(HotRejoinOutcome::NotEligible("raid not online on consumer"));
    };
    // Membership barrier (§12, the record shape): a raid holding writes for
    // a leg loss not yet recorded is the node agent's for that second. W1's
    // quiesce would wait on the held writes, and the add would be refused
    // for the lost slot until the confirm; the next tick finds it settled.
    if crate::membership_barrier::holds_writes(raid) {
        return Ok(HotRejoinOutcome::NotEligible(
            "the raid holds writes for a leg loss not yet recorded (membership barrier)",
        ));
    }
    // No empty slot, no live add (`raid_has_empty_slot`). A raid NodeStage
    // assembled while this leg was unreachable has one where the target
    // takes empty slots (series 0016); where it does not, it has none, and
    // every attempt would quiesce the live raid and cut E_f for W7 to fail
    // with -EINVAL, and the intent would demote the standby for catch-up to
    // redo it. The leg stays a standby; the next assembly takes it.
    if !raid_has_empty_slot(raid) {
        return Ok(HotRejoinOutcome::NotEligible(
            "the live raid has no empty slot (assembled without this leg): it joins at the next assembly",
        ));
    }
    let raid = &crate::membership_barrier::healthy_view(raid);

    // HotFix "win" (formal/FlintCatchupN.tla): the window's source is a
    // CONFIGURED base of the live raid, not pick_source's record answer. A
    // leg can be record in_sync while it already misses acked writes (the
    // monitor's detection lag, a stale mark that never landed); the raid
    // that dropped it is the witness that knows. The window re-checks it
    // under the quiesce.
    let members = replica_sync::configured_replicas(raid, volume_id, &record);
    let Some((src_idx, src_rec, src)) = pick_window_source(&record, replicas, consumer, &members)
    else {
        return Ok(HotRejoinOutcome::NotEligible(
            "no in-sync replica is a configured base of the live raid",
        ));
    };
    topo.src = src;
    topo.src_idx = src_idx;
    topo.src_rec = src_rec;

    // HotFix "tie", before anything moves: a standby whose copy sources no
    // longer vouch for its head (one went stale since the copy, has a new
    // head, or is not a member of this raid) is not rejoined. It is demoted
    // to stale with a forced re-revert, as the stage's admission does.
    if topo.rec.sync_state == SyncState::Standby {
        if let Some(why) = record.source_tie_broken(&topo.rec.lvol_uuid, &members) {
            store
                .record_stale(volume_id, &topo.rec.lvol_uuid, &format!("hot rejoin refused: {}", why))
                .await?;
            store
                .emit(
                    volume_id,
                    "Warning",
                    "ReplicaSourceTieBroken",
                    &format!(
                        "Hot rejoin of replica {} on {} refused: {} — demoted to stale for a \
                         fresh catch-up",
                        topo.rec.lvol_uuid, topo.identity.node_name, why
                    ),
                )
                .await;
            return Ok(HotRejoinOutcome::Refused { reason: why });
        }
    }

    // Choose E_f: next epoch seq, stepping over any name already present on
    // a survivor (a stranded earlier E_f, or the scheduler winning a race
    // to this seq). The strict in-window cut still refuses EEXIST — this
    // pre-pick just makes collisions rare instead of fatal.
    // A scheduler cut that passed its hot-rejoin check just before this
    // rejoin's claim may still be cutting: wait it out, so its epoch is on
    // the survivor when we list (see `epoch_scheduler::cut_gate`).
    drop(crate::epoch_scheduler::cut_gate(volume_id).lock().await);
    let mut ef_seq = record.latest_epoch_seq(volume_id) + 1;
    let src_names = list_lvol_names(rpc, &topo.src.node_name, &topo.src.lvs_name).await?;
    while src_names.contains(&epoch_name(volume_id, ef_seq)) {
        ef_seq += 1;
    }
    let ef = epoch_name(volume_id, ef_seq);

    // The head name may still be held by the promoted head of an EARLIER
    // rejoin (7b-3 P1): the §5 revert supersedes it in the record but a
    // pre-fix chase left the lvol behind, and the orphan sweep protects
    // `_hr` shapes while the PV exists. W4 would EEXIST on it forever. If
    // the holder IS the record's live lvol, the previous rejoin's head is
    // still serving the leg's data — not ours to delete; refuse and let
    // catch-up supersede it first. Any other holder is a stranded stray:
    // delete it here, pre-intent, so every crash point stays marker-free.
    let head_name = head_lvol_name(&topo.sid, topo.idx);
    let head_alias = format!("{}/{}", topo.identity.lvs_name, head_name);
    if let Some(holder) = get_bdev(rpc, &topo.identity.node_name, &head_alias).await? {
        if holder.get("uuid").and_then(|u| u.as_str()) == Some(topo.rec.live_lvol_uuid()) {
            return Ok(HotRejoinOutcome::NotEligible(
                "head name held by the replica's live lvol (previous rejoin not yet superseded by catch-up)",
            ));
        }
        match rpc
            .spdk_rpc(
                &topo.identity.node_name,
                &json!({ "method": "bdev_lvol_delete", "params": { "name": head_alias } }),
            )
            .await
        {
            Ok(_) => info!(volume_id, node = %topo.identity.node_name, head = %head_alias,
                "[HOT_REJOIN] Deleted the stranded head of a superseded rejoin before the window"),
            Err(e) if is_missing(&e.to_string()) => {}
            Err(e) => return Err(format!("stranded head {} delete: {}", head_alias, e).into()),
        }
    }

    // 7b-4 path selection, read-only and before the intent: a converged
    // standby whose replay is estimably small takes the inline
    // fenced-final-delta window (no esnap head, no exposure); anything
    // else — stale targets, big or unestimable deltas, the knob off —
    // takes the O(1) esnap window.
    let inline_estimate = if cfg.inline_delta_max > 0
        && topo.rec.sync_state == SyncState::Standby
    {
        match estimate_unchased_delta(rpc, &topo).await {
            Ok(Some(bytes)) if bytes <= cfg.inline_delta_max => Some(bytes),
            Ok(_) => None,
            Err(e) => {
                tracing::debug!(volume_id, error = %e, "[HOT_REJOIN] Delta estimate failed — esnap path");
                None
            }
        }
    } else {
        None
    };

    // INTENT before any node mutation: from here every crash point is
    // marker-recoverable. A standby target is demoted to stale in the same
    // write (see mark_hot_rejoin_intent). The CAS closure no-ops if the
    // target changed state under us (e.g. a restage admitted it in_sync
    // between our load and the write) — verify the marker actually landed
    // before opening a window on a stranger.
    store.record_hot_rejoin_intent(volume_id, &topo.rec.lvol_uuid, &ef).await?;
    let intent_landed = store.load(volume_id).await?.is_some_and(|r| {
        r.replicas
            .iter()
            .any(|rec| rec.lvol_uuid == topo.rec.lvol_uuid && rec.hot_rejoin.as_deref() == Some(ef.as_str()))
    });
    if !intent_landed {
        return Ok(HotRejoinOutcome::NotEligible(
            "target replica changed state before the window opened",
        ));
    }
    // HotFix "tie", write-ahead: the window source joins this head's copy
    // sources before any of its data reaches the leg (the esnap head reads
    // its E_f; the inline window copies from it).
    store
        .record_copy_source(volume_id, &topo.rec.lvol_uuid, &topo.src.lvol_uuid)
        .await?;

    // 7b-4 inline path: any failure here unwinds node state inside
    // window_inline, clears the marker, and reports InlineAborted — the
    // orchestrator denies inline for a while and the next attempt takes
    // the esnap window. No 300 s failure back-off: nothing consumer-visible
    // broke beyond one bounded quiesce.
    if let Some(est) = inline_estimate {
        let attempt: Result<(Vec<(&'static str, u128)>, String), RpcError> = async {
            let dst_bdev = prestage_inline(rpc, &topo).await?;
            window_inline(rpc, &topo, &record, &ef, &dst_bdev, cfg).await
        }
        .await;
        match attempt {
            Ok((timings, live_uuid)) => {
                let window_ms: u128 = timings.iter().map(|(_, ms)| ms).sum();
                let cut_uuids: Vec<String> =
                    topo.survivors.iter().map(|s| s.info.lvol_uuid.clone()).collect();
                store
                    .record_hot_rejoin_flip(
                        volume_id,
                        &topo.rec.lvol_uuid,
                        &ef,
                        &cut_uuids,
                        &live_uuid,
                    )
                    .await?;
                // HotFix "tie" at the promotion: every source this head
                // copied from must still vouch for it as an in-sync member
                // of the live raid; otherwise out of the raid and demoted
                // (HotRefuse). After the flip, so E_f stays a recorded
                // epoch either way.
                if let Some(why) =
                    tie_broken_now(rpc, store, volume_id, &topo.raid_name, consumer, &topo.rec.lvol_uuid)
                        .await?
                {
                    refuse_rejoin(
                        rpc, store, volume_id, &topo.raid_name, consumer, &topo.rec.lvol_uuid, &why,
                    )
                    .await?;
                    return Ok(HotRejoinOutcome::Refused { reason: why });
                }
                // No localization phase exists: the leg is independent the
                // moment writes resume — promote in the same breath. A
                // crash between the flip and here is decoded by the
                // reconciler (leg-at-E_f, no esnap head → promote).
                store.record_in_sync(volume_id, &topo.rec.lvol_uuid, &ef).await?;
                let detail = timings
                    .iter()
                    .map(|(step, ms)| format!("{}={}ms", step, ms))
                    .collect::<Vec<_>>()
                    .join(" ");
                store
                    .emit(
                        volume_id,
                        "Normal",
                        "HotRejoinSucceeded",
                        &format!(
                            "Replica on {} hot-rejoined raid {} at {} in {}ms ({}); inline \
                             fenced final delta ({} bytes est.) — no esnap exposure, fully \
                             redundant immediately",
                            topo.identity.node_name, topo.raid_name, ef, window_ms, detail, est
                        ),
                    )
                    .await;
                info!(volume_id, node = %topo.identity.node_name, window_ms, "[HOT_REJOIN] Window committed (inline)");
                if window_ms > cfg.window_target.as_millis() {
                    store
                        .emit(
                            volume_id,
                            "Warning",
                            "HotRejoinWindowSlow",
                            &format!(
                                "Inline hot-rejoin window took {}ms against the {}ms target ({}) — \
                                 lower FLINT_HOT_REJOIN_INLINE_DELTA_MAX_MIB if this persists",
                                window_ms,
                                cfg.window_target.as_millis(),
                                detail
                            ),
                        )
                        .await;
                }
                // Post-window transport hygiene, best-effort: the copy
                // source's controller and its export re-admission are dead
                // weight now. Unless the source IS the consumer (a volume
                // whose only in-sync leg is the consumer's own): then the
                // copy controller is the consumer's pre-connect, the base
                // the add just made a member, and the source's host is the
                // consumer's. Removing that host fences the consumer off
                // the leg it admitted, and its controller reconnect-loops
                // with writes held until the leg faults out (nightly
                // 2026-12-10: the leg's export refused the consumer 300 ms
                // after the commit; the writer stalled).
                if topo.src.node_name != topo.consumer {
                    let expected = expected_remote_base_bdev(&topo.sid, topo.idx);
                    let ctrl = expected.strip_suffix("n1").unwrap_or(&expected).to_string();
                    detach_controller(rpc, &topo.src.node_name, &ctrl).await;
                    let _ = rpc
                        .spdk_rpc(
                            &topo.identity.node_name,
                            &json!({ "method": "nvmf_subsystem_remove_host",
                                     "params": { "nqn": replica_export_nqn(&topo.sid, topo.idx),
                                                  "host": flint_host_nqn(&topo.src.node_name) } }),
                        )
                        .await;
                }
                return Ok(HotRejoinOutcome::Rejoined { window_ms, localized: true });
            }
            Err(e) => {
                release_consumer_preconnect(rpc, &topo).await;
                store
                    .record_hot_rejoin_cleared(
                        volume_id,
                        &topo.rec.lvol_uuid,
                        &format!("inline window unwound: {}", e),
                        false,
                    )
                    .await?;
                store
                    .emit(
                        volume_id,
                        "Warning",
                        "HotRejoinUnwound",
                        &format!(
                            "Inline hot rejoin of replica on {} unwound ({}); the next attempt \
                             takes the esnap window",
                            topo.identity.node_name, e
                        ),
                    )
                    .await;
                warn!(volume_id, error = %e, "[HOT_REJOIN] Inline window unwound — esnap on retry");
                return Ok(HotRejoinOutcome::InlineAborted { reason: e.to_string() });
            }
        }
    }

    prestage(rpc, &topo).await.inspect_err(|_| {
        // Nothing consumer-visible was touched; the marker-driven scrub
        // owns whatever skeleton half-landed.
    })?;

    match window(rpc, &topo, &ef, &head_name, cfg).await {
        Ok((timings, head_uuid)) => {
            let window_ms: u128 = timings.iter().map(|(_, ms)| ms).sum();
            let cut_uuids: Vec<String> =
                topo.survivors.iter().map(|s| s.info.lvol_uuid.clone()).collect();
            store
                .record_hot_rejoin_flip(volume_id, &topo.rec.lvol_uuid, &ef, &cut_uuids, &head_uuid)
                .await?;
            // Drill point: controller death with a committed, flipped,
            // un-localized window — the B1 resume shape.
            fault_point("abort_after_flip");
            let detail = timings
                .iter()
                .map(|(step, ms)| format!("{}={}ms", step, ms))
                .collect::<Vec<_>>()
                .join(" ");
            store
                .emit(
                    volume_id,
                    "Normal",
                    "HotRejoinSucceeded",
                    &format!(
                        "Replica on {} hot-rejoined raid {} at {} in {}ms ({}); localizing the esnap chain",
                        topo.identity.node_name, topo.raid_name, ef, window_ms, detail
                    ),
                )
                .await;
            info!(volume_id, node = %topo.identity.node_name, window_ms, "[HOT_REJOIN] Window committed");
            if window_ms > cfg.window_target.as_millis() {
                store
                    .emit(
                        volume_id,
                        "Warning",
                        "HotRejoinWindowSlow",
                        &format!(
                            "Hot-rejoin quiesce window took {}ms against the {}ms target ({}) — \
                             if this persists, reconsider the atomic-add variant (§7 option b)",
                            window_ms,
                            cfg.window_target.as_millis(),
                            detail
                        ),
                    )
                    .await;
            }

            // Post-commit: reload the record (the flip changed it) and run
            // localization inline. Failure is retried by the reconciler.
            let localized = match store.load(volume_id).await? {
                Some(rec2) => {
                    let marked = rec2
                        .replicas
                        .iter()
                        .find(|r| r.lvol_uuid == topo.rec.lvol_uuid)
                        .cloned();
                    match marked {
                        Some(m) if m.hot_rejoin.is_some() => match localize(
                            rpc, store, &topo.sid, &rec2, &m, replicas, Some(consumer), cfg,
                        )
                        .await
                        {
                            Ok(Localized::Done) => true,
                            Ok(Localized::Refused(reason)) => {
                                return Ok(HotRejoinOutcome::Refused { reason })
                            }
                            Err(e) => {
                                // Hand off now: this owner stops here, and
                                // the reconciler takes the rejoin at the next
                                // tick, not after the F50 grace. If the write
                                // fails, the grace path still recovers it.
                                let ef = m.hot_rejoin.clone().unwrap_or_default();
                                if let Err(he) = store
                                    .record_hot_rejoin_handed_off(volume_id, &m.lvol_uuid, &ef)
                                    .await
                                {
                                    warn!(volume_id, error = %he, "[HOT_REJOIN] Hand-off to the reconciler not recorded — it resumes after the grace");
                                }
                                warn!(volume_id, error = %e, "[HOT_REJOIN] Localization deferred — handed to the reconciler (next tick)");
                                false
                            }
                        },
                        _ => true,
                    }
                }
                None => false,
            };
            Ok(HotRejoinOutcome::Rejoined { window_ms, localized })
        }
        Err(e) => {
            release_consumer_preconnect(rpc, &topo).await;
            store
                .record_hot_rejoin_cleared(
                    volume_id,
                    &topo.rec.lvol_uuid,
                    &format!("hot-rejoin window unwound: {}", e),
                    false,
                )
                .await?;
            store
                .emit(
                    volume_id,
                    "Warning",
                    "HotRejoinUnwound",
                    &format!(
                        "Hot rejoin of replica on {} unwound: {}",
                        topo.identity.node_name, e
                    ),
                )
                .await;
            Err(e)
        }
    }
}

/// Everything that can happen OUTSIDE the quiesce window: the E_f export
/// skeleton (subsystem + host fence + listener, NO namespace), the
/// namespace-less controller pre-connect on the rejoin target, and the
/// consumer-side controller to the replica export. In-window the only
/// transport work left is `add_ns` / the ns swap, surfaced by AER.
async fn prestage(rpc: &dyn HotRejoinRpc, topo: &Topology<'_>) -> Result<(), RpcError> {
    let nqn_ef = ef_export_nqn(&topo.sid);
    let src_node = &topo.src.node_name;
    let dst_node = &topo.identity.node_name;

    // E_f export skeleton on the source survivor.
    let create = json!({
        "method": "nvmf_create_subsystem",
        "params": { "nqn": nqn_ef, "allow_any_host": false, "model_number": "FLINT hot-rejoin E_f" }
    });
    match rpc.spdk_rpc(src_node, &create).await {
        Ok(_) => {}
        Err(e) if is_already_exists(&e.to_string()) => {}
        Err(e) => {
            // F48 (runah 2.9 run A): SPDK reports a DUPLICATE subsystem as
            // the generic "-32603 Unable to create subsystem", which the
            // textual already-exists matcher cannot recognize — a residual
            // or concurrently-created E_f skeleton then failed the whole
            // admission. Probe instead of parsing the message: if the
            // subsystem exists now, creation is converged.
            if get_subsystem(rpc, src_node, &nqn_ef).await.is_none() {
                return Err(format!("E_f subsystem on {}: {}", src_node, e).into());
            }
        }
    }
    let host_nqn = flint_host_nqn(dst_node);
    let host = json!({
        "method": "nvmf_subsystem_add_host",
        "params": { "nqn": nqn_ef, "host": host_nqn }
    });
    match rpc.spdk_rpc(src_node, &host).await {
        Ok(_) => {}
        Err(e) if is_already_exists(&e.to_string()) => {}
        Err(e) => {
            // F54 (runak 2.9): the same trap as F48, one RPC later. An
            // attempt that unwinds AFTER prestage leaves the E_f skeleton
            // behind with this host already fenced in; the retry's create
            // is adopted by the probe above, and then add_host fails with
            // a bare "-32603 Internal error" — SPDK says nothing about a
            // duplicate host, so there is no text to match. Parsing cost
            // the whole retry (~7min of backoff) for a subsystem that was
            // already in the wanted state. Probe the host list instead.
            if !subsystem_has_host(rpc, src_node, &nqn_ef, &host_nqn).await {
                return Err(format!("E_f host fence on {}: {}", src_node, e).into());
            }
        }
    }
    let src_ip = rpc.leg_ip(src_node).await?;
    // E_f is a leg like any other: it rides the cluster's leg transport,
    // which on anything but TCP must exist on the source's spdk-tgt first.
    let trtype = rpc.leg_transport().to_uppercase();
    crate::nvmeof_export::ensure_transport(&NodeRpc { rpc, node: src_node }, &trtype)
        .await
        .map_err(|e| format!("E_f transport on {}: {}", src_node, e))?;
    let listener = json!({
        "method": "nvmf_subsystem_add_listener",
        "params": {
            "nqn": nqn_ef,
            "listen_address": { "trtype": trtype, "traddr": src_ip, "trsvcid": "4420", "adrfam": "ipv4" }
        }
    });
    match rpc.spdk_rpc(src_node, &listener).await {
        Ok(_) => {}
        Err(e) if is_already_exists(&e.to_string()) => {}
        Err(e) => {
            // Same residual-skeleton path as the host fence above: a
            // leftover E_f carries its listener too. Whatever shape this
            // SPDK reports a duplicate listen address in, an address that
            // is already published is converged.
            if !subsystem_has_listener(rpc, src_node, &nqn_ef, &src_ip, "4420").await {
                return Err(format!("E_f listener on {}: {}", src_node, e).into());
            }
        }
    }

    // Pre-connect the rejoin target to the (still namespace-less) E_f
    // export — the in-window add_ns surfaces as an AER namespace hot-add.
    let ef_ctrl = ef_controller_name(&topo.sid);
    let mut attach = json!({
        "method": "bdev_nvme_attach_controller",
        "params": {
            "name": ef_ctrl, "trtype": trtype, "traddr": src_ip, "trsvcid": "4420",
            "subnqn": nqn_ef, "adrfam": "IPv4", "hostnqn": flint_host_nqn(dst_node)
        }
    });
    bound_attach_transport(&mut attach);
    attach_converged(rpc, dst_node, &attach, &ef_ctrl, "E_f pre-connect").await?;

    // Converge the replica export (subsystem/listener/fence; namespace =
    // the pad, its current state) and pre-connect the consumer to it. The
    // window swaps only the namespace.
    let pad_alias = format!("{}/{}", topo.identity.lvs_name, topo.identity.lvol_name);
    let conn = rpc
        .export_replica(dst_node, &pad_alias, &topo.sid, topo.idx, topo.consumer)
        .await?;
    let expected = expected_remote_base_bdev(&topo.sid, topo.idx);
    let ctrl = expected.strip_suffix("n1").unwrap_or(&expected).to_string();
    // F54 §3: identity-verified, not presence-verified (prestage_inline's
    // check, ported). The F48 zombie leaves a consumer controller + bdev
    // behind whose namespace view is the DESTROYED head — presence passed
    // here, then the window's ns-swap missed its AER budget and burned a
    // whole backoff cycle (the 357s-vs-264s recovery difference). A bdev
    // serving any uuid but the pad's is dead weight either way: replace it
    // with a fresh attach whose namespace state cannot be stale.
    let consumer_ok = get_bdev(rpc, topo.consumer, &expected)
        .await?
        .and_then(|b| b.get("uuid").and_then(|u| u.as_str()).map(String::from))
        .as_deref()
        == Some(topo.rec.live_lvol_uuid());
    if !consumer_ok {
        // Controller may exist but serve nothing usable (dead reconnect
        // loop after the replica's spdk-tgt restart, or the stale zombie
        // above) — replace it.
        detach_controller(rpc, topo.consumer, &ctrl).await;
        let mut attach = json!({
            "method": "bdev_nvme_attach_controller",
            "params": {
                "name": ctrl, "trtype": conn.transport.to_uppercase(),
                "traddr": conn.target_ip, "trsvcid": conn.target_port.to_string(),
                "subnqn": conn.nqn, "adrfam": "IPv4", "hostnqn": flint_host_nqn(topo.consumer)
            }
        });
        bound_attach_transport(&mut attach);
        // The detach above is best-effort — if it silently failed, this
        // attach is a duplicate over a still-registered controller.
        attach_converged(rpc, topo.consumer, &attach, &ctrl, "consumer pre-connect").await?;
    }
    Ok(())
}

/// The quiesce window (§7): every step timed, any failure unwound in
/// reverse dependency order. Returns per-step timings and the head's uuid.
async fn window(
    rpc: &dyn HotRejoinRpc,
    topo: &Topology<'_>,
    ef: &str,
    head_name: &str,
    cfg: &HotRejoinConfig,
) -> Result<(Vec<(&'static str, u128)>, String), RpcError> {
    let vol = topo.volume_id;
    let dst_node = &topo.identity.node_name;
    let src_node = &topo.src.node_name;
    let dst_lvs = &topo.identity.lvs_name;
    let nqn_ef = ef_export_nqn(&topo.sid);
    let nqn_replica = replica_export_nqn(&topo.sid, topo.idx);
    let expected = expected_remote_base_bdev(&topo.sid, topo.idx);
    let pad_alias = format!("{}/{}", dst_lvs, topo.identity.lvol_name);
    let head_alias = format!("{}/{}", dst_lvs, head_name);

    let mut timings: Vec<(&'static str, u128)> = Vec::new();
    let mut t = Instant::now();
    let mut lap = |name: &'static str, t: &mut Instant| {
        timings.push((name, t.elapsed().as_millis()));
        *t = Instant::now();
    };

    // Unwind bookkeeping.
    let mut cut_done = false;
    let mut ef_ns_added = false;
    let mut head_created = false;
    let mut ns_swapped = false;
    // The lease this window holds; every later lease call names it.
    let mut lease_id: Option<u64> = None;

    // Find the pad's nsid before touching anything (used by the swap).
    let pad_nsid = subsystem_nsid(rpc, dst_node, &nqn_replica).await?.unwrap_or(1);

    let result: Result<String, RpcError> = async {
        // W1: leased quiesce.
        let resp = rpc
            .spdk_rpc(
                topo.consumer,
                &json!({ "method": "bdev_raid_quiesce",
                         "params": { "name": topo.raid_name, "lease_ms": cfg.lease_ms } }),
            )
            .await
            .map_err(|e| format!("quiesce: {}", e))?;
        lease_id = lease_id_of(&resp);
        if lease_id.is_none() {
            warn!(volume_id = vol, "[HOT_REJOIN] Target issued no lease id (raid patch predates lease ids): a lapsed lease cannot be told from a renewed one, so this window relies on the lease outliving it");
        }
        lap("quiesce", &mut t);
        fault_point("abort_after_quiesce");

        // W1b, HotFix "win": with writes fenced, the source must still be
        // a configured base of the live raid.
        source_still_configured(rpc, topo).await?;

        // W2: E_f on every survivor — strict, all-or-abort, EEXIST refused
        // (an EEXIST snapshot was cut at some OTHER instant and is not the
        // quiesced image; adopting it silently is the §7 divergence bug).
        cut_ef_strict(rpc, &topo.survivors, ef).await?;
        cut_done = true;
        lap("cut E_f", &mut t);

        // W3: publish E_f under the pre-staged export; AER surfaces it on
        // the pre-connected rejoin target.
        rpc.spdk_rpc(
            src_node,
            &json!({ "method": "nvmf_subsystem_add_ns",
                     "params": { "nqn": nqn_ef,
                                  "namespace": { "bdev_name": format!("{}/{}", topo.src.lvs_name, ef) } } }),
        )
        .await
        .map_err(|e| format!("E_f add_ns: {}", e))?;
        ef_ns_added = true;
        let ef_bdev = ef_bdev_on_dst(&topo.sid);
        wait_bdev(rpc, dst_node, &ef_bdev, true, None, cfg)
            .await
            .map_err(|e| format!("E_f bdev on {}: {}", dst_node, e))?;
        // The E_f bdev is registered BEFORE SPDK has examined it, and the
        // lvol module's examine holds it open for WRITE until it is done
        // (vbdev_lvol.c, vbdev_lvs_examine: spdk_bdev_create_bs_dev_ext
        // opens read-write). An esnap clone taken meanwhile cannot get its
        // read-only-many claim: SPDK keeps the clone as a DEGRADED lvol with
        // no bdev, and bdev_lvol_clone_bdev still answers with its uuid
        // (kind replica-drop drill, 2026-12-09: "Cannot obtain read-only-many
        // claim while another descriptor is open for writing", then the ns
        // swap's add failed on the missing head).
        rpc.spdk_rpc(dst_node, &json!({ "method": "bdev_wait_for_examine" }))
            .await
            .map_err(|e| format!("E_f examine on {}: {}", dst_node, e))?;
        lap("export+aer E_f", &mut t);

        // W4: esnap-clone the head from the E_f bdev.
        let resp = rpc
            .spdk_rpc(
                dst_node,
                &json!({ "method": "bdev_lvol_clone_bdev",
                         "params": { "bdev": ef_bdev, "lvs_name": dst_lvs, "clone_name": head_name } }),
            )
            .await
            .map_err(|e| format!("esnap clone: {}", e))?;
        let head_uuid = resp
            .get("result")
            .and_then(|r| r.as_str())
            .map(String::from)
            .ok_or("bdev_lvol_clone_bdev returned no uuid")?;
        head_created = true;
        // A healthy clone's bdev is registered before the RPC answers; a
        // degraded one (above) never gets one. One lookup decides, BEFORE
        // W5 takes the pad's namespace away: the swap's add cannot open a
        // head that is not a bdev.
        match get_bdev(rpc, dst_node, &head_alias).await? {
            Some(b) if b.get("uuid").and_then(|u| u.as_str()) == Some(head_uuid.as_str()) => {}
            _ => {
                return Err(format!(
                    "esnap clone head {} on {} has no bdev (a degraded clone: the E_f bdev could not be claimed)",
                    head_alias, dst_node
                )
                .into())
            }
        }
        lap("esnap clone head", &mut t);

        // W5: swap the replica export's namespace pad → head. Two AER
        // round-trips (gone, then present with the head's uuid) — the
        // initiator must not serve the pad's cached namespace.
        rpc.spdk_rpc(
            dst_node,
            &json!({ "method": "nvmf_subsystem_remove_ns",
                     "params": { "nqn": nqn_replica, "nsid": pad_nsid } }),
        )
        .await
        .map_err(|e| format!("ns swap (remove): {}", e))?;
        ns_swapped = true;
        wait_bdev(rpc, topo.consumer, &expected, false, None, cfg)
            .await
            .map_err(|e| format!("ns swap (old ns still visible on consumer): {}", e))?;
        rpc.spdk_rpc(
            dst_node,
            &json!({ "method": "nvmf_subsystem_add_ns",
                     "params": { "nqn": nqn_replica,
                                  "namespace": { "bdev_name": head_alias, "nsid": pad_nsid } } }),
        )
        .await
        .map_err(|e| format!("ns swap (add): {}", e))?;
        wait_bdev(rpc, topo.consumer, &expected, true, Some(&head_uuid), cfg)
            .await
            .map_err(|e| format!("head bdev on consumer: {}", e))?;
        lap("export+aer head", &mut t);

        // W6: renew immediately before the add — hard invariant. Naming the
        // lease makes this renew-only: a lapsed lease is -ENOENT, a
        // successor's is -ESTALE, and neither is ever mistaken for ours.
        let mut renew = json!({ "name": topo.raid_name, "lease_ms": cfg.lease_ms });
        if let Some(id) = lease_id {
            renew["lease_id"] = json!(id);
        }
        rpc.spdk_rpc(
            topo.consumer,
            &json!({ "method": "bdev_raid_quiesce", "params": renew }),
        )
        .await
        .map_err(|e| format!("lease renew (window breached — never add): {}", e))?;
        lap("lease renew", &mut t);

        // W7: the patched add. EBUSY = a just-released lease's unquiesce in
        // flight — bounded retry.
        let mut add_params = json!({ "raid_bdev": topo.raid_name, "base_bdev": expected,
                                     "skip_rebuild": true });
        if let Some(id) = lease_id {
            // The target refuses the add unless the lease it holds is this
            // one — the lease that covered the E_f cut.
            add_params["lease_id"] = json!(id);
        }
        let add = json!({ "method": "bdev_raid_add_base_bdev", "params": add_params });
        let mut attempt = 0;
        loop {
            match rpc.spdk_rpc(topo.consumer, &add).await {
                Ok(_) => break,
                Err(e) if is_busy(&e.to_string()) && attempt < cfg.add_retries => {
                    attempt += 1;
                    if !cfg.aer_poll.is_zero() {
                        tokio::time::sleep(cfg.aer_poll).await;
                    }
                }
                Err(e) => return Err(format!("skip_rebuild add: {}", e).into()),
            }
        }
        lap("add --skip-rebuild", &mut t);

        // W8: release. -ENOENT = the lease auto-released already (expiry
        // deferred past the pinned add, then fired) — the release happened,
        // treat as success. Any other failure: v3 keeps the lease armed and
        // its expiry poller retries the release — commit anyway.
        match rpc
            .spdk_rpc(
                topo.consumer,
                &json!({ "method": "bdev_raid_unquiesce",
                         "params": lease_params(&topo.raid_name, lease_id) }),
            )
            .await
        {
            Ok(_) => {}
            Err(e)
                if is_missing(&e.to_string())
                    || e.to_string().contains("no quiesce lease")
                    || is_stale_lease(&e.to_string()) => {}
            Err(e) => {
                warn!(volume_id = vol, error = %e, "[HOT_REJOIN] Unquiesce failed post-add — v3 expiry poller owns the release");
            }
        }
        lap("unquiesce", &mut t);
        Ok(head_uuid)
    }
    .await;

    match result {
        Ok(head_uuid) => Ok((timings, head_uuid)),
        Err(e) => {
            // Unwind in reverse dependency order, best-effort.
            if ns_swapped {
                let _ = rpc
                    .spdk_rpc(
                        dst_node,
                        &json!({ "method": "nvmf_subsystem_remove_ns",
                                 "params": { "nqn": nqn_replica, "nsid": pad_nsid } }),
                    )
                    .await;
                let _ = rpc
                    .spdk_rpc(
                        dst_node,
                        &json!({ "method": "nvmf_subsystem_add_ns",
                                 "params": { "nqn": nqn_replica,
                                              "namespace": { "bdev_name": pad_alias, "nsid": pad_nsid } } }),
                    )
                    .await;
            }
            if head_created {
                let _ = rpc
                    .spdk_rpc(
                        dst_node,
                        &json!({ "method": "bdev_lvol_delete", "params": { "name": head_alias } }),
                    )
                    .await;
            }
            if ef_ns_added {
                let _ = rpc
                    .spdk_rpc(
                        src_node,
                        &json!({ "method": "nvmf_subsystem_remove_ns",
                                 "params": { "nqn": nqn_ef, "nsid": 1 } }),
                    )
                    .await;
            }
            if cut_done {
                // E_f never became a recorded epoch — reap it now rather
                // than leaving EEXIST-convergence litter.
                for s in &topo.survivors {
                    let alias = format!("{}/{}", s.info.lvs_name, ef);
                    let _ = rpc
                        .spdk_rpc(
                            &s.info.node_name,
                            &json!({ "method": "bdev_lvol_delete", "params": { "name": alias } }),
                        )
                        .await;
                }
            }
            // Named release: never takes down a successor's lease if ours
            // lapsed (-ESTALE is then the same non-event as -ENOENT).
            match rpc
                .spdk_rpc(
                    topo.consumer,
                    &json!({ "method": "bdev_raid_unquiesce",
                             "params": lease_params(&topo.raid_name, lease_id) }),
                )
                .await
            {
                Ok(_) => {}
                Err(e2)
                    if is_missing(&e2.to_string())
                        || e2.to_string().contains("no quiesce lease")
                        || is_stale_lease(&e2.to_string()) => {}
                Err(e2) => {
                    warn!(volume_id = vol, error = %e2, "[HOT_REJOIN] Unwind unquiesce failed — lease expiry will release");
                }
            }
            Err(e)
        }
    }
}

/// Cut E_f on every survivor, strictly fresh: EEXIST aborts (see W2 note),
/// any failure rolls back the snapshots already cut.
// ---------------------------------------------------------------------------
// 7b-4: the inline fenced-final-delta window (adaptive dual-path)
// ---------------------------------------------------------------------------

/// Pure half of the delta estimator: total allocated clusters the inline
/// window's base-inclusive replay would copy — every epoch snapshot at or
/// after the standby's mark plus the source head's un-snapshotted sliver.
/// `None` = not estimable (missing cluster counts, or user snapshots on the
/// source chain whose interleaving we can't order cheaply) — the caller
/// takes the esnap path.
fn sum_replay_clusters(
    lvols: &[serde_json::Value],
    volume_id: &str,
    base_seq: u64,
    src_head_name: &str,
) -> Option<u64> {
    let mut total: u64 = 0;
    let mut head_seen = false;
    for l in lvols {
        let name = l.get("name").and_then(|n| n.as_str())?;
        if crate::replica_sync::user_snapshot_ts(volume_id, name).is_some() {
            return None; // conservative: user snapshots interleave deltas
        }
        let is_epoch = epoch_seq(volume_id, name);
        let counted = match is_epoch {
            Some(seq) => seq >= base_seq,
            None if name == src_head_name => {
                head_seen = true;
                true
            }
            None => false,
        };
        if counted {
            total = total.saturating_add(l.get("num_allocated_clusters").and_then(|c| c.as_u64())?);
        }
    }
    if !head_seen {
        return None;
    }
    Some(total)
}

/// Estimate the bytes the inline window would copy. Read-only; any gap in
/// the data routes to the esnap path rather than guessing.
async fn estimate_unchased_delta(
    rpc: &dyn HotRejoinRpc,
    topo: &Topology<'_>,
) -> Result<Option<u64>, RpcError> {
    let Some(base) = topo.rec.last_epoch.as_deref() else { return Ok(None) };
    let Some(base_seq) = epoch_seq(topo.volume_id, base) else { return Ok(None) };
    let lvols = rpc
        .spdk_rpc(
            &topo.src.node_name,
            &json!({ "method": "bdev_lvol_get_lvols",
                     "params": { "lvs_name": topo.src.lvs_name } }),
        )
        .await?;
    let Some(lvols) = lvols.get("result").and_then(|r| r.as_array()).cloned() else {
        return Ok(None);
    };
    let Some(clusters) =
        sum_replay_clusters(&lvols, topo.volume_id, base_seq, &topo.src.lvol_name)
    else {
        return Ok(None);
    };
    let stores = rpc
        .spdk_rpc(
            &topo.src.node_name,
            &json!({ "method": "bdev_lvol_get_lvstores",
                     "params": { "lvs_name": topo.src.lvs_name } }),
        )
        .await?;
    let Some(cluster_size) = stores
        .get("result")
        .and_then(|r| r.as_array())
        .and_then(|a| a.first())
        .and_then(|s| s.get("cluster_size"))
        .and_then(|c| c.as_u64())
    else {
        return Ok(None);
    };
    Ok(Some(clusters.saturating_mul(cluster_size)))
}

/// Pre-window transport for the inline path: the replica export converged
/// and fenced to the CONSUMER with its controller pre-connected (the leg
/// the add uses — the handshake stays outside the window), plus the copy
/// SOURCE re-admitted on the same export and attached (the fenced final
/// delta's push path). Returns the source-side copy bdev.
async fn prestage_inline(rpc: &dyn HotRejoinRpc, topo: &Topology<'_>) -> Result<String, RpcError> {
    let dst_node = &topo.identity.node_name;
    let src_node = &topo.src.node_name;
    let live_uuid = topo.rec.live_lvol_uuid();
    let leg_alias = format!("{}/{}", topo.identity.lvs_name, topo.identity.lvol_name);
    let nqn_replica = replica_export_nqn(&topo.sid, topo.idx);
    let expected = expected_remote_base_bdev(&topo.sid, topo.idx);
    let ctrl = expected.strip_suffix("n1").unwrap_or(&expected).to_string();

    let conn = rpc
        .export_replica(dst_node, &leg_alias, &topo.sid, topo.idx, topo.consumer)
        .await?;

    // Consumer pre-connect, identity-verified (a reconnect-looping stale
    // controller serves nothing usable — replace it).
    let consumer_ok = get_bdev(rpc, topo.consumer, &expected)
        .await?
        .and_then(|b| b.get("uuid").and_then(|u| u.as_str()).map(String::from))
        .as_deref()
        == Some(live_uuid);
    if !consumer_ok {
        detach_controller(rpc, topo.consumer, &ctrl).await;
        let mut attach = json!({
            "method": "bdev_nvme_attach_controller",
            "params": {
                "name": ctrl, "trtype": conn.transport.to_uppercase(),
                "traddr": conn.target_ip, "trsvcid": conn.target_port.to_string(),
                "subnqn": conn.nqn, "adrfam": "IPv4", "hostnqn": flint_host_nqn(topo.consumer)
            }
        });
        bound_attach_transport(&mut attach);
        // The detach above is best-effort — if it silently failed, this
        // attach is a duplicate over a still-registered controller.
        attach_converged(rpc, topo.consumer, &attach, &ctrl, "consumer pre-connect").await?;
    }

    // Re-admit the copy source (the converge above fenced to the consumer
    // only). Raw add_host: any later export converge removes it again.
    let src_host_nqn = flint_host_nqn(src_node);
    let host = json!({
        "method": "nvmf_subsystem_add_host",
        "params": { "nqn": nqn_replica, "host": src_host_nqn }
    });
    match rpc.spdk_rpc(dst_node, &host).await {
        Ok(_) => {}
        Err(e) if is_already_exists(&e.to_string()) => {}
        // F54: a retry re-admitting a host it already admitted is converged,
        // and SPDK's duplicate is untextual — probe, do not parse.
        Err(e) => {
            if !subsystem_has_host(rpc, dst_node, &nqn_replica, &src_host_nqn).await {
                return Err(format!("copy-source re-admit on {}: {}", dst_node, e).into());
            }
        }
    }

    // Source-side copy attachment (reuse the steady chase's if live).
    let src_ok = get_bdev(rpc, src_node, &expected)
        .await?
        .and_then(|b| b.get("uuid").and_then(|u| u.as_str()).map(String::from))
        .as_deref()
        == Some(live_uuid);
    if !src_ok {
        detach_controller(rpc, src_node, &ctrl).await;
        let mut attach = json!({
            "method": "bdev_nvme_attach_controller",
            "params": {
                "name": ctrl, "trtype": conn.transport.to_uppercase(),
                "traddr": conn.target_ip, "trsvcid": conn.target_port.to_string(),
                "subnqn": conn.nqn, "adrfam": "IPv4", "hostnqn": flint_host_nqn(src_node)
            }
        });
        bound_attach_transport(&mut attach);
        attach_converged(rpc, src_node, &attach, &ctrl, "copy-source attach").await?;
    }
    Ok(expected)
}

/// The 7b-4 inline window: quiesce (the fence) → strict E_f → fenced final
/// delta onto the LEG ITSELF (base-inclusive replay to exactly E_f, aligned
/// as the local E_f snapshot) → renew → `--skip-rebuild` add of the leg →
/// unquiesce. No esnap head, no localization, no exposure: the leg is an
/// independent raid member from the instant writes resume. The delta copy
/// is bounded by lease/2 — an overrun unwinds (the quiesce is released,
/// the unrecorded E_f reaped; the partially-copied leg needs nothing, the
/// §5 chase is revert-first and idempotent over it).
async fn window_inline(
    rpc: &dyn HotRejoinRpc,
    topo: &Topology<'_>,
    record: &VolumeSyncRecord,
    ef: &str,
    dst_bdev_on_src: &str,
    cfg: &HotRejoinConfig,
) -> Result<(Vec<(&'static str, u128)>, String), RpcError> {
    let vol = topo.volume_id;
    let live_uuid = topo.rec.live_lvol_uuid().to_string();
    let leg_alias = format!("{}/{}", topo.identity.lvs_name, topo.identity.lvol_name);
    let expected = expected_remote_base_bdev(&topo.sid, topo.idx);
    let base = topo
        .rec
        .last_epoch
        .clone()
        .ok_or("inline window needs a standby chase mark")?;

    let mut timings: Vec<(&'static str, u128)> = Vec::new();
    let mut t = Instant::now();
    let mut lap = |name: &'static str, t: &mut Instant| {
        timings.push((name, t.elapsed().as_millis()));
        *t = Instant::now();
    };

    let mut cut_done = false;
    // The lease this window holds; every later lease call names it.
    let mut lease_id: Option<u64> = None;
    let result: Result<(), RpcError> = async {
        // W1: leased quiesce — the correctness fence for the fenced delta.
        let resp = rpc
            .spdk_rpc(
                topo.consumer,
                &json!({ "method": "bdev_raid_quiesce",
                         "params": { "name": topo.raid_name, "lease_ms": cfg.lease_ms } }),
            )
            .await
            .map_err(|e| format!("quiesce: {}", e))?;
        lease_id = lease_id_of(&resp);
        if lease_id.is_none() {
            warn!(volume_id = vol, "[HOT_REJOIN] Target issued no lease id (raid patch predates lease ids): a lapsed lease cannot be told from a renewed one, so this window relies on the lease outliving it");
        }
        lap("quiesce", &mut t);
        fault_point("abort_after_quiesce");

        // W1b, HotFix "win": with writes fenced, the source must still be
        // a configured base of the live raid.
        source_still_configured(rpc, topo).await?;

        // W2: strict E_f on every survivor (same all-or-abort as esnap).
        cut_ef_strict(rpc, &topo.survivors, ef).await?;
        cut_done = true;
        lap("cut E_f", &mut t);

        // W3: the fenced final delta — the phase-4 equalization run under
        // the quiesce instead of the unstaged fence, bounded by lease/2.
        let deadline = Instant::now() + Duration::from_millis(cfg.lease_ms / 2);
        copy_chain_to(
            rpc,
            vol,
            record,
            topo.src,
            topo.identity,
            &leg_alias,
            dst_bdev_on_src,
            Some(&base),
            ef,
            cfg.poll_interval,
            Some(deadline),
        )
        .await
        .map_err(|e| format!("fenced final delta: {}", e))?;
        lap("fenced final delta", &mut t);

        // W4: renew immediately before the add — hard invariant, renew-only
        // when the lease is named (see the esnap window's W6).
        let mut renew = json!({ "name": topo.raid_name, "lease_ms": cfg.lease_ms });
        if let Some(id) = lease_id {
            renew["lease_id"] = json!(id);
        }
        rpc.spdk_rpc(
            topo.consumer,
            &json!({ "method": "bdev_raid_quiesce", "params": renew }),
        )
        .await
        .map_err(|e| format!("lease renew (window breached — never add): {}", e))?;
        lap("lease renew", &mut t);

        // W5: identity-check the pre-staged leg (the namespace never
        // changed — no AER wait), then the patched add.
        let ok = get_bdev(rpc, topo.consumer, &expected)
            .await?
            .and_then(|b| b.get("uuid").and_then(|u| u.as_str()).map(String::from))
            .as_deref()
            == Some(live_uuid.as_str());
        if !ok {
            return Err(format!(
                "pre-staged leg {} lost or replaced on {} — never add",
                expected, topo.consumer
            )
            .into());
        }
        let mut add_params = json!({ "raid_bdev": topo.raid_name, "base_bdev": expected,
                                     "skip_rebuild": true });
        if let Some(id) = lease_id {
            // The target refuses the add unless the lease it holds is this
            // one — the lease that covered the E_f cut.
            add_params["lease_id"] = json!(id);
        }
        let add = json!({ "method": "bdev_raid_add_base_bdev", "params": add_params });
        let mut attempt = 0;
        loop {
            match rpc.spdk_rpc(topo.consumer, &add).await {
                Ok(_) => break,
                Err(e) if is_busy(&e.to_string()) && attempt < cfg.add_retries => {
                    attempt += 1;
                    if !cfg.aer_poll.is_zero() {
                        tokio::time::sleep(cfg.aer_poll).await;
                    }
                }
                Err(e) => return Err(format!("skip_rebuild add: {}", e).into()),
            }
        }
        lap("add --skip-rebuild", &mut t);

        // W6: release (same tolerant semantics as the esnap window).
        match rpc
            .spdk_rpc(
                topo.consumer,
                &json!({ "method": "bdev_raid_unquiesce",
                         "params": lease_params(&topo.raid_name, lease_id) }),
            )
            .await
        {
            Ok(_) => {}
            Err(e)
                if is_missing(&e.to_string())
                    || e.to_string().contains("no quiesce lease")
                    || is_stale_lease(&e.to_string()) => {}
            Err(e) => {
                warn!(volume_id = vol, error = %e, "[HOT_REJOIN] Unquiesce failed post-add — v3 expiry poller owns the release");
            }
        }
        lap("unquiesce", &mut t);
        Ok(())
    }
    .await;

    match result {
        Ok(()) => Ok((timings, live_uuid)),
        Err(e) => {
            if cut_done {
                // E_f never became a recorded epoch — reap it.
                for s in &topo.survivors {
                    let alias = format!("{}/{}", s.info.lvs_name, ef);
                    let _ = rpc
                        .spdk_rpc(
                            &s.info.node_name,
                            &json!({ "method": "bdev_lvol_delete", "params": { "name": alias } }),
                        )
                        .await;
                }
            }
            // Named release: never takes down a successor's lease if ours
            // lapsed (-ESTALE is then the same non-event as -ENOENT).
            match rpc
                .spdk_rpc(
                    topo.consumer,
                    &json!({ "method": "bdev_raid_unquiesce",
                             "params": lease_params(&topo.raid_name, lease_id) }),
                )
                .await
            {
                Ok(_) => {}
                Err(e2)
                    if is_missing(&e2.to_string())
                        || e2.to_string().contains("no quiesce lease")
                        || is_stale_lease(&e2.to_string()) => {}
                Err(e2) => {
                    warn!(volume_id = vol, error = %e2, "[HOT_REJOIN] Inline unwind unquiesce failed — lease expiry will release");
                }
            }
            Err(e)
        }
    }
}

async fn cut_ef_strict(
    rpc: &dyn CatchupRpc,
    survivors: &[Survivor<'_>],
    ef: &str,
) -> Result<(), RpcError> {
    let mut cut: Vec<(&str, String)> = Vec::new();
    for s in survivors {
        // The record's live head — never the canonical alias, which does
        // not exist on a survivor that itself hot-rejoined (see Survivor).
        let payload = json!({ "method": "bdev_lvol_snapshot",
                              "params": { "lvol_name": s.snapshot_source, "snapshot_name": ef } });
        match rpc.spdk_rpc(&s.info.node_name, &payload).await {
            Ok(_) => cut.push((&s.info.node_name, format!("{}/{}", s.info.lvs_name, ef))),
            Err(e) => {
                for (node, alias) in &cut {
                    let _ = rpc
                        .spdk_rpc(
                            node,
                            &json!({ "method": "bdev_lvol_delete", "params": { "name": alias } }),
                        )
                        .await;
                }
                let kind = if is_already_exists(&e.to_string()) {
                    "E_f name collision (concurrent epoch cut?)"
                } else {
                    "E_f cut failed"
                };
                return Err(format!("{} on {}: {}", kind, s.info.node_name, e).into());
            }
        }
    }
    Ok(())
}

/// Poll for a bdev to appear (optionally with an exact uuid) or disappear,
/// within the AER budget.
async fn wait_bdev(
    rpc: &dyn CatchupRpc,
    node: &str,
    name: &str,
    want_present: bool,
    want_uuid: Option<&str>,
    cfg: &HotRejoinConfig,
) -> Result<(), RpcError> {
    let deadline = Instant::now() + cfg.aer_wait;
    loop {
        let bdev = get_bdev(rpc, node, name).await?;
        let ok = match (&bdev, want_present) {
            (Some(b), true) => match want_uuid {
                Some(u) => b.get("uuid").and_then(|x| x.as_str()) == Some(u),
                None => true,
            },
            (None, false) => true,
            _ => false,
        };
        if ok {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "bdev {} did not become {} on {} within the AER budget",
                name,
                if want_present { "present" } else { "absent" },
                node
            )
            .into());
        }
        if !cfg.aer_poll.is_zero() {
            tokio::time::sleep(cfg.aer_poll).await;
        }
    }
}

fn is_busy(msg: &str) -> bool {
    msg.contains("EBUSY") || msg.contains("Code=-16") || msg.to_lowercase().contains("busy")
}

// --- lease identity -------------------------------------------------------
//
// `bdev_raid_quiesce` acquires OR renews with the same call, and a lease that
// lapsed (expired, auto-released, guest writes resumed) is gone by the time
// the window comes back to renew: the bare RPC then arms a FRESH lease and
// answers success, indistinguishable from a renewal. The skip_rebuild add
// that follows passes the target's held-lease check against a base that
// missed every write since the lapse — the silent divergence the single
// window exists to prevent. So the target now issues a `lease_id` on acquire,
// and the window names it on every later call: the renew becomes renew-only
// (`-ENOENT` if the lease lapsed, `-ESTALE` if a successor is held), the add
// is refused unless the held lease is that one, and the release never takes
// down a successor's lease. A target whose patch predates lease ids answers
// `true`: the window then runs the old protocol and says so once.

/// The lease id a `bdev_raid_quiesce` acquire returned, or `None` on a
/// target whose raid patch predates lease ids.
fn lease_id_of(resp: &serde_json::Value) -> Option<u64> {
    resp.get("result")?.get("lease_id")?.as_u64()
}

/// `{"name": raid}` plus `"lease_id"` when the target issued one. Never 0:
/// the target reads 0 as "unspecified".
fn lease_params(raid: &str, lease_id: Option<u64>) -> serde_json::Value {
    let mut p = json!({ "name": raid });
    if let Some(id) = lease_id {
        p["lease_id"] = json!(id);
    }
    p
}

/// The target holds a lease that is not the caller's (`-ESTALE`): the
/// caller's lapsed and another actor armed one. For a release that means
/// "ours is already gone" — the same non-event as `-ENOENT`.
fn is_stale_lease(msg: &str) -> bool {
    msg.contains("Code=-116") || msg.contains("not the caller's") || msg.contains("lapsed")
}

// --- converge probes (F48/F54) ---------------------------------------------
//
// SPDK reports "you already did this" for the nvmf subsystem builders in
// shapes that carry no recognizable text: a duplicate create is "-32603
// Unable to create subsystem", a duplicate host is a bare "-32603 Internal
// error". Parsing those messages loses a whole admission retry to a target
// that is already in the wanted state, so every builder in `prestage`
// re-reads the subsystem instead. An unreachable node reads as "not
// converged" and the caller fails — the honest direction.

/// The subsystem record for `nqn` on `node`, or `None` when the RPC fails
/// or the subsystem is absent.
async fn get_subsystem(rpc: &dyn CatchupRpc, node: &str, nqn: &str) -> Option<serde_json::Value> {
    rpc.spdk_rpc(node, &json!({ "method": "nvmf_get_subsystems" }))
        .await
        .ok()?
        .get("result")?
        .as_array()?
        .iter()
        .find(|s| s.get("nqn").and_then(|n| n.as_str()) == Some(nqn))
        .cloned()
}

/// True when `host_nqn` is already in the subsystem's allowed-host list.
async fn subsystem_has_host(
    rpc: &dyn CatchupRpc,
    node: &str,
    nqn: &str,
    host_nqn: &str,
) -> bool {
    get_subsystem(rpc, node, nqn)
        .await
        .as_ref()
        .and_then(|s| s.get("hosts"))
        .and_then(|h| h.as_array())
        .is_some_and(|hosts| {
            hosts
                .iter()
                .any(|h| h.get("nqn").and_then(|n| n.as_str()) == Some(host_nqn))
        })
}

/// True when the subsystem already publishes `traddr:trsvcid`. Compared on
/// address and port only — SPDK echoes adrfam/trtype back in its own case.
async fn subsystem_has_listener(
    rpc: &dyn CatchupRpc,
    node: &str,
    nqn: &str,
    traddr: &str,
    trsvcid: &str,
) -> bool {
    get_subsystem(rpc, node, nqn)
        .await
        .as_ref()
        .and_then(|s| s.get("listen_addresses"))
        .and_then(|l| l.as_array())
        .is_some_and(|addrs| {
            addrs.iter().any(|a| {
                a.get("traddr").and_then(|t| t.as_str()) == Some(traddr)
                    && a.get("trsvcid").and_then(|t| t.as_str()) == Some(trsvcid)
            })
        })
}

/// True when an initiator controller with this name exists on `node`.
async fn controller_present(rpc: &dyn CatchupRpc, node: &str, controller: &str) -> bool {
    rpc.spdk_rpc(
        node,
        &json!({ "method": "bdev_nvme_get_controllers", "params": { "name": controller } }),
    )
    .await
    .ok()
    .and_then(|r| r.get("result").and_then(|c| c.as_array()).map(|c| !c.is_empty()))
    .unwrap_or(false)
}

/// `bdev_nvme_attach_controller`, converged on state (P3, the F48/F54
/// class on the initiator side). A duplicate attach has two v26.05 shapes:
/// the name-checked one says "A controller named X already exists …", but
/// one layer down `spdk_bdev_nvme_create` reports a registered trid as
/// -EALREADY = "Operation already in progress" — no matchable text. And a
/// timeout whose attach landed reads as failure with the controller live.
/// So on any unrecognized error, ask for the controller instead of parsing.
async fn attach_converged(
    rpc: &dyn CatchupRpc,
    node: &str,
    attach: &serde_json::Value,
    controller: &str,
    context: &str,
) -> Result<(), RpcError> {
    match rpc.spdk_rpc(node, attach).await {
        Ok(_) => Ok(()),
        Err(e) if is_already_exists(&e.to_string()) => Ok(()),
        Err(e) => {
            if controller_present(rpc, node, controller).await {
                return Ok(());
            }
            Err(format!("{} on {}: {}", context, node, e).into())
        }
    }
}

async fn subsystem_nsid(
    rpc: &dyn CatchupRpc,
    node: &str,
    nqn: &str,
) -> Result<Option<u64>, RpcError> {
    let resp = rpc
        .spdk_rpc(node, &json!({ "method": "nvmf_get_subsystems" }))
        .await?;
    Ok(resp
        .get("result")
        .and_then(|r| r.as_array())
        .and_then(|subs| {
            subs.iter().find(|s| s.get("nqn").and_then(|n| n.as_str()) == Some(nqn))
        })
        .and_then(|s| s.get("namespaces"))
        .and_then(|n| n.as_array())
        .and_then(|nss| nss.first())
        .and_then(|ns| ns.get("nsid"))
        .and_then(|n| n.as_u64()))
}

// ---------------------------------------------------------------------------
// The marker-driven reconciler (called from the catch-up orchestrator)
// ---------------------------------------------------------------------------

/// Resolve every marker-claimed replica against reality — see the module
/// note's case table. Failures are contained per replica (warned + evented,
/// retried next tick).
pub async fn reconcile_marked(
    rpc: &dyn CatchupRpc,
    store: &dyn CatchupStore,
    volume_id: &str,
    record: &VolumeSyncRecord,
    replicas: &[ReplicaInfo],
    consumer_node: Option<&str>,
    cfg: &CatchupConfig,
) {
    // The one wrapper→inner conversion for the whole reconcile family —
    // callers (the two orchestrator ticks) hold the k8s PV name. The
    // serving raid's staged domain rides in on the config (S2: backing
    // for RWX, user for RWO).
    let sid = StorageId::of_handle(volume_id);
    let staged = cfg.staged_domain.handle_for(&sid);
    for rec in record.replicas.iter().filter(|r| r.hot_rejoin.is_some()) {
        // F50: a marker younger than the grace may belong to a LIVE window
        // in ANOTHER controller process (helm rolling-upgrade overlap; the
        // vestigial operator pod pre-F50) — the in-process claim cannot
        // see it, and a live pre-flip window is indistinguishable from a
        // crashed one by record state alone (both are stale+marker, head
        // not yet in the raid). Leave it alone: the owner commits, unwinds
        // (clearing the marker), or dies — and a dead window's artifacts
        // are inert (the data-plane quiesce lease self-expires). Markers
        // without a timestamp (older builds) reconcile immediately.
        if let Some(age) = rec.hot_rejoin_age(chrono::Utc::now()) {
            let grace = chrono::Duration::from_std(cfg.reconcile_grace)
                .unwrap_or_else(|_| chrono::Duration::seconds(300));
            if age < grace {
                debug!(
                    volume_id,
                    replica = %rec.lvol_uuid,
                    age_secs = age.num_seconds(),
                    "[HOT_REJOIN] Marker inside the reconcile grace — a live window may own it (F50); skipping"
                );
                continue;
            }
        }
        let outcome = match rec.sync_state {
            SyncState::Stale => {
                adopt_or_scrub(rpc, store, &sid, &staged, record, rec, replicas, consumer_node)
                    .await
            }
            SyncState::Standby => {
                resume_standby(
                    rpc, store, &sid, &staged, record, rec, replicas, consumer_node, cfg,
                )
                .await
            }
            // mark_in_sync clears the marker — an in_sync marked replica is
            // a record written by a newer build or a partial CAS; clear it.
            SyncState::InSync => {
                store
                    .record_hot_rejoin_cleared(
                        volume_id,
                        &rec.lvol_uuid,
                        "marker on an in_sync replica (defensive clear)",
                        false,
                    )
                    .await
            }
        };
        if let Err(e) = outcome {
            warn!(volume_id, replica = %rec.lvol_uuid, error = %e, "[HOT_REJOIN] Reconcile failed — retrying next cycle");
            store
                .emit(
                    volume_id,
                    "Warning",
                    "HotRejoinReconcileFailed",
                    &format!(
                        "Hot-rejoin reconcile of replica on {} failed: {}",
                        rec.node_name, e
                    ),
                )
                .await;
        }
    }
}

/// Is the rejoined head configured in the consumer's raid, and does it
/// belong to this replica's `_hr` head lvol?
#[allow(clippy::too_many_arguments)]
async fn live_head_leg(
    rpc: &dyn CatchupRpc,
    volume_id: &StorageId,
    staged: &crate::identity::StagedHandle,
    idx: usize,
    identity: &ReplicaInfo,
    consumer: Option<&str>,
    ef: &str,
) -> Result<Option<String>, RpcError> {
    let Some(consumer) = consumer else { return Ok(None) };
    let expected = expected_remote_base_bdev(volume_id, idx);
    let raid_name = crate::identity::raid_name(staged);
    let leg_configured = get_raids(rpc, consumer).await?.iter().any(|r| {
        r.get("name").and_then(|n| n.as_str()) == Some(raid_name.as_str())
            && r.get("base_bdevs_list")
                .and_then(|b| b.as_array())
                .map(|bases| {
                    bases.iter().any(|b| {
                        b.get("name").and_then(|n| n.as_str()) == Some(expected.as_str())
                            && b.get("is_configured").and_then(|c| c.as_bool()) == Some(true)
                    })
                })
                .unwrap_or(false)
    });
    if !leg_configured {
        return Ok(None);
    }
    // The leg is only THIS rejoin's if the consumer-side bdev carries the
    // head lvol's uuid (the namespace inherits the backing bdev's uuid).
    let head_alias = format!(
        "{}/{}",
        identity.lvs_name,
        head_lvol_name(volume_id, idx)
    );
    let head_uuid = get_bdev(rpc, &identity.node_name, &head_alias)
        .await?
        .and_then(|b| b.get("uuid").and_then(|u| u.as_str()).map(String::from));
    let consumer_uuid = get_bdev(rpc, consumer, &expected)
        .await?
        .and_then(|b| b.get("uuid").and_then(|u| u.as_str()).map(String::from));
    if let (Some(h), Some(c)) = (&head_uuid, &consumer_uuid) {
        if h == c {
            return Ok(Some(h.clone()));
        }
    }
    // Inline-admitted leg (7b-4): no esnap head — the raid member is the
    // replica lvol itself. It is only THIS window's if its chain is
    // aligned at exactly E_f (the align precedes the add, so an in-raid
    // leg at E_f proves the fenced delta committed).
    let leg_alias = format!("{}/{}", identity.lvs_name, identity.lvol_name);
    if let Some(leg) = get_bdev(rpc, &identity.node_name, &leg_alias).await? {
        let uuid = leg.get("uuid").and_then(|u| u.as_str()).map(String::from);
        let at_ef = leg
            .get("driver_specific")
            .and_then(|d| d.get("lvol"))
            .and_then(|l| l.get("base_snapshot"))
            .and_then(|s| s.as_str())
            == Some(ef);
        if at_ef {
            if let (Some(u), Some(c)) = (&uuid, &consumer_uuid) {
                if u == c {
                    return Ok(Some(u.clone()));
                }
            }
        }
    }
    Ok(None)
}

/// stale + marker OLDER THAN THE RECONCILE GRACE (the caller's F50 gate):
/// the window opened but the flip never landed. If the head leg is live in
/// the raid the add committed — adopt it (re-flip). If not, the window
/// died: scrub the strandings and release the claim.
/// A window that died between quiesce and unquiesce leaves the raid frozen
/// under an orphaned lease: guest writes stall until the lease auto-expires
/// (the full `lease_ms` — measured live at exactly 10.0 s, 2026-07-03). A
/// stale+marker decode proves no window is in flight for this volume (the
/// per-volume claim serializes them), so the reconciler releases the
/// quiesce defensively and the stall shrinks to reconciler latency. Safe in
/// both decode shapes: an uncommitted window mutated nothing behind the
/// quiesce, and a committed one's own next step was exactly this unquiesce.
/// `-ENOENT` ("no quiesce lease held" — the common case: the crash landed
/// outside the quiesced span, or the lease already expired) and a missing
/// raid are non-events, and no failure here may block the decode — the
/// data-plane lease expiry remains the backstop.
async fn release_orphaned_quiesce(
    rpc: &dyn CatchupRpc,
    volume_id: &StorageId,
    staged: &crate::identity::StagedHandle,
    consumer_node: Option<&str>,
) {
    let Some(consumer) = consumer_node else { return };
    let raid_name = crate::identity::raid_name(staged);
    match rpc
        .spdk_rpc(
            consumer,
            &json!({ "method": "bdev_raid_unquiesce", "params": { "name": raid_name } }),
        )
        .await
    {
        Ok(_) => {
            info!(volume_id = volume_id.as_str(), consumer, "[HOT_REJOIN] Released an orphaned quiesce lease left by a crashed window");
        }
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("no quiesce lease held") || msg.contains("not found") {
                debug!(volume_id = volume_id.as_str(), error = %msg, "[HOT_REJOIN] No orphaned quiesce to release");
            } else {
                warn!(volume_id = volume_id.as_str(), error = %msg, "[HOT_REJOIN] Defensive unquiesce failed — the lease expiry remains the backstop");
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn adopt_or_scrub(
    rpc: &dyn CatchupRpc,
    store: &dyn CatchupStore,
    volume_id: &StorageId,
    staged: &crate::identity::StagedHandle,
    record: &VolumeSyncRecord,
    rec: &ReplicaSyncRecord,
    replicas: &[ReplicaInfo],
    consumer_node: Option<&str>,
) -> Result<(), RpcError> {
    // First move, before any inspection: if the window died inside its
    // quiesced span, every second of decode work is a second of guest
    // write stall.
    release_orphaned_quiesce(rpc, volume_id, staged, consumer_node).await;

    let ef = rec.hot_rejoin.clone().expect("caller filters on marker");
    let Some((idx, identity)) = replicas
        .iter()
        .enumerate()
        .find(|(_, ri)| ri.lvol_uuid == rec.lvol_uuid)
    else {
        return store
            .record_hot_rejoin_cleared(volume_id.as_str(), &rec.lvol_uuid, "identity replaced", false)
            .await;
    };

    if let Some(head_uuid) =
        live_head_leg(rpc, volume_id, staged, idx, identity, consumer_node, &ef).await?
    {
        let cut_uuids: Vec<String> = record
            .replicas
            .iter()
            .filter(|r| r.sync_state == SyncState::InSync)
            .map(|r| r.lvol_uuid.clone())
            .collect();
        store
            .record_hot_rejoin_flip(volume_id.as_str(), &rec.lvol_uuid, &ef, &cut_uuids, &head_uuid)
            .await?;
        store
            .emit(
                volume_id.as_str(),
                "Normal",
                "HotRejoinAdopted",
                &format!(
                    "Adopted a committed hot rejoin on {} (flip was lost to a crash); localizing",
                    rec.node_name
                ),
            )
            .await;
        info!(volume_id = volume_id.as_str(), node = %rec.node_name, "[HOT_REJOIN] Adopted committed window");
        return Ok(());
    }

    scrub_uncommitted(rpc, volume_id, record, rec, replicas, idx, identity, &ef).await;
    store
        .record_hot_rejoin_cleared(
            volume_id.as_str(),
            &rec.lvol_uuid,
            "hot-rejoin window died before commit; artifacts scrubbed",
            false,
        )
        .await?;
    store
        .emit(
            volume_id.as_str(),
            "Normal",
            "HotRejoinScrubbed",
            &format!(
                "Scrubbed the stranded artifacts of an uncommitted hot rejoin on {}",
                rec.node_name
            ),
        )
        .await;
    Ok(())
}

/// Remove everything an uncommitted window may have stranded. Every delete
/// is missing-tolerant; the E_f snapshots are reaped only when E_f never
/// became a recorded epoch.
#[allow(clippy::too_many_arguments)]
async fn scrub_uncommitted(
    rpc: &dyn CatchupRpc,
    volume_id: &StorageId,
    record: &VolumeSyncRecord,
    _rec: &ReplicaSyncRecord,
    replicas: &[ReplicaInfo],
    idx: usize,
    identity: &ReplicaInfo,
    ef: &str,
) {
    let dst_node = &identity.node_name;
    let head_alias = format!("{}/{}", identity.lvs_name, head_lvol_name(volume_id, idx));
    let nqn_replica = replica_export_nqn(volume_id, idx);

    // The head may still be the replica export's namespace — release that
    // claim first or the lvol delete returns EBUSY. The next chase's
    // `ensure_dst_attached` converges the export back to the pad.
    if let Ok(Some(nsid)) = subsystem_nsid(rpc, dst_node, &nqn_replica).await {
        let _ = rpc
            .spdk_rpc(
                dst_node,
                &json!({ "method": "nvmf_subsystem_remove_ns",
                         "params": { "nqn": nqn_replica, "nsid": nsid } }),
            )
            .await;
    }
    let _ = rpc
        .spdk_rpc(
            dst_node,
            &json!({ "method": "bdev_lvol_delete", "params": { "name": head_alias } }),
        )
        .await;
    detach_controller(rpc, dst_node, &ef_controller_name(volume_id)).await;
    let nqn_ef = ef_export_nqn(volume_id);
    for r in record.replicas.iter().filter(|r| r.sync_state == SyncState::InSync) {
        if let Some(ri) = replicas.iter().find(|ri| ri.lvol_uuid == r.lvol_uuid) {
            let _ = rpc
                .spdk_rpc(
                    &ri.node_name,
                    &json!({ "method": "nvmf_delete_subsystem", "params": { "nqn": nqn_ef } }),
                )
                .await;
            if !record.epochs.iter().any(|e| e.name == ef) {
                let alias = format!("{}/{}", ri.lvs_name, ef);
                let _ = rpc
                    .spdk_rpc(
                        &ri.node_name,
                        &json!({ "method": "bdev_lvol_delete", "params": { "name": alias } }),
                    )
                    .await;
            }
        }
    }
}

/// standby + marker: resume localization while the leg lives; when the leg
/// is gone (restage excluded it, or the esnap chain broke) either promote a
/// head that already localized, or demote to stale.
#[allow(clippy::too_many_arguments)]
async fn resume_standby(
    rpc: &dyn CatchupRpc,
    store: &dyn CatchupStore,
    volume_id: &StorageId,
    staged: &crate::identity::StagedHandle,
    record: &VolumeSyncRecord,
    rec: &ReplicaSyncRecord,
    replicas: &[ReplicaInfo],
    consumer_node: Option<&str>,
    cfg: &CatchupConfig,
) -> Result<(), RpcError> {
    let ef = rec.hot_rejoin.clone().expect("caller filters on marker");
    let Some((idx, identity)) = replicas
        .iter()
        .enumerate()
        .find(|(_, ri)| ri.lvol_uuid == rec.lvol_uuid)
    else {
        return store
            .record_hot_rejoin_cleared(volume_id.as_str(), &rec.lvol_uuid, "identity replaced", true)
            .await;
    };

    if live_head_leg(rpc, volume_id, staged, idx, identity, consumer_node, &ef)
        .await?
        .is_some()
    {
        let hr_cfg = HotRejoinConfig {
            poll_interval: cfg.poll_interval,
            staged_domain: cfg.staged_domain,
            t_back: cfg.t_back,
            ..HotRejoinConfig::default()
        };
        return localize(
            rpc, store, volume_id, record, rec, replicas, consumer_node, &hr_cfg,
        )
        .await
        .map(|_| ());
    }

    // Leg gone. Localized already? Then it is an ordinary standby at E_f —
    // release the claim and let phase-4 admission own it.
    let head_alias = format!("{}/{}", identity.lvs_name, head_lvol_name(volume_id, idx));
    let head = get_bdev(rpc, &identity.node_name, &head_alias).await?;
    let localized = head
        .as_ref()
        .and_then(|b| b.get("driver_specific"))
        .and_then(|d| d.get("lvol"))
        .and_then(|l| l.get("base_snapshot"))
        .and_then(|s| s.as_str())
        == Some(ef.as_str());
    if localized {
        store
            .record_hot_rejoin_cleared(
                volume_id.as_str(),
                &rec.lvol_uuid,
                "localized standby; leg not in the current raid — phase-4 admission owns it",
                false,
            )
            .await?;
        info!(volume_id = volume_id.as_str(), node = %rec.node_name, "[HOT_REJOIN] Promoted localized head to plain standby");
        return Ok(());
    }

    // Not localized and not serving: the esnap head is unusable without its
    // remote parent — demote and let the ordinary catch-up rebuild.
    if head.is_some() {
        let _ = rpc
            .spdk_rpc(
                &identity.node_name,
                &json!({ "method": "bdev_lvol_delete", "params": { "name": head_alias } }),
            )
            .await;
    }
    detach_controller(rpc, &identity.node_name, &ef_controller_name(volume_id)).await;
    store
        .record_hot_rejoin_cleared(
            volume_id.as_str(),
            &rec.lvol_uuid,
            "hot-rejoined leg lost before localization; demoted for ordinary catch-up",
            true,
        )
        .await?;
    store
        .emit(
            volume_id.as_str(),
            "Warning",
            "HotRejoinDemoted",
            &format!(
                "Hot-rejoined replica on {} lost its leg before localization — demoted to stale",
                rec.node_name
            ),
        )
        .await;
    Ok(())
}

// ---------------------------------------------------------------------------
// Localization: pad backfill → local E_f → set_parent → dispose pad
// ---------------------------------------------------------------------------

/// Design item 1's choreography. Idempotent at every rung: a crash resumes
/// here via the marker, and a head already re-rooted onto the local E_f
/// short-circuits straight to cleanup.
#[allow(clippy::too_many_arguments)]
async fn localize(
    rpc: &dyn CatchupRpc,
    store: &dyn CatchupStore,
    volume_id: &StorageId,
    record: &VolumeSyncRecord,
    rec: &ReplicaSyncRecord,
    replicas: &[ReplicaInfo],
    consumer_node: Option<&str>,
    cfg: &HotRejoinConfig,
) -> Result<Localized, RpcError> {
    let ef = rec.hot_rejoin.clone().expect("caller filters on marker");
    let Some((idx, identity)) = replicas
        .iter()
        .enumerate()
        .find(|(_, ri)| ri.lvol_uuid == rec.lvol_uuid)
    else {
        return Ok(Localized::Done);
    };
    let raid_name = crate::identity::raid_name(&cfg.staged_domain.handle_for(volume_id));
    let dst_node = &identity.node_name;
    let dst_lvs = &identity.lvs_name;
    let head_name = head_lvol_name(volume_id, idx);
    let head_alias = format!("{}/{}", dst_lvs, head_name);
    let pad_alias = format!("{}/{}", dst_lvs, identity.lvol_name);
    let ef_local_alias = format!("{}/{}", dst_lvs, ef);

    // Inline-admitted leg (7b-4): there is no esnap head — the raid member
    // is the replica lvol itself, aligned at E_f by the in-window fenced
    // delta. Promotion is all that remains, and the esnap tail below must
    // NEVER run for it: the "pad" alias IS the serving leg (its disposal
    // would repeat the orphan-sweep P0 by hand).
    if get_bdev(rpc, dst_node, &head_alias).await?.is_none() {
        let leg = get_bdev(rpc, dst_node, &pad_alias).await?.ok_or_else(|| {
            format!(
                "neither esnap head {} nor the leg {} is present on {}",
                head_alias, pad_alias, dst_node
            )
        })?;
        let at_ef = leg
            .get("driver_specific")
            .and_then(|d| d.get("lvol"))
            .and_then(|l| l.get("base_snapshot"))
            .and_then(|s| s.as_str())
            == Some(ef.as_str());
        let is_live = leg.get("uuid").and_then(|u| u.as_str()) == Some(rec.live_lvol_uuid());
        if !(at_ef && is_live) {
            return Err(format!(
                "marked leg {} on {} is not the live lvol aligned at {} — cannot promote",
                pad_alias, dst_node, ef
            )
            .into());
        }
        // HotFix "tie" at the promotion (HotRefuse otherwise).
        let consumer = consumer_node.ok_or("no consumer node to read the raid's membership from")?;
        if let Some(why) =
            tie_broken_now(rpc, store, volume_id.as_str(), &raid_name, consumer, &rec.lvol_uuid).await?
        {
            refuse_rejoin(rpc, store, volume_id.as_str(), &raid_name, consumer, &rec.lvol_uuid, &why)
                .await?;
            return Ok(Localized::Refused(why));
        }
        store.record_in_sync(volume_id.as_str(), &rec.lvol_uuid, &ef).await?;
        store
            .emit(
                volume_id.as_str(),
                "Normal",
                "HotRejoinLocalized",
                &format!(
                    "Hot-rejoined replica on {} was admitted by the inline fenced delta at {} — \
                     fully redundant with no esnap exposure",
                    rec.node_name, ef
                ),
            )
            .await;
        info!(volume_id = volume_id.as_str(), node = %rec.node_name, ef = %ef, "[HOT_REJOIN] Inline admission promoted");
        return Ok(Localized::Done);
    }
    let head = get_bdev(rpc, dst_node, &head_alias)
        .await?
        .ok_or_else(|| format!("esnap head {} missing on {}", head_alias, dst_node))?;
    let already_localized = head
        .get("driver_specific")
        .and_then(|d| d.get("lvol"))
        .and_then(|l| l.get("base_snapshot"))
        .and_then(|s| s.as_str())
        == Some(ef.as_str());

    if !already_localized {
        let ef_seq = epoch_seq(volume_id.as_str(), &ef)
            .ok_or_else(|| format!("marker {} is not an epoch of {}", ef, volume_id))?;
        let present = list_lvol_names(rpc, dst_node, dst_lvs).await?;

        if present.contains(&ef) {
            // A previous attempt's backfill completed and crashed between
            // the align and set_parent. Any COMPLETED local E_f is THE E_f
            // (§5 source-independence: a base-inclusive replay to E_f is
            // bit-identical whichever survivor sourced it), so the resume
            // needs no source, no transport and no data movement — and
            // repeating the replay would collide with the existing local
            // E_f at the align. Straight to the re-root.
            info!(volume_id = volume_id.as_str(), ef = %ef, "[HOT_REJOIN] Local E_f already present — resume skips the backfill");
        } else {
            // §5 base for the pad, HotFix "pad" (formal/FlintCatchupN.tla):
            // the catch-up revert's rule, the back-off and the stale
            // episode's floor, over this leg's own epochs below E_f. Not the
            // pad's chain top: a STALE target was never chased, and its top
            // may be an epoch cut while it already missed acked writes
            // (FlintCatchupN3CHot). None → the thin-aware full build.
            let present_epochs: HashSet<String> = present
                .iter()
                .filter(|n| epoch_seq(volume_id.as_str(), n).is_some())
                .cloned()
                .collect();
            let below_ef: HashSet<String> = present_epochs
                .iter()
                .filter(|n| epoch_seq(volume_id.as_str(), n).is_some_and(|s| s < ef_seq))
                .cloned()
                .collect();
            let base = select_base_epoch(volume_id.as_str(), record, rec, &below_ef, cfg.t_back);

            // The backfill source must actually COVER the replay: E_f (and the
            // base, when set) in its LIVE lineage. A survivor that localized
            // its OWN rejoin after cutting this E_f may have re-rooted past it,
            // and retention retires it eventually — blindly re-picking the
            // preferred source then retries into the same wall every cycle
            // while another chain may still hold the epoch (observed live,
            // Drill B redux 2026-07-03: HotRejoinReconcileFailed ×3). Fail
            // over to any covering source. When NONE covers definitively, the
            // committed window is unrecoverable by replay — keep the claim and
            // fail the cycle: the dead E_f export fails the leg soon after,
            // and the leg-gone reconcile arm demotes it (never force-demote a
            // leg that may still be serving raid writes).
            // HotFix "tie": the backfill source is an in-sync configured
            // member of the live raid.
            let consumer =
                consumer_node.ok_or("no consumer node to read the raid's membership from")?;
            let members =
                live_members(rpc, consumer, &raid_name, volume_id.as_str(), record).await?;
            let candidates: Vec<&ReplicaInfo> = in_sync_sources(record, replicas, consumer_node)
                .into_iter()
                .filter(|s| members.contains(&s.lvol_uuid))
                .collect();
            let mut base = base;
            let src = loop {
                match select_covering_source_among(
                    rpc,
                    record,
                    candidates.clone(),
                    &ef,
                    base.as_deref(),
                )
                .await?
                {
                    CoveringSource::Covering(src) => break src,
                    CoveringSource::NoneInSync => {
                        return Err("no in-sync source for the backfill".into())
                    }
                    // No member lineage holds the base any more (retention
                    // retired it there; B1's wedge). The full build needs
                    // only E_f covered, as the catch-up falls back to it.
                    CoveringSource::NoneCovering if base.is_some() => base = None,
                    CoveringSource::NoneCovering => {
                        return Err(format!(
                            "{} is in no in-sync source lineage (base {}) — the committed \
                             window cannot localize by replay; awaiting the leg-gone demote",
                            ef,
                            base.as_deref().unwrap_or("<full>"),
                        )
                        .into())
                    }
                }
            };

            // The backfill source joins the head's copy sources before its
            // data does, and the base is pinned against retention (as the
            // catch-up pins its own) for the length of the replay.
            store
                .record_copy_source(volume_id.as_str(), &rec.lvol_uuid, &src.lvol_uuid)
                .await?;
            // A tie already broken refuses now, before the replay's work
            // (HotLocalize needs it; HotRefuse otherwise). The check before
            // in_sync below still catches one that breaks during the replay.
            if let Some(why) =
                tie_broken_now(rpc, store, volume_id.as_str(), &raid_name, consumer, &rec.lvol_uuid)
                    .await?
            {
                refuse_rejoin(
                    rpc, store, volume_id.as_str(), &raid_name, consumer, &rec.lvol_uuid, &why,
                )
                .await?;
                return Ok(Localized::Refused(why));
            }
            let pinned = match &base {
                Some(b) => b.clone(),
                None => record
                    .oldest_epoch(volume_id.as_str())
                    .ok_or("no recorded epoch to anchor the pad's full build")?
                    .to_string(),
            };
            store.pin_retention(volume_id.as_str(), &pinned).await?;

            // Revert the pad onto the base (or empty) — the landing pad must be
            // write-virgin for the replay. Its lvol name is the stable replica
            // alias, so this is crash-idempotent exactly like the §5 revert.
            let pad_uuid = match &base {
                Some(b) => {
                    let base_alias = format!("{}/{}", dst_lvs, b);
                    let uuid =
                        revert_head(rpc, dst_node, &pad_alias, &identity.lvol_name, &base_alias)
                            .await?;
                    // HotFix "reap": this leg's epochs newer than the base are
                    // copies a later revert could re-base on (F75); the
                    // catch-up's revert reaps them too.
                    reap_epochs_newer_than_base(
                        rpc, dst_node, dst_lvs, volume_id.as_str(), b, &present_epochs,
                    )
                    .await?;
                    uuid
                }
                None => {
                    let src_ef_alias = format!("{}/{}", src.lvs_name, ef);
                    let src_ef = get_bdev(rpc, &src.node_name, &src_ef_alias)
                        .await?
                        .ok_or_else(|| {
                            format!("E_f {} missing on source {}", src_ef_alias, src.node_name)
                        })?;
                    let bytes = src_ef.get("num_blocks").and_then(|v| v.as_u64()).unwrap_or(0)
                        * src_ef.get("block_size").and_then(|v| v.as_u64()).unwrap_or(0);
                    if bytes == 0 {
                        return Err("cannot size the landing pad: E_f reports no size".into());
                    }
                    let uuid = revert_head_to_empty(
                        rpc,
                        dst_node,
                        &pad_alias,
                        &identity.lvol_name,
                        dst_lvs,
                        bytes.div_ceil(1024 * 1024),
                    )
                    .await?;
                    // HotFix "reap", the full build: every retained epoch name.
                    reap_retained_epochs_for_full_build(
                        rpc, dst_node, dst_lvs, volume_id.as_str(), record, &present_epochs,
                    )
                    .await?;
                    uuid
                }
            };

            // Attach the pad on the source as the shallow-copy destination —
            // under its OWN export id: the replica export belongs to the live
            // head leg now.
            let conn = rpc
                .export_pad(dst_node, &pad_uuid, volume_id, idx, &src.node_name)
                .await?;
            let pad_ctrl = format!("nvme_{}", conn.nqn.replace(':', "_").replace('.', "_"));
            let pad_bdev = format!("{}n1", pad_ctrl);
            if let Some(b) = get_bdev(rpc, &src.node_name, &pad_bdev).await? {
                if b.get("uuid").and_then(|u| u.as_str()) != Some(pad_uuid.as_str()) {
                    detach_controller(rpc, &src.node_name, &pad_ctrl).await;
                }
            }
            if get_bdev(rpc, &src.node_name, &pad_bdev).await?.is_none() {
                let mut attach = json!({
                    "method": "bdev_nvme_attach_controller",
                    "params": {
                        "name": pad_ctrl, "trtype": conn.transport.to_uppercase(),
                        "traddr": conn.target_ip, "trsvcid": conn.target_port.to_string(),
                        "subnqn": conn.nqn, "adrfam": "IPv4",
                        "hostnqn": flint_host_nqn(&src.node_name)
                    }
                });
                bound_attach_transport(&mut attach);
                attach_converged(rpc, &src.node_name, &attach, &pad_ctrl, "pad attach").await?;
            }

            // Base-inclusive replay to exactly E_f; the final align snapshots
            // the pad as the LOCAL E_f.
            copy_chain_to(
                rpc,
                volume_id.as_str(),
                record,
                src,
                identity,
                &pad_alias,
                &pad_bdev,
                base.as_deref(),
                &ef,
                cfg.poll_interval,
                None,
            )
            .await?;
        }

        // Re-root the esnap head onto the local E_f (strips the external
        // parent). "already parent" = a crash between set_parent and the
        // record write — converged.
        let set_parent = json!({ "method": "bdev_lvol_set_parent",
                                 "params": { "lvol_name": head_alias, "parent_name": ef_local_alias } });
        match rpc.spdk_rpc(dst_node, &set_parent).await {
            Ok(_) => {}
            Err(e) if is_already_exists(&e.to_string()) => {}
            Err(e) => return Err(format!("set_parent: {}", e).into()),
        }
    }

    // Cleanup, all missing-tolerant: the pad's copy transport, the pad
    // itself (now a redundant clone of the local E_f), and the E_f export
    // chain the esnap no longer needs. The pad detaches from EVERY in-sync
    // node — the backfill may have failed over between cycles, so the
    // attach can live on a node the current preference order would not
    // re-pick.
    {
        let pad_nqn = format!(
            "nqn.2024-11.com.flint:volume:{}",
            pad_export_volume_id(volume_id, idx)
        );
        let pad_ctrl = format!("nvme_{}", pad_nqn.replace(':', "_").replace('.', "_"));
        for src in in_sync_sources(record, replicas, consumer_node) {
            detach_controller(rpc, &src.node_name, &pad_ctrl).await;
        }
        let _ = rpc
            .spdk_rpc(
                dst_node,
                &json!({ "method": "nvmf_delete_subsystem", "params": { "nqn": pad_nqn } }),
            )
            .await;
    }
    let _ = rpc
        .spdk_rpc(
            dst_node,
            &json!({ "method": "bdev_lvol_delete", "params": { "name": pad_alias } }),
        )
        .await;
    detach_controller(rpc, dst_node, &ef_controller_name(volume_id)).await;
    let nqn_ef = ef_export_nqn(volume_id);
    for r in record.replicas.iter().filter(|r| r.sync_state == SyncState::InSync) {
        if let Some(ri) = replicas.iter().find(|ri| ri.lvol_uuid == r.lvol_uuid) {
            let _ = rpc
                .spdk_rpc(
                    &ri.node_name,
                    &json!({ "method": "nvmf_delete_subsystem", "params": { "nqn": nqn_ef } }),
                )
                .await;
        }
    }

    // HotFix "tie" before in_sync: every source this head copied from (the
    // chase's, the window's, the backfill's) must still vouch for it as an
    // in-sync member of the live raid; otherwise HotRefuse.
    let consumer = consumer_node.ok_or("no consumer node to read the raid's membership from")?;
    if let Some(why) =
        tie_broken_now(rpc, store, volume_id.as_str(), &raid_name, consumer, &rec.lvol_uuid).await?
    {
        refuse_rejoin(rpc, store, volume_id.as_str(), &raid_name, consumer, &rec.lvol_uuid, &why)
            .await?;
        return Ok(Localized::Refused(why));
    }

    // The head's chain reaches the local E_f and the leg has taken every
    // raid write since the add: fully in sync. mark_in_sync clears the
    // marker atomically with the state change.
    store.record_in_sync(volume_id.as_str(), &rec.lvol_uuid, &ef).await?;
    // Localization lag (design item 5): how long the leg depended on the
    // remote E_f export — the new-in-kind SPOF exposure the eval flags.
    // `since` was stamped at the record flip.
    let exposure = rec
        .since
        .as_deref()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|t| (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_seconds())
        .filter(|secs| *secs >= 0)
        .map(|secs| format!(" after {}s of esnap exposure", secs))
        .unwrap_or_default();
    store
        .emit(
            volume_id.as_str(),
            "Normal",
            "HotRejoinLocalized",
            &format!(
                "Hot-rejoined replica on {} localized its chain at {} — fully redundant{}",
                rec.node_name, ef, exposure
            ),
        )
        .await;
    info!(volume_id = volume_id.as_str(), node = %rec.node_name, ef = %ef, "[HOT_REJOIN] Localization complete");
    Ok(Localized::Done)
}

/// How a localization ended.
enum Localized {
    /// The leg is in sync.
    Done,
    /// HotRefuse: the leg was taken out of the raid and demoted.
    Refused(String),
}

/// HotFix "win": the window's source, in `pick_source`'s preference order
/// (off the consumer's node first) but only among `members`, the live
/// raid's configured bases. With its replica index and record entry.
fn pick_window_source<'a>(
    record: &'a VolumeSyncRecord,
    replicas: &'a [ReplicaInfo],
    consumer: &str,
    members: &[String],
) -> Option<(usize, &'a ReplicaSyncRecord, &'a ReplicaInfo)> {
    in_sync_sources(record, replicas, Some(consumer))
        .into_iter()
        .filter(|s| members.contains(&s.lvol_uuid))
        .find_map(|s| {
            record
                .replicas
                .iter()
                .enumerate()
                .find(|(_, r)| r.lvol_uuid == s.lvol_uuid)
                .map(|(i, r)| (i, r, s))
        })
}

/// HotFix "win" under the quiesce: the window's source must still be a
/// configured base of the live raid. An unreadable raid fails the window.
async fn source_still_configured(rpc: &dyn CatchupRpc, topo: &Topology<'_>) -> Result<(), RpcError> {
    let raids = get_raids(rpc, topo.consumer)
        .await
        .map_err(|e| format!("raid membership under the quiesce: {}", e))?;
    let held = raids
        .iter()
        .find(|r| r.get("name").and_then(|n| n.as_str()) == Some(topo.raid_name.as_str()))
        .is_some_and(|raid| {
            // a base whose loss is unconfirmed is no source (membership barrier)
            let raid = &crate::membership_barrier::healthy_view(raid);
            replica_sync::raid_holds_replica(raid, topo.volume_id, topo.src_idx, topo.src_rec)
        });
    if held {
        Ok(())
    } else {
        Err(format!(
            "window source {} on {} is no longer a configured base of {}",
            topo.src.lvol_uuid, topo.src.node_name, topo.raid_name
        )
        .into())
    }
}

/// The live raid's members on `consumer`, as record replica uuids. Fails
/// closed: an unreadable raid list, or no such raid, is an error, never an
/// empty membership.
async fn live_members(
    rpc: &dyn CatchupRpc,
    consumer: &str,
    raid_name: &str,
    volume_id: &str,
    record: &VolumeSyncRecord,
) -> Result<Vec<String>, RpcError> {
    let raids = get_raids(rpc, consumer).await?;
    let raid = raids
        .iter()
        .find(|r| r.get("name").and_then(|n| n.as_str()) == Some(raid_name))
        .ok_or_else(|| format!("raid {} is not on {}", raid_name, consumer))?;
    Ok(replica_sync::configured_replicas(raid, volume_id, record))
}

/// HotFix "tie" now, on a fresh record and the live raid's membership: why
/// `target`'s copy sources no longer vouch for its head, or None.
async fn tie_broken_now(
    rpc: &dyn CatchupRpc,
    store: &dyn CatchupStore,
    volume_id: &str,
    raid_name: &str,
    consumer: &str,
    target: &str,
) -> Result<Option<String>, RpcError> {
    let record = store.load(volume_id).await?.ok_or("the sync record vanished")?;
    let members = live_members(rpc, consumer, raid_name, volume_id, &record).await?;
    Ok(record.source_tie_broken(target, &members))
}

/// HotRefuse (formal/FlintCatchupN.tla): the tie broke with the leg in the
/// live raid. Take it out of the raid, then demote it. Out first: a failed
/// removal fails the cycle and the next one retries, rather than leave a
/// leg the record calls stale while the raid still writes it.
async fn refuse_rejoin(
    rpc: &dyn CatchupRpc,
    store: &dyn CatchupStore,
    volume_id: &str,
    raid_name: &str,
    consumer: &str,
    target: &str,
    why: &str,
) -> Result<(), RpcError> {
    let record = store.load(volume_id).await?.ok_or("the sync record vanished")?;
    let (idx, rec) = record
        .replicas
        .iter()
        .enumerate()
        .find(|(_, r)| r.lvol_uuid == target)
        .ok_or_else(|| format!("replica {} has no record entry", target))?;
    let raids = get_raids(rpc, consumer).await?;
    if let Some(base) = raids
        .iter()
        .find(|r| r.get("name").and_then(|n| n.as_str()) == Some(raid_name))
        .and_then(|raid| replica_sync::raid_base_of_replica(raid, volume_id, idx, rec))
    {
        rpc.spdk_rpc(
            consumer,
            &json!({ "method": "bdev_raid_remove_base_bdev", "params": { "name": base } }),
        )
        .await
        .map_err(|e| format!("removing {} from {}: {}", base, raid_name, e))?;
    }
    store
        .record_hot_rejoin_refused(volume_id, target, &format!("hot rejoin refused: {}", why))
        .await?;
    store
        .emit(
            volume_id,
            "Warning",
            "ReplicaSourceTieBroken",
            &format!(
                "Hot-rejoined replica {} was taken out of raid {} and demoted to stale: {} — \
                 catch-up rebuilds it",
                target, raid_name, why
            ),
        )
        .await;
    Ok(())
}

// ---------------------------------------------------------------------------
// 7b-2: the trigger loop — plan_hot_rejoin + orchestrator (controller role)
// ---------------------------------------------------------------------------

/// PV annotation opting a volume OUT of automatic hot rejoin (Decision 1:
/// policy (B) auto-triggers on the no-opt-in class; this is the surgical
/// per-volume lever). Only the literal "disabled" (any case) opts out.
pub const HOT_REJOIN_ANNOTATION: &str = "disk.chert.us/hot-rejoin";

#[derive(Debug, Clone)]
pub struct HotRejoinTriggerConfig {
    /// Default ON; opt out with FLINT_HOT_REJOIN=disabled. Hot-rejoin is
    /// the admission step that restores redundancy after replace+catch-up
    /// bring a leg to standby — without it the standby parks forever and a
    /// node-loss volume serves degraded indefinitely (found live, runad
    /// drill 2.5). It needs the raid-skip-rebuild SPDK patch, which the
    /// flint-shipped spdk-tgt always includes; the earlier default-off was
    /// over-conservative for arbitrary targets and is the footgun that let
    /// an env-block omission silently disable healing.
    pub enabled: bool,
    /// A standby may trail by at most this many epochs to be rejoined —
    /// same readiness bar as the cutover planner (the chase has converged;
    /// localization replays the least). FLINT_HOT_REJOIN_MAX_LAG, default 1.
    pub max_lag: u64,
    /// Wall-clock back-off after a FAILED (unwound) window before the
    /// volume is retried — every attempt costs the consumer a quiesce.
    /// FLINT_HOT_REJOIN_RETRY_SECS, default 300.
    pub retry_backoff: Duration,
    /// S2: RWX volumes admit their caught-up standbys IN PLACE via the
    /// hot-rejoin window on the NFS server's node — no Tier-1 pod bounce.
    /// FLINT_RWX_INPLACE_ADMISSION, default ON; disabling returns RWX
    /// admission to the cutover planner's bounce.
    pub rwx_inplace: bool,
}

impl Default for HotRejoinTriggerConfig {
    fn default() -> Self {
        HotRejoinTriggerConfig {
            enabled: true,
            max_lag: 1,
            retry_backoff: Duration::from_secs(300),
            rwx_inplace: true,
        }
    }
}

impl HotRejoinTriggerConfig {
    pub fn from_env() -> Self {
        let d = HotRejoinTriggerConfig::default();
        HotRejoinTriggerConfig {
            // Opt-out (default ON): only an explicit disabled/false/0 turns
            // it off; unset or any other value keeps healing on.
            enabled: std::env::var("FLINT_HOT_REJOIN")
                .map(|v| {
                    !(v.eq_ignore_ascii_case("disabled")
                        || v.eq_ignore_ascii_case("false")
                        || v == "0")
                })
                .unwrap_or(d.enabled),
            max_lag: std::env::var("FLINT_HOT_REJOIN_MAX_LAG")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(d.max_lag),
            retry_backoff: std::env::var("FLINT_HOT_REJOIN_RETRY_SECS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .map(Duration::from_secs)
                .unwrap_or(d.retry_backoff),
            rwx_inplace: rwx_inplace_admission_enabled(),
        }
    }
}

/// Everything the planner needs about one volume, gathered by the tick.
#[derive(Debug, Clone)]
pub struct VolumeHotRejoinView {
    pub volume_id: String,
    pub record: VolumeSyncRecord,
    /// Node consuming the volume per its VolumeAttachment.
    pub consumer: Option<String>,
    /// The PV is NFS-shared (RWX or ROX, [`crate::replica_sync::is_nfs_shared_pv`]):
    /// its raid serves under the backing PV on the NFS server's node.
    pub nfs_shared: bool,
    /// The PV is the synthetic backing PV of an NFS-shared volume. It is itself an
    /// attached multi-replica RWO PV that never opts into rejoin-bounce, so
    /// a literal policy (B) would hot-rejoin it — Decision 1's explicit
    /// exclusion: `plan_cutover` owns those bounces.
    pub nfs_backing: bool,
    /// `disk.chert.us/rejoin-bounce` == enabled: the volume opted
    /// into the disruptive Tier-1 path — the two planners stay disjoint.
    pub rwo_bounce_enabled: bool,
    /// `disk.chert.us/hot-rejoin` == "disabled" (the opt-out).
    pub hot_rejoin_disabled: bool,
    /// Record-home PV carries chert.us/degraded-direct: single-survivor
    /// DIRECT serve — there is NO raid to admit into. Hot-rejoin planning
    /// against it just churns claims every tick (found live on runab,
    /// 2026-07-23); the healer for this state is restage admission.
    pub degraded_direct: bool,
    /// The lvol_uuids of replicas carrying a LIVE maintenance-drain
    /// suppression mark (the csi-node roll).  PER-LEG since 2026-07-29
    /// (the model's SuppressScoped fix, MaintPark run): the old boolean
    /// parked the WHOLE volume's admission planning while ANY replica was
    /// marked — under a wedged roll (marks renewed forever, no wedge
    /// timeout) a warm standby on an UNAFFECTED node parked indefinitely
    /// at reduced redundancy, the F43 shape through a third door.  A
    /// marked leg is simply not a candidate, mirroring `resolve`'s own
    /// per-leg `maint_drain_live` filter.  Precomputed by the tick (the
    /// planner stays clock-free); an expired mark reads as absent there —
    /// the lease expiry that un-parks a dead roller's drain.
    pub maint_suppressed_uuids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum HotRejoinDecision {
    /// Open a window for this volume's rejoin target (the mechanism picks
    /// the same target `resolve` does: most-converged standby).
    Rejoin,
    /// Nothing to do; the reason is for operator-facing logs.
    Wait(&'static str),
}

/// Decide whether this volume gets a hot rejoin now — Decision 1, policy
/// (B): automatic for attached multi-replica RWO volumes that did NOT opt
/// into `rejoin-bounce`, with a per-PV `hot-rejoin: "disabled"` opt-out and
/// the synthetic RWX backing PV excluded. Pure; the tick owns the shared
/// per-volume claim and the retry back-off.
///
/// The trigger fires on a READY STANDBY (lag ≤ max_lag), not on a raw stale:
/// Tier-1's fenced chase stays the bulk-copy engine (no data-path impact
/// while it runs), and hot rejoin is the admission step that replaces the
/// reassembly the (B) class never gets. A cold stale rejoined directly would
/// serve most reads through the remote E_f export for the whole backfill —
/// a live read-latency regression the chase avoids for free.
pub fn plan_hot_rejoin(
    view: &VolumeHotRejoinView,
    cfg: &HotRejoinTriggerConfig,
) -> HotRejoinDecision {
    let vol = &view.volume_id;
    if view.nfs_backing {
        return HotRejoinDecision::Wait(
            "synthetic NFS backing PV — the record-home (parent) PV owns admission",
        );
    }
    // S2: with in-place admission ON (the default), RWX volumes admit via
    // the window on the NFS server's node like any RWO consumer — no
    // bounce, no fh-identity churn, no F48 two-head phase. The kill
    // switch returns them to the cutover planner's Tier-1 bounce.
    if view.nfs_shared && !cfg.rwx_inplace {
        return HotRejoinDecision::Wait(
            "NFS-shared volume — in-place admission disabled (FLINT_RWX_INPLACE_ADMISSION); the Tier-1 NFS bounce owns reassembly",
        );
    }
    if view.degraded_direct {
        return HotRejoinDecision::Wait("direct-serve (no raid layer): the caught-up standby admits at the next restage (final-delta admission), not via hot-rejoin");
    }
    if view.hot_rejoin_disabled {
        return HotRejoinDecision::Wait("hot-rejoin disabled by PV annotation");
    }
    if view.rwo_bounce_enabled {
        return HotRejoinDecision::Wait(
            "volume opted into rejoin-bounce — the cutover planner owns it",
        );
    }
    if view.record.replicas.iter().any(|r| r.hot_rejoin.is_some()) {
        return HotRejoinDecision::Wait("hot rejoin in progress — the reconciler owns it");
    }
    if view.consumer.is_none() {
        return HotRejoinDecision::Wait(
            "volume not attached — the next stage admits standbys naturally",
        );
    }
    let latest = view.record.latest_epoch_seq(vol);
    if latest == 0 {
        return HotRejoinDecision::Wait("no epoch history");
    }
    // Mirror resolve()'s target choice so the decision and the mechanism
    // agree on which replica a Rejoin means — including its per-leg
    // maintenance filter: a marked leg is not a candidate, but it never
    // parks the OTHER legs' admission (the SuppressScoped fix; model run
    // FlintReplicationMaintPark found the volume-wide parking lasso).
    let suppressed =
        |uuid: &str| view.maint_suppressed_uuids.iter().any(|u| u == uuid);
    let standby = view
        .record
        .replicas
        .iter()
        .filter(|r| r.sync_state == SyncState::Standby && !suppressed(&r.lvol_uuid))
        .max_by_key(|r| {
            r.last_epoch
                .as_deref()
                .and_then(|e| epoch_seq(vol, e))
                .unwrap_or(0)
        });
    match standby {
        Some(rec) => {
            let Some(seq) = rec.last_epoch.as_deref().and_then(|e| epoch_seq(vol, e)) else {
                return HotRejoinDecision::Wait("standby mark unreadable — not ready");
            };
            if latest.saturating_sub(seq) > cfg.max_lag {
                return HotRejoinDecision::Wait(
                    "standby lag above threshold — the chase has not converged",
                );
            }
            HotRejoinDecision::Rejoin
        }
        None => {
            if view.record.replicas.iter().any(|r| r.sync_state == SyncState::Standby) {
                // Standbys exist but every one carries a live mark: the
                // per-volume Wait is honest only in this all-marked case.
                return HotRejoinDecision::Wait(
                    "maintenance drain in progress — the roller clears the mark after the node's restart",
                );
            }
            if view
                .record
                .replicas
                .iter()
                .any(|r| r.sync_state == SyncState::Stale && !suppressed(&r.lvol_uuid))
            {
                return HotRejoinDecision::Wait(
                    "stale replica awaits the Tier-1 catch-up to standby (FLINT_CATCHUP)",
                );
            }
            if view.record.replicas.iter().any(|r| r.sync_state == SyncState::Stale) {
                return HotRejoinDecision::Wait(
                    "maintenance drain in progress — the roller clears the mark after the node's restart",
                );
            }
            HotRejoinDecision::Wait("no standby replica to rejoin")
        }
    }
}

/// Background trigger loop (controller role, DEFAULT-ON since v1.19.0 —
/// 076985d flipped it after runad's parked standby; opt out with
/// FLINT_HOT_REJOIN=disabled). Each volume's rejoin (or marker
/// reconcile) runs as its own task under the shared per-volume claim — a
/// long localization on one volume must not stall another's two-second
/// window.
pub async fn run_hot_rejoin_orchestrator(
    driver: std::sync::Arc<SpdkCsiDriver>,
    cfg: HotRejoinTriggerConfig,
) {
    info!(
        max_lag = cfg.max_lag,
        retry_backoff_secs = cfg.retry_backoff.as_secs(),
        "[HOT_REJOIN] Hot-rejoin orchestrator started"
    );
    let backoff: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, Instant>>> =
        Default::default();
    // 7b-4: volumes whose inline window recently unwound — deny the inline
    // path so the next attempt takes the esnap window instead of re-running
    // the same doomed copy every tick.
    let inline_deny: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, Instant>>> =
        Default::default();
    let mut tick = tokio::time::interval(Duration::from_secs(60));
    loop {
        tick.tick().await;
        if !crate::orchestrator_lease::is_leader() {
            continue; // standing by — the orchestrator lease is held elsewhere
        }
        if let Err(e) = hot_rejoin_tick(&driver, &cfg, &backoff, &inline_deny).await {
            warn!(error = %e, "[HOT_REJOIN] Orchestrator tick failed (non-fatal)");
        }
    }
}

/// How long an inline-window unwind keeps a volume on the esnap path.
const INLINE_DENY_TTL: Duration = Duration::from_secs(900);

async fn hot_rejoin_tick(
    driver: &std::sync::Arc<SpdkCsiDriver>,
    cfg: &HotRejoinTriggerConfig,
    backoff: &std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, Instant>>>,
    inline_deny: &std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, Instant>>>,
) -> Result<(), RpcError> {
    use k8s_openapi::api::core::v1::PersistentVolume;
    use k8s_openapi::api::storage::v1::VolumeAttachment;
    use kube::api::ListParams;
    use kube::Api;
    use std::collections::HashMap;

    let pvs: Api<PersistentVolume> = Api::all(driver.kube_client.clone());
    let vas: Api<VolumeAttachment> = Api::all(driver.kube_client.clone());

    let consumers: HashMap<String, String> = vas
        .list(&ListParams::default())
        .await?
        .items
        .into_iter()
        .filter(|va| va.status.as_ref().map(|s| s.attached).unwrap_or(false))
        .filter_map(|va| {
            va.spec
                .source
                .persistent_volume_name
                .map(|pv| (pv, va.spec.node_name))
        })
        .collect();

    for pv in pvs.list(&ListParams::default()).await?.items {
        let Some(volume_id) = pv.metadata.name.clone() else { continue };
        let is_flint = pv
            .spec
            .as_ref()
            .and_then(|s| s.csi.as_ref())
            .map(|c| c.driver == "disk.csi.chert.us")
            .unwrap_or(false);
        if !is_flint {
            continue;
        }
        let replicas = match crate::replica_sync::replicas_from_pv(&pv) {
            Ok(Some(r)) => r,
            Ok(None) => continue, // single replica
            Err(e) => {
                tracing::debug!(volume_id, error = %e, "[HOT_REJOIN] Skipping PV with unreadable replica info");
                continue;
            }
        };
        let Some(record) = pv
            .metadata
            .annotations
            .as_ref()
            .and_then(|a| a.get(crate::replica_sync::SYNC_STATE_ANNOTATION))
            .and_then(|s| VolumeSyncRecord::from_annotation(s).ok())
        else {
            continue;
        };

        let annotations = pv.metadata.annotations.as_ref();
        let nfs_shared = crate::replica_sync::is_nfs_shared_pv(&pv);
        // The node holding the SERVING raid: the record-home PV's own VA
        // for RWO; for an NFS-shared volume (RWX or ROX) the raid lives
        // under the synthetic backing PV on the NFS server's node — the
        // parent PV's VA is an NFS *client*, the wrong node for every
        // window operation (S2).
        let consumer = if nfs_shared {
            let sid = crate::identity::StorageId::of_handle(&volume_id);
            consumers.get(&crate::identity::backing_pv_name(sid.as_str())).cloned()
        } else {
            consumers.get(&volume_id).cloned()
        };
        let view = VolumeHotRejoinView {
            volume_id: volume_id.clone(),
            consumer,
            nfs_shared,
            nfs_backing: crate::replica_sync::nfs_backing_parent(&pv).is_some(),
            degraded_direct: annotations
                .and_then(|a| a.get("chert.us/degraded-direct"))
                .is_some(),
            rwo_bounce_enabled: annotations
                .and_then(|a| a.get(crate::cutover::REJOIN_BOUNCE_ANNOTATION))
                .map(|v| v.eq_ignore_ascii_case("enabled") || v == "true" || v == "1")
                .unwrap_or(false),
            hot_rejoin_disabled: annotations
                .and_then(|a| a.get(HOT_REJOIN_ANNOTATION))
                .map(|v| v.eq_ignore_ascii_case("disabled"))
                .unwrap_or(false),
            maint_suppressed_uuids: {
                // Per-leg (the SuppressScoped fix): only the marked legs
                // are excluded from candidacy — a mark never parks the
                // other legs' admission.
                let now = crate::replica_sync::now_rfc3339();
                record
                    .replicas
                    .iter()
                    .filter(|r| r.maint_drain_live(&now))
                    .map(|r| r.lvol_uuid.clone())
                    .collect()
            },
            record,
        };

        // Marker present: dispatch the reconciler (resume localization,
        // adopt, scrub…) — this is what keeps a crashed rejoin converging
        // even when FLINT_CATCHUP is off. The catch-up orchestrator makes
        // the same dispatch; the shared claim keeps them from overlapping.
        // Skip the backing-PV/RWX classes: their records belong to Tier-1
        // streams that never set markers.
        if !view.nfs_backing
            && view.record.replicas.iter().any(|r| r.hot_rejoin.is_some())
        {
            // Maintainer-class claim (F43 arbitration): this dispatch does
            // the same reconcile work the catch-up orchestrator performs —
            // it must never preempt catch-up, and it must yield to cutover
            // exactly as catch-up does. Only the Rejoin site below resolves.
            let Some(claim) = crate::volume_claims::global()
                .try_claim(&volume_id, crate::volume_claims::OP_HOT_REJOIN_RECONCILE)
            else {
                // F39: starvation must be visible — log holder + age.
                crate::volume_claims::log_claim_skip(
                    &volume_id,
                    crate::volume_claims::OP_HOT_REJOIN_RECONCILE,
                    crate::volume_claims::global(),
                );
                continue;
            };
            let driver = driver.clone();
            let view = view.clone();
            tokio::spawn(async move {
                let _claim = claim;
                let store = crate::catchup::KubeStore { client: driver.kube_client.clone() };
                let mut rec_cfg = CatchupConfig::from_env();
                if view.nfs_shared {
                    rec_cfg.staged_domain = crate::identity::StagedDomain::NfsBacking;
                }
                reconcile_marked(
                    driver.as_ref(),
                    &store,
                    &view.volume_id,
                    &view.record,
                    &replicas,
                    view.consumer.as_deref(),
                    &rec_cfg,
                )
                .await;
            });
            continue;
        }

        match plan_hot_rejoin(&view, cfg) {
            HotRejoinDecision::Wait(reason) => {
                tracing::debug!(volume_id, reason, "[HOT_REJOIN] Waiting");
                // F48: if a reservation from an earlier tick still stands
                // (posted while a standby existed) it must be released the
                // moment the work is gone — the standby may have been
                // demoted or admitted between ticks, and an idle
                // reservation otherwise starves catch-up and expansion
                // until the TTL lapse (~3-4 min observed live on runah).
                crate::volume_claims::global()
                    .release_reservation(&volume_id, crate::volume_claims::OP_HOT_REJOIN);
            }
            HotRejoinDecision::Rejoin => {
                // Back off after a failed window — every attempt costs the
                // consumer a quiesce.
                let recently_failed = backoff
                    .lock()
                    .expect("hot-rejoin backoff lock poisoned")
                    .get(&volume_id)
                    .map(|at| at.elapsed() < cfg.retry_backoff)
                    .unwrap_or(false);
                if recently_failed {
                    tracing::debug!(volume_id, "[HOT_REJOIN] In retry back-off — skipping");
                    continue;
                }
                let Some(claim) = crate::volume_claims::global()
                    .try_claim(&volume_id, crate::volume_claims::OP_HOT_REJOIN)
                else {
                    crate::volume_claims::log_claim_skip(
                        &volume_id,
                        crate::volume_claims::OP_HOT_REJOIN,
                        crate::volume_claims::global(),
                    );
                    continue;
                };
                let consumer = view
                    .consumer
                    .clone()
                    .expect("planner only says Rejoin for attached volumes");
                let driver = driver.clone();
                let backoff = backoff.clone();
                let inline_deny = inline_deny.clone();
                let mut mech_cfg = HotRejoinConfig::from_env();
                if view.nfs_shared {
                    mech_cfg.staged_domain = crate::identity::StagedDomain::NfsBacking;
                }
                let inline_denied = inline_deny
                    .lock()
                    .expect("hot-rejoin inline-deny lock poisoned")
                    .get(&volume_id)
                    .map(|at| at.elapsed() < INLINE_DENY_TTL)
                    .unwrap_or(false);
                if inline_denied {
                    mech_cfg.inline_delta_max = 0;
                }
                tokio::spawn(async move {
                    let _claim = claim;
                    let store = crate::catchup::KubeStore { client: driver.kube_client.clone() };
                    match hot_rejoin_volume(
                        driver.as_ref(),
                        &store,
                        &volume_id,
                        &replicas,
                        &consumer,
                        &mech_cfg,
                    )
                    .await
                    {
                        Ok(HotRejoinOutcome::Rejoined { window_ms, localized }) => {
                            info!(volume_id, window_ms, localized, "[HOT_REJOIN] Rejoin complete");
                        }
                        Ok(HotRejoinOutcome::NotEligible(reason)) => {
                            tracing::debug!(volume_id, reason, "[HOT_REJOIN] Not eligible after claim");
                        }
                        Ok(HotRejoinOutcome::Refused { reason }) => {
                            warn!(volume_id, reason, "[HOT_REJOIN] Refused: the source tie broke — the leg is demoted to stale for catch-up");
                        }
                        Ok(HotRejoinOutcome::InlineAborted { reason }) => {
                            // Node state is already unwound and the marker
                            // cleared; keep the volume off the inline path
                            // for a while — no failure back-off (the next
                            // eligible tick retries with the esnap window).
                            info!(volume_id, reason, "[HOT_REJOIN] Inline window aborted — esnap path denied-in for {}s", INLINE_DENY_TTL.as_secs());
                            inline_deny
                                .lock()
                                .expect("hot-rejoin inline-deny lock poisoned")
                                .insert(volume_id.clone(), Instant::now());
                        }
                        Err(e) => {
                            warn!(volume_id, error = %e, "[HOT_REJOIN] Rejoin failed (unwound) — backing off");
                            backoff
                                .lock()
                                .expect("hot-rejoin backoff lock poisoned")
                                .insert(volume_id.clone(), Instant::now());
                        }
                    }
                });
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catchup::CatchupRpc;
    use crate::driver::NvmeofConnectionInfo;
    use serde_json::Value;
    use std::collections::{HashMap, HashSet};
    use std::sync::Mutex;

    // -- Fake world ---------------------------------------------------------

    #[derive(Default)]
    struct Sub {
        namespaces: Vec<(u64, String)>, // (nsid, bdev alias/name)
        hosts: Vec<String>,
        listener: bool,
    }

    #[derive(Default)]
    struct World {
        /// (node, bdev name) → bdev JSON. Lvol bdevs are stored under their
        /// alias `lvs/name`; nvme namespace bdevs under `{ctrl}n{nsid}`.
        bdevs: HashMap<(String, String), Value>,
        subsystems: HashMap<(String, String), Sub>,
        /// (node, controller name) → (target node, nqn).
        controllers: HashMap<(String, String), (String, String)>,
        raids: HashMap<String, Vec<Value>>,
        copy_states: Vec<String>,
        uuid_seq: u64,
        /// F54 §3 mock fidelity: controllers whose AER stream is "lost" —
        /// propagate_namespaces leaves their namespace bdevs untouched, the
        /// way a real zombie's stale view survives target-side ns changes.
        /// A detach clears the freeze (a fresh controller sees live state).
        frozen_aer: HashSet<(String, String)>,
        /// The raid quiesce lease the fake target holds: (raid, lease id).
        /// Models the patch's lease-id contract, so the renew-vs-acquire
        /// hole is testable: a bare quiesce acquires or renews, a quiesce
        /// naming a lease is renew-only, the skip_rebuild add and the
        /// release refuse a lease that is not the caller's.
        lease: Option<(String, u64)>,
        lease_seq: u64,
        /// Knob: the lease lapses (expires, auto-releases) right after the
        /// acquire answers — the renew must refuse, never re-acquire.
        lapse_lease_after_acquire: bool,
        /// Knob: the lease lapses and ANOTHER actor arms a successor before
        /// the renew — renew and add must refuse it as not ours.
        foreign_lease_after_acquire: bool,
        /// Knob: the target's raid patch predates lease ids and answers
        /// `true` to bdev_raid_quiesce (the old protocol must still run).
        legacy_lease_bool: bool,
        /// Knob: SPDK's lvol examine still holds a bdev open for write until
        /// a `bdev_wait_for_examine` on its node has returned. An esnap
        /// clone of a bdev not yet examined comes out DEGRADED, as on SPDK.
        examine_holds_new_bdevs: bool,
        /// (node, bdev) the node's examine has finished with.
        examined: HashSet<(String, String)>,
        /// (node, TRTYPE) nvmf transports created by RPC. TCP is not in
        /// it: the image's startup config creates TCP on every target.
        transports: HashSet<(String, String)>,
        /// Knob: every esnap clone comes out degraded, examined or not.
        degrade_every_clone: bool,
        /// (node, lvs/name) of degraded lvols: an lvol with no bdev. SPDK's
        /// bdev_lvol_clone_bdev answers success for one; nvmf_subsystem_add_ns
        /// cannot open it; bdev_lvol_delete finds it by name.
        degraded: HashSet<(String, String)>,
    }

    impl World {
        fn next_uuid(&mut self) -> String {
            self.uuid_seq += 1;
            format!("uuid-{:04}", self.uuid_seq)
        }

        /// Re-derive every attached controller's namespace bdevs from the
        /// subsystem state — the fake's stand-in for AER-driven hot add.
        fn propagate_namespaces(&mut self) {
            let subs: Vec<((String, String), Vec<(u64, String)>)> = self
                .subsystems
                .iter()
                .map(|(k, s)| (k.clone(), s.namespaces.clone()))
                .collect();
            let ctrls: Vec<((String, String), (String, String))> = self
                .controllers
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            // Drop stale namespace bdevs of every controller, then re-add.
            // Frozen-AER controllers keep their (stale) view verbatim.
            for ((node, ctrl), _) in &ctrls {
                if self.frozen_aer.contains(&(node.clone(), ctrl.clone())) {
                    continue;
                }
                let prefix = format!("{}n", ctrl);
                self.bdevs.retain(|(n, name), _| {
                    !(n == node
                        && name.starts_with(&prefix)
                        && name[prefix.len()..].bytes().all(|b| b.is_ascii_digit()))
                });
            }
            for ((node, ctrl), (target, nqn)) in &ctrls {
                if self.frozen_aer.contains(&(node.clone(), ctrl.clone())) {
                    continue;
                }
                for ((sub_node, sub_nqn), namespaces) in &subs {
                    if sub_node == target && sub_nqn == nqn {
                        for (nsid, backing) in namespaces {
                            let uuid = self
                                .bdevs
                                .get(&(sub_node.clone(), backing.clone()))
                                .and_then(|b| b.get("uuid").and_then(|u| u.as_str()))
                                .unwrap_or("uuid-unknown")
                                .to_string();
                            self.bdevs.insert(
                                (node.clone(), format!("{}n{}", ctrl, nsid)),
                                json!({ "name": format!("{}n{}", ctrl, nsid), "uuid": uuid,
                                        "num_blocks": 2048, "block_size": 4096 }),
                            );
                        }
                    }
                }
            }
        }
    }

    struct FakeRpc {
        world: Mutex<World>,
        calls: Mutex<Vec<(String, String, Value)>>,
        /// (node, method) → queue of injected results; None = pass through.
        fail_seq: Mutex<HashMap<(String, String), Vec<Option<String>>>>,
        /// `HotRejoinRpc::leg_transport`; "tcp" unless a test says otherwise.
        leg_transport: String,
    }

    impl FakeRpc {
        fn new() -> Self {
            FakeRpc {
                world: Mutex::new(World::default()),
                calls: Mutex::new(Vec::new()),
                fail_seq: Mutex::new(HashMap::new()),
                leg_transport: "tcp".to_string(),
            }
        }

        fn fail(&self, node: &str, method: &str, msg: &str) {
            self.fail_seq
                .lock()
                .unwrap()
                .entry((node.into(), method.into()))
                .or_default()
                .push(Some(msg.into()));
        }

        fn fail_then_ok(&self, node: &str, method: &str, msg: &str) {
            let mut m = self.fail_seq.lock().unwrap();
            let q = m.entry((node.into(), method.into())).or_default();
            q.push(Some(msg.into()));
            q.push(None);
        }

        fn seed_lvol(&self, node: &str, lvs: &str, name: &str, uuid: &str) {
            self.seed_lvol_with_parent(node, lvs, name, uuid, None);
        }

        fn seed_lvol_with_parent(
            &self,
            node: &str,
            lvs: &str,
            name: &str,
            uuid: &str,
            parent: Option<&str>,
        ) {
            let mut w = self.world.lock().unwrap();
            let mut lvol = json!({ "snapshot": false });
            if let Some(p) = parent {
                lvol["base_snapshot"] = json!(p);
            }
            w.bdevs.insert(
                (node.into(), format!("{}/{}", lvs, name)),
                json!({ "name": format!("{}/{}", lvs, name), "uuid": uuid,
                        "num_blocks": 2048, "block_size": 4096,
                        "driver_specific": { "lvol": lvol } }),
            );
        }

        /// `("", false)` seeds an EMPTY slot, SPDK's shape for a member the
        /// raid lost: name null, uuid all zeros.
        fn seed_raid(&self, node: &str, name: &str, state: &str, bases: &[(&str, bool)]) {
            let mut w = self.world.lock().unwrap();
            let list: Vec<Value> = bases
                .iter()
                .map(|(n, c)| {
                    if n.is_empty() {
                        json!({ "name": Value::Null,
                                "uuid": "00000000-0000-0000-0000-000000000000",
                                "is_configured": false })
                    } else {
                        json!({ "name": n, "is_configured": c })
                    }
                })
                .collect();
            w.raids.entry(node.into()).or_default().push(json!({
                "name": name, "state": state, "base_bdevs_list": list
            }));
        }

        fn calls_of(&self, method: &str) -> Vec<(String, Value)> {
            self.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, m, _)| m == method)
                .map(|(n, _, p)| (n.clone(), p.clone()))
                .collect()
        }

        fn methods_in_order(&self) -> Vec<String> {
            self.calls.lock().unwrap().iter().map(|(_, m, _)| m.clone()).collect()
        }

        fn has_bdev(&self, node: &str, name: &str) -> bool {
            self.world
                .lock()
                .unwrap()
                .bdevs
                .contains_key(&(node.into(), name.into()))
        }
    }

    #[async_trait]
    impl CatchupRpc for FakeRpc {
        async fn spdk_rpc(&self, node: &str, payload: &Value) -> Result<Value, RpcError> {
            let method = payload.get("method").and_then(|m| m.as_str()).unwrap_or("").to_string();
            let params = payload.get("params").cloned().unwrap_or(json!({}));
            self.calls
                .lock()
                .unwrap()
                .push((node.to_string(), method.clone(), params.clone()));

            if let Some(q) = self
                .fail_seq
                .lock()
                .unwrap()
                .get_mut(&(node.to_string(), method.clone()))
            {
                if !q.is_empty() {
                    if let Some(msg) = q.remove(0) {
                        return Err(msg.into());
                    }
                }
            }

            let mut w = self.world.lock().unwrap();
            let node_s = node.to_string();
            let resp = match method.as_str() {
                "bdev_wait_for_examine" | "bdev_examine" => {
                    // Examine done: the lvol module's open-for-write is gone
                    // from every bdev the node has now.
                    let here: Vec<(String, String)> =
                        w.bdevs.keys().filter(|(n, _)| *n == node_s).cloned().collect();
                    w.examined.extend(here);
                    json!({ "result": true })
                }
                "bdev_raid_quiesce" => {
                    let raid = params["name"].as_str().unwrap_or("").to_string();
                    let named = params.get("lease_id").and_then(|v| v.as_u64()).filter(|id| *id != 0);
                    let held = w.lease.as_ref().map(|(_, id)| *id);
                    match (held, named) {
                        (None, Some(id)) => {
                            return Err(format!(
                                "SPDK RPC error: Code=-2 Msg=no quiesce lease held on raid bdev {}: lease {} lapsed",
                                raid, id
                            )
                            .into())
                        }
                        (Some(h), Some(id)) if h != id => {
                            return Err(format!(
                                "SPDK RPC error: Code=-116 Msg=quiesce lease on raid bdev {} is {}, not {}: the caller's lease lapsed and was re-acquired",
                                raid, h, id
                            )
                            .into())
                        }
                        _ => {}
                    }
                    let id = match held {
                        Some(h) => h,
                        None => {
                            w.lease_seq += 1;
                            w.lease = Some((raid.clone(), w.lease_seq));
                            w.lease_seq
                        }
                    };
                    if named.is_none() {
                        if w.lapse_lease_after_acquire {
                            w.lease = None;
                        } else if w.foreign_lease_after_acquire {
                            w.lease_seq += 1;
                            w.lease = Some((raid, w.lease_seq));
                        }
                    }
                    if w.legacy_lease_bool {
                        json!({ "result": true })
                    } else {
                        json!({ "result": { "lease_id": id } })
                    }
                }
                "bdev_raid_unquiesce" => {
                    let raid = params["name"].as_str().unwrap_or("").to_string();
                    let named = params.get("lease_id").and_then(|v| v.as_u64()).filter(|id| *id != 0);
                    let held = w.lease.as_ref().map(|(_, id)| *id);
                    match (held, named) {
                        (None, _) => {
                            return Err(format!(
                                "SPDK RPC error: Code=-2 Msg=no quiesce lease held on raid bdev {}",
                                raid
                            )
                            .into())
                        }
                        (Some(h), Some(id)) if h != id => {
                            return Err(format!(
                                "SPDK RPC error: Code=-116 Msg=quiesce lease on raid bdev {} is {}, not the caller's {}",
                                raid, h, id
                            )
                            .into())
                        }
                        _ => {
                            w.lease = None;
                            json!({ "result": true })
                        }
                    }
                }
                "bdev_raid_get_bdevs" => {
                    json!({ "result": w.raids.get(&node_s).cloned().unwrap_or_default() })
                }
                "bdev_raid_add_base_bdev" => {
                    let raid = params["raid_bdev"].as_str().unwrap().to_string();
                    let base = params["base_bdev"].as_str().unwrap().to_string();
                    if params["skip_rebuild"].as_bool() == Some(true) {
                        // The patch's contract: a held lease, and — when the
                        // caller names one — THAT lease.
                        let held = w.lease.as_ref().map(|(_, id)| *id);
                        let named =
                            params.get("lease_id").and_then(|v| v.as_u64()).filter(|id| *id != 0);
                        match (held, named) {
                            (None, _) => {
                                return Err(format!(
                                    "SPDK RPC error: Code=-1 Msg=skip_rebuild add requires a held bdev_raid_quiesce lease on {}",
                                    raid
                                )
                                .into())
                            }
                            (Some(h), Some(id)) if h != id => {
                                return Err(format!(
                                    "SPDK RPC error: Code=-116 Msg=skip_rebuild add refused: held lease on {} is {}, the caller's lease {} lapsed (snapshot window breached)",
                                    raid, h, id
                                )
                                .into())
                            }
                            _ => {}
                        }
                    }
                    // Faithful to v26.09 raid_bdev_add_base_bdev: an ONLINE
                    // raid takes the base only into an EMPTY slot (name and
                    // uuid null); none is -EINVAL, the text the RPC sends.
                    if let Some(raids) = w.raids.get_mut(&node_s) {
                        for r in raids.iter_mut() {
                            if r["name"].as_str() == Some(raid.as_str()) {
                                let slots = r["base_bdevs_list"].as_array_mut().unwrap();
                                let empty = slots.iter_mut().find(|slot| {
                                    slot["name"].is_null()
                                        && slot["uuid"]
                                            .as_str()
                                            .is_none_or(|u| u.bytes().all(|c| c == b'0' || c == b'-'))
                                });
                                let Some(slot) = empty else {
                                    return Err(format!(
                                        "SPDK RPC error: Code=-22 Msg=Failed to add base bdev {} to RAID bdev {}: Invalid argument",
                                        base, raid
                                    )
                                    .into());
                                };
                                *slot = json!({ "name": base, "is_configured": true });
                            }
                        }
                    }
                    json!({ "result": true })
                }
                // Graceful member removal (the maintenance drain). Faithful
                // to SPDK's slot semantics: the slot is NULLED, not
                // shrunk — the F48 note documents exactly this shape for
                // departed members ("SPDK nulls a failed slot's name and
                // uuid"), and the nulled slot is what makes the drain's
                // re-drive idempotent (no configured target ⇒ success).
                "bdev_raid_remove_base_bdev" => {
                    let base = params["name"].as_str().unwrap().to_string();
                    let mut found = false;
                    if let Some(raids) = w.raids.get_mut(&node_s) {
                        for r in raids.iter_mut() {
                            for slot in r["base_bdevs_list"].as_array_mut().unwrap() {
                                if slot["name"].as_str() == Some(base.as_str()) {
                                    *slot = json!({ "name": Value::Null,
                                                    "uuid": Value::Null,
                                                    "is_configured": false });
                                    found = true;
                                }
                            }
                        }
                    }
                    if !found {
                        return Err(format!(
                            "bdev_raid_remove_base_bdev: {base}: No such device"
                        )
                        .into());
                    }
                    json!({ "result": true })
                }
                "bdev_get_bdevs" => {
                    let name = params["name"].as_str().unwrap_or("");
                    // Exact key first, then by uuid (an lvol bdev's name IS
                    // its uuid) — mirrors SPDK's dual addressability.
                    let hit = w.bdevs.get(&(node_s.clone(), name.to_string())).or_else(|| {
                        (!name.contains('/'))
                            .then(|| {
                                w.bdevs.iter().find_map(|((n, _), b)| {
                                    (n == &node_s && b["uuid"].as_str() == Some(name)).then_some(b)
                                })
                            })
                            .flatten()
                    });
                    match hit {
                        Some(b) => json!({ "result": [b] }),
                        None => return Err(format!("bdev {} not found: No such device", name).into()),
                    }
                }
                "bdev_lvol_get_lvols" => {
                    let lvs = params["lvs_name"].as_str().unwrap_or("");
                    let prefix = format!("{}/", lvs);
                    let names: Vec<Value> = w
                        .bdevs
                        .iter()
                        .filter(|((n, name), _)| *n == node_s && name.starts_with(&prefix))
                        .map(|((_, name), b)| {
                            let mut e = json!({ "name": name[prefix.len()..],
                                    "uuid": b.get("uuid").cloned().unwrap_or(json!("")),
                                    "alias": name });
                            if let Some(c) = b.get("num_allocated_clusters") {
                                e["num_allocated_clusters"] = c.clone();
                            }
                            e
                        })
                        .collect();
                    json!({ "result": names })
                }
                "bdev_lvol_snapshot" => {
                    let lvol_arg = params["lvol_name"].as_str().unwrap().to_string();
                    let snap = params["snapshot_name"].as_str().unwrap().to_string();
                    // SPDK resolves an lvol by `lvs/name` alias OR by bdev
                    // name (an lvol's name IS its uuid) — mirror that: a
                    // bare uuid resolves to the seeded alias key, and an
                    // unknown uuid is a hard miss (the live E_f-cut bug).
                    let lvol = if lvol_arg.contains('/') {
                        lvol_arg
                    } else {
                        match w.bdevs.iter().find_map(|((n, key), b)| {
                            (n == &node_s
                                && key.contains('/')
                                && b["uuid"].as_str() == Some(lvol_arg.as_str()))
                            .then(|| key.clone())
                        }) {
                            Some(key) => key,
                            None => {
                                return Err(format!(
                                    "SPDK RPC error: Code=-19 Msg=No such device: {}",
                                    lvol_arg
                                )
                                .into())
                            }
                        }
                    };
                    let lvs = lvol.split('/').next().unwrap().to_string();
                    let alias = format!("{}/{}", lvs, snap);
                    if w.bdevs.contains_key(&(node_s.clone(), alias.clone())) {
                        return Err(format!("snapshot {} already exists", snap).into());
                    }
                    // Blobstore chain insertion: the snapshot takes the
                    // head's old parent; the head re-roots onto the
                    // snapshot (what lineage_chain walks).
                    let old_parent = w
                        .bdevs
                        .get_mut(&(node_s.clone(), lvol.clone()))
                        .and_then(|b| {
                            let l = &mut b["driver_specific"]["lvol"];
                            let old = l
                                .get("base_snapshot")
                                .and_then(|s| s.as_str())
                                .map(String::from);
                            l["base_snapshot"] = json!(snap);
                            old
                        });
                    let uuid = w.next_uuid();
                    let mut snap_lvol = json!({ "snapshot": true });
                    if let Some(p) = old_parent {
                        snap_lvol["base_snapshot"] = json!(p);
                    }
                    w.bdevs.insert(
                        (node_s.clone(), alias.clone()),
                        json!({ "name": alias, "uuid": uuid, "num_blocks": 2048, "block_size": 4096,
                                "driver_specific": { "lvol": snap_lvol } }),
                    );
                    json!({ "result": uuid })
                }
                "bdev_lvol_clone_bdev" => {
                    let esnap = params["bdev"].as_str().unwrap().to_string();
                    let lvs = params["lvs_name"].as_str().unwrap().to_string();
                    let name = params["clone_name"].as_str().unwrap().to_string();
                    let uuid = w.next_uuid();
                    let alias = format!("{}/{}", lvs, name);
                    if w.degrade_every_clone
                        || (w.examine_holds_new_bdevs
                            && !w.examined.contains(&(node_s.clone(), esnap.clone())))
                    {
                        // vbdev_lvol_esnap_dev_create: the read-only-many
                        // claim fails, the lvol is kept degraded, no bdev.
                        w.degraded.insert((node_s.clone(), alias));
                        return Ok(json!({ "result": uuid }));
                    }
                    w.bdevs.insert(
                        (node_s.clone(), alias.clone()),
                        json!({ "name": alias, "uuid": uuid, "num_blocks": 2048, "block_size": 4096,
                                "driver_specific": { "lvol": { "esnap_clone": true,
                                                                "external_snapshot_name": esnap } } }),
                    );
                    json!({ "result": uuid })
                }
                "bdev_lvol_clone" => {
                    let snap = params["snapshot_name"].as_str().unwrap().to_string();
                    let name = params["clone_name"].as_str().unwrap().to_string();
                    let lvs = snap.split('/').next().unwrap().to_string();
                    let uuid = w.next_uuid();
                    let alias = format!("{}/{}", lvs, name);
                    let parent_short = snap.split('/').nth(1).unwrap_or(&snap).to_string();
                    w.bdevs.insert(
                        (node_s.clone(), alias.clone()),
                        json!({ "name": alias, "uuid": uuid, "num_blocks": 2048, "block_size": 4096,
                                "driver_specific": { "lvol": { "base_snapshot": parent_short } } }),
                    );
                    json!({ "result": uuid })
                }
                // The full build's empty head (revert_head_to_empty): a thin
                // lvol with no parent, sized in MiB, EEXIST on a taken name.
                "bdev_lvol_create" => {
                    let lvs = params["lvs_name"].as_str().unwrap().to_string();
                    let name = params["lvol_name"].as_str().unwrap().to_string();
                    let alias = format!("{}/{}", lvs, name);
                    if w.bdevs.contains_key(&(node_s.clone(), alias.clone())) {
                        return Err(format!(
                            "SPDK RPC error: Code=-17 Msg=lvol with name {} already exists",
                            name
                        )
                        .into());
                    }
                    let mib = params["size_in_mib"].as_u64().unwrap_or(0);
                    let uuid = w.next_uuid();
                    w.bdevs.insert(
                        (node_s.clone(), alias.clone()),
                        json!({ "name": alias, "uuid": uuid, "num_blocks": mib * 256, "block_size": 4096,
                                "driver_specific": { "lvol": {} } }),
                    );
                    json!({ "result": uuid })
                }
                "bdev_lvol_delete" => {
                    let name = params["name"].as_str().unwrap().to_string();
                    if w.degraded.remove(&(node_s.clone(), name.clone())) {
                        return Ok(json!({ "result": true }));
                    }
                    // Blobstore fidelity (lib/blob/blobstore.c): a snapshot
                    // with more than one clone refuses deletion
                    // (bs_is_blob_deletable, -EBUSY), and deleting one with
                    // a single clone RE-PARENTS that clone onto the deleted
                    // snapshot's own parent (the delete_snapshot ctx's
                    // clone->parent_id assignment). A bare remove() left
                    // dangling base_snapshot pointers — a state real SPDK
                    // cannot produce — and a same-named snapshot recreate
                    // then became its own parent: sweep finding #1's
                    // localize livelock was THIS fake, not the reconciler.
                    let short = name.split('/').nth(1).unwrap_or(&name).to_string();
                    let children: Vec<String> = w
                        .bdevs
                        .iter()
                        .filter(|((n, _), b)| {
                            *n == node_s
                                && b["driver_specific"]["lvol"]["base_snapshot"].as_str()
                                    == Some(short.as_str())
                        })
                        .map(|((_, k), _)| k.clone())
                        .collect();
                    if children.len() > 1 {
                        return Err(format!(
                            "SPDK RPC error: Code=-16 Msg=Cannot remove snapshot {} with more than one clone",
                            name
                        )
                        .into());
                    }
                    let Some(removed) = w.bdevs.remove(&(node_s.clone(), name.clone())) else {
                        return Err(format!("lvol {} not found: No such device", name).into());
                    };
                    let parent = removed["driver_specific"]["lvol"]["base_snapshot"]
                        .as_str()
                        .map(String::from);
                    for child in children {
                        if let Some(b) = w.bdevs.get_mut(&(node_s.clone(), child)) {
                            let l = b["driver_specific"]["lvol"].as_object_mut().unwrap();
                            match &parent {
                                Some(p) => {
                                    l.insert("base_snapshot".into(), json!(p));
                                }
                                None => {
                                    l.remove("base_snapshot");
                                }
                            }
                        }
                    }
                    json!({ "result": true })
                }
                "bdev_lvol_set_parent" => {
                    let lvol = params["lvol_name"].as_str().unwrap().to_string();
                    let parent = params["parent_name"].as_str().unwrap().to_string();
                    let parent_short = parent.split('/').nth(1).unwrap_or(&parent).to_string();
                    match w.bdevs.get_mut(&(node_s.clone(), lvol.clone())) {
                        Some(b) => {
                            let l = &mut b["driver_specific"]["lvol"];
                            l.as_object_mut().unwrap().remove("esnap_clone");
                            l.as_object_mut().unwrap().remove("external_snapshot_name");
                            l["base_snapshot"] = json!(parent_short);
                            json!({ "result": true })
                        }
                        None => return Err(format!("lvol {} not found", lvol).into()),
                    }
                }
                "bdev_lvol_start_shallow_copy" => json!({ "result": { "operation_id": 1 } }),
                "bdev_lvol_check_shallow_copy" => {
                    let state = if w.copy_states.is_empty() {
                        "complete".to_string()
                    } else {
                        w.copy_states.remove(0)
                    };
                    json!({ "result": { "state": state } })
                }
                "nvmf_create_subsystem" => {
                    let nqn = params["nqn"].as_str().unwrap().to_string();
                    // Faithful to SPDK: a duplicate create fails with the
                    // GENERIC -32603 shape, not an "already exists" the
                    // textual matcher would recognize (the F48 trap).
                    if w.subsystems.contains_key(&(node_s.clone(), nqn.clone())) {
                        return Err(format!(
                            "SPDK RPC error: Code=-32603 Msg=Unable to create subsystem {}",
                            nqn
                        )
                        .into());
                    }
                    w.subsystems.entry((node_s.clone(), nqn)).or_default();
                    json!({ "result": true })
                }
                "nvmf_delete_subsystem" => {
                    let nqn = params["nqn"].as_str().unwrap().to_string();
                    if w.subsystems.remove(&(node_s.clone(), nqn.clone())).is_none() {
                        return Err(format!("subsystem {} not found: No such device", nqn).into());
                    }
                    w.propagate_namespaces();
                    json!({ "result": true })
                }
                "nvmf_subsystem_add_host" => {
                    let nqn = params["nqn"].as_str().unwrap().to_string();
                    let host = params["host"].as_str().unwrap().to_string();
                    let sub = w.subsystems.entry((node_s.clone(), nqn)).or_default();
                    // Faithful to SPDK (runak 2.9, F54): a duplicate host is
                    // a BARE "-32603 Internal error" — no "already exists"
                    // anywhere, and spdk-tgt logs nothing at all.
                    if sub.hosts.contains(&host) {
                        return Err("SPDK RPC error: Code=-32603 Msg=Internal error".into());
                    }
                    sub.hosts.push(host);
                    json!({ "result": true })
                }
                "nvmf_subsystem_remove_host" => {
                    let nqn = params["nqn"].as_str().unwrap().to_string();
                    let host = params["host"].as_str().unwrap().to_string();
                    if let Some(s) = w.subsystems.get_mut(&(node_s.clone(), nqn)) {
                        s.hosts.retain(|h| h != &host);
                    }
                    json!({ "result": true })
                }
                "nvmf_subsystem_add_listener" => {
                    let nqn = params["nqn"].as_str().unwrap().to_string();
                    // Faithful to SPDK: a listener needs its transport, and
                    // only TCP exists without an nvmf_create_transport.
                    let trtype = params["listen_address"]["trtype"].as_str().unwrap_or("TCP");
                    if !trtype.eq_ignore_ascii_case("TCP")
                        && !w.transports.contains(&(node_s.clone(), trtype.to_uppercase()))
                    {
                        return Err(format!(
                            "SPDK RPC error: Code=-32602 Msg=Unable to find transport {}",
                            trtype
                        )
                        .into());
                    }
                    w.subsystems.entry((node_s.clone(), nqn)).or_default().listener = true;
                    json!({ "result": true })
                }
                "nvmf_get_transports" => {
                    let mut list = vec![json!({ "trtype": "TCP" })];
                    for (n, t) in &w.transports {
                        if *n == node_s {
                            list.push(json!({ "trtype": t }));
                        }
                    }
                    json!({ "result": list })
                }
                "nvmf_create_transport" => {
                    let t = params["trtype"].as_str().unwrap().to_uppercase();
                    if t == "TCP" || !w.transports.insert((node_s.clone(), t.clone())) {
                        return Err(format!(
                            "SPDK RPC error: Code=-32603 Msg=Transport type '{}' already exists",
                            t
                        )
                        .into());
                    }
                    json!({ "result": true })
                }
                "bdev_lvol_get_lvstores" => {
                    let lvs = params["lvs_name"].as_str().unwrap_or("").to_string();
                    json!({ "result": [{ "name": lvs, "cluster_size": 1_048_576u64 }] })
                }
                "nvmf_subsystem_add_ns" => {
                    let nqn = params["nqn"].as_str().unwrap().to_string();
                    let bdev = params["namespace"]["bdev_name"].as_str().unwrap().to_string();
                    if w.degraded.contains(&(node_s.clone(), bdev.clone())) {
                        // spdk_nvmf_subsystem_add_ns_ext: the bdev cannot be
                        // opened (-ENODEV) → the RPC's "Invalid parameters".
                        return Err("SPDK RPC error: Code=-32602 Msg=Invalid parameters".into());
                    }
                    let nsid = params["namespace"]["nsid"].as_u64().unwrap_or(1);
                    w.subsystems
                        .entry((node_s.clone(), nqn))
                        .or_default()
                        .namespaces
                        .push((nsid, bdev));
                    w.propagate_namespaces();
                    json!({ "result": nsid })
                }
                "nvmf_subsystem_remove_ns" => {
                    let nqn = params["nqn"].as_str().unwrap().to_string();
                    let nsid = params["nsid"].as_u64().unwrap_or(1);
                    if let Some(s) = w.subsystems.get_mut(&(node_s.clone(), nqn)) {
                        s.namespaces.retain(|(id, _)| *id != nsid);
                    }
                    w.propagate_namespaces();
                    json!({ "result": true })
                }
                "nvmf_get_subsystems" => {
                    let subs: Vec<Value> = w
                        .subsystems
                        .iter()
                        .filter(|((n, _), _)| *n == node_s)
                        .map(|((_, nqn), s)| {
                            let nss: Vec<Value> = s
                                .namespaces
                                .iter()
                                .map(|(id, b)| json!({ "nsid": id, "bdev_name": b }))
                                .collect();
                            // hosts + listen_addresses mirror the real RPC's
                            // shape — the F54 converge probes read them.
                            let hosts: Vec<Value> =
                                s.hosts.iter().map(|h| json!({ "nqn": h })).collect();
                            let listeners: Vec<Value> = if s.listener {
                                vec![json!({
                                    "traddr": format!("10.0.0.{}", node_s.len()),
                                    "trsvcid": "4420", "trtype": "TCP", "adrfam": "IPv4"
                                })]
                            } else {
                                vec![]
                            };
                            json!({
                                "nqn": nqn, "namespaces": nss, "hosts": hosts,
                                "listen_addresses": listeners
                            })
                        })
                        .collect();
                    json!({ "result": subs })
                }
                "bdev_nvme_attach_controller" => {
                    let name = params["name"].as_str().unwrap().to_string();
                    let nqn = params["subnqn"].as_str().unwrap().to_string();
                    // Faithful to v26.05 rpc_bdev_nvme_attach_controller: a
                    // duplicate name is REFUSED (-EALREADY, this text) and
                    // the existing controller is kept.
                    if w.controllers.contains_key(&(node_s.clone(), name.clone())) {
                        return Err(format!(
                            "SPDK RPC error: Code=-114 Msg=A controller named {} \
                             already exists with the specified network path",
                            name
                        )
                        .into());
                    }
                    // The fake routes by nqn: find the node hosting it.
                    let target = w
                        .subsystems
                        .keys()
                        .find(|(_, n)| *n == nqn)
                        .map(|(host, _)| host.clone())
                        .unwrap_or_else(|| "nowhere".to_string());
                    w.controllers.insert((node_s.clone(), name), (target, nqn));
                    w.propagate_namespaces();
                    json!({ "result": ["ok"] })
                }
                "bdev_nvme_detach_controller" => {
                    let name = params["name"].as_str().unwrap().to_string();
                    w.controllers.remove(&(node_s.clone(), name.clone()));
                    // The frozen stale view dies with its controller — and
                    // its orphaned namespace bdevs go too (a re-attach
                    // under the same name must start from live state).
                    if w.frozen_aer.remove(&(node_s.clone(), name.clone())) {
                        let prefix = format!("{}n", name);
                        w.bdevs.retain(|(n, b), _| {
                            !(n == &node_s
                                && b.starts_with(&prefix)
                                && b[prefix.len()..].bytes().all(|x| x.is_ascii_digit()))
                        });
                    }
                    w.propagate_namespaces();
                    json!({ "result": true })
                }
                "bdev_nvme_get_controllers" => {
                    let name = params["name"].as_str().unwrap_or("").to_string();
                    let found = w.controllers.contains_key(&(node_s.clone(), name.clone()));
                    if found {
                        json!({ "result": [{ "name": name }] })
                    } else {
                        json!({ "result": [] })
                    }
                }
                other => return Err(format!("fake: unhandled method {}", other).into()),
            };
            Ok(resp)
        }

        async fn export_replica(
            &self,
            node: &str,
            bdev_name: &str,
            volume_id: &StorageId,
            replica_index: usize,
            consumer_node: &str,
        ) -> Result<NvmeofConnectionInfo, RpcError> {
            let export_volume_id = format!("{}_{}", volume_id, replica_index);
            self.fake_export(node, bdev_name, &export_volume_id, consumer_node, "export_replica")
        }

        async fn export_pad(
            &self,
            node: &str,
            bdev_name: &str,
            volume_id: &StorageId,
            replica_index: usize,
            consumer_node: &str,
        ) -> Result<NvmeofConnectionInfo, RpcError> {
            let export_volume_id = pad_export_volume_id(volume_id, replica_index);
            self.fake_export(node, bdev_name, &export_volume_id, consumer_node, "export_pad")
        }
    }

    impl FakeRpc {
        /// Shared body of the two export fakes: converge the subsystem in
        /// the world model exactly as the old single-method fake did.
        fn fake_export(
            &self,
            node: &str,
            bdev_name: &str,
            export_volume_id: &str,
            consumer_node: &str,
            label: &str,
        ) -> Result<NvmeofConnectionInfo, RpcError> {
            let nqn = crate::identity::volume_nqn(export_volume_id);
            self.calls.lock().unwrap().push((
                node.to_string(),
                label.to_string(),
                json!({ "bdev": bdev_name, "id": export_volume_id, "consumer": consumer_node }),
            ));
            let mut w = self.world.lock().unwrap();
            // Convergent: the namespace is (re)pointed at bdev_name. The
            // fake resolves a uuid to its alias so propagation can find it.
            let alias = if bdev_name.contains('/') {
                bdev_name.to_string()
            } else {
                w.bdevs
                    .iter()
                    .find(|((n, _), b)| {
                        *n == node && b.get("uuid").and_then(|u| u.as_str()) == Some(bdev_name)
                    })
                    .map(|((_, name), _)| name.clone())
                    .unwrap_or_else(|| bdev_name.to_string())
            };
            let sub = w.subsystems.entry((node.to_string(), nqn.clone())).or_default();
            sub.listener = true;
            sub.namespaces = vec![(1, alias)];
            w.propagate_namespaces();
            Ok(NvmeofConnectionInfo {
                nqn,
                target_ip: format!("10.0.0.{}", node.len()),
                target_port: 4420,
                transport: self.leg_transport.clone(),
            })
        }
    }

    #[async_trait]
    impl HotRejoinRpc for FakeRpc {
        async fn leg_ip(&self, node: &str) -> Result<String, RpcError> {
            Ok(format!("10.0.0.{}", node.len()))
        }

        fn leg_transport(&self) -> String {
            self.leg_transport.clone()
        }
    }

    // -- Fake store ----------------------------------------------------------

    struct FakeStore {
        record: Mutex<VolumeSyncRecord>,
        ops: Mutex<Vec<String>>,
        events: Mutex<Vec<String>>,
    }

    impl FakeStore {
        fn new(record: VolumeSyncRecord) -> Self {
            FakeStore {
                record: Mutex::new(record),
                ops: Mutex::new(Vec::new()),
                events: Mutex::new(Vec::new()),
            }
        }
        fn record(&self) -> VolumeSyncRecord {
            self.record.lock().unwrap().clone()
        }
        fn ops(&self) -> Vec<String> {
            self.ops.lock().unwrap().clone()
        }
        fn events(&self) -> Vec<String> {
            self.events.lock().unwrap().clone()
        }
    }

    const NOW: &str = "2026-07-01T00:00:00Z";

    #[async_trait]
    impl CatchupStore for FakeStore {
        async fn load(&self, _volume_id: &str) -> Result<Option<VolumeSyncRecord>, RpcError> {
            Ok(Some(self.record()))
        }
        async fn pin_retention(&self, _v: &str, epoch: &str) -> Result<(), RpcError> {
            self.ops.lock().unwrap().push(format!("pin:{}", epoch));
            Ok(())
        }
        async fn record_maint_drain(
            &self,
            _v: &str,
            replica_uuid: &str,
            deadline_rfc3339: &str,
        ) -> Result<(), RpcError> {
            self.ops.lock().unwrap().push(format!("maint-drain:{}", replica_uuid));
            self.record
                .lock()
                .unwrap()
                .drain_for_maintenance(replica_uuid, deadline_rfc3339, NOW);
            Ok(())
        }
        async fn record_maint_mark(
            &self,
            _v: &str,
            replica_uuid: &str,
            deadline_rfc3339: Option<&str>,
        ) -> Result<(), RpcError> {
            self.ops
                .lock()
                .unwrap()
                .push(format!("maint-mark:{}:{:?}", replica_uuid, deadline_rfc3339));
            self.record.lock().unwrap().set_maint_drain(replica_uuid, deadline_rfc3339);
            Ok(())
        }
        async fn record_copy_source(
            &self,
            _v: &str,
            replica_uuid: &str,
            source_uuid: &str,
        ) -> Result<(), RpcError> {
            self.record.lock().unwrap().note_copy_source(replica_uuid, source_uuid);
            Ok(())
        }
        async fn record_revert(
            &self,
            v: &str,
            replica_uuid: &str,
            base_epoch: &str,
            new_head_uuid: &str,
        ) -> Result<(), RpcError> {
            self.ops
                .lock()
                .unwrap()
                .push(format!("revert:{}:{}", base_epoch, new_head_uuid));
            let mut r = self.record.lock().unwrap();
            r.apply_revert(v, replica_uuid, base_epoch, new_head_uuid);
            Ok(())
        }
        async fn record_standby(
            &self,
            _v: &str,
            replica_uuid: &str,
            caught_up_through: &str,
        ) -> Result<(), RpcError> {
            self.ops.lock().unwrap().push(format!("standby:{}", caught_up_through));
            self.record
                .lock()
                .unwrap()
                .mark_standby(replica_uuid, caught_up_through, "test", NOW);
            Ok(())
        }
        async fn record_reason(&self, _v: &str, _u: &str, reason: &str) -> Result<(), RpcError> {
            self.ops.lock().unwrap().push(format!("reason:{}", reason));
            Ok(())
        }
        async fn record_epoch_cut(
            &self,
            _v: &str,
            epoch: &str,
            cut_uuids: &[String],
        ) -> Result<(), RpcError> {
            self.ops.lock().unwrap().push(format!("cut:{}", epoch));
            self.record.lock().unwrap().apply_epoch_cut(epoch, cut_uuids, NOW);
            Ok(())
        }
        async fn record_in_sync(
            &self,
            _v: &str,
            replica_uuid: &str,
            last_epoch: &str,
        ) -> Result<(), RpcError> {
            self.ops.lock().unwrap().push(format!("in_sync:{}", last_epoch));
            self.record
                .lock()
                .unwrap()
                .mark_in_sync(replica_uuid, last_epoch, "test", NOW);
            Ok(())
        }
        async fn clear_snapshot_tombstone(&self, _v: &str, name: &str) -> Result<(), RpcError> {
            self.ops.lock().unwrap().push(format!("untomb:{}", name));
            Ok(())
        }
        async fn emit(&self, _v: &str, _t: &str, reason: &str, _m: &str) {
            self.events.lock().unwrap().push(reason.to_string());
        }
        async fn record_hot_rejoin_intent(
            &self,
            _v: &str,
            replica_uuid: &str,
            ef_epoch: &str,
        ) -> Result<(), RpcError> {
            self.ops.lock().unwrap().push(format!("hr_intent:{}", ef_epoch));
            self.record
                .lock()
                .unwrap()
                .mark_hot_rejoin_intent(replica_uuid, ef_epoch, NOW);
            Ok(())
        }
        async fn record_hot_rejoin_flip(
            &self,
            _v: &str,
            replica_uuid: &str,
            ef_epoch: &str,
            cut_uuids: &[String],
            head_uuid: &str,
        ) -> Result<(), RpcError> {
            self.ops
                .lock()
                .unwrap()
                .push(format!("hr_flip:{}:{}", ef_epoch, head_uuid));
            self.record.lock().unwrap().mark_hot_rejoined(
                replica_uuid,
                ef_epoch,
                cut_uuids,
                head_uuid,
                NOW,
            );
            Ok(())
        }
        async fn record_hot_rejoin_handed_off(
            &self,
            _v: &str,
            replica_uuid: &str,
            ef_epoch: &str,
        ) -> Result<(), RpcError> {
            self.ops.lock().unwrap().push(format!("hr_handoff:{}", ef_epoch));
            self.record.lock().unwrap().hand_off_hot_rejoin(replica_uuid, ef_epoch);
            Ok(())
        }
        async fn record_hot_rejoin_cleared(
            &self,
            _v: &str,
            replica_uuid: &str,
            reason: &str,
            demote_to_stale: bool,
        ) -> Result<(), RpcError> {
            self.ops
                .lock()
                .unwrap()
                .push(format!("hr_clear:{}", demote_to_stale));
            self.record
                .lock()
                .unwrap()
                .clear_hot_rejoin(replica_uuid, reason, demote_to_stale, NOW);
            Ok(())
        }
        async fn record_stale(
            &self,
            _v: &str,
            replica_uuid: &str,
            reason: &str,
        ) -> Result<(), RpcError> {
            self.ops.lock().unwrap().push(format!("stale:{}", replica_uuid));
            self.record.lock().unwrap().mark_stale(replica_uuid, reason, NOW);
            Ok(())
        }
        async fn record_hot_rejoin_refused(
            &self,
            _v: &str,
            replica_uuid: &str,
            reason: &str,
        ) -> Result<(), RpcError> {
            self.ops.lock().unwrap().push(format!("hr_refused:{}", replica_uuid));
            self.record.lock().unwrap().refuse_hot_rejoin(replica_uuid, reason, NOW);
            Ok(())
        }
    }

    // -- Fixtures ------------------------------------------------------------

    const VOL: &str = "vol1";

    /// Inner-domain id for the typed naming helpers (tests hold plain strs).
    fn sid(v: &str) -> StorageId {
        StorageId::of_handle(v)
    }

    fn replica(node: &str, uuid: &str) -> ReplicaInfo {
        ReplicaInfo {
            node_name: node.to_string(),
            node_uid: format!("uid-{}", node),
            disk_pci_address: "0000:00:04.0".to_string(),
            lvol_uuid: uuid.to_string(),
            lvol_name: format!("vol_{}_replica_{}", VOL, if uuid.ends_with('a') { 0 } else { 1 }),
            lvs_name: format!("lvs_{}", node),
            nqn: None,
            target_ip: None,
            target_port: None,
            health: "online".to_string(),
        }
    }

    fn replicas2() -> Vec<ReplicaInfo> {
        vec![replica("node-a", "uuid-a"), replica("node-b", "uuid-b")]
    }

    /// Record: replica a in_sync, replica b stale; epochs 1..=2 recorded.
    fn stale_b_record() -> VolumeSyncRecord {
        let mut r = VolumeSyncRecord::initial(&replicas2());
        // Cut a day before the failure: past T_back, so the pad's own copy
        // of epoch-1 is a base (cut at the failure, none is: the full build).
        r.apply_epoch_cut(&epoch_name(VOL, 1), &["uuid-a".into(), "uuid-b".into()], EARLIER);
        r.apply_epoch_cut(&epoch_name(VOL, 2), &["uuid-a".into(), "uuid-b".into()], EARLIER);
        r.mark_stale("uuid-b", "leg failed", NOW);
        r
    }

    fn cfg() -> HotRejoinConfig {
        HotRejoinConfig {
            lease_ms: 5000,
            aer_wait: Duration::from_millis(100),
            aer_poll: Duration::ZERO,
            add_retries: 2,
            poll_interval: Duration::ZERO,
            window_target: Duration::from_secs(2),
            // Existing tests exercise the esnap window; the inline tests
            // opt in explicitly.
            inline_delta_max: 0,
            staged_domain: crate::identity::StagedDomain::User,
            t_back: Duration::from_secs(120),
        }
    }

    fn cfg_inline() -> HotRejoinConfig {
        HotRejoinConfig { inline_delta_max: 64 * 1024 * 1024, ..cfg() }
    }

    fn catchup_cfg() -> CatchupConfig {
        let mut c = CatchupConfig::default();
        c.poll_interval = Duration::ZERO;
        c
    }

    /// A fully staged world: survivor head + epochs on node-a, pad + epoch-1
    /// on node-b, online raid on the consumer with the survivor leg.
    fn staged_world(rpc: &FakeRpc) {
        // Survivor head + its epoch snapshots.
        rpc.seed_lvol("node-a", "lvs_node-a", &format!("vol_{}_replica_0", VOL), "uuid-a");
        rpc.seed_lvol_with_parent(
            "node-a", "lvs_node-a", &epoch_name(VOL, 1), "uuid-ep1", None,
        );
        rpc.seed_lvol_with_parent(
            "node-a", "lvs_node-a", &epoch_name(VOL, 2), "uuid-ep2", None,
        );
        // Chain: head → ep2 → ep1 (parent links walked by lineage_chain).
        {
            let mut w = rpc.world.lock().unwrap();
            let head = w
                .bdevs
                .get_mut(&("node-a".into(), format!("lvs_node-a/vol_{}_replica_0", VOL)))
                .unwrap();
            head["driver_specific"]["lvol"]["base_snapshot"] = json!(epoch_name(VOL, 2));
            let ep2 = w
                .bdevs
                .get_mut(&("node-a".into(), format!("lvs_node-a/{}", epoch_name(VOL, 2))))
                .unwrap();
            ep2["driver_specific"]["lvol"]["base_snapshot"] = json!(epoch_name(VOL, 1));
        }
        // The stale pad + its copy of epoch-1 on node-b.
        rpc.seed_lvol("node-b", "lvs_node-b", &format!("vol_{}_replica_1", VOL), "uuid-b");
        rpc.seed_lvol("node-b", "lvs_node-b", &epoch_name(VOL, 1), "uuid-ep1b");
        // Online raid on the consumer, survivor leg configured; B's slot is
        // empty (the raid lost it).
        rpc.seed_raid(
            "consumer",
            &format!("raid_{}", VOL),
            "online",
            &[(&expected_remote_base_bdev(&sid(VOL), 0), true), ("", false)],
        );
    }

    /// The S2 world: identical replicas/epochs, but the SERVING raid is the
    /// RWX volume's — staged under the BACKING handle on the NFS server's
    /// node ("consumer" here plays that node).
    fn staged_world_rwx(rpc: &FakeRpc) {
        staged_world(rpc);
        let backing =
            crate::identity::raid_name(&crate::identity::StagedHandle::backing_for(&sid(VOL)));
        {
            let mut w = rpc.world.lock().unwrap();
            if let Some(raids) = w.raids.get_mut("consumer") {
                let user = format!("raid_{}", VOL);
                raids.retain(|r| r.get("name").and_then(|n| n.as_str()) != Some(user.as_str()));
            }
        }
        rpc.seed_raid(
            "consumer",
            &backing,
            "online",
            &[(&expected_remote_base_bdev(&sid(VOL), 0), true), ("", false)],
        );
    }

    // -- Window tests ---------------------------------------------------------

    #[tokio::test]
    async fn full_window_flips_and_localizes() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        let store = FakeStore::new(stale_b_record());

        let out = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap();
        match out {
            HotRejoinOutcome::Rejoined { localized, .. } => assert!(localized),
            other => panic!("expected Rejoined, got {:?}", other),
        }

        // Window RPC order on the load-bearing steps.
        let methods = rpc.methods_in_order();
        let idx = |m: &str| methods.iter().position(|x| x == m).unwrap_or(usize::MAX);
        assert!(idx("bdev_raid_quiesce") < idx("bdev_lvol_snapshot"), "quiesce before E_f cut");
        assert!(idx("bdev_lvol_snapshot") < idx("bdev_lvol_clone_bdev"), "cut before clone");
        assert!(idx("bdev_lvol_clone_bdev") < idx("bdev_raid_add_base_bdev"), "clone before add");
        assert!(idx("bdev_raid_add_base_bdev") < idx("bdev_raid_unquiesce"), "add before release");

        // Renew-before-add invariant: two quiesce calls, the second after
        // the ns swap and before the add.
        let quiesces: Vec<usize> = methods
            .iter()
            .enumerate()
            .filter(|(_, m)| *m == "bdev_raid_quiesce")
            .map(|(i, _)| i)
            .collect();
        assert_eq!(quiesces.len(), 2);
        assert!(quiesces[1] < idx("bdev_raid_add_base_bdev"));

        // The add used the standard replica bdev name with skip_rebuild.
        let adds = rpc.calls_of("bdev_raid_add_base_bdev");
        assert_eq!(adds.len(), 1);
        assert_eq!(adds[0].1["base_bdev"].as_str().unwrap(), expected_remote_base_bdev(&sid(VOL), 1));
        assert_eq!(adds[0].1["skip_rebuild"].as_bool(), Some(true));

        // End state: in_sync, marker cleared, E_f recorded, head is live.
        let rec = store.record();
        let b = rec.get("uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::InSync);
        assert!(b.hot_rejoin.is_none());
        assert_eq!(b.last_epoch.as_deref(), Some(epoch_name(VOL, 3).as_str()));
        assert!(rec.epochs.iter().any(|e| e.name == epoch_name(VOL, 3)));
        assert!(b.active_lvol_uuid.is_some());

        // Localization disposed of the pad and re-rooted the head locally.
        assert!(!rpc.has_bdev("node-b", &format!("lvs_node-b/vol_{}_replica_1", VOL)));
        let w = rpc.world.lock().unwrap();
        let head = w
            .bdevs
            .get(&("node-b".into(), format!("lvs_node-b/vol_{}_replica_1_hr", VOL)))
            .expect("head kept");
        assert_eq!(
            head["driver_specific"]["lvol"]["base_snapshot"].as_str(),
            Some(epoch_name(VOL, 3).as_str())
        );
        drop(w);

        assert_eq!(store.events(), vec!["HotRejoinSucceeded", "HotRejoinLocalized"]);
    }

    /// RDMA legs: E_f is a leg and rides the leg transport. Its listener and
    /// the rejoin target's pre-connect say RDMA, and the source's RDMA
    /// transport exists before the listener (the fake refuses a listener
    /// without its transport, as SPDK does).
    #[tokio::test]
    async fn the_ef_export_rides_the_leg_transport() {
        let mut rpc = FakeRpc::new();
        rpc.leg_transport = "rdma".into();
        staged_world(&rpc);
        let store = FakeStore::new(stale_b_record());
        let out = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap();
        assert!(matches!(out, HotRejoinOutcome::Rejoined { .. }), "{:?}", out);

        let nqn_ef = ef_export_nqn(&sid(VOL));
        let calls = rpc.calls.lock().unwrap().clone();
        let listen = calls
            .iter()
            .position(|(_, m, p)| m == "nvmf_subsystem_add_listener" && p["nqn"] == nqn_ef.as_str())
            .expect("E_f listener");
        assert_eq!(calls[listen].2["listen_address"]["trtype"], "RDMA");
        let src = &calls[listen].0;
        let create = calls
            .iter()
            .position(|(n, m, p)| m == "nvmf_create_transport" && p["trtype"] == "RDMA" && n == src)
            .expect("RDMA transport created on the E_f source");
        assert!(create < listen, "the E_f listener went up before its transport");
        let (_, _, attach) = calls
            .iter()
            .find(|(_, m, p)| m == "bdev_nvme_attach_controller" && p["subnqn"] == nqn_ef.as_str())
            .expect("E_f pre-connect");
        assert_eq!(attach["trtype"], "RDMA");
    }

    /// F48 (runah 2.9 run A): a RESIDUAL E_f subsystem from an earlier
    /// attempt makes `nvmf_create_subsystem` fail with SPDK's duplicate
    /// shape ("-32603 Unable to create subsystem"), which the textual
    /// already-exists matcher cannot recognize — the whole admission then
    /// unwound and the standby was demoted to a full rebuild. The prestage
    /// now probes the live subsystems and adopts the residue.
    #[tokio::test]
    async fn residual_ef_subsystem_does_not_fail_the_admission() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        {
            // Residue on the source survivor: the E_f skeleton exists.
            let mut w = rpc.world.lock().unwrap();
            w.subsystems.entry(("node-a".into(), ef_export_nqn(&sid(VOL)))).or_default();
        }
        let store = FakeStore::new(stale_b_record());
        let out = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap();
        assert!(
            matches!(out, HotRejoinOutcome::Rejoined { .. }),
            "residual E_f skeleton must be adopted, not fail the admission: {:?}",
            out
        );
    }

    /// F54 (runak 2.9): the SAME trap one RPC later. The residual E_f
    /// skeleton left by an unwound attempt already carries the host fence
    /// and the listener; the retry's `nvmf_create_subsystem` is adopted by
    /// the F48 probe, and then `nvmf_subsystem_add_host` fails with SPDK's
    /// bare "-32603 Internal error" — no text to match, so the parse-only
    /// arm failed the whole admission and cost a full backoff cycle. The
    /// converge probes must adopt the fully-built residue.
    #[tokio::test]
    async fn residual_ef_with_host_and_listener_does_not_fail_the_admission() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        {
            // Residue on the source survivor: E_f fully built — subsystem,
            // host fence for the rejoin target, listener (the state attempt
            // #1 leaves behind when it unwinds inside the window).
            let mut w = rpc.world.lock().unwrap();
            let sub = w.subsystems.entry(("node-a".into(), ef_export_nqn(&sid(VOL)))).or_default();
            sub.hosts.push(flint_host_nqn("node-b"));
            sub.listener = true;
        }
        let store = FakeStore::new(stale_b_record());
        let out = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap();
        assert!(
            matches!(out, HotRejoinOutcome::Rejoined { .. }),
            "fully-built residual E_f (host already fenced) must be adopted: {:?}",
            out
        );
    }

    /// P3 (the F48/F54 class on the initiator side): a residual E_f
    /// pre-connect controller from an unwound attempt makes the retry's
    /// `bdev_nvme_attach_controller` a duplicate, which v26.05 REFUSES
    /// ("A controller named X already exists…", kept intact). The
    /// admission must adopt the live controller, not unwind.
    #[tokio::test]
    async fn residual_ef_preconnect_controller_is_adopted() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        {
            // Residue on the rejoin target: attempt #1's E_f initiator
            // controller is still registered.
            let mut w = rpc.world.lock().unwrap();
            w.controllers.insert(
                ("node-b".into(), ef_controller_name(&sid(VOL))),
                ("node-a".into(), ef_export_nqn(&sid(VOL))),
            );
        }
        let store = FakeStore::new(stale_b_record());
        let out = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap();
        assert!(
            matches!(out, HotRejoinOutcome::Rejoined { .. }),
            "residual pre-connect controller must be adopted, not fail the admission: {:?}",
            out
        );
    }

    /// F54 §3: the F48 zombie — a consumer-side controller whose namespace
    /// view is the DESTROYED head (its AER stream died with the old
    /// target). Presence-checking prestage trusted it and the window then
    /// burned a backoff cycle on "old ns still visible within the AER
    /// budget". The identity-verified pre-connect must detach the zombie
    /// and re-attach fresh, and the admission must succeed first try.
    #[tokio::test]
    async fn f54s3_zombie_consumer_preconnect_is_replaced_not_trusted() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        let expected = expected_remote_base_bdev(&sid(VOL), 1);
        let ctrl = expected.strip_suffix("n1").unwrap().to_string();
        {
            let mut w = rpc.world.lock().unwrap();
            // The zombie: controller registered against the replica export,
            // AER frozen, bdev pinned at the destroyed head's uuid.
            w.controllers.insert(
                ("consumer".into(), ctrl.clone()),
                ("node-b".into(), replica_export_nqn(&sid(VOL), 1)),
            );
            w.frozen_aer.insert(("consumer".into(), ctrl.clone()));
            w.bdevs.insert(
                ("consumer".into(), expected.clone()),
                json!({ "name": expected, "uuid": "uuid-old-destroyed-head" }),
            );
        }
        let store = FakeStore::new(stale_b_record());
        let out = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap();
        assert!(
            matches!(out, HotRejoinOutcome::Rejoined { .. }),
            "the zombie must be replaced in prestage, not ride into the window: {:?}",
            out
        );
        let detached: Vec<_> = rpc
            .calls_of("bdev_nvme_detach_controller")
            .into_iter()
            .filter(|(node, p)| node == "consumer" && p["name"].as_str() == Some(&ctrl))
            .collect();
        assert!(!detached.is_empty(), "the stale consumer controller was never detached");
    }

    // -- Deterministic crash-sweep sim harness -------------------------------
    // The formal model (formal/FlintReplication.tla) checks the DESIGN; this
    // sweep checks the IMPLEMENTATION's crash discipline: a controller that
    // dies at ANY RPC boundary of the hot-rejoin flow must leave a state the
    // next controller's ticks (reconcile_marked + a fresh attempt) converge
    // from. Crash = cancellation: the flow future is DROPPED mid-await —
    // faithful to a controller crash, because the explicit unwind code after
    // the await never runs (RAII claims release; nothing else may rely on
    // running). The budgeted wrapper hangs the K-th RPC forever; virtual
    // time (start_paused) makes the timeout that drops the flow instant.

    struct CrashRpc<'a> {
        inner: &'a FakeRpc,
        budget: std::sync::atomic::AtomicI64,
    }

    impl CrashRpc<'_> {
        async fn tick(&self) {
            use std::sync::atomic::Ordering;
            if self.budget.fetch_sub(1, Ordering::SeqCst) <= 0 {
                std::future::pending::<()>().await;
                unreachable!("pending resolved");
            }
        }
    }

    #[async_trait]
    impl CatchupRpc for CrashRpc<'_> {
        async fn spdk_rpc(&self, node: &str, payload: &Value) -> Result<Value, RpcError> {
            self.tick().await;
            self.inner.spdk_rpc(node, payload).await
        }
        async fn export_replica(
            &self,
            node: &str,
            bdev_name: &str,
            volume_id: &StorageId,
            replica_index: usize,
            consumer_node: &str,
        ) -> Result<NvmeofConnectionInfo, RpcError> {
            self.tick().await;
            self.inner.export_replica(node, bdev_name, volume_id, replica_index, consumer_node).await
        }
        async fn export_pad(
            &self,
            node: &str,
            bdev_name: &str,
            volume_id: &StorageId,
            replica_index: usize,
            consumer_node: &str,
        ) -> Result<NvmeofConnectionInfo, RpcError> {
            self.tick().await;
            self.inner.export_pad(node, bdev_name, volume_id, replica_index, consumer_node).await
        }
    }

    #[async_trait]
    impl HotRejoinRpc for CrashRpc<'_> {
        async fn leg_ip(&self, node: &str) -> Result<String, RpcError> {
            self.tick().await;
            self.inner.leg_ip(node).await
        }

        fn leg_transport(&self) -> String {
            self.inner.leg_transport()
        }
    }

    /// The reconciler acts only past the F50 grace (a young marker may be a
    /// LIVE window in another process). The sim models the owner being
    /// verifiably dead — grace elapsed — which is grace ZERO here.
    fn sim_catchup_cfg() -> CatchupConfig {
        let mut c = catchup_cfg();
        c.reconcile_grace = Duration::ZERO;
        c
    }

    /// Runtime shadow of the chain axiom the formal model leans on (the
    /// finding-#1 class): blobstore parent links form a TREE — every
    /// base_snapshot resolves on its node and no walk cycles. Real SPDK
    /// guarantees this structurally (snapshot delete re-parents the single
    /// clone, lib/blob/blobstore.c; more than one clone refuses -EBUSY),
    /// so if this fires, suspect the fake before the reconciler.
    fn assert_chains_are_trees(rpc: &FakeRpc, context: &str) {
        let w = rpc.world.lock().unwrap();
        for ((node, name), b) in &w.bdevs {
            let lvs = name.split('/').next().unwrap_or("");
            let mut cur = b.clone();
            let mut hops = 0;
            while let Some(p) = cur["driver_specific"]["lvol"]["base_snapshot"].as_str() {
                hops += 1;
                assert!(
                    hops <= 64,
                    "{context}: parent chain from {node}/{name} exceeds 64 hops — a cycle \
                     (finding-#1 class: a state real SPDK cannot produce)"
                );
                let key = (node.clone(), format!("{}/{}", lvs, p));
                let Some(next) = w.bdevs.get(&key) else {
                    panic!(
                        "{context}: chain from {node}/{name} hits dangling parent {p} — \
                         real SPDK re-parents the clone on snapshot delete"
                    );
                };
                cur = next.clone();
            }
        }
    }

    /// Sweep K over every RPC boundary of the flow: crash there, then the
    /// next controller's ticks must converge — the rejoining leg ends
    /// InSync and no hot-rejoin marker is stranded. Terminates at the
    /// first K that lets the flow complete naturally.
    /// FINDING #1 (2026-07-28, maiden run) — ATTRIBUTED same day: crash
    /// at RPC boundary 15 → scrub → the retry's same-named epoch
    /// snapshot became ITS OWN PARENT, and localize failed every
    /// reconcile tick with "source lineage exceeds 4096 elements".
    /// Root cause: the fake's bdev_lvol_delete was a bare remove() that
    /// left the head's base_snapshot dangling — a state real SPDK
    /// cannot produce (blobstore re-parents the single clone onto the
    /// deleted snapshot's parent, lib/blob/blobstore.c
    /// delete_snapshot ctx; >1 clones refuses -EBUSY,
    /// bs_is_blob_deletable). With the mock faithful, every boundary
    /// recovers — the reconciler was innocent; the harness's first
    /// finding was about the harness. The 4096 guard in lineage_chain
    /// did its exact stated job: bounding a corrupted fake of reality.
    #[tokio::test(start_paused = true)]
    async fn sim_crash_sweep_every_rpc_boundary_recovers() {
        crash_sweep_body(staged_world, cfg(), sim_catchup_cfg()).await
    }

    /// S2 acceptance gate 2: the SAME sweep over the in-place RWX
    /// admission flow — the serving raid lives under the BACKING domain
    /// (`raid_nfs-server-<id>`) on the NFS server's node, and both the
    /// window and the recovery ticks route through `staged_domain =
    /// NfsBacking`. Every RPC boundary must recover exactly as the RWO
    /// sweep does; a domain leak anywhere in the window/reconcile family
    /// shows up here as "raid not online on consumer" or a stranded
    /// marker.
    #[tokio::test(start_paused = true)]
    async fn sim_crash_sweep_rwx_backing_domain_recovers() {
        let mut mech = cfg();
        mech.staged_domain = crate::identity::StagedDomain::NfsBacking;
        let mut rec_cfg = sim_catchup_cfg();
        rec_cfg.staged_domain = crate::identity::StagedDomain::NfsBacking;
        crash_sweep_body(staged_world_rwx, mech, rec_cfg).await
    }

    async fn crash_sweep_body(
        seed: fn(&FakeRpc),
        mech_cfg: HotRejoinConfig,
        rec_cfg: crate::catchup::CatchupConfig,
    ) {
        let mut crash_points = 0usize;
        for k in 0..500i64 {
            let rpc = FakeRpc::new();
            seed(&rpc);
            let store = FakeStore::new(stale_b_record());
            let crash = CrashRpc {
                inner: &rpc,
                budget: std::sync::atomic::AtomicI64::new(k),
            };
            let replicas = replicas2();
            let flow = hot_rejoin_volume(&crash, &store, VOL, &replicas, "consumer", &mech_cfg);
            let completed =
                tokio::time::timeout(Duration::from_secs(600), flow).await.is_ok();
            if !completed {
                crash_points += 1;
            }

            // Recovery: the next controller process, unbudgeted, running
            // the SAME ticks the real one does — the reconciler (adopt or
            // scrub the marker), the catch-up orchestrator (an adopted
            // standby belongs to the chase/admission path, which is what
            // clears the marker at mark_in_sync), and a fresh hot-rejoin
            // attempt for a still-stale leg.
            let mut rejoined = false;
            for _tick in 0..4 {
                let record = store.record();
                reconcile_marked(
                    &rpc, &store, VOL, &record, &replicas2(), Some("consumer"), &rec_cfg,
                )
                .await;
                let _ = crate::catchup::run_catchup_for_volume(
                    &rpc, &store, VOL, &replicas2(), Some("consumer"), &rec_cfg,
                )
                .await;
                if let Ok(HotRejoinOutcome::Rejoined { .. }) =
                    hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &mech_cfg)
                        .await
                {
                    rejoined = true;
                }
                let rec = store.record();
                if rec.replicas[1].sync_state == SyncState::InSync
                    && rec.replicas.iter().all(|r| r.hot_rejoin.is_none())
                {
                    rejoined = true;
                    break;
                }
            }

            let rec = store.record();
            assert!(
                rejoined || rec.replicas[1].sync_state == SyncState::InSync,
                "crash at RPC boundary {k}: leg never re-admitted (state {:?}, reason {:?})",
                rec.replicas[1].sync_state,
                rec.replicas[1].reason,
            );
            assert!(
                rec.replicas.iter().all(|r| r.hot_rejoin.is_none()),
                "crash at RPC boundary {k}: stranded hot-rejoin marker after recovery",
            );
            assert_chains_are_trees(&rpc, &format!("crash at RPC boundary {k}"));

            if completed {
                assert!(
                    crash_points >= 10,
                    "sweep covered only {crash_points} crash points before natural \
                     completion — the flow shrank or the wrapper miscounts"
                );
                return;
            }
        }
        panic!("flow never completed naturally within 500 RPC boundaries");
    }

    /// S2: the window admits into the BACKING-domain raid when told the
    /// volume serves under it — and the domain is load-bearing in BOTH
    /// directions: a user-domain window against the same world must fall
    /// out at the raid-online gate, never touch the raid, and a
    /// backing-domain window against an RWO world likewise. A silent
    /// domain leak anywhere in resolve/window would break one of these.
    #[tokio::test]
    async fn rwx_inplace_window_admits_on_the_backing_raid() {
        let rpc = FakeRpc::new();
        staged_world_rwx(&rpc);
        let store = FakeStore::new(stale_b_record());

        // Wrong domain (RWO default) against the RWX world: no raid.
        let out = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap();
        assert!(
            matches!(out, HotRejoinOutcome::NotEligible(r) if r.contains("raid not online")),
            "user-domain window must not find the backing raid, got {:?}",
            out
        );
        assert!(rpc.calls_of("bdev_raid_quiesce").is_empty(), "no quiesce without a raid");

        // Right domain: full window, flip, localize — on the backing raid.
        let mut mech = cfg();
        mech.staged_domain = crate::identity::StagedDomain::NfsBacking;
        let out = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &mech)
            .await
            .unwrap();
        match out {
            HotRejoinOutcome::Rejoined { localized, .. } => assert!(localized),
            other => panic!("expected Rejoined, got {:?}", other),
        }
        let backing =
            crate::identity::raid_name(&crate::identity::StagedHandle::backing_for(&sid(VOL)));
        let quiesced: Vec<_> = rpc
            .calls_of("bdev_raid_quiesce")
            .into_iter()
            .filter_map(|(_, p)| p.get("name").and_then(|n| n.as_str()).map(String::from))
            .collect();
        assert!(
            !quiesced.is_empty() && quiesced.iter().all(|n| n == &backing),
            "every quiesce must target the backing raid, got {:?}",
            quiesced
        );
        let adds: Vec<_> = rpc
            .calls_of("bdev_raid_add_base_bdev")
            .into_iter()
            .filter_map(|(_, p)| p.get("raid_bdev").and_then(|n| n.as_str()).map(String::from))
            .collect();
        assert!(
            !adds.is_empty() && adds.iter().all(|n| n == &backing),
            "the add must target the backing raid, got {:?}",
            adds
        );
    }

    /// S2 kill switch: default ON, opt-out semantics only.
    #[test]
    fn rwx_inplace_kill_switch_defaults_on_opt_out_semantics() {
        assert!(rwx_inplace_admission(None));
        assert!(rwx_inplace_admission(Some("enabled")));
        assert!(rwx_inplace_admission(Some("anything")));
        assert!(!rwx_inplace_admission(Some("disabled")));
        assert!(!rwx_inplace_admission(Some("FALSE")));
        assert!(!rwx_inplace_admission(Some("0")));
    }

    /// P3: one layer below the name check, `spdk_bdev_nvme_create` reports
    /// a registered trid as -EALREADY = "Operation already in progress" —
    /// no matchable text (same family: a timeout whose attach landed).
    /// The probe arm must converge on the live controller.
    #[tokio::test]
    async fn attach_converged_probes_state_when_the_error_carries_no_text() {
        let rpc = FakeRpc::new();
        {
            let mut w = rpc.world.lock().unwrap();
            w.controllers
                .insert(("node-x".into(), "ctrl-1".into()), ("node-a".into(), "nqn-1".into()));
        }
        rpc.fail(
            "node-x",
            "bdev_nvme_attach_controller",
            "SPDK RPC error: Code=-114 Msg=Operation already in progress",
        );
        let attach = json!({
            "method": "bdev_nvme_attach_controller",
            "params": { "name": "ctrl-1", "subnqn": "nqn-1" }
        });
        attach_converged(&rpc, "node-x", &attach, "ctrl-1", "test attach")
            .await
            .expect("an untextual duplicate over a live controller must converge");
    }

    /// P3: the probe arm must not degrade attach failures into false
    /// convergence — an error with NO live controller stays an error.
    #[tokio::test]
    async fn attach_converged_fails_honestly_when_the_controller_is_absent() {
        let rpc = FakeRpc::new();
        rpc.fail("node-x", "bdev_nvme_attach_controller", "connect timeout");
        let attach = json!({
            "method": "bdev_nvme_attach_controller",
            "params": { "name": "ctrl-1", "subnqn": "nqn-1" }
        });
        let err = attach_converged(&rpc, "node-x", &attach, "ctrl-1", "test attach")
            .await
            .expect_err("no controller, no convergence");
        assert!(err.to_string().contains("connect timeout"), "got: {}", err);
    }

    /// `staged_world` where the survivor has ITSELF hot-rejoined: its live
    /// head is the promoted `_hr` clone (uuid-a-live) and the canonical
    /// replica_0 alias does not exist on node-a.
    fn staged_world_hr_survivor(rpc: &FakeRpc) {
        let hr_head = format!("vol_{}_replica_0_hr", VOL);
        rpc.seed_lvol("node-a", "lvs_node-a", &hr_head, "uuid-a-live");
        rpc.seed_lvol_with_parent("node-a", "lvs_node-a", &epoch_name(VOL, 1), "uuid-ep1", None);
        rpc.seed_lvol_with_parent("node-a", "lvs_node-a", &epoch_name(VOL, 2), "uuid-ep2", None);
        {
            let mut w = rpc.world.lock().unwrap();
            let head = w
                .bdevs
                .get_mut(&("node-a".into(), format!("lvs_node-a/{}", hr_head)))
                .unwrap();
            head["driver_specific"]["lvol"]["base_snapshot"] = json!(epoch_name(VOL, 2));
            let ep2 = w
                .bdevs
                .get_mut(&("node-a".into(), format!("lvs_node-a/{}", epoch_name(VOL, 2))))
                .unwrap();
            ep2["driver_specific"]["lvol"]["base_snapshot"] = json!(epoch_name(VOL, 1));
        }
        rpc.seed_lvol("node-b", "lvs_node-b", &format!("vol_{}_replica_1", VOL), "uuid-b");
        rpc.seed_lvol("node-b", "lvs_node-b", &epoch_name(VOL, 1), "uuid-ep1b");
        rpc.seed_raid(
            "consumer",
            &format!("raid_{}", VOL),
            "online",
            &[(&expected_remote_base_bdev(&sid(VOL), 0), true), ("", false)],
        );
    }

    #[tokio::test]
    async fn ef_cut_targets_the_survivors_live_head_after_its_own_rejoin() {
        // 3-replica drill (2026-07-03): the E_f cut must address the
        // record's live uuid — the canonical alias does not exist on a
        // survivor that itself hot-rejoined, and cutting by name livelocked
        // the rejoin (cut fails → unwind → demote to stale → re-chase →
        // retry → same failure, forever).
        let rpc = FakeRpc::new();
        staged_world_hr_survivor(&rpc);
        let mut record = stale_b_record();
        record.replicas[0].active_lvol_uuid = Some("uuid-a-live".to_string());
        let store = FakeStore::new(record);

        let out = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap();
        assert!(
            matches!(out, HotRejoinOutcome::Rejoined { .. }),
            "expected Rejoined, got {:?}",
            out
        );

        // Every E_f cut on the survivor addressed the live uuid, never the
        // (nonexistent) canonical alias.
        let cuts = rpc.calls_of("bdev_lvol_snapshot");
        let survivor_cuts: Vec<&Value> =
            cuts.iter().filter(|(n, _)| n == "node-a").map(|(_, p)| p).collect();
        assert!(!survivor_cuts.is_empty());
        assert!(
            survivor_cuts.iter().all(|p| p["lvol_name"] == json!("uuid-a-live")),
            "survivor cuts: {:?}",
            survivor_cuts
        );

        // End state: b admitted in_sync at the E_f epoch.
        let rec = store.record();
        let b = rec.get("uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::InSync);
        assert_eq!(b.last_epoch.as_deref(), Some(epoch_name(VOL, 3).as_str()));
    }

    #[tokio::test]
    async fn stranded_head_is_deleted_before_the_window() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        // A previous rejoin's promoted head, superseded by a chase (the
        // record's live lvol is uuid-b), still holds the head name — the
        // 7b-3 P1 trap that EEXISTed every later window.
        rpc.seed_lvol("node-b", "lvs_node-b", &format!("vol_{}_replica_1_hr", VOL), "uuid-stray");
        let store = FakeStore::new(stale_b_record());

        let out = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap();
        assert!(matches!(out, HotRejoinOutcome::Rejoined { .. }), "got {:?}", out);

        // The stray died BEFORE the window opened, and nothing with its
        // uuid survives (the head at that alias now is the fresh clone).
        let methods = rpc.methods_in_order();
        let idx = |m: &str| methods.iter().position(|x| x == m).unwrap_or(usize::MAX);
        assert!(idx("bdev_lvol_delete") < idx("bdev_raid_quiesce"), "stray deleted pre-window");
        let w = rpc.world.lock().unwrap();
        assert!(
            !w.bdevs.values().any(|b| b["uuid"].as_str() == Some("uuid-stray")),
            "stray head must be gone"
        );
    }

    #[tokio::test]
    async fn head_name_held_by_the_live_lvol_defers_to_catchup() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        // The previous rejoin's head IS still the record's live lvol (no
        // chase has superseded it): it holds the leg's only data — the
        // guard must refuse the window rather than delete it.
        rpc.seed_lvol(
            "node-b", "lvs_node-b", &format!("vol_{}_replica_1_hr", VOL), "uuid-head-live",
        );
        let mut record = stale_b_record();
        record
            .replicas
            .iter_mut()
            .find(|r| r.lvol_uuid == "uuid-b")
            .unwrap()
            .active_lvol_uuid = Some("uuid-head-live".to_string());
        let store = FakeStore::new(record);

        let out = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap();
        match out {
            HotRejoinOutcome::NotEligible(why) => {
                assert!(why.contains("held by the replica's live lvol"), "{}", why)
            }
            other => panic!("expected NotEligible, got {:?}", other),
        }
        // No window opened, no marker landed, the serving head untouched.
        assert!(!rpc.methods_in_order().contains(&"bdev_raid_quiesce".to_string()));
        assert!(rpc.has_bdev("node-b", &format!("lvs_node-b/vol_{}_replica_1_hr", VOL)));
        let rec = store.record.lock().unwrap();
        assert!(rec.replicas.iter().all(|r| r.hot_rejoin.is_none()));
    }

    #[tokio::test]
    async fn a_raid_holding_writes_for_an_unrecorded_loss_waits_for_the_confirm() {
        // Membership barrier: the node agent records and confirms first; a
        // window now would quiesce on the held writes.
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        for raid in rpc.world.lock().unwrap().raids.get_mut("consumer").unwrap().iter_mut() {
            raid["membership_barrier"] = json!({"hold_ms": 0, "seq": 1, "confirmed_seq": 0,
                "pending": true, "held": 1, "expired": 0, "failed": false, "settled": true,
                "lost": [{"slot": 0, "name": "x", "uuid": "x", "seq": 1, "confirmed": false}]});
        }
        let store = FakeStore::new(stale_b_record());

        let out = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap();
        match out {
            HotRejoinOutcome::NotEligible(why) => assert!(why.contains("membership barrier"), "{}", why),
            other => panic!("expected NotEligible, got {:?}", other),
        }
        assert!(!rpc.methods_in_order().contains(&"bdev_raid_quiesce".to_string()));
        assert!(store.record.lock().unwrap().replicas.iter().all(|r| r.hot_rejoin.is_none()));
    }

    // -- 7b-4 inline fenced-final-delta tests ---------------------------------

    fn src_head_name() -> String {
        format!("vol_{}_replica_0", VOL)
    }

    /// Give the source chain the cluster counts the estimator needs.
    fn seed_allocated(rpc: &FakeRpc, counts: &[(&str, u64)]) {
        let mut w = rpc.world.lock().unwrap();
        for (name, c) in counts {
            let alias = format!("lvs_node-a/{}", name);
            w.bdevs
                .get_mut(&("node-a".to_string(), alias))
                .expect("seeded bdev")["num_allocated_clusters"] = json!(c);
        }
    }

    #[test]
    fn replay_cluster_estimator_is_base_inclusive_and_bails_on_gaps() {
        let head = src_head_name();
        let lvols = vec![
            json!({ "name": epoch_name(VOL, 1), "num_allocated_clusters": 100 }),
            json!({ "name": epoch_name(VOL, 2), "num_allocated_clusters": 7 }),
            json!({ "name": head, "num_allocated_clusters": 3 }),
        ];
        // Base seq 2: epoch-2 (the base-inclusive replay re-copies it) plus
        // the head's un-snapshotted sliver; epoch-1 is already local.
        assert_eq!(sum_replay_clusters(&lvols, VOL, 2, &head), Some(10));
        // A counted element without a cluster count → not estimable.
        let missing = vec![
            json!({ "name": epoch_name(VOL, 2) }),
            json!({ "name": head, "num_allocated_clusters": 3 }),
        ];
        assert_eq!(sum_replay_clusters(&missing, VOL, 2, &head), None);
        // No head in the listing → not estimable (the sliver is unknown).
        let headless = vec![json!({ "name": epoch_name(VOL, 2), "num_allocated_clusters": 7 })];
        assert_eq!(sum_replay_clusters(&headless, VOL, 2, &head), None);
    }

    #[tokio::test]
    async fn inline_window_admits_the_leg_without_esnap_machinery() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        // Small, fully-estimable replay: epoch-2 (7 clusters) + head sliver
        // (3) at 1 MiB clusters = 10 MiB ≤ 64 MiB → inline path.
        seed_allocated(
            &rpc,
            &[(&epoch_name(VOL, 1), 100), (&epoch_name(VOL, 2), 7), (&src_head_name(), 3)],
        );
        let store = FakeStore::new(standby_b_record());

        let out = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg_inline())
            .await
            .unwrap();
        match out {
            HotRejoinOutcome::Rejoined { localized, .. } => assert!(localized),
            other => panic!("expected Rejoined, got {:?}", other),
        }

        // None of the esnap machinery ran: no head clone, no ns swap, no
        // E_f export namespace, no pad.
        let methods = rpc.methods_in_order();
        assert!(!methods.contains(&"bdev_lvol_clone_bdev".to_string()));
        assert!(!methods.contains(&"nvmf_subsystem_remove_ns".to_string()));
        assert!(!methods.contains(&"nvmf_subsystem_add_ns".to_string()));
        assert!(!rpc.has_bdev("node-b", &format!("lvs_node-b/vol_{}_replica_1_hr", VOL)));

        // The quiesced fenced delta, in dependency order.
        let idx = |m: &str| methods.iter().position(|x| x == m).unwrap_or(usize::MAX);
        assert!(idx("bdev_raid_quiesce") < idx("bdev_lvol_snapshot"), "quiesce before E_f cut");
        assert!(
            idx("bdev_lvol_snapshot") < idx("bdev_lvol_start_shallow_copy"),
            "cut before the fenced delta"
        );
        assert!(
            idx("bdev_lvol_start_shallow_copy") < idx("bdev_raid_add_base_bdev"),
            "delta before the add"
        );
        assert!(idx("bdev_raid_add_base_bdev") < idx("bdev_raid_unquiesce"), "add before release");

        // The member added is the pre-staged LEG bdev with --skip-rebuild.
        let adds = rpc.calls_of("bdev_raid_add_base_bdev");
        assert_eq!(adds.len(), 1);
        assert_eq!(adds[0].1["base_bdev"], json!(expected_remote_base_bdev(&sid(VOL), 1)));
        assert_eq!(adds[0].1["skip_rebuild"], json!(true));

        // The leg's local chain is aligned at E_f (epoch-3).
        let w = rpc.world.lock().unwrap();
        let leg = w
            .bdevs
            .get(&("node-b".to_string(), format!("lvs_node-b/vol_{}_replica_1", VOL)))
            .expect("leg lvol");
        assert_eq!(
            leg["driver_specific"]["lvol"]["base_snapshot"].as_str(),
            Some(epoch_name(VOL, 3).as_str())
        );

        // The copy source (node-a, not the consumer) is released after the
        // window: its controller detached, its host off the leg's export;
        // the consumer's controller kept. (The fake export does not model
        // the consumer's admission: only raw add_host calls move its host
        // list, here the source's re-admission.)
        let ctrl = adds[0].1["base_bdev"].as_str().unwrap().strip_suffix("n1").unwrap().to_string();
        assert!(!w.controllers.contains_key(&("node-a".to_string(), ctrl.clone())));
        assert!(w.controllers.contains_key(&("consumer".to_string(), ctrl)));
        let export = &w.subsystems[&("node-b".to_string(), replica_export_nqn(&sid(VOL), 1))];
        assert!(!export.hosts.contains(&flint_host_nqn("node-a")), "{:?}", export.hosts);
        drop(w);

        // Record: in_sync at E_f, marker cleared — no localization phase.
        let rec = store.record.lock().unwrap();
        let b = rec.replicas.iter().find(|r| r.lvol_uuid == "uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::InSync);
        assert!(b.hot_rejoin.is_none());
        assert_eq!(b.last_epoch.as_deref(), Some(epoch_name(VOL, 3).as_str()));
        drop(rec);
        assert_eq!(store.events(), vec!["HotRejoinSucceeded"]);
    }

    /// The consumer holds the only in-sync leg (a 2-replica volume served
    /// where its survivor lives), so the window's copy source is the
    /// consumer and the copy controller is the consumer's pre-connect: the
    /// member the add makes. The post-window release must leave that
    /// controller and the consumer's host on the leg's export (nightly
    /// 2026-12-10: the export refused the consumer 300 ms after the commit
    /// and the writer stalled).
    #[tokio::test]
    async fn inline_window_with_the_consumer_as_source_keeps_the_new_member_path() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        // Served on node-a instead: the survivor leg is a local base there.
        rpc.world.lock().unwrap().raids.remove("consumer");
        rpc.seed_raid("node-a", &format!("raid_{}", VOL), "online", &[("uuid-a", true), ("", false)]);
        seed_allocated(
            &rpc,
            &[(&epoch_name(VOL, 1), 100), (&epoch_name(VOL, 2), 7), (&src_head_name(), 3)],
        );
        let store = FakeStore::new(standby_b_record());

        let out = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "node-a", &cfg_inline())
            .await
            .unwrap();
        assert!(matches!(out, HotRejoinOutcome::Rejoined { localized: true, .. }), "{:?}", out);

        // The add made the consumer's pre-connect a member of its raid...
        let expected = expected_remote_base_bdev(&sid(VOL), 1);
        let adds = rpc.calls_of("bdev_raid_add_base_bdev");
        assert_eq!(adds.len(), 1);
        assert_eq!(adds[0].0, "node-a");
        assert_eq!(adds[0].1["base_bdev"], json!(expected));

        // ...and nothing took that member's path away afterwards.
        let ctrl = expected.strip_suffix("n1").unwrap().to_string();
        let w = rpc.world.lock().unwrap();
        assert!(
            w.controllers.contains_key(&("node-a".to_string(), ctrl)),
            "the new member's controller is kept"
        );
        let export = &w.subsystems[&("node-b".to_string(), replica_export_nqn(&sid(VOL), 1))];
        assert!(
            export.hosts.contains(&flint_host_nqn("node-a")),
            "the consumer stays admitted on the leg's export: {:?}",
            export.hosts
        );
        drop(w);
        assert_eq!(store.events(), vec!["HotRejoinSucceeded"]);
    }

    #[tokio::test]
    async fn inline_estimator_routes_large_deltas_to_the_esnap_window() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        // 100k clusters at 1 MiB ≈ 100 GiB — way past the inline ceiling.
        seed_allocated(
            &rpc,
            &[(&epoch_name(VOL, 1), 1), (&epoch_name(VOL, 2), 100_000), (&src_head_name(), 1)],
        );
        let store = FakeStore::new(standby_b_record());

        let out = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg_inline())
            .await
            .unwrap();
        assert!(matches!(out, HotRejoinOutcome::Rejoined { .. }), "got {:?}", out);
        // The esnap machinery ran.
        assert!(rpc.methods_in_order().contains(&"bdev_lvol_clone_bdev".to_string()));
    }

    #[tokio::test]
    async fn inline_abort_unwinds_clears_the_marker_and_reports() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        seed_allocated(
            &rpc,
            &[(&epoch_name(VOL, 1), 100), (&epoch_name(VOL, 2), 7), (&src_head_name(), 3)],
        );
        // The fenced delta dies mid-copy.
        rpc.fail("node-a", "bdev_lvol_start_shallow_copy", "copy blew up");
        let store = FakeStore::new(standby_b_record());

        let out = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg_inline())
            .await
            .unwrap();
        match out {
            HotRejoinOutcome::InlineAborted { reason } => {
                assert!(reason.contains("fenced final delta"), "{}", reason)
            }
            other => panic!("expected InlineAborted, got {:?}", other),
        }
        // Unwound: the unrecorded E_f reaped from the survivor, the quiesce
        // released, the marker cleared (leg stays stale for the chase), and
        // no add ever happened.
        assert!(!rpc.has_bdev("node-a", &format!("lvs_node-a/{}", epoch_name(VOL, 3))));
        assert!(rpc.methods_in_order().contains(&"bdev_raid_unquiesce".to_string()));
        assert!(rpc.calls_of("bdev_raid_add_base_bdev").is_empty());
        let rec = store.record.lock().unwrap();
        let b = rec.replicas.iter().find(|r| r.lvol_uuid == "uuid-b").unwrap();
        assert!(b.hot_rejoin.is_none());
        assert_eq!(b.sync_state, SyncState::Stale);
        drop(rec);
        assert_eq!(store.events(), vec!["HotRejoinUnwound"]);
        let ctrl = expected_remote_base_bdev(&sid(VOL), 1).strip_suffix("n1").unwrap().to_string();
        let w = rpc.world.lock().unwrap();
        assert!(!w.controllers.contains_key(&("consumer".into(), ctrl.clone())), "consumer pre-connect detached");
        assert!(w.controllers.contains_key(&("node-a".into(), ctrl)), "the copy source's attachment is the chase's");
    }

    #[tokio::test]
    async fn inline_crash_between_flip_and_promote_is_promoted_by_the_reconciler() {
        // Post-flip pre-promote crash state: marker set, no esnap head, the
        // leg aligned at E_f and serving in the raid. The resume arm must
        // promote WITHOUT running the esnap disposal tail (which would
        // delete the serving leg — the "pad" alias IS the leg here).
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        {
            // The leg chain aligned at E_f + in the raid + on the consumer.
            let mut w = rpc.world.lock().unwrap();
            let leg = w
                .bdevs
                .get_mut(&("node-b".to_string(), format!("lvs_node-b/vol_{}_replica_1", VOL)))
                .unwrap();
            leg["driver_specific"]["lvol"]["base_snapshot"] = json!(epoch_name(VOL, 3));
            let expected = expected_remote_base_bdev(&sid(VOL), 1);
            w.bdevs.insert(
                ("consumer".to_string(), expected.clone()),
                json!({ "name": expected, "uuid": "uuid-b" }),
            );
        }
        rpc.seed_raid(
            "consumer",
            &format!("raid_{}", VOL),
            "online",
            &[
                (&expected_remote_base_bdev(&sid(VOL), 0), true),
                (&expected_remote_base_bdev(&sid(VOL), 1), true),
            ],
        );
        let mut record = standby_b_record();
        record.mark_hot_rejoin_intent("uuid-b", &epoch_name(VOL, 3), NOW);
        record.mark_hot_rejoined(
            "uuid-b",
            &epoch_name(VOL, 3),
            &["uuid-a".to_string()],
            "uuid-b",
            NOW,
        );
        let rec = record.replicas.iter().find(|r| r.lvol_uuid == "uuid-b").cloned().unwrap();
        assert!(rec.hot_rejoin.is_some(), "fixture must model the crash window");
        let store = FakeStore::new(record.clone());

        resume_standby(
            &rpc,
            &store,
            &sid(VOL),
            &crate::identity::StagedHandle::user(&sid(VOL)),
            &record,
            &rec,
            &replicas2(),
            Some("consumer"),
            &catchup_cfg(),
        )
        .await
        .unwrap();

        // Promoted, marker cleared — and the serving leg is UNTOUCHED.
        let recs = store.record.lock().unwrap();
        let b = recs.replicas.iter().find(|r| r.lvol_uuid == "uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::InSync);
        assert!(b.hot_rejoin.is_none());
        drop(recs);
        assert!(rpc.has_bdev("node-b", &format!("lvs_node-b/vol_{}_replica_1", VOL)));
        let deletes = rpc.calls_of("bdev_lvol_delete");
        assert!(
            !deletes
                .iter()
                .any(|(_, p)| p["name"].as_str() == Some(&format!("lvs_node-b/vol_{}_replica_1", VOL))),
            "the disposal tail must never touch an inline leg: {:?}",
            deletes
        );
        assert_eq!(store.events(), vec!["HotRejoinLocalized"]);
    }

    #[tokio::test]
    async fn ef_collision_unwinds_without_adding() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        // The scheduler wins the race to epoch-3 on the survivor mid-window:
        // seed the name AFTER the pre-pick would have seen it clean — the
        // fake's snapshot handler refuses duplicates, so pre-seed it and
        // fail the pre-pick's step-over by seeding only after resolve.
        // Simplest deterministic injection: fail the snapshot RPC itself.
        rpc.fail(
            "node-a",
            "bdev_lvol_snapshot",
            "snapshot epoch-vol1-3 already exists",
        );
        let store = FakeStore::new(stale_b_record());

        let err = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("collision"), "unexpected: {}", err);

        // Never added, always released, marker cleared, state still stale.
        assert!(rpc.calls_of("bdev_raid_add_base_bdev").is_empty());
        assert!(!rpc.calls_of("bdev_raid_unquiesce").is_empty());
        let rec = store.record();
        let b = rec.get("uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::Stale);
        assert!(b.hot_rejoin.is_none());
        assert_eq!(store.events(), vec!["HotRejoinUnwound"]);
    }

    /// SPDK registers the E_f bdev on the rejoin node before its lvol
    /// examine is done, and the examine holds it open for write: a clone
    /// taken then comes out degraded. The window waits for the examine.
    #[tokio::test]
    async fn the_esnap_clone_waits_for_the_ef_examine() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        rpc.world.lock().unwrap().examine_holds_new_bdevs = true;
        let store = FakeStore::new(stale_b_record());

        let out = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap();
        assert!(matches!(out, HotRejoinOutcome::Rejoined { .. }), "got {:?}", out);

        let calls = rpc.calls.lock().unwrap().clone();
        let pos = |m: &str| calls.iter().position(|(_, x, _)| x == m).unwrap_or(usize::MAX);
        let wait = pos("bdev_wait_for_examine");
        assert!(wait < pos("bdev_lvol_clone_bdev"), "examine wait before the clone");
        assert_eq!(calls[wait].0, "node-b", "the wait runs where the clone is taken");
        assert!(rpc.world.lock().unwrap().degraded.is_empty());
    }

    /// A clone that comes out degraded anyway (the examine wait is not the
    /// only open-for-write) answers success with no bdev. The window must
    /// abort BEFORE the ns swap takes the pad's namespace away.
    #[tokio::test]
    async fn a_degraded_clone_never_swaps_the_namespace() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        rpc.world.lock().unwrap().degrade_every_clone = true;
        let store = FakeStore::new(stale_b_record());

        let err = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("degraded clone"), "unexpected: {}", err);

        let nqn = replica_export_nqn(&sid(VOL), 1);
        assert!(
            rpc.calls_of("nvmf_subsystem_remove_ns")
                .iter()
                .all(|(n, p)| !(n == "node-b" && p["nqn"].as_str() == Some(nqn.as_str()))),
            "the replica export's namespace was never touched"
        );
        assert!(rpc.calls_of("bdev_raid_add_base_bdev").is_empty());
        assert!(!rpc.calls_of("bdev_raid_unquiesce").is_empty());
        {
            let w = rpc.world.lock().unwrap();
            assert!(w.degraded.is_empty(), "the degraded head was deleted");
            let sub = w.subsystems.get(&("node-b".into(), nqn.clone())).expect("replica export kept");
            assert_eq!(sub.namespaces.len(), 1);
            assert!(sub.namespaces[0].1.contains("vol_vol1_replica_1"), "pad ns kept");
        }
        let b = store.record();
        assert_eq!(b.get("uuid-b").unwrap().sync_state, SyncState::Stale);
        assert!(b.get("uuid-b").unwrap().hot_rejoin.is_none());
    }

    /// A scheduler cut that passed its hot-rejoin check just before the
    /// rejoin's claim is still cutting when the rejoin picks E_f. The pick
    /// waits for it and steps over its epoch, instead of taking the same
    /// seq and meeting EEXIST in the window.
    #[tokio::test]
    async fn the_ef_pick_waits_out_a_scheduler_cut_in_flight() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        let store = FakeStore::new(stale_b_record());

        let gate = crate::epoch_scheduler::cut_gate(VOL);
        let cut = gate.lock().await; // the scheduler, mid-cycle
        let (reps, c) = (replicas2(), cfg());
        let flow = hot_rejoin_volume(&rpc, &store, VOL, &reps, "consumer", &c);
        tokio::pin!(flow);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut flow).await.is_err(),
            "the E_f pick waits for the cut in flight"
        );
        // The scheduler's epoch-3 lands on the survivor; then it lets go.
        rpc.seed_lvol("node-a", "lvs_node-a", &epoch_name(VOL, 3), "uuid-sched3");
        drop(cut);

        let out = flow.await.unwrap();
        assert!(matches!(out, HotRejoinOutcome::Rejoined { .. }), "got {:?}", out);
        let cuts: Vec<String> = rpc
            .calls_of("bdev_lvol_snapshot")
            .iter()
            .filter_map(|(_, p)| p["snapshot_name"].as_str().map(String::from))
            .collect();
        assert!(!cuts.contains(&epoch_name(VOL, 3)), "never re-cut the scheduler's seq: {:?}", cuts);
        assert!(cuts.contains(&epoch_name(VOL, 4)), "E_f stepped over it: {:?}", cuts);
    }

    #[tokio::test]
    async fn add_failure_unwinds_ladder() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        rpc.fail("consumer", "bdev_raid_add_base_bdev", "Code=-1 add refused");
        let store = FakeStore::new(stale_b_record());

        let err = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("skip_rebuild add"), "unexpected: {}", err);

        // Head deleted, E_f snapshots reaped, pad namespace restored,
        // released.
        assert!(!rpc.has_bdev("node-b", &format!("lvs_node-b/vol_{}_replica_1_hr", VOL)));
        assert!(!rpc.has_bdev("node-a", &format!("lvs_node-a/{}", epoch_name(VOL, 3))));
        let w = rpc.world.lock().unwrap();
        let sub = w
            .subsystems
            .get(&("node-b".into(), replica_export_nqn(&sid(VOL), 1)))
            .expect("replica export kept");
        assert_eq!(sub.namespaces.len(), 1);
        assert!(sub.namespaces[0].1.contains("vol_vol1_replica_1"), "pad ns restored");
        drop(w);
        assert!(!rpc.calls_of("bdev_raid_unquiesce").is_empty());
        let b = store.record();
        assert_eq!(b.get("uuid-b").unwrap().sync_state, SyncState::Stale);
        assert!(b.get("uuid-b").unwrap().hot_rejoin.is_none());
        // The consumer's pre-connect backs no slot: detached, not left for
        // catch-up's F48 sever.
        let expected = expected_remote_base_bdev(&sid(VOL), 1);
        let ctrl = expected.strip_suffix("n1").unwrap().to_string();
        assert!(
            rpc.calls_of("bdev_nvme_attach_controller")
                .iter()
                .any(|(n, p)| n == "consumer" && p["name"] == ctrl.as_str()),
            "prestage attached the consumer pre-connect"
        );
        assert!(
            !rpc.world.lock().unwrap().controllers.contains_key(&("consumer".into(), ctrl)),
            "the unwind detached it"
        );
    }

    /// 2.14 on gate166 (12-09): pg moved while its third leg was cut off, so
    /// NodeStage built the raid from the two legs it reached. SPDK has no
    /// slot for the third: every attempt quiesced the live raid, cut E_f,
    /// and failed W7 with -EINVAL "no empty slot", demoting the standby
    /// each time. Not eligible, before anything moves.
    #[tokio::test]
    async fn a_raid_without_an_empty_slot_is_not_eligible_before_anything_moves() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        rpc.world.lock().unwrap().raids.clear();
        rpc.seed_raid(
            "consumer",
            &format!("raid_{}", VOL),
            "online",
            &[(&expected_remote_base_bdev(&sid(VOL), 0), true)],
        );
        let store = FakeStore::new(standby_b_record());
        let before = store.record();

        let out = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap();
        assert!(
            matches!(&out, HotRejoinOutcome::NotEligible(r) if r.contains("no empty slot")),
            "{:?}",
            out
        );
        for m in [
            "bdev_raid_quiesce",
            "bdev_lvol_snapshot",
            "bdev_nvme_attach_controller",
            "nvmf_create_subsystem",
            "bdev_raid_add_base_bdev",
        ] {
            assert!(rpc.calls_of(m).is_empty(), "{m} called");
        }
        let after = store.record();
        assert_eq!(after.get("uuid-b").unwrap().sync_state, SyncState::Standby);
        assert!(after.get("uuid-b").unwrap().hot_rejoin.is_none());
        assert_eq!(
            serde_json::to_value(&after).unwrap(),
            serde_json::to_value(&before).unwrap(),
            "the record is untouched"
        );
        assert!(store.events().is_empty(), "{:?}", store.events());
    }

    /// The double is SPDK's: without the check above, the same world reaches
    /// W7 and the add is refused for want of a slot.
    #[tokio::test]
    async fn the_double_refuses_an_add_without_an_empty_slot() {
        let rpc = FakeRpc::new();
        rpc.seed_raid("consumer", "raid_x", "online", &[("base-a", true)]);
        let add = json!({ "method": "bdev_raid_add_base_bdev",
                          "params": { "raid_bdev": "raid_x", "base_bdev": "base-b" } });
        let err = rpc.spdk_rpc("consumer", &add).await.unwrap_err();
        assert!(err.to_string().contains("Code=-22"), "{err}");
        rpc.seed_raid("consumer", "raid_y", "online", &[("base-a", true), ("", false)]);
        let add = json!({ "method": "bdev_raid_add_base_bdev",
                          "params": { "raid_bdev": "raid_y", "base_bdev": "base-b" } });
        rpc.spdk_rpc("consumer", &add).await.unwrap();
        let w = rpc.world.lock().unwrap();
        let y = w.raids["consumer"].iter().find(|r| r["name"] == "raid_y").unwrap();
        assert_eq!(y["base_bdevs_list"][1]["name"], "base-b", "the empty slot is filled in place");
        assert_eq!(y["base_bdevs_list"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn an_empty_slot_is_a_null_name_and_a_null_uuid() {
        let raid = |slots: Value| json!({ "base_bdevs_list": slots });
        let zero = "00000000-0000-0000-0000-000000000000";
        assert!(raid_has_empty_slot(&raid(json!([
            { "name": "a", "uuid": "11111111-2222-3333-4444-555555555555", "is_configured": true },
            { "name": Value::Null, "uuid": zero, "is_configured": false }
        ]))));
        // The double's shape for a removed member (uuid null).
        assert!(raid_has_empty_slot(&raid(json!([{ "name": Value::Null, "uuid": Value::Null }]))));
        // Every slot named: no room.
        assert!(!raid_has_empty_slot(&raid(json!([
            { "name": "a", "uuid": "11111111-2222-3333-4444-555555555555", "is_configured": true },
            { "name": "b", "uuid": "66666666-2222-3333-4444-555555555555", "is_configured": true }
        ]))));
        // A named slot not configured (a member being removed, or one a
        // CONFIGURING raid waits for) is not empty: SPDK's search skips it.
        assert!(!raid_has_empty_slot(&raid(json!([
            { "name": "b", "uuid": zero, "is_configured": false }
        ]))));
        // A nameless slot that keeps its uuid (CONFIGURING keeps it for its
        // member) is not empty either.
        assert!(!raid_has_empty_slot(&raid(json!([
            { "name": Value::Null, "uuid": "66666666-2222-3333-4444-555555555555", "is_configured": false }
        ]))));
        assert!(!raid_has_empty_slot(&json!({})));
    }

    /// An add that landed despite its error leaves the base NAMED in the
    /// raid: the unwind must not pull the controller from under it.
    #[tokio::test]
    async fn the_unwind_keeps_a_consumer_controller_a_raid_names() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        rpc.world.lock().unwrap().raids.clear();
        let expected = expected_remote_base_bdev(&sid(VOL), 1);
        rpc.seed_raid(
            "consumer",
            &format!("raid_{}", VOL),
            "online",
            &[(&expected_remote_base_bdev(&sid(VOL), 0), true), ("", false), (&expected, false)],
        );
        rpc.fail("consumer", "bdev_raid_add_base_bdev", "Code=-110 timed out");
        let store = FakeStore::new(stale_b_record());

        hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap_err();
        // Prestage attached it; a detach after that would have removed it.
        let ctrl = expected.strip_suffix("n1").unwrap().to_string();
        assert!(rpc.world.lock().unwrap().controllers.contains_key(&("consumer".into(), ctrl)));
    }

    #[tokio::test]
    async fn renew_failure_never_adds() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        // First quiesce passes, the renew fails (lease lost mid-window).
        rpc.fail_seq
            .lock()
            .unwrap()
            .insert(
                ("consumer".into(), "bdev_raid_quiesce".into()),
                vec![None, Some("lease expired".into())],
            );
        let store = FakeStore::new(stale_b_record());

        let err = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("never add"), "unexpected: {}", err);
        assert!(rpc.calls_of("bdev_raid_add_base_bdev").is_empty());
    }

    #[tokio::test]
    async fn add_ebusy_retries_then_succeeds() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        rpc.fail_then_ok("consumer", "bdev_raid_add_base_bdev", "Code=-16 EBUSY release in flight");
        let store = FakeStore::new(stale_b_record());

        let out = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap();
        assert!(matches!(out, HotRejoinOutcome::Rejoined { .. }));
        assert_eq!(rpc.calls_of("bdev_raid_add_base_bdev").len(), 2);
    }

    // -- Lease identity: the renew-vs-acquire hole -----------------------------
    //
    // Before lease ids, the fake (like the target) answered `true` to every
    // quiesce, so a lease that lapsed mid-window was silently re-acquired by
    // the "renew" and the add passed the held-lease check against a base
    // that had missed writes. These pin the closed hole at the RPC seam.

    #[tokio::test]
    async fn lease_id_threads_through_the_window() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        let store = FakeStore::new(stale_b_record());

        let out = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap();
        assert!(matches!(out, HotRejoinOutcome::Rejoined { .. }), "got {:?}", out);

        let q = rpc.calls_of("bdev_raid_quiesce");
        assert_eq!(q.len(), 2);
        assert!(q[0].1.get("lease_id").is_none(), "the acquire names no lease");
        let id = q[1].1["lease_id"].as_u64().expect("the renew names the acquired lease");
        assert_eq!(id, 1);
        let adds = rpc.calls_of("bdev_raid_add_base_bdev");
        assert_eq!(adds[0].1["lease_id"].as_u64(), Some(id), "the add rides that lease");
        let rel = rpc.calls_of("bdev_raid_unquiesce");
        assert_eq!(rel[0].1["lease_id"].as_u64(), Some(id), "the release names it");
        assert!(rpc.world.lock().unwrap().lease.is_none(), "released");
    }

    #[tokio::test]
    async fn lapsed_lease_is_refused_by_the_renew_never_reacquired() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        // The lease expires and auto-releases between the acquire and the
        // renew (guest writes resumed in between).
        rpc.world.lock().unwrap().lapse_lease_after_acquire = true;
        let store = FakeStore::new(stale_b_record());

        let err = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("never add"), "unexpected: {}", err);
        assert!(err.to_string().contains("lapsed"), "unexpected: {}", err);
        assert!(rpc.calls_of("bdev_raid_add_base_bdev").is_empty(), "no add on a lapsed lease");
        // The old protocol would have armed a fresh lease right here.
        assert!(rpc.world.lock().unwrap().lease.is_none());
        let rec = store.record();
        let b = rec.get("uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::Stale);
        assert!(b.hot_rejoin.is_none());
        assert_eq!(store.events(), vec!["HotRejoinUnwound"]);
    }

    #[tokio::test]
    async fn successor_lease_is_refused_and_left_alone() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        // Ours lapsed and another actor armed lease 2 before the renew.
        rpc.world.lock().unwrap().foreign_lease_after_acquire = true;
        let store = FakeStore::new(stale_b_record());

        let err = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("never add"), "unexpected: {}", err);
        assert!(rpc.calls_of("bdev_raid_add_base_bdev").is_empty());
        // The unwind's named release did not take down the other actor's lease.
        let w = rpc.world.lock().unwrap();
        assert_eq!(w.lease.as_ref().map(|(_, id)| *id), Some(2));
    }

    #[tokio::test]
    async fn legacy_target_without_lease_ids_runs_the_old_protocol() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        rpc.world.lock().unwrap().legacy_lease_bool = true;
        let store = FakeStore::new(stale_b_record());

        let out = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap();
        assert!(matches!(out, HotRejoinOutcome::Rejoined { .. }), "got {:?}", out);
        for method in ["bdev_raid_quiesce", "bdev_raid_add_base_bdev", "bdev_raid_unquiesce"] {
            for (_, p) in rpc.calls_of(method) {
                assert!(
                    p.get("lease_id").is_none(),
                    "{} carried a lease_id the target never issued",
                    method
                );
            }
        }
    }

    #[tokio::test]
    async fn inline_window_threads_the_lease_id_and_refuses_a_lapse() {
        // Happy path: the inline window names its lease on renew, add and
        // release, exactly like the esnap window.
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        seed_allocated(
            &rpc,
            &[(&epoch_name(VOL, 1), 100), (&epoch_name(VOL, 2), 7), (&src_head_name(), 3)],
        );
        let store = FakeStore::new(standby_b_record());
        let out = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg_inline())
            .await
            .unwrap();
        assert!(matches!(out, HotRejoinOutcome::Rejoined { .. }), "got {:?}", out);
        assert!(
            !rpc.methods_in_order().contains(&"bdev_lvol_clone_bdev".to_string()),
            "inline path taken"
        );
        let q = rpc.calls_of("bdev_raid_quiesce");
        assert_eq!(q.len(), 2);
        assert_eq!(q[1].1["lease_id"].as_u64(), Some(1));
        assert_eq!(rpc.calls_of("bdev_raid_add_base_bdev")[0].1["lease_id"].as_u64(), Some(1));
        assert_eq!(rpc.calls_of("bdev_raid_unquiesce")[0].1["lease_id"].as_u64(), Some(1));

        // The fenced delta outlived the lease: the renew refuses, no add,
        // and the inline path reports the abort as an outcome.
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        seed_allocated(
            &rpc,
            &[(&epoch_name(VOL, 1), 100), (&epoch_name(VOL, 2), 7), (&src_head_name(), 3)],
        );
        rpc.world.lock().unwrap().lapse_lease_after_acquire = true;
        let store = FakeStore::new(standby_b_record());
        let out = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg_inline())
            .await
            .unwrap();
        match out {
            HotRejoinOutcome::InlineAborted { reason } => {
                assert!(reason.contains("never add"), "unexpected: {}", reason);
                assert!(reason.contains("lapsed"), "unexpected: {}", reason);
            }
            other => panic!("expected InlineAborted, got {:?}", other),
        }
        assert!(rpc.calls_of("bdev_raid_add_base_bdev").is_empty(), "no add on a lapsed lease");
        assert!(rpc.world.lock().unwrap().lease.is_none(), "nothing re-acquired");
    }

    #[tokio::test]
    async fn unquiesce_enoent_is_commit() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        rpc.fail(
            "consumer",
            "bdev_raid_unquiesce",
            "Code=-2 no quiesce lease held on raid bdev raid_vol1",
        );
        let store = FakeStore::new(stale_b_record());

        let out = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap();
        assert!(matches!(out, HotRejoinOutcome::Rejoined { .. }));
        assert!(store.ops().iter().any(|o| o.starts_with("hr_flip:")));
    }

    // -- Reconciler tests ------------------------------------------------------

    #[tokio::test]
    async fn reconcile_adopts_committed_window() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        // Reality: the head exists AND its leg is configured in the raid
        // (the add committed), but the record still says stale + marker
        // (flip lost to a crash).
        rpc.seed_lvol("node-b", "lvs_node-b", &format!("vol_{}_replica_1_hr", VOL), "uuid-head");
        {
            let mut w = rpc.world.lock().unwrap();
            let raids = w.raids.get_mut("consumer").unwrap();
            raids[0]["base_bdevs_list"]
                .as_array_mut()
                .unwrap()
                .push(json!({ "name": expected_remote_base_bdev(&sid(VOL), 1), "is_configured": true }));
            w.bdevs.insert(
                ("consumer".into(), expected_remote_base_bdev(&sid(VOL), 1)),
                json!({ "name": expected_remote_base_bdev(&sid(VOL), 1), "uuid": "uuid-head" }),
            );
        }
        let mut record = stale_b_record();
        record.mark_hot_rejoin_intent("uuid-b", &epoch_name(VOL, 3), "t");
        let store = FakeStore::new(record.clone());

        reconcile_marked(
            &rpc, &store, VOL, &record, &replicas2(), Some("consumer"), &catchup_cfg(),
        )
        .await;

        let rec = store.record();
        let b = rec.get("uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::Standby);
        assert_eq!(b.hot_rejoin.as_deref(), Some(epoch_name(VOL, 3).as_str()));
        assert_eq!(b.active_lvol_uuid.as_deref(), Some("uuid-head"));
        assert!(rec.epochs.iter().any(|e| e.name == epoch_name(VOL, 3)));
        assert_eq!(store.events(), vec!["HotRejoinAdopted"]);
    }

    #[tokio::test]
    async fn reconcile_scrubs_uncommitted_window() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        // Strandings: head clone, E_f export subsystem, unrecorded E_f cut.
        rpc.seed_lvol("node-b", "lvs_node-b", &format!("vol_{}_replica_1_hr", VOL), "uuid-head");
        rpc.seed_lvol("node-a", "lvs_node-a", &epoch_name(VOL, 3), "uuid-ef");
        {
            let mut w = rpc.world.lock().unwrap();
            w.subsystems
                .entry(("node-a".into(), ef_export_nqn(&sid(VOL))))
                .or_default();
        }
        let mut record = stale_b_record();
        record.mark_hot_rejoin_intent("uuid-b", &epoch_name(VOL, 3), "t");
        let store = FakeStore::new(record.clone());

        reconcile_marked(
            &rpc, &store, VOL, &record, &replicas2(), Some("consumer"), &catchup_cfg(),
        )
        .await;

        assert!(!rpc.has_bdev("node-b", &format!("lvs_node-b/vol_{}_replica_1_hr", VOL)));
        assert!(!rpc.has_bdev("node-a", &format!("lvs_node-a/{}", epoch_name(VOL, 3))));
        assert!(!rpc
            .world
            .lock()
            .unwrap()
            .subsystems
            .contains_key(&("node-a".into(), ef_export_nqn(&sid(VOL)))));
        let rec = store.record();
        let b = rec.get("uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::Stale);
        assert!(b.hot_rejoin.is_none());
        assert_eq!(store.events(), vec!["HotRejoinScrubbed"]);
    }

    /// F50: a marker inside the reconcile grace may belong to a LIVE
    /// window in another controller process — the reconciler must not
    /// touch ANYTHING: no scrub, no defensive unquiesce, no marker
    /// clear, no events. (On runai the scrub deleted a mid-flight
    /// window's E_f subsystem 200ms after its prestage — the -32602
    /// livelock.) Once the marker ages past the grace, the same state
    /// scrubs normally.
    #[tokio::test]
    async fn reconcile_leaves_a_young_marker_alone_until_the_grace_lapses() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        rpc.seed_lvol("node-b", "lvs_node-b", &format!("vol_{}_replica_1_hr", VOL), "uuid-head");
        rpc.seed_lvol("node-a", "lvs_node-a", &epoch_name(VOL, 3), "uuid-ef");
        {
            let mut w = rpc.world.lock().unwrap();
            w.subsystems
                .entry(("node-a".into(), ef_export_nqn(&sid(VOL))))
                .or_default();
        }
        let mut record = stale_b_record();
        // A REAL just-now timestamp — the exact shape a live window's
        // intent write produces.
        record.mark_hot_rejoin_intent(
            "uuid-b",
            &epoch_name(VOL, 3),
            &crate::replica_sync::now_rfc3339(),
        );
        let store = FakeStore::new(record.clone());

        reconcile_marked(
            &rpc, &store, VOL, &record, &replicas2(), Some("consumer"), &catchup_cfg(),
        )
        .await;

        // Untouched, in every observable dimension.
        assert!(
            rpc.has_bdev("node-b", &format!("lvs_node-b/vol_{}_replica_1_hr", VOL)),
            "head must survive"
        );
        assert!(
            rpc.has_bdev("node-a", &format!("lvs_node-a/{}", epoch_name(VOL, 3))),
            "E_f snapshot must survive"
        );
        assert!(
            rpc.world
                .lock()
                .unwrap()
                .subsystems
                .contains_key(&("node-a".into(), ef_export_nqn(&sid(VOL)))),
            "E_f export must survive — deleting it is the F50 kill shot"
        );
        assert!(
            rpc.calls_of("bdev_raid_unquiesce").is_empty(),
            "no defensive unquiesce against a possibly-live window"
        );
        let rec = store.record();
        assert!(rec.get("uuid-b").unwrap().hot_rejoin.is_some(), "marker retained");
        assert!(store.events().is_empty(), "no events for a skip");

        // Age the marker past the grace: now it scrubs as before.
        let mut old = store.record();
        if let Some(b) = old.replicas.iter_mut().find(|r| r.lvol_uuid == "uuid-b") {
            b.hot_rejoin_at = Some("2026-07-27T00:00:00Z".into());
        }
        let store2 = FakeStore::new(old.clone());
        reconcile_marked(
            &rpc, &store2, VOL, &old, &replicas2(), Some("consumer"), &catchup_cfg(),
        )
        .await;
        assert!(!rpc
            .world
            .lock()
            .unwrap()
            .subsystems
            .contains_key(&("node-a".into(), ef_export_nqn(&sid(VOL)))));
        assert_eq!(store2.events(), vec!["HotRejoinScrubbed"]);
    }

    #[tokio::test]
    async fn reconcile_releases_the_orphaned_quiesce_before_any_decode_work() {
        // A window that died inside its quiesced span: the scrub arm must
        // unquiesce the consumer raid FIRST — every ms of decode work is
        // guest write stall — and still scrub normally afterwards.
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        rpc.seed_lvol("node-b", "lvs_node-b", &format!("vol_{}_replica_1_hr", VOL), "uuid-head");
        let mut record = stale_b_record();
        record.mark_hot_rejoin_intent("uuid-b", &epoch_name(VOL, 3), "t");
        let store = FakeStore::new(record.clone());

        reconcile_marked(
            &rpc, &store, VOL, &record, &replicas2(), Some("consumer"), &catchup_cfg(),
        )
        .await;

        let calls = rpc.calls.lock().unwrap();
        let unq = calls
            .iter()
            .position(|(node, m, _)| node == "consumer" && m == "bdev_raid_unquiesce")
            .expect("the reconcile must attempt the defensive unquiesce");
        assert_eq!(unq, 0, "defensive unquiesce must be the first RPC of the decode");
        drop(calls);
        assert_eq!(store.events(), vec!["HotRejoinScrubbed"]);
    }

    #[tokio::test]
    async fn reconcile_tolerates_no_lease_on_the_defensive_unquiesce() {
        // The common case: the crash landed outside the quiesced span (or
        // the lease already expired) — the unquiesce returns -ENOENT and
        // the adopt arm must proceed untroubled.
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        rpc.fail(
            "consumer",
            "bdev_raid_unquiesce",
            "SPDK RPC error: Code=-2 Msg=no quiesce lease held on raid bdev",
        );
        rpc.seed_lvol("node-b", "lvs_node-b", &format!("vol_{}_replica_1_hr", VOL), "uuid-head");
        {
            let mut w = rpc.world.lock().unwrap();
            let raids = w.raids.get_mut("consumer").unwrap();
            raids[0]["base_bdevs_list"]
                .as_array_mut()
                .unwrap()
                .push(json!({ "name": expected_remote_base_bdev(&sid(VOL), 1), "is_configured": true }));
            w.bdevs.insert(
                ("consumer".into(), expected_remote_base_bdev(&sid(VOL), 1)),
                json!({ "name": expected_remote_base_bdev(&sid(VOL), 1), "uuid": "uuid-head" }),
            );
        }
        let mut record = stale_b_record();
        record.mark_hot_rejoin_intent("uuid-b", &epoch_name(VOL, 3), "t");
        let store = FakeStore::new(record.clone());

        reconcile_marked(
            &rpc, &store, VOL, &record, &replicas2(), Some("consumer"), &catchup_cfg(),
        )
        .await;

        let rec = store.record();
        let b = rec.get("uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::Standby, "adopt must proceed past the -ENOENT");
        assert_eq!(store.events(), vec!["HotRejoinAdopted"]);
    }

    #[tokio::test]
    async fn reconcile_localizes_marked_standby() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        // Post-flip world: E_f cut on the survivor, head esnap-cloned and
        // serving as the configured leg.
        rpc.seed_lvol("node-a", "lvs_node-a", &epoch_name(VOL, 3), "uuid-ef");
        rpc.seed_lvol_with_parent(
            "node-b", "lvs_node-b", &format!("vol_{}_replica_1_hr", VOL), "uuid-head", None,
        );
        {
            let mut w = rpc.world.lock().unwrap();
            // Head chain on survivor now reaches E_f: head → ef → ep2 → ep1.
            let ef_alias = format!("lvs_node-a/{}", epoch_name(VOL, 3));
            let ef = w.bdevs.get_mut(&("node-a".into(), ef_alias)).unwrap();
            ef["driver_specific"]["lvol"]["base_snapshot"] = json!(epoch_name(VOL, 2));
            let head_alias = format!("lvs_node-a/vol_{}_replica_0", VOL);
            let head = w.bdevs.get_mut(&("node-a".into(), head_alias)).unwrap();
            head["driver_specific"]["lvol"]["base_snapshot"] = json!(epoch_name(VOL, 3));
            let raids = w.raids.get_mut("consumer").unwrap();
            raids[0]["base_bdevs_list"]
                .as_array_mut()
                .unwrap()
                .push(json!({ "name": expected_remote_base_bdev(&sid(VOL), 1), "is_configured": true }));
            w.bdevs.insert(
                ("consumer".into(), expected_remote_base_bdev(&sid(VOL), 1)),
                json!({ "name": expected_remote_base_bdev(&sid(VOL), 1), "uuid": "uuid-head" }),
            );
        }
        let mut record = stale_b_record();
        record.mark_hot_rejoin_intent("uuid-b", &epoch_name(VOL, 3), "t");
        record.mark_hot_rejoined(
            "uuid-b",
            &epoch_name(VOL, 3),
            &["uuid-a".into()],
            "uuid-head",
            NOW,
        );
        let store = FakeStore::new(record.clone());

        reconcile_marked(
            &rpc, &store, VOL, &record, &replicas2(), Some("consumer"), &catchup_cfg(),
        )
        .await;

        let rec = store.record();
        let b = rec.get("uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::InSync);
        assert!(b.hot_rejoin.is_none());
        // Pad disposed; head re-rooted onto the local E_f.
        assert!(!rpc.has_bdev("node-b", &format!("lvs_node-b/vol_{}_replica_1", VOL)));
        let w = rpc.world.lock().unwrap();
        let head = w
            .bdevs
            .get(&("node-b".into(), format!("lvs_node-b/vol_{}_replica_1_hr", VOL)))
            .unwrap();
        assert_eq!(
            head["driver_specific"]["lvol"]["base_snapshot"].as_str(),
            Some(epoch_name(VOL, 3).as_str())
        );
        drop(w);
        assert_eq!(store.events(), vec!["HotRejoinLocalized"]);
    }

    #[tokio::test]
    async fn localize_short_circuits_after_set_parent_crash() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        // Crash landed after set_parent: head already rooted at local E_f,
        // pad already gone. Only cleanup + the record write remain.
        {
            let mut w = rpc.world.lock().unwrap();
            w.bdevs
                .remove(&("node-b".into(), format!("lvs_node-b/vol_{}_replica_1", VOL)));
        }
        rpc.seed_lvol_with_parent(
            "node-b",
            "lvs_node-b",
            &format!("vol_{}_replica_1_hr", VOL),
            "uuid-head",
            Some(&epoch_name(VOL, 3)),
        );
        {
            let mut w = rpc.world.lock().unwrap();
            let raids = w.raids.get_mut("consumer").unwrap();
            raids[0]["base_bdevs_list"]
                .as_array_mut()
                .unwrap()
                .push(json!({ "name": expected_remote_base_bdev(&sid(VOL), 1), "is_configured": true }));
            w.bdevs.insert(
                ("consumer".into(), expected_remote_base_bdev(&sid(VOL), 1)),
                json!({ "name": expected_remote_base_bdev(&sid(VOL), 1), "uuid": "uuid-head" }),
            );
        }
        let mut record = stale_b_record();
        record.mark_hot_rejoin_intent("uuid-b", &epoch_name(VOL, 3), "t");
        record.mark_hot_rejoined("uuid-b", &epoch_name(VOL, 3), &["uuid-a".into()], "uuid-head", NOW);
        let store = FakeStore::new(record.clone());

        reconcile_marked(
            &rpc, &store, VOL, &record, &replicas2(), Some("consumer"), &catchup_cfg(),
        )
        .await;

        // No copy ran; the record still converged to in_sync.
        assert!(rpc.calls_of("bdev_lvol_start_shallow_copy").is_empty());
        assert_eq!(store.record().get("uuid-b").unwrap().sync_state, SyncState::InSync);
    }

    #[tokio::test]
    async fn reconcile_promotes_localized_but_legless() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        // Localized head (parent = E_f), but no leg (restage excluded it).
        rpc.seed_lvol_with_parent(
            "node-b",
            "lvs_node-b",
            &format!("vol_{}_replica_1_hr", VOL),
            "uuid-head",
            Some(&epoch_name(VOL, 3)),
        );
        let mut record = stale_b_record();
        record.mark_hot_rejoin_intent("uuid-b", &epoch_name(VOL, 3), "t");
        record.mark_hot_rejoined("uuid-b", &epoch_name(VOL, 3), &["uuid-a".into()], "uuid-head", NOW);
        let store = FakeStore::new(record.clone());

        reconcile_marked(
            &rpc, &store, VOL, &record, &replicas2(), Some("consumer"), &catchup_cfg(),
        )
        .await;

        let rec = store.record();
        let b = rec.get("uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::Standby, "stays a plain standby");
        assert!(b.hot_rejoin.is_none(), "claim released");
        assert!(
            rpc.has_bdev("node-b", &format!("lvs_node-b/vol_{}_replica_1_hr", VOL)),
            "localized head kept"
        );
    }

    // -- Reconcile backfill coverage (3-replica worlds) -----------------------

    fn replica_at(node: &str, uuid: &str, idx: usize) -> ReplicaInfo {
        ReplicaInfo {
            node_name: node.to_string(),
            node_uid: format!("uid-{}", node),
            disk_pci_address: "0000:00:04.0".to_string(),
            lvol_uuid: uuid.to_string(),
            lvol_name: format!("vol_{}_replica_{}", VOL, idx),
            lvs_name: format!("lvs_{}", node),
            nqn: None,
            target_ip: None,
            target_port: None,
            health: "online".to_string(),
        }
    }

    fn replicas3() -> Vec<ReplicaInfo> {
        vec![
            replica_at("node-a", "uuid-a", 0),
            replica_at("node-b", "uuid-b", 1),
            replica_at("node-c", "uuid-c", 2),
        ]
    }

    /// A committed-but-unlocalized window for replica b (E_f = epoch 3),
    /// leg live in the consumer raid, esnap head still on its external
    /// parent. `src_a_chain`/`src_c_chain` are each source's lineage,
    /// oldest FIRST; the head's parent is the last (newest) element.
    fn marked_world3(rpc: &FakeRpc, src_a_chain: &[&str], src_c_chain: &[&str]) -> VolumeSyncRecord {
        for (node, idx, chain) in
            [("node-a", 0usize, src_a_chain), ("node-c", 2usize, src_c_chain)]
        {
            let lvs = format!("lvs_{}", node);
            let mut parent: Option<String> = None;
            for e in chain.iter() {
                rpc.seed_lvol_with_parent(node, &lvs, e, &format!("uuid-{}-{}", node, e), parent.as_deref());
                parent = Some(e.to_string());
            }
            rpc.seed_lvol_with_parent(
                node, &lvs, &format!("vol_{}_replica_{}", VOL, idx),
                &format!("uuid-{}-head", node), parent.as_deref(),
            );
        }
        // Rejoiner b: un-localized esnap head (external parent, no local
        // base_snapshot), the landing pad, and its copy of epoch-1.
        rpc.seed_lvol("node-b", "lvs_node-b", &format!("vol_{}_replica_1_hr", VOL), "uuid-head");
        {
            let mut w = rpc.world.lock().unwrap();
            let head = w
                .bdevs
                .get_mut(&("node-b".into(), format!("lvs_node-b/vol_{}_replica_1_hr", VOL)))
                .unwrap();
            head["driver_specific"]["lvol"]["esnap_clone"] = json!(true);
        }
        rpc.seed_lvol("node-b", "lvs_node-b", &format!("vol_{}_replica_1", VOL), "uuid-b");
        rpc.seed_lvol("node-b", "lvs_node-b", &epoch_name(VOL, 1), "uuid-ep1b");
        // Leg live in the consumer raid, carrying the head's uuid.
        rpc.seed_raid(
            "consumer",
            &format!("raid_{}", VOL),
            "online",
            &[
                (&expected_remote_base_bdev(&sid(VOL), 0), true),
                (&expected_remote_base_bdev(&sid(VOL), 1), true),
                (&expected_remote_base_bdev(&sid(VOL), 2), true),
            ],
        );
        {
            let mut w = rpc.world.lock().unwrap();
            w.bdevs.insert(
                ("consumer".into(), expected_remote_base_bdev(&sid(VOL), 1)),
                json!({ "name": expected_remote_base_bdev(&sid(VOL), 1), "uuid": "uuid-head" }),
            );
        }

        let mut record = VolumeSyncRecord::initial(&replicas3());
        let all: Vec<String> =
            vec!["uuid-a".into(), "uuid-b".into(), "uuid-c".into()];
        // A day before the failure, as in stale_b_record.
        record.apply_epoch_cut(&epoch_name(VOL, 1), &all, EARLIER);
        record.apply_epoch_cut(&epoch_name(VOL, 2), &all, EARLIER);
        record.mark_stale("uuid-b", "leg failed", NOW);
        record.mark_hot_rejoin_intent("uuid-b", &epoch_name(VOL, 3), "t");
        record.mark_hot_rejoined(
            "uuid-b",
            &epoch_name(VOL, 3),
            &["uuid-a".into(), "uuid-c".into()],
            "uuid-head",
            NOW,
        );
        record
    }

    #[tokio::test]
    async fn localize_backfill_fails_over_to_a_source_covering_ef() {
        // Drill B redux residual (2026-07-03): the preferred source
        // (node-a) re-rooted past this window's E_f after its OWN rejoin —
        // its chain no longer contains epoch 3. node-c still holds it. The
        // backfill must fail over instead of retrying into node-a forever.
        let rpc = FakeRpc::new();
        let e1 = epoch_name(VOL, 1);
        let e2 = epoch_name(VOL, 2);
        let e3 = epoch_name(VOL, 3);
        let record =
            marked_world3(&rpc, &[&e1, &e2], &[&e1, &e2, &e3]);
        let store = FakeStore::new(record.clone());

        reconcile_marked(
            &rpc, &store, VOL, &record, &replicas3(), Some("consumer"), &catchup_cfg(),
        )
        .await;

        // Replay ran from node-c only; head re-rooted; b admitted in_sync.
        let copies = rpc.calls_of("bdev_lvol_start_shallow_copy");
        assert!(!copies.is_empty());
        assert!(copies.iter().all(|(n, _)| n == "node-c"), "copies: {:?}", copies);
        let rec = store.record();
        let b = rec.get("uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::InSync);
        assert!(b.hot_rejoin.is_none(), "marker cleared by the localization");
        let w = rpc.world.lock().unwrap();
        let head = w
            .bdevs
            .get(&("node-b".into(), format!("lvs_node-b/vol_{}_replica_1_hr", VOL)))
            .expect("head kept");
        assert_eq!(
            head["driver_specific"]["lvol"]["base_snapshot"].as_str(),
            Some(epoch_name(VOL, 3).as_str()),
            "head re-rooted onto the local E_f"
        );
    }

    #[tokio::test]
    async fn localize_definitive_ef_loss_keeps_the_claim_for_the_leg_gone_demote() {
        // E_f is in NO in-sync lineage (retired everywhere): the window can
        // never localize by replay. The reconcile must fail the cycle and
        // KEEP the claim — the leg may still be serving; the leg-gone arm
        // demotes once the dead E_f export fails it. Never force-demote.
        let rpc = FakeRpc::new();
        let e1 = epoch_name(VOL, 1);
        let e2 = epoch_name(VOL, 2);
        let record = marked_world3(&rpc, &[&e1, &e2], &[&e1, &e2]);
        let store = FakeStore::new(record.clone());

        reconcile_marked(
            &rpc, &store, VOL, &record, &replicas3(), Some("consumer"), &catchup_cfg(),
        )
        .await;

        assert!(rpc.calls_of("bdev_lvol_start_shallow_copy").is_empty());
        assert!(store.events().contains(&"HotRejoinReconcileFailed".to_string()));
        let rec = store.record();
        let b = rec.get("uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::Standby, "not demoted");
        assert_eq!(
            b.hot_rejoin.as_deref(),
            Some(epoch_name(VOL, 3).as_str()),
            "claim kept for the leg-gone reconcile"
        );
    }

    /// A day before NOW: epochs cut long before the leg went stale, as the
    /// scheduler's cadence makes them, so the §5 back-off admits them.
    const EARLIER: &str = "2026-06-30T00:00:00Z";

    /// HotFix "pad" (formal/FlintCatchupN.tla): the pad's base follows the
    /// catch-up revert's rule, the back-off and the stale episode's floor,
    /// not the pad's chain top. Here the top is e2 but the floor is e1: e2
    /// is a copy above the floor and may hold a bad source's content. The
    /// revert reaps the leg's e2 too (HotFix "reap"), as §5's does.
    #[tokio::test]
    async fn the_pads_base_honours_the_floor_not_its_chain_top() {
        let rpc = FakeRpc::new();
        let e1 = epoch_name(VOL, 1);
        let e2 = epoch_name(VOL, 2);
        let e3 = epoch_name(VOL, 3);
        let mut record = marked_world3(&rpc, &[&e1, &e2, &e3], &[&e1, &e2, &e3]);
        rpc.seed_lvol("node-b", "lvs_node-b", &e2, "uuid-ep2b");
        rpc.seed_lvol_with_parent(
            "node-b", "lvs_node-b", &format!("vol_{}_replica_1", VOL), "uuid-b", Some(&e2),
        );
        for e in record.epochs.iter_mut() {
            e.recorded_at = EARLIER.into();
        }
        record.replicas[1].base_floor = Some(e1.clone());
        let store = FakeStore::new(record.clone());

        reconcile_marked(
            &rpc, &store, VOL, &record, &replicas3(), Some("consumer"), &catchup_cfg(),
        )
        .await;

        let clones = rpc.calls_of("bdev_lvol_clone");
        assert!(
            clones.iter().any(|(n, p)| n == "node-b"
                && p["snapshot_name"].as_str() == Some(format!("lvs_node-b/{}", e1).as_str())),
            "the pad must revert onto the floor e1; clones: {:?}",
            clones
        );
        assert!(
            !clones.iter().any(|(_, p)| p["snapshot_name"].as_str()
                == Some(format!("lvs_node-b/{}", e2).as_str())),
            "never onto the chain top e2"
        );
        let deletes = rpc.calls_of("bdev_lvol_delete");
        assert!(
            deletes.iter().any(|(n, p)| n == "node-b"
                && p["name"].as_str() == Some(format!("lvs_node-b/{}", e2).as_str())),
            "the revert reaps the leg's e2 above the base; deletes: {:?}",
            deletes
        );
        let rec = store.record();
        let b = rec.get("uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::InSync, "events: {:?}", store.events());
        assert!(b.hot_rejoin.is_none());
    }

    /// B1 (2026-07-02) under the new rule: the base the back-off and the
    /// floor allow (e1) is in no member's lineage any more (every source is
    /// rooted at e2). A based replay can never be covered; the full build
    /// needs only E_f, so localization falls back to it instead of wedging
    /// on a retired base.
    #[tokio::test]
    async fn an_uncovered_pad_base_falls_back_to_the_full_build() {
        let rpc = FakeRpc::new();
        let e1 = epoch_name(VOL, 1);
        let e2 = epoch_name(VOL, 2);
        let e3 = epoch_name(VOL, 3);
        let mut record = marked_world3(&rpc, &[&e2, &e3], &[&e2, &e3]);
        rpc.seed_lvol("node-b", "lvs_node-b", &e2, "uuid-ep2b");
        rpc.seed_lvol_with_parent(
            "node-b", "lvs_node-b", &format!("vol_{}_replica_1", VOL), "uuid-b", Some(&e2),
        );
        for e in record.epochs.iter_mut() {
            e.recorded_at = EARLIER.into();
        }
        record.replicas[1].base_floor = Some(e1.clone());
        let store = FakeStore::new(record.clone());

        reconcile_marked(
            &rpc, &store, VOL, &record, &replicas3(), Some("consumer"), &catchup_cfg(),
        )
        .await;

        assert!(
            !rpc.calls_of("bdev_lvol_clone").iter().any(|(n, _)| n == "node-b"),
            "no based revert of the pad: e1 is covered nowhere"
        );
        assert!(!rpc.calls_of("bdev_lvol_start_shallow_copy").is_empty(), "the full build replayed");
        assert!(
            !store.events().contains(&"HotRejoinReconcileFailed".to_string()),
            "an uncovered base must not wedge the marker: {:?}",
            store.events()
        );
        let rec = store.record();
        let b = rec.get("uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::InSync);
        assert!(b.hot_rejoin.is_none());
    }

    /// HotFix "tie" at localization (HotRefuse): the window's source went
    /// stale after the copy, so it no longer vouches for this head. The leg
    /// is taken out of the live raid and demoted (stale, must revert), and
    /// nothing is replayed onto the pad.
    #[tokio::test]
    async fn a_broken_tie_at_localization_takes_the_leg_out_and_demotes_it() {
        let rpc = FakeRpc::new();
        let e1 = epoch_name(VOL, 1);
        let e2 = epoch_name(VOL, 2);
        let e3 = epoch_name(VOL, 3);
        let mut record = marked_world3(&rpc, &[&e1, &e2, &e3], &[&e1, &e2, &e3]);
        record.note_copy_source("uuid-b", "uuid-a");
        record.mark_stale("uuid-a", "leg failed", NOW);
        let store = FakeStore::new(record.clone());

        reconcile_marked(
            &rpc, &store, VOL, &record, &replicas3(), Some("consumer"), &catchup_cfg(),
        )
        .await;

        let removes = rpc.calls_of("bdev_raid_remove_base_bdev");
        assert_eq!(
            removes,
            vec![(
                "consumer".to_string(),
                json!({ "name": expected_remote_base_bdev(&sid(VOL), 1) })
            )],
            "the leg leaves the live raid"
        );
        assert!(rpc.calls_of("bdev_lvol_start_shallow_copy").is_empty(), "no replay");
        assert!(store.events().contains(&"ReplicaSourceTieBroken".to_string()));
        let rec = store.record();
        let b = rec.get("uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::Stale);
        assert!(b.must_revert, "its head holds copies nobody vouches for");
        assert!(b.copied_from.is_empty());
        assert!(b.hot_rejoin.is_none(), "the marker goes with the refusal");
    }

    /// HotFix "tie" before the window: a standby whose copy source went
    /// stale after the copy (its `since` moved) is not rejoined. It is
    /// demoted to stale with a forced re-revert, and no quiesce opens.
    #[tokio::test]
    async fn a_standby_whose_copy_source_went_stale_is_refused_before_the_window() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        let mut record = standby_b_record();
        record.replicas[1].copied_from.push(crate::replica_sync::CopySource {
            lvol_uuid: "uuid-a".into(),
            head_uuid: "uuid-a".into(),
            since: Some("1999-01-01T00:00:00Z".into()),
        });
        let store = FakeStore::new(record);

        let out = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap();
        match out {
            HotRejoinOutcome::Refused { reason } => assert!(reason.contains("uuid-a"), "{reason}"),
            other => panic!("expected Refused, got {:?}", other),
        }
        assert!(rpc.calls_of("bdev_raid_quiesce").is_empty(), "no window opened");
        let rec = store.record();
        let b = rec.get("uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::Stale);
        assert!(b.must_revert);
        assert!(b.copied_from.is_empty());
        assert!(b.hot_rejoin.is_none());
    }

    /// HotFix "win": node-a is record in_sync and off the consumer, so the
    /// record alone picks it, but the live raid has dropped it. The window's
    /// source is node-c, the configured member; with no member, none.
    #[test]
    fn the_window_source_is_a_configured_member_not_the_records_first_choice() {
        let replicas = replicas3();
        let mut record = VolumeSyncRecord::initial(&replicas);
        record.mark_stale("uuid-b", "leg failed", NOW);
        assert_eq!(
            pick_source(&record, &replicas, Some("consumer")).map(|s| s.lvol_uuid.as_str()),
            Some("uuid-a")
        );
        let (idx, rec, src) =
            pick_window_source(&record, &replicas, "consumer", &["uuid-c".to_string()])
                .expect("a member source");
        assert_eq!((idx, rec.lvol_uuid.as_str(), src.node_name.as_str()), (2, "uuid-c", "node-c"));
        assert!(pick_window_source(&record, &replicas, "consumer", &[]).is_none());
    }

    /// HotFix "win" under the quiesce: the window re-reads the raid, and a
    /// source that left it (SPDK nulls the slot), or a raid it cannot read,
    /// fails the window.
    #[tokio::test]
    async fn the_window_source_must_still_be_configured_under_the_quiesce() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        let record = stale_b_record();
        let replicas = replicas2();
        let topo =
            resolve(VOL, &record, &replicas, "consumer", crate::identity::StagedDomain::User)
                .unwrap();
        source_still_configured(&rpc, &topo).await.expect("node-a is a configured base");

        rpc.fail("consumer", "bdev_raid_get_bdevs", "Code=-1 Msg=boom");
        let err = source_still_configured(&rpc, &topo).await.unwrap_err();
        assert!(err.to_string().contains("raid membership under the quiesce"), "{err}");

        {
            let mut w = rpc.world.lock().unwrap();
            for r in w.raids.get_mut("consumer").unwrap().iter_mut() {
                for slot in r["base_bdevs_list"].as_array_mut().unwrap() {
                    *slot = json!({ "name": Value::Null, "uuid": Value::Null, "is_configured": false });
                }
            }
        }
        let err = source_still_configured(&rpc, &topo).await.unwrap_err();
        assert!(err.to_string().contains("no longer a configured base"), "{err}");
    }

    #[tokio::test]
    async fn localize_resume_short_circuits_on_an_existing_local_ef() {
        // Crash between the backfill's align (local E_f snapshotted) and
        // set_parent: the resume must re-root onto the finished local E_f
        // with NO source dependency at all — the source chains here are
        // empty, so any replay attempt could only fail.
        let rpc = FakeRpc::new();
        let e3 = epoch_name(VOL, 3);
        let record = marked_world3(&rpc, &[], &[]);
        rpc.seed_lvol("node-b", "lvs_node-b", &e3, "uuid-ef-local");
        let store = FakeStore::new(record.clone());

        reconcile_marked(
            &rpc, &store, VOL, &record, &replicas3(), Some("consumer"), &catchup_cfg(),
        )
        .await;

        assert!(rpc.calls_of("bdev_lvol_start_shallow_copy").is_empty(), "no replay");
        assert!(rpc.calls_of("bdev_lvol_clone").is_empty(), "no pad revert");
        assert_eq!(store.events(), vec!["HotRejoinLocalized"]);
        let rec = store.record();
        let b = rec.get("uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::InSync);
        assert!(b.hot_rejoin.is_none());
        let w = rpc.world.lock().unwrap();
        let head = w
            .bdevs
            .get(&("node-b".into(), format!("lvs_node-b/vol_{}_replica_1_hr", VOL)))
            .expect("head kept");
        assert_eq!(
            head["driver_specific"]["lvol"]["base_snapshot"].as_str(),
            Some(e3.as_str()),
            "head re-rooted onto the pre-existing local E_f"
        );
    }

    #[tokio::test]
    async fn reconcile_demotes_unlocalized_legless() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        // Head still esnap (no local parent), no leg: unusable — demote.
        rpc.seed_lvol("node-b", "lvs_node-b", &format!("vol_{}_replica_1_hr", VOL), "uuid-head");
        let mut record = stale_b_record();
        record.mark_hot_rejoin_intent("uuid-b", &epoch_name(VOL, 3), "t");
        record.mark_hot_rejoined("uuid-b", &epoch_name(VOL, 3), &["uuid-a".into()], "uuid-head", NOW);
        let store = FakeStore::new(record.clone());

        reconcile_marked(
            &rpc, &store, VOL, &record, &replicas2(), Some("consumer"), &catchup_cfg(),
        )
        .await;

        let rec = store.record();
        let b = rec.get("uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::Stale);
        assert!(b.hot_rejoin.is_none());
        assert!(!rpc.has_bdev("node-b", &format!("lvs_node-b/vol_{}_replica_1_hr", VOL)));
        assert_eq!(store.events(), vec!["HotRejoinDemoted"]);
    }

    /// gate167 (2026-12-11): the window committed, its inline localization
    /// failed (the copy source's spdk_tgt was killed), and the owner
    /// returned. The owner must hand the rejoin to the reconciler: marker
    /// kept, clock dropped.
    #[tokio::test]
    async fn window_hands_off_when_inline_localization_fails() {
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        // The esnap window itself copies nothing; the first shallow copy is
        // localization's backfill from the survivor.
        rpc.fail("node-a", "bdev_lvol_start_shallow_copy", "source spdk_tgt restarting");
        let store = FakeStore::new(stale_b_record());

        let out = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap();
        assert!(
            matches!(out, HotRejoinOutcome::Rejoined { localized: false, .. }),
            "got {:?}",
            out
        );
        let ef = epoch_name(VOL, 3);
        assert!(
            store.ops.lock().unwrap().contains(&format!("hr_handoff:{}", ef)),
            "the owner hands off: {:?}",
            store.ops.lock().unwrap()
        );
        let rec = store.record();
        let b = rec.get("uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::Standby, "committed: a standby, not stale");
        assert_eq!(b.hot_rejoin.as_deref(), Some(ef.as_str()), "the marker stays");
        assert!(b.hot_rejoin_at.is_none(), "the clock goes (the flip stamped one)");
    }

    /// The reconcile half: a committed rejoin whose leg is gone and whose
    /// marker is YOUNG (the flip just stamped it) is left alone for the F50
    /// grace (the control), but once its owner handed it off, the same
    /// state demotes at once.
    #[tokio::test]
    async fn reconcile_takes_a_handed_off_rejoin_inside_the_grace() {
        let young = || {
            let mut record = stale_b_record();
            let now = crate::replica_sync::now_rfc3339();
            record.mark_hot_rejoin_intent("uuid-b", &epoch_name(VOL, 3), &now);
            record.mark_hot_rejoined(
                "uuid-b",
                &epoch_name(VOL, 3),
                &["uuid-a".into()],
                "uuid-head",
                &now,
            );
            record
        };
        let head = format!("lvs_node-b/vol_{}_replica_1_hr", VOL);

        // Control: young clock, no hand-off — the grace holds it.
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        rpc.seed_lvol("node-b", "lvs_node-b", &format!("vol_{}_replica_1_hr", VOL), "uuid-head");
        let record = young();
        assert!(record.get("uuid-b").unwrap().hot_rejoin_at.is_some());
        let store = FakeStore::new(record.clone());
        reconcile_marked(
            &rpc, &store, VOL, &record, &replicas2(), Some("consumer"), &catchup_cfg(),
        )
        .await;
        assert!(store.events().is_empty(), "inside the grace: untouched");
        assert!(rpc.has_bdev("node-b", &head));
        assert_eq!(store.record().get("uuid-b").unwrap().sync_state, SyncState::Standby);

        // Handed off: the same young state demotes on this tick.
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        rpc.seed_lvol("node-b", "lvs_node-b", &format!("vol_{}_replica_1_hr", VOL), "uuid-head");
        let mut record = young();
        assert!(record.hand_off_hot_rejoin("uuid-b", &epoch_name(VOL, 3)));
        let store = FakeStore::new(record.clone());
        reconcile_marked(
            &rpc, &store, VOL, &record, &replicas2(), Some("consumer"), &catchup_cfg(),
        )
        .await;
        let rec = store.record();
        let b = rec.get("uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::Stale);
        assert!(b.hot_rejoin.is_none());
        assert!(!rpc.has_bdev("node-b", &head));
        assert_eq!(store.events(), vec!["HotRejoinDemoted"]);
    }

    // -- Name/shape tests -------------------------------------------------------

    #[test]
    fn ef_export_is_outside_the_reaper_prefix() {
        // 7b-0's dead-controller reaper condemns only
        // `nvme_nqn_2024-11_com_flint_volume_` controllers — the esnap
        // parent's controller must never match while its source restarts.
        let prefix = crate::controller_reap::flint_controller_prefix();
        assert!(!ef_controller_name(&sid("pvc-x")).starts_with(&prefix));
    }

    #[test]
    fn head_name_within_lvol_limit() {
        // 36-char uuid volume names + "_hr" must stay under SPDK's 64-char
        // lvol name cap (the 1.2.0-rc2 clamp lesson).
        let vol = "pvc-0123456789abcdef0123456789abcdef0123";
        assert!(head_lvol_name(&sid(vol), 2).len() < 64);
    }

    // -- 7b-2: standby targets + the trigger planner ---------------------------

    /// stale_b_record chased to convergence: replica b standby at epoch 2
    /// (the record's latest) — the trigger's class.
    fn standby_b_record() -> VolumeSyncRecord {
        let mut r = stale_b_record();
        r.mark_standby("uuid-b", &epoch_name(VOL, 2), "chased", NOW);
        r
    }

    fn trigger_cfg() -> HotRejoinTriggerConfig {
        HotRejoinTriggerConfig {
            enabled: true,
            max_lag: 1,
            retry_backoff: Duration::from_secs(300),
            rwx_inplace: true,
        }
    }

    fn hr_view(record: VolumeSyncRecord) -> VolumeHotRejoinView {
        VolumeHotRejoinView {
            volume_id: VOL.to_string(),
            record,
            consumer: Some("consumer".to_string()),
            nfs_shared: false,
            nfs_backing: false,
            rwo_bounce_enabled: false,
            hot_rejoin_disabled: false,
            degraded_direct: false,
            maint_suppressed_uuids: Vec::new(),
        }
    }

    #[test]
    fn trigger_config_defaults_enabled_opt_out_semantics() {
        // runad drill 2.5: hot-rejoin must be ON by default — a parked
        // standby otherwise never restores redundancy.
        assert!(HotRejoinTriggerConfig::default().enabled, "default must be ON");
        // Only an explicit disabled/false/0 opts out; the enable-side
        // spellings still parse to on. (from_env reads the process env, so
        // exercise the same predicate the parse uses.)
        let off = |v: &str| {
            !(v.eq_ignore_ascii_case("disabled") || v.eq_ignore_ascii_case("false") || v == "0")
        };
        assert!(!off("disabled") && !off("false") && !off("0"), "opt-out tokens turn it off");
        assert!(off("enabled") && off("true") && off("1"), "enable tokens keep it on");
    }

    #[tokio::test]
    async fn standby_target_demotes_at_intent_then_flips_and_localizes() {
        // The 7b-2 production path: a converged standby (stuck waiting for
        // a reassembly that never comes) goes through the same window and
        // ends in_sync — with the intent CAS demoting it to stale+marker so
        // the crash decode table stays exact.
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        let store = FakeStore::new(standby_b_record());

        let out = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap();
        match out {
            HotRejoinOutcome::Rejoined { localized, .. } => assert!(localized),
            other => panic!("expected Rejoined, got {:?}", other),
        }

        // Intent landed before the flip (the demote+claim single write).
        let ops = store.ops();
        let pos = |needle: &str| {
            ops.iter()
                .position(|o| o.starts_with(needle))
                .unwrap_or(usize::MAX)
        };
        assert!(
            pos(&format!("hr_intent:{}", epoch_name(VOL, 3)))
                < pos(&format!("hr_flip:{}", epoch_name(VOL, 3))),
            "intent must precede the flip: {:?}",
            ops
        );

        let rec = store.record();
        let b = rec.get("uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::InSync);
        assert!(b.hot_rejoin.is_none());
        assert_eq!(b.last_epoch.as_deref(), Some(epoch_name(VOL, 3).as_str()));
        assert_eq!(store.events(), vec!["HotRejoinSucceeded", "HotRejoinLocalized"]);
    }

    #[tokio::test]
    async fn second_rejoin_refused_while_any_marker_set() {
        // The E_f export NQN is per-volume: a second concurrent window
        // would collide with the first's transport. resolve() refuses the
        // whole volume while any replica carries a marker.
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        let mut record = stale_b_record();
        record.mark_hot_rejoin_intent("uuid-b", &epoch_name(VOL, 3), "t");
        let store = FakeStore::new(record);

        let out = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap();
        match out {
            HotRejoinOutcome::NotEligible(reason) => {
                assert!(reason.contains("already in progress"), "unexpected: {}", reason)
            }
            other => panic!("expected NotEligible, got {:?}", other),
        }
        assert!(rpc.calls_of("bdev_raid_quiesce").is_empty(), "no window opened");
    }

    #[test]
    fn resolve_prefers_the_most_converged_standby() {
        let replicas = vec![
            replica("node-a", "uuid-a"),
            replica("node-b", "uuid-b"),
            {
                let mut c = replica("node-c", "uuid-c");
                c.lvol_name = format!("vol_{}_replica_2", VOL);
                c
            },
        ];
        let mut record = VolumeSyncRecord::initial(&replicas);
        let all: Vec<String> =
            vec!["uuid-a".into(), "uuid-b".into(), "uuid-c".into()];
        for seq in 1..=3 {
            record.apply_epoch_cut(&epoch_name(VOL, seq), &all, NOW);
        }
        // b: stale. c: standby at epoch 3. The standby wins even though the
        // stale comes first in the record.
        record.mark_stale("uuid-b", "leg failed", NOW);
        record.mark_stale("uuid-c", "leg failed", NOW);
        record.mark_standby("uuid-c", &epoch_name(VOL, 3), "chased", NOW);

        let topo =
            resolve(VOL, &record, &replicas, "consumer", crate::identity::StagedDomain::User)
                .expect("resolves");
        assert_eq!(topo.rec.lvol_uuid, "uuid-c");
        assert_eq!(topo.idx, 2);
    }

    #[test]
    fn plan_rejoins_the_target_class_and_only_it() {
        let cfg = trigger_cfg();

        // The (B) class: attached multi-replica RWO, no opt-in/out, ready
        // standby.
        assert_eq!(plan_hot_rejoin(&hr_view(standby_b_record()), &cfg), HotRejoinDecision::Rejoin);

        // Direct-serve (no raid): planning Rejoin would churn claims every
        // tick against a raid that does not exist (runab 2026-07-23). Wait
        // with the restage-admission reason instead.
        let mut dd = hr_view(standby_b_record());
        dd.degraded_direct = true;
        assert!(matches!(
            plan_hot_rejoin(&dd, &cfg),
            HotRejoinDecision::Wait(r) if r.contains("direct-serve")
        ));

        // Synthetic RWX backing PV: never a rejoin target — the parent
        // (record-home) PV owns admission.
        let mut v = hr_view(standby_b_record());
        v.nfs_backing = true;
        assert!(matches!(plan_hot_rejoin(&v, &cfg), HotRejoinDecision::Wait(r) if r.contains("backing")));

        // RWX parent, S2 default: in-place admission — the window runs on
        // the NFS server's node like any consumer.
        let mut v = hr_view(standby_b_record());
        v.nfs_shared = true;
        assert_eq!(plan_hot_rejoin(&v, &cfg), HotRejoinDecision::Rejoin);

        // The FLINT_RWX_INPLACE_ADMISSION kill switch returns an NFS-shared
        // volume (RWX or ROX) to the Tier-1 bounce.
        let mut off = cfg.clone();
        off.rwx_inplace = false;
        assert!(matches!(plan_hot_rejoin(&v, &off), HotRejoinDecision::Wait(r) if r.contains("NFS-shared volume")));

        // The surgical opt-out.
        let mut v = hr_view(standby_b_record());
        v.hot_rejoin_disabled = true;
        assert!(matches!(plan_hot_rejoin(&v, &cfg), HotRejoinDecision::Wait(r) if r.contains("disabled")));

        // Bounce-opted volumes stay on the disjoint Tier-1 path.
        let mut v = hr_view(standby_b_record());
        v.rwo_bounce_enabled = true;
        assert!(matches!(plan_hot_rejoin(&v, &cfg), HotRejoinDecision::Wait(r) if r.contains("cutover")));

        // Detached: the next stage admits the standby for free.
        let mut v = hr_view(standby_b_record());
        v.consumer = None;
        assert!(matches!(plan_hot_rejoin(&v, &cfg), HotRejoinDecision::Wait(r) if r.contains("not attached")));
    }

    #[test]
    fn plan_requires_a_ready_standby() {
        let cfg = trigger_cfg();

        // A raw stale belongs to the Tier-1 chase first (read-latency: a
        // cold esnap leg would forward reads to the source for the whole
        // backfill).
        assert!(matches!(
            plan_hot_rejoin(&hr_view(stale_b_record()), &cfg),
            HotRejoinDecision::Wait(r) if r.contains("catch-up")
        ));

        // Lagging standby: the chase has not converged.
        let mut record = standby_b_record();
        record.apply_epoch_cut(&epoch_name(VOL, 3), &["uuid-a".into()], NOW);
        record.apply_epoch_cut(&epoch_name(VOL, 4), &["uuid-a".into()], NOW);
        assert!(matches!(
            plan_hot_rejoin(&hr_view(record), &cfg),
            HotRejoinDecision::Wait(r) if r.contains("lag")
        ));

        // Marker set: the reconciler owns the volume.
        let mut record = stale_b_record();
        record.mark_hot_rejoin_intent("uuid-b", &epoch_name(VOL, 3), "t");
        assert!(matches!(
            plan_hot_rejoin(&hr_view(record), &cfg),
            HotRejoinDecision::Wait(r) if r.contains("in progress")
        ));

        // Fully redundant: nothing to do.
        let mut record = stale_b_record();
        record.mark_in_sync("uuid-b", &epoch_name(VOL, 2), "healed", NOW);
        assert!(matches!(
            plan_hot_rejoin(&hr_view(record), &cfg),
            HotRejoinDecision::Wait(r) if r.contains("no standby")
        ));

        // Unreadable standby mark: never ready.
        let mut record = standby_b_record();
        record.replicas[1].last_epoch = Some("garbage".to_string());
        assert!(matches!(
            plan_hot_rejoin(&hr_view(record), &cfg),
            HotRejoinDecision::Wait(r) if r.contains("unreadable")
        ));
    }

    // ── maintenance drain (the csi-node roll fence) ──────────────────────
    //
    // The orchestration half of docs/maintenance-drain-csi-node-roll.md,
    // exercised against the same fakes as the rejoin machinery it must
    // compose with. The formal model (maintenance tranche) gates the
    // design; these gate the code.

    const T_MAINT_FUTURE: &str = "2099-01-01T00:00:00Z"; // live vs real now
    const T_MAINT_PAST: &str = "2000-01-01T00:00:00Z"; // expired vs real now

    fn insync_record() -> VolumeSyncRecord {
        let mut r = VolumeSyncRecord::initial(&replicas2());
        r.apply_epoch_cut(&epoch_name(VOL, 1), &["uuid-a".into(), "uuid-b".into()], NOW);
        r.apply_epoch_cut(&epoch_name(VOL, 2), &["uuid-a".into(), "uuid-b".into()], NOW);
        r
    }

    /// staged_world with the serving raid 2/2 — the pre-drain state.
    fn staged_world_both_legs(rpc: &FakeRpc) {
        staged_world(rpc);
        {
            let mut w = rpc.world.lock().unwrap();
            if let Some(raids) = w.raids.get_mut("consumer") {
                raids.clear();
            }
        }
        rpc.seed_raid(
            "consumer",
            &format!("raid_{}", VOL),
            "online",
            &[
                (&expected_remote_base_bdev(&sid(VOL), 0), true),
                (&expected_remote_base_bdev(&sid(VOL), 1), true),
            ],
        );
    }

    fn drain_target_b() -> crate::maint_roll::DrainTarget {
        crate::maint_roll::DrainTarget {
            volume_id: VOL.to_string(),
            replica_uuid: "uuid-b".to_string(),
            replica_index: 1,
            live_uuid: "uuid-b".to_string(),
            consumer: "consumer".to_string(),
            raid_name: format!("raid_{}", VOL),
        }
    }

    #[tokio::test]
    async fn maint_drain_removes_the_leg_record_first_and_is_idempotent() {
        let rpc = FakeRpc::new();
        staged_world_both_legs(&rpc);
        let store = FakeStore::new(insync_record());
        crate::maint_roll::drain_leg(&rpc, &store, &drain_target_b(), T_MAINT_FUTURE)
            .await
            .unwrap();
        let rec = store.record();
        assert_eq!(rec.replicas[1].sync_state, SyncState::Stale);
        assert!(rec.replicas[1].maint_drain_live(&crate::replica_sync::now_rfc3339()));
        assert!(!rec.writer_uuids().contains(&"uuid-b".to_string()));
        let removes = rpc.calls_of("bdev_raid_remove_base_bdev");
        assert_eq!(removes.len(), 1, "exactly one graceful remove");
        assert_eq!(removes[0].0, "consumer");
        assert_eq!(
            removes[0].1["name"].as_str().unwrap(),
            expected_remote_base_bdev(&sid(VOL), 1)
        );
        // Re-drive (the level-triggered roller): slot already out —
        // success without a second remove.
        crate::maint_roll::drain_leg(&rpc, &store, &drain_target_b(), T_MAINT_FUTURE)
            .await
            .unwrap();
        assert_eq!(rpc.calls_of("bdev_raid_remove_base_bdev").len(), 1);
    }

    #[tokio::test]
    async fn maint_drain_never_outruns_a_refusing_record() {
        let rpc = FakeRpc::new();
        staged_world_both_legs(&rpc);
        // B mid hot-rejoin: the record refuses the drain — the raid must
        // not lose the leg (the record-first ordering is load-bearing).
        let mut rec = insync_record();
        rec.mark_stale("uuid-b", "leg failed", NOW);
        rec.mark_hot_rejoin_intent("uuid-b", &epoch_name(VOL, 2), NOW);
        let store = FakeStore::new(rec);
        let out =
            crate::maint_roll::drain_leg(&rpc, &store, &drain_target_b(), T_MAINT_FUTURE).await;
        assert!(out.is_err(), "drain must refuse a window-claimed leg");
        assert!(rpc.calls_of("bdev_raid_remove_base_bdev").is_empty());
        // Same for the last in-sync leg: the belt behind the barrier.
        let rpc2 = FakeRpc::new();
        staged_world_both_legs(&rpc2);
        let mut rec2 = insync_record();
        rec2.mark_stale("uuid-a", "leg failed", NOW);
        let store2 = FakeStore::new(rec2);
        let out2 =
            crate::maint_roll::drain_leg(&rpc2, &store2, &drain_target_b(), T_MAINT_FUTURE).await;
        assert!(out2.is_err(), "drain must refuse the last in-sync leg");
        assert!(rpc2.calls_of("bdev_raid_remove_base_bdev").is_empty());
    }

    #[tokio::test]
    async fn maint_drain_ground_truth_belt_beats_a_stale_record() {
        // The RecordBarrier TLC counterexample as a unit test: leg A is
        // already deconfigured from the serving raid, but the record
        // still calls it insync (the monitor-tick lag). Every
        // record-level check passes — the barrier AND the record's own
        // last-insync belt — so only the ground-truth probe stands
        // between the drain and stale-marking + writer-pruning the SOLE
        // serving leg holding the acked tail. The probe must refuse
        // BEFORE any record change.
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        {
            let mut w = rpc.world.lock().unwrap();
            if let Some(raids) = w.raids.get_mut("consumer") {
                raids.clear();
            }
        }
        rpc.seed_raid(
            "consumer",
            &format!("raid_{}", VOL),
            "online",
            &[
                (&expected_remote_base_bdev(&sid(VOL), 0), false), // A: deconfigured
                (&expected_remote_base_bdev(&sid(VOL), 1), true),  // B: sole serving
            ],
        );
        let mut record = insync_record(); // the record lies: both insync
        record.set_writer_set(&["uuid-a".into(), "uuid-b".into()], NOW);
        let store = FakeStore::new(record);
        let out =
            crate::maint_roll::drain_leg(&rpc, &store, &drain_target_b(), T_MAINT_FUTURE).await;
        assert!(out.is_err(), "must refuse to drain the last configured base");
        let rec = store.record();
        assert_eq!(rec.replicas[1].sync_state, SyncState::InSync, "record untouched");
        assert!(rec.replicas[1].maint_drain.is_none(), "no mark stamped");
        assert!(
            rec.writer_uuids().contains(&"uuid-b".to_string()),
            "writer set untouched — pruning the sole serving leg is the silent-loss vector"
        );
        assert!(rpc.calls_of("bdev_raid_remove_base_bdev").is_empty());
    }

    #[tokio::test]
    async fn catchup_and_rejoin_skip_a_live_maint_mark_until_it_expires() {
        // Live mark: the drained leg belongs to the roll — catch-up must
        // not rebuild it, hot rejoin must not admit it.
        let rpc = FakeRpc::new();
        staged_world(&rpc);
        let mut rec = stale_b_record();
        rec.set_maint_drain("uuid-b", Some(T_MAINT_FUTURE));
        let store = FakeStore::new(rec);
        crate::catchup::run_catchup_for_volume(
            &rpc, &store, VOL, &replicas2(), Some("consumer"), &sim_catchup_cfg(),
        )
        .await
        .unwrap();
        let ops = store.ops.lock().unwrap().clone();
        assert!(
            ops.iter().all(|o| {
                !o.starts_with("pin:") && !o.starts_with("revert:") && !o.starts_with("standby:")
            }),
            "catch-up dispatched a mark-suppressed leg: {ops:?}"
        );
        let out = hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap();
        assert!(
            matches!(&out, HotRejoinOutcome::NotEligible(r) if r.contains("no stale or standby")),
            "rejoin must not target a suppressed leg, got {out:?}"
        );

        // Expired mark (a dead roller): the lease — the leg is dispatch-
        // able again. Catch-up's pin is the dispatch evidence (a single
        // tick in this world converges via the rejoin path, not the
        // revert), and the rejoin now finds its target.
        let rpc2 = FakeRpc::new();
        staged_world(&rpc2);
        let mut rec2 = stale_b_record();
        rec2.set_maint_drain("uuid-b", Some(T_MAINT_PAST));
        let store2 = FakeStore::new(rec2);
        crate::catchup::run_catchup_for_volume(
            &rpc2, &store2, VOL, &replicas2(), Some("consumer"), &sim_catchup_cfg(),
        )
        .await
        .unwrap();
        let ops2 = store2.ops.lock().unwrap().clone();
        assert!(
            ops2.iter().any(|o| o.starts_with("pin:")),
            "an expired mark must read as absent — catch-up never dispatched the leg: {ops2:?}"
        );
        let out2 = hot_rejoin_volume(&rpc2, &store2, VOL, &replicas2(), "consumer", &cfg())
            .await
            .unwrap();
        assert!(
            !matches!(&out2, HotRejoinOutcome::NotEligible(r) if r.contains("no stale or standby")),
            "an expired mark must not hide the rejoin target, got {out2:?}"
        );
    }

    #[test]
    fn plan_waits_under_maintenance_suppression() {
        // ALL-marked: every candidate carries a live mark — the one case
        // where the volume-level maintenance Wait is honest.
        let mut view = hr_view(standby_b_record());
        view.maint_suppressed_uuids =
            view.record.replicas.iter().map(|r| r.lvol_uuid.clone()).collect();
        assert!(matches!(
            plan_hot_rejoin(&view, &trigger_cfg()),
            HotRejoinDecision::Wait(r) if r.contains("maintenance")
        ));
    }

    #[test]
    fn plan_admits_unmarked_standby_while_another_leg_is_marked() {
        // The SuppressScoped fix (model run FlintReplicationMaintPark —
        // the wedged-roll parked-standby lasso, F43's third door): a mark
        // on one leg must not park the whole volume's admission planning;
        // the unmarked warm standby still rejoins.
        let mut view = hr_view(standby_b_record());
        let marked: Vec<String> = view
            .record
            .replicas
            .iter()
            .filter(|r| r.sync_state != SyncState::Standby)
            .map(|r| r.lvol_uuid.clone())
            .collect();
        assert!(!marked.is_empty(), "fixture needs a non-standby leg to mark");
        view.maint_suppressed_uuids = marked;
        assert!(matches!(plan_hot_rejoin(&view, &trigger_cfg()), HotRejoinDecision::Rejoin));
    }

    /// Acceptance gate 2 of the maintenance-drain design: crash at every
    /// RPC boundary of the drain flow (drain -> restart -> clear), then a
    /// re-driven roller plus the normal readmission machinery — every
    /// boundary converges back to in_sync with no stranded suppression
    /// mark, no stranded rejoin marker, and tree-shaped chains.
    #[tokio::test(start_paused = true)]
    async fn sim_crash_sweep_maint_drain_roll_recovers() {
        let mut crash_points = 0usize;
        for k in 0..500i64 {
            let rpc = FakeRpc::new();
            staged_world_both_legs(&rpc);
            let store = FakeStore::new(insync_record());
            let crash = CrashRpc {
                inner: &rpc,
                budget: std::sync::atomic::AtomicI64::new(k),
            };
            let flow = async {
                crate::maint_roll::drain_leg(&crash, &store, &drain_target_b(), T_MAINT_FUTURE)
                    .await?;
                // The node's tgt restart is invisible to the fake; then
                // the roller lifts the mark (MaintClear).
                store.record_maint_mark(VOL, "uuid-b", None).await?;
                Ok::<(), crate::catchup::RpcError>(())
            };
            let completed = matches!(
                tokio::time::timeout(Duration::from_secs(600), flow).await,
                Ok(Ok(()))
            );
            if !completed {
                crash_points += 1;
            }

            // Recovery: the level-triggered roller re-drives (drain and
            // clear are both idempotent), then the normal machinery
            // readmits, unbudgeted — the same ticks the controller runs.
            let _ = crate::maint_roll::drain_leg(&rpc, &store, &drain_target_b(), T_MAINT_FUTURE)
                .await;
            let _ = store.record_maint_mark(VOL, "uuid-b", None).await;
            let mech = cfg();
            let rec_cfg = sim_catchup_cfg();
            for _tick in 0..4 {
                let record = store.record();
                reconcile_marked(
                    &rpc, &store, VOL, &record, &replicas2(), Some("consumer"), &rec_cfg,
                )
                .await;
                let _ = crate::catchup::run_catchup_for_volume(
                    &rpc, &store, VOL, &replicas2(), Some("consumer"), &rec_cfg,
                )
                .await;
                let _ =
                    hot_rejoin_volume(&rpc, &store, VOL, &replicas2(), "consumer", &mech).await;
                let rec = store.record();
                if rec.replicas[1].sync_state == SyncState::InSync
                    && rec.replicas.iter().all(|r| r.hot_rejoin.is_none())
                {
                    break;
                }
            }

            let rec = store.record();
            assert_eq!(
                rec.replicas[1].sync_state,
                SyncState::InSync,
                "crash at RPC boundary {k}: leg never readmitted (reason {:?})",
                rec.replicas[1].reason,
            );
            assert!(
                rec.replicas.iter().all(|r| r.hot_rejoin.is_none()),
                "crash at RPC boundary {k}: stranded hot-rejoin marker",
            );
            assert!(
                rec.replicas.iter().all(|r| r.maint_drain.is_none()),
                "crash at RPC boundary {k}: stranded maintenance mark",
            );
            assert_chains_are_trees(&rpc, &format!("crash at RPC boundary {k}"));

            if completed {
                assert!(
                    crash_points >= 2,
                    "sweep covered only {crash_points} crash points before natural \
                     completion — the flow shrank or the wrapper miscounts"
                );
                return;
            }
        }
        panic!("flow never completed naturally within 500 RPC boundaries");
    }
}
