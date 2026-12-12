// replica_sync.rs — persistent per-replica sync state on the PV.
// Phase 1 of docs/incremental-replica-rebuild.md §9.
//
// The PV — not the raid superblock — is the authoritative record of which
// replicas hold the volume's acknowledged write history (§2 governing
// principle). Immutable replica identity lives in
// PV.spec.csi.volumeAttributes["disk.chert.us/replicas"]; this module
// owns the mutable companion record in the PV annotation
// "disk.chert.us/replica-sync-state":
//
//   { "current_epoch": null,
//     "replicas": [ { "node_name": "...", "node_uid": "...",
//                     "lvol_uuid": "...", "sync_state": "in_sync",
//                     "last_epoch": null, "since": "...", "reason": "..." } ] }
//
// Phase 1 records state truthfully but changes no behavior: nothing consumes
// sync_state for raid membership yet (phase 4). Phase 3's catch-up
// orchestrator (catchup.rs) transitions stale → standby; in_sync admission
// remains phase 4's. A replica that misses acknowledged writes therefore
// still stays out of `in_sync` even after a later reassembly re-admits it —
// that admission is today's documented divergence hazard, surfaced via a
// StaleReplicaAdmitted event.
//
// Writers: the controller seeds the record after CreateVolume; the consumer
// node's agent (raid health monitor) and NodeStage record stale transitions;
// the catch-up orchestrator records revert/standby/chase progress.
// Updates are read-modify-write patches guarded by resourceVersion, so a
// concurrent writer costs a retry, never a silently lost transition.

use k8s_openapi::api::core::v1::PersistentVolume;
use kube::api::{Patch, PatchParams};
use kube::Api;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tracing::{debug, warn};

use crate::minimal_models::ReplicaInfo;

/// Mutable sync record (this module). volumeAttributes hold the immutable
/// identities; the annotation holds everything that changes over time.
pub const SYNC_STATE_ANNOTATION: &str = "disk.chert.us/replica-sync-state";
/// Immutable replica identity list, written by CreateVolume.
pub const REPLICAS_ATTRIBUTE: &str = "disk.chert.us/replicas";
pub const REPLICA_COUNT_ATTRIBUTE: &str = "disk.chert.us/replica-count";
/// Mutable replica-identity override, written ONLY by the re-placement
/// orchestrator (U11). PV spec.csi.volumeAttributes is API-immutable, so an
/// identity swap after permanent node loss lives in metadata; every reader
/// funnels through `raw_replicas_json`, which prefers this annotation.
pub const REPLICAS_OVERRIDE_ANNOTATION: &str = "disk.chert.us/replicas-override";
/// autoRebuild StorageClass parameter, echoed into volumeAttributes by
/// CreateVolume. "false" opts the volume out of replica re-placement.
pub const AUTO_REBUILD_ATTRIBUTE: &str = "disk.chert.us/auto-rebuild";
/// Comma-separated lvol uuids that CreateVolume seeds STALE: the empty
/// placeholder legs of a multi-replica restore from a VolumeSnapshot
/// (2026-10-27). The provisioner writes volumeAttributes atomically with
/// the PV, so a sync-record annotation that never landed (the PV did not
/// exist when the controller tried) or was lost can never read those legs
/// as in_sync — which is what the record's `initial` default would say,
/// and what would let an EMPTY lvol into a raid. `initial_seeded` honours
/// it wherever a record is synthesized from volumeAttributes.
pub const SEEDED_STALE_ATTRIBUTE: &str = "disk.chert.us/replicas-seeded-stale";
/// The reason stamped on a seeded-stale leg.
pub const SEEDED_STALE_REASON: &str =
    "restored from a snapshot: empty leg awaiting the full build from the clone";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncState {
    /// Holds every acknowledged write; eligible raid member.
    InSync,
    /// Missed acknowledged writes (leg failure, excluded from assembly, node
    /// outage). Not a valid read source until caught up (phase 3).
    Stale,
    /// Caught up and chasing epochs; rejoins at the next assembly (phase 3/4).
    Standby,
}

impl SyncState {
    pub fn as_str(&self) -> &'static str {
        match self {
            SyncState::InSync => "in_sync",
            SyncState::Stale => "stale",
            SyncState::Standby => "standby",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplicaSyncRecord {
    pub node_name: String,
    pub node_uid: String,
    pub lvol_uuid: String,
    pub sync_state: SyncState,
    /// Newest common epoch known present on this replica. None until the
    /// snapshot scheduler (phase 2) cuts the first epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_epoch: Option<String>,
    /// RFC3339 time of the last sync_state transition.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// Why the last transition happened (operator-facing).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Live head lvol uuid when it differs from the immutable identity in
    /// volumeAttributes — the catch-up revert (§5 step 0) deletes the head
    /// and re-creates it as a clone, which assigns a new uuid. The lvol
    /// *name* (and so the `lvs/name` alias) is preserved across the revert;
    /// this override is how anything addressing the replica by uuid finds
    /// the live bdev. None = volumeAttributes' uuid is still live.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_lvol_uuid: Option<String>,
    /// Epoch the head was last reverted to (catch-up §5 step 0). While set,
    /// the head is a write-virgin clone of this epoch that has only ever
    /// received catch-up copy writes — the orchestrator may resume an
    /// interrupted copy onto it without re-reverting. Any transition to
    /// in_sync (phase 4) MUST clear it: from then on the head takes raid
    /// writes and a later catch-up must revert again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reverted_to: Option<String>,
    /// Hot-rejoin marker (Tier-2 7b): the E_f epoch of an in-progress hot
    /// rejoin. Written on the STALE record as intent immediately before the
    /// quiesce window opens, and carried through the flip to standby while
    /// the head is an esnap clone whose parent is the REMOTE E_f export —
    /// the local chain does not reach E_f until localization completes.
    /// While set, the replica belongs exclusively to the hot-rejoin
    /// reconciler: excluded from the chase and the bulk catch-up (their
    /// export/revert choreography would fight the live leg), and never
    /// admitted directly at reassembly (revert-first: the external parent
    /// may be gone). Cleared by localization (`mark_in_sync`), by the
    /// post-crash scrub of an uncommitted window, or by demotion back to
    /// stale.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hot_rejoin: Option<String>,
    /// RFC3339 time the marker was written (F50). The marker-driven
    /// reconciler refuses to scrub/resume a marker younger than its grace
    /// period: the in-process claim cannot see a window run by ANOTHER
    /// controller process (a helm rolling-upgrade overlap; the vestigial
    /// operator pod pre-F50), and a young marker most likely belongs to a
    /// LIVE window. Absent on records written by older builds — treated
    /// as old (reconcile freely, the pre-F50 behavior).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hot_rejoin_at: Option<String>,
    /// Maintenance-drain suppression mark (the csi-node roll fence,
    /// docs/maintenance-drain-csi-node-roll.md): the RFC3339 lease
    /// deadline until which this leg is excluded from readmission
    /// planning — the catch-up chase and rebuild, hot-rejoin planning,
    /// and the admission door all skip a live mark. Stamped in the SAME
    /// record round as the drain's `mark_stale` (one CAS — the atomicity
    /// the formal model's MaintDrain assumes). TTL is enforced by
    /// READERS: an expired or unparseable deadline reads as absent —
    /// that is the model's SuppressExpire, a dead roller's mark
    /// self-clears, failing toward readmission and never toward
    /// permanent suppression. A live roller renews the deadline each
    /// tick and clears the mark (MaintClear) once the node's restart
    /// completes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maint_drain: Option<String>,
    /// The head is an EMPTY placeholder that has never held the volume's
    /// data (2026-10-27): a restore's extra leg (seeded at CreateVolume) or
    /// a U11 replacement leg (minted at the swap). Cleared when the leg
    /// reaches standby or in_sync — a full build has then filled it. While
    /// set the leg is never served: it is stale, so staging excludes it,
    /// and the forced-stale fallback skips it (`head_not_built`). The flag
    /// exists because "stale" alone does not say "empty": the fallback's
    /// whole premise is that a stale leg missed only a TAIL, and it admits
    /// one to avoid bricking the volume — an availability trade that is
    /// destruction when the head holds nothing (formal/FlintReplication.tla,
    /// Inv_NoVirginServing, worlds EmptyHeadRestore and EmptyHeadU11).
    #[serde(default, skip_serializing_if = "is_false")]
    pub empty_head: bool,
    /// The source tie (formal/FlintCatchupN.tla, 2026-10-28): every leg this
    /// head copied from since its last revert, written BEFORE each copy
    /// starts (a crash mid-copy leaves that source's clusters on the head,
    /// whichever source a resume uses next). Admission accepts the head only
    /// if each listed source is still in_sync, attached, and never marked
    /// stale since the copy (`since` and the live head uuid unchanged). A
    /// source can be record in_sync while it already misses acked writes:
    /// the monitor's detection lag, or a failed best-effort record write.
    /// Copying from it then admitted a leg missing a write acked on the
    /// others (FlintCatchupN3C: two failures, three legs). Cleared by a
    /// revert, by in_sync, and by a demotion.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub copied_from: Vec<CopySource>,
    /// The stale episode's base floor: the lowest base any revert of this
    /// episode used, [`FULL_BUILD_MARKER`] below every epoch. A catch-up
    /// base is never newer than it. Above the floor the head's own epochs
    /// are COPIES (the revert reaped the rest, F75) and may hold a bad
    /// source's content, which no later re-copy from a good source removes
    /// unless that source happens to rewrite the same block
    /// (FlintCatchupN3CTie without the floor). It must be the MIN over the
    /// episode's reverts: a full build aligns a copy under a recorded epoch
    /// name. Cleared when the leg reaches in_sync and when an in_sync leg
    /// goes stale (a new episode).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_floor: Option<String>,
    /// A standby was demoted (its tie broke, or its chase cannot be
    /// covered): its head holds copies the catch-up no longer trusts, so
    /// the next session must revert it again rather than resume onto it.
    /// `reverted_to` stays set, so [`ReplicaSyncRecord::head_not_built`]
    /// keeps the head out of the forced-stale fallback. Cleared by the
    /// revert.
    #[serde(default, skip_serializing_if = "is_false")]
    pub must_revert: bool,
}

/// One copy source in [`ReplicaSyncRecord::copied_from`], as the record
/// knew it when the copy was set up.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CopySource {
    /// The source leg's identity uuid.
    pub lvol_uuid: String,
    /// Its live head uuid then (changes only through a revert, which needs
    /// stale first: a belt beside `since`).
    pub head_uuid: String,
    /// Its `since` then: the time it last became in_sync. A source marked
    /// stale since then has a different `since`, even if it is in_sync again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// The `reverted_to` value of a thin-aware full build in progress: the head
/// was recreated EMPTY and the source's lineage is being replayed onto it
/// (catch-up §9-5). `catchup::FULL_BUILD_BASE` is this constant.
pub const FULL_BUILD_MARKER: &str = "empty";

impl ReplicaSyncRecord {
    /// The head does not hold a crash-consistent image of the volume: an
    /// empty placeholder (`empty_head`), or ANY catch-up revert not yet
    /// admitted in_sync (`reverted_to` set). A full build
    /// ([`FULL_BUILD_MARKER`]) recreated the head empty; a delta catch-up
    /// reverted it to an epoch OLDER than the leg's own content and then
    /// shallow-copies the lineage cluster by cluster in address order
    /// (SPDK bs_shallow_copy_cluster_find_next), so an interrupted copy is
    /// an address-ordered mix of two epochs — newer metadata over older
    /// data — not a prefix. A stale leg that merely missed a tail is a
    /// prefix and crash-consistent; these are not (flint-e4's review of the
    /// code, 2026-10-27; the model's catch-up is atomic and cannot see it).
    /// Conservative: a standby demoted back to stale keeps its marker and
    /// is skipped, at an availability cost only.
    pub fn head_not_built(&self) -> bool {
        self.empty_head || self.reverted_to.is_some()
    }

    /// The uuid that addresses the live head lvol (post-revert override, or
    /// the immutable identity uuid).
    pub fn live_lvol_uuid(&self) -> &str {
        self.active_lvol_uuid.as_deref().unwrap_or(&self.lvol_uuid)
    }

    /// Age of the hot-rejoin marker, or None when no marker is set or the
    /// timestamp is absent/unparseable (legacy records) — callers treat
    /// None as "old enough to reconcile".
    pub fn hot_rejoin_age(&self, now: chrono::DateTime<chrono::Utc>) -> Option<chrono::Duration> {
        self.hot_rejoin.as_ref()?;
        let at = chrono::DateTime::parse_from_rfc3339(self.hot_rejoin_at.as_deref()?).ok()?;
        Some(now - at.with_timezone(&chrono::Utc))
    }

    /// True while the maintenance-drain suppression mark is LIVE: present
    /// and its lease deadline is still ahead of `now`. An absent, expired,
    /// or unparseable mark reads as not-live — the lease expiry that lets
    /// a dead roller's drain readmit (fail toward readmission, never
    /// toward permanent suppression; the roll-lease TLC mutation is the
    /// proof this direction matters).
    pub fn maint_drain_live(&self, now_rfc3339: &str) -> bool {
        match &self.maint_drain {
            Some(deadline) => !crate::freshness_gate::deadline_passed(deadline, now_rfc3339),
            None => false,
        }
    }
}

/// One retained common epoch (phase 2). An epoch is recorded here only after
/// its snapshot was cut on *every* in-sync replica — that is what "common"
/// means and what the §5 catch-up correctness argument relies on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EpochEntry {
    pub name: String,
    /// RFC3339 time the epoch was recorded common. A conservative upper
    /// bound on every per-replica cut time (an EEXIST-converged retry may
    /// have cut a replica earlier) — phase 3's `T_back` back-off must
    /// compare against this, which only ever errs toward an older, safer
    /// base epoch.
    pub recorded_at: String,
}

/// Legs of the LAST serving assembly (F36c,
/// docs/f36c-assembly-freshness-gate.md). For a synchronous raid1 every
/// acknowledged write lives on every member of the serving assembly, so
/// this set — not `last_epoch`, whose cut cadence cannot see the post-cut
/// tail — is what separates "holds every acked write" from "in_sync but
/// possibly trailing" at assembly time. Stamped wholesale by the
/// assembling node BEFORE the new membership can take a write; shrunk
/// only by `mark_stale` (a stale leg is out of the serving set by
/// definition); grown by `mark_in_sync` (live-grow admission). A
/// too-LARGE set only defers an assembly longer than needed; a too-SMALL
/// set is the F36c loss vector, which is why removal has exactly one
/// path.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WriterSet {
    pub lvol_uuids: Vec<String>,
    /// RFC3339 time the membership last changed.
    pub since: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VolumeSyncRecord {
    /// The volume's current common epoch name (phase 2 owns this).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_epoch: Option<String>,
    /// Retained common epochs, oldest first; the newest entry is
    /// `current_epoch`. Maintained by the epoch scheduler (phase 2);
    /// serde defaults keep records written by phase-1 builds parseable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub epochs: Vec<EpochEntry>,
    /// Oldest epoch a pending or active catch-up still needs (§5 retention
    /// pinning). Phase 3 sets it; the scheduler refuses to retire this
    /// epoch or anything newer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention_pin: Option<String>,
    /// Tombstones for deleted user snapshots whose copies could not be
    /// removed from every replica at delete time (§11, phase 5b). Reaping
    /// is tombstone-driven, never absence-driven: the catch-up reconciles
    /// these at heal time and clears each entry once every current replica
    /// confirms absence.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deleted_snapshots: Vec<String>,
    /// F36c: membership of the last serving assembly. None until the first
    /// post-F36c assembly stamps it — the freshness gate is inert then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writer_set: Option<WriterSet>,
    pub replicas: Vec<ReplicaSyncRecord>,
}

impl VolumeSyncRecord {
    /// Fresh record at volume creation: every replica in_sync, no epochs yet.
    /// Order mirrors the volumeAttributes replica list — replica index is
    /// positional everywhere else (per-replica NQNs, base bdev names).
    pub fn initial(replicas: &[ReplicaInfo]) -> Self {
        VolumeSyncRecord {
            current_epoch: None,
            epochs: Vec::new(),
            retention_pin: None,
            deleted_snapshots: Vec::new(),
            // No serving assembly exists yet; the first NodeStage assembly
            // stamps the writer set (F36c gate is inert until then).
            writer_set: None,
            replicas: replicas
                .iter()
                .map(|r| ReplicaSyncRecord {
                    node_name: r.node_name.clone(),
                    node_uid: r.node_uid.clone(),
                    lvol_uuid: r.lvol_uuid.clone(),
                    sync_state: SyncState::InSync,
                    last_epoch: None,
                    since: None,
                    reason: None,
                    active_lvol_uuid: None,
                    reverted_to: None,
                    hot_rejoin: None,
                    hot_rejoin_at: None,
                    maint_drain: None,
                    empty_head: false,
                    copied_from: Vec::new(),
                    base_floor: None,
                    must_revert: false,
                })
                .collect(),
        }
    }

    /// `initial`, with the legs in `stale_uuids` entered STALE (reason
    /// [`SEEDED_STALE_REASON`], `since` = `now`) and `empty_head` instead
    /// of in_sync — the multi-replica restore's empty placeholders. Unknown
    /// uuids are ignored. With an empty list this is exactly `initial`.
    pub fn initial_seeded(replicas: &[ReplicaInfo], stale_uuids: &[String], now_rfc3339: &str) -> Self {
        let mut record = Self::initial(replicas);
        for uuid in stale_uuids {
            record.mark_stale(uuid, SEEDED_STALE_REASON, now_rfc3339);
            if let Some(rec) = record.replicas.iter_mut().find(|r| r.lvol_uuid == *uuid) {
                rec.empty_head = true;
            }
        }
        record
    }

    pub fn from_annotation(s: &str) -> serde_json::Result<Self> {
        serde_json::from_str(s)
    }

    pub fn to_annotation(&self) -> String {
        serde_json::to_string(self).expect("VolumeSyncRecord serialization cannot fail")
    }

    /// Align the record's membership with the authoritative identity list,
    /// preserving known states and positional order. Returns true if
    /// anything changed.
    ///
    /// Laundering pins (contract, C2): a new/re-entering identity enters
    /// STALE — it reaches in_sync only through the fenced final-delta
    /// admission. The old in_sync default let any membership write launder
    /// an arbitrary lvol into the trusted set with zero copies. And this
    /// method NEVER touches the writer set: membership drift (a bad
    /// replicas-override write, an intent bug) must not silently drop a
    /// writer and silence the F36c gate. Writers leave the set only through
    /// [`Self::prune_writers_for_replacement`], called by the replacement
    /// flow that KNOWS the leg is permanently gone.
    pub fn reconcile_membership(&mut self, replicas: &[ReplicaInfo]) -> bool {
        let rebuilt: Vec<ReplicaSyncRecord> = replicas
            .iter()
            .map(|r| {
                self.replicas
                    .iter()
                    .find(|rec| rec.lvol_uuid == r.lvol_uuid)
                    .cloned()
                    .unwrap_or_else(|| ReplicaSyncRecord {
                        node_name: r.node_name.clone(),
                        node_uid: r.node_uid.clone(),
                        lvol_uuid: r.lvol_uuid.clone(),
                        sync_state: SyncState::Stale,
                        last_epoch: None,
                        since: None,
                        reason: Some(
                            "membership-reconcile: new identity enters stale pending fenced admission"
                                .to_string(),
                        ),
                        active_lvol_uuid: None,
                        reverted_to: None,
                        hot_rejoin: None,
                        hot_rejoin_at: None,
                        maint_drain: None,
                        // Unknown content, not known-empty: an identity that
                        // appears through membership drift is stale pending
                        // fenced admission, and the fallback may still weigh it.
                        empty_head: false,
                        copied_from: Vec::new(),
                        base_floor: None,
                        must_revert: false,
                    })
            })
            .collect();
        let changed = rebuilt != self.replicas;
        self.replicas = rebuilt;
        changed
    }

    /// F36c + C2 pin: the ONLY path by which a lvol_uuid leaves the writer
    /// set. The replacement flow calls this at identity-swap time — the old
    /// leg's node is verifiably gone (Node deleted / NotReady past the
    /// budget), so its acked tail is unrecoverable and waiting on it would
    /// hold the gate open forever. Returns true if anything changed.
    pub fn prune_writers_for_replacement(&mut self, replaced_uuids: &[String]) -> bool {
        let Some(ws) = &mut self.writer_set else {
            return false;
        };
        let before = ws.lvol_uuids.len();
        ws.lvol_uuids.retain(|u| !replaced_uuids.contains(u));
        ws.lvol_uuids.len() != before
    }

    pub fn get(&self, lvol_uuid: &str) -> Option<&ReplicaSyncRecord> {
        self.replicas.iter().find(|r| r.lvol_uuid == lvol_uuid)
    }

    #[cfg(test)]
    pub(crate) fn get_mut_for_tests(&mut self, lvol_uuid: &str) -> &mut ReplicaSyncRecord {
        self.replicas.iter_mut().find(|r| r.lvol_uuid == lvol_uuid).expect("replica in record")
    }

    /// F36c: stamp the serving-assembly membership wholesale (sorted,
    /// deduplicated). `since` is preserved when the membership is unchanged
    /// — it records when this membership began serving. Returns true if
    /// anything changed.
    pub fn set_writer_set(&mut self, lvol_uuids: &[String], now_rfc3339: &str) -> bool {
        let mut uuids: Vec<String> = lvol_uuids.to_vec();
        uuids.sort();
        uuids.dedup();
        match &self.writer_set {
            Some(ws) if ws.lvol_uuids == uuids => false,
            _ => {
                self.writer_set = Some(WriterSet {
                    lvol_uuids: uuids,
                    since: now_rfc3339.to_string(),
                });
                true
            }
        }
    }

    /// F36c: the recorded serving-assembly membership. Empty when never
    /// stamped — the freshness gate is inert then.
    pub fn writer_uuids(&self) -> &[String] {
        self.writer_set
            .as_ref()
            .map(|w| w.lvol_uuids.as_slice())
            .unwrap_or(&[])
    }

    /// Transition a replica to stale. Idempotent: an already-stale replica
    /// keeps its original timestamp/reason (they mark when divergence began).
    /// Returns true only on a real transition.
    pub fn mark_stale(&mut self, lvol_uuid: &str, reason: &str, now_rfc3339: &str) -> bool {
        let transitioned = match self.replicas.iter_mut().find(|r| r.lvol_uuid == lvol_uuid) {
            // A standby DEMOTED (FlintCatchupN's Demote): its head holds
            // copies, and the tie or the chase no longer vouches for them.
            // Force a re-revert, drop the list (the re-revert would), keep
            // the floor, and keep `since`. Keeping `since` keeps the STANDBY
            // stamp, later than the episode's stale time; that is safe
            // because every base is at or below the floor (the MIN over this
            // episode's reverts), the floor passed T_back against the
            // original `since`, epochs are recorded in sequence, and T_back
            // is the only time-based filter. So the later stamp never admits
            // a base the original would refuse.
            Some(rec) if rec.sync_state == SyncState::Standby => {
                rec.sync_state = SyncState::Stale;
                if rec.since.is_none() {
                    rec.since = Some(now_rfc3339.to_string());
                }
                rec.reason = Some(reason.to_string());
                rec.must_revert = true;
                rec.copied_from.clear();
                true
            }
            // In sync -> stale: a new stale episode. Its floor and list start
            // empty. (Stale -> stale changes nothing at all: a list cleared
            // mid-copy while `reverted_to` stays would let a resume onto
            // that partial copy skip the source it came from.)
            Some(rec) if rec.sync_state != SyncState::Stale => {
                rec.sync_state = SyncState::Stale;
                rec.since = Some(now_rfc3339.to_string());
                rec.reason = Some(reason.to_string());
                rec.base_floor = None;
                rec.copied_from.clear();
                rec.must_revert = false;
                true
            }
            _ => false,
        };
        // F36c: a stale leg is out of the serving set by definition — writes
        // stopped reaching it. This is the ONLY writer-set removal path
        // besides the wholesale assembly stamp (a too-small set is the F36c
        // loss vector). Return value stays transition-only; update_sync_record
        // persists via whole-record comparison.
        if let Some(ws) = &mut self.writer_set {
            let before = ws.lvol_uuids.len();
            ws.lvol_uuids.retain(|u| u != lvol_uuid);
            if ws.lvol_uuids.len() != before {
                ws.since = now_rfc3339.to_string();
            }
        }
        transitioned
    }

    /// The maintenance drain's one record round (the formal model's
    /// MaintDrain as a single CAS): stale-mark the leg — which is also the
    /// writer-set exit, see `mark_stale` — and stamp the leased suppression
    /// mark in the same write. Refuses a leg carrying a hot-rejoin marker
    /// (it belongs to a window; the roll must wait) and a leg that is the
    /// volume's only in-sync replica (never drain the last serving leg —
    /// the barrier upstream should prevent reaching this, the refusal is
    /// the belt). Idempotent: re-draining refreshes the lease deadline.
    /// Returns true if anything changed.
    pub fn drain_for_maintenance(
        &mut self,
        lvol_uuid: &str,
        deadline_rfc3339: &str,
        now_rfc3339: &str,
    ) -> bool {
        let Some(target) = self.replicas.iter().find(|r| r.lvol_uuid == lvol_uuid) else {
            return false;
        };
        if target.hot_rejoin.is_some() {
            return false;
        }
        // The two-roller belts (2026-07-29; model runs
        // FlintReplicationRollerRace / RollerRaceFixed — F59 candidate):
        // one-node-at-a-time and the readmission barrier were PLANNER-only
        // (gather-snapshot reads), so a deposed-but-alive roller's
        // in-flight drain could land after the new leader's drain marked —
        // or drained, rolled and CLEARED — a different node: two legs out
        // of service under planned maintenance with zero real failures.
        // The lease cannot close this (one in-process is_leader read per
        // tick, while a tick's RPC work is unbounded vs a 15s lease); THIS
        // mutation is where the checks are race-proof — update_sync_record's
        // rv-guarded retry re-runs them against the fresh record.
        // Marks-empty alone is insufficient (TLC found the
        // capture→drain→roll→clear→commit erosion); all-others-insync
        // alone has the stage-admission edge (admit_standbys_at_stage has
        // no maintenance filter, so a marked leg can be record-InSync) —
        // hence both conjuncts.  No legitimate drain is refused: the
        // planner's own barrier already requires full record redundancy
        // before it ever plans one.
        if self.replicas.iter().any(|r| {
            r.lvol_uuid != lvol_uuid
                && (r.maint_drain_live(now_rfc3339) || r.sync_state != SyncState::InSync)
        }) {
            return false;
        }
        if target.sync_state == SyncState::InSync {
            let other_insync = self
                .replicas
                .iter()
                .any(|r| r.lvol_uuid != lvol_uuid && r.sync_state == SyncState::InSync);
            if !other_insync {
                return false;
            }
        }
        let mut changed = self.mark_stale(lvol_uuid, "maintenance drain (planned roll)", now_rfc3339);
        if let Some(rec) = self.replicas.iter_mut().find(|r| r.lvol_uuid == lvol_uuid) {
            if rec.maint_drain.as_deref() != Some(deadline_rfc3339) {
                rec.maint_drain = Some(deadline_rfc3339.to_string());
                changed = true;
            }
        }
        changed
    }

    /// MaintClear / lease renewal: clear the suppression mark (deadline =
    /// None) or extend it. Touches only the mark — the leg's stale state
    /// stays for the normal hot-rejoin machinery to pick up after the
    /// clear. Returns true if anything changed.
    pub fn set_maint_drain(&mut self, lvol_uuid: &str, deadline_rfc3339: Option<&str>) -> bool {
        match self.replicas.iter_mut().find(|r| r.lvol_uuid == lvol_uuid) {
            Some(rec) if rec.maint_drain.as_deref() != deadline_rfc3339 => {
                rec.maint_drain = deadline_rfc3339.map(|s| s.to_string());
                true
            }
            _ => false,
        }
    }

    /// Record a catch-up revert of `lvol_uuid`'s head to `base`
    /// ([`FULL_BUILD_MARKER`] for a full build) under its new uuid, in one
    /// write: the live-uuid override and the write-virgin marker, a cleared
    /// source list and `must_revert` (this IS the revert), and the episode's
    /// floor lowered to `base` (see [`ReplicaSyncRecord::base_floor`] for
    /// why it is the MIN). A revert supersedes an interrupted hot rejoin:
    /// the esnap head is gone. Returns true if anything changed.
    pub fn apply_revert(
        &mut self,
        volume_id: &str,
        lvol_uuid: &str,
        base: &str,
        new_head_uuid: &str,
    ) -> bool {
        let Some(rec) = self.replicas.iter_mut().find(|r| r.lvol_uuid == lvol_uuid) else {
            return false;
        };
        let before = rec.clone();
        rec.active_lvol_uuid = Some(new_head_uuid.to_string());
        rec.reverted_to = Some(base.to_string());
        rec.reason = Some(format!("catch-up: head reverted to {}", base));
        rec.hot_rejoin = None;
        rec.copied_from.clear();
        rec.must_revert = false;
        rec.base_floor = Some(lower_base(volume_id, rec.base_floor.as_deref(), base));
        *rec != before
    }

    /// Write-ahead for the source tie: `dst_uuid`'s head is about to receive
    /// a copy from `src_uuid`. Lists the source as the record knows it now
    /// (its `since` and live head uuid), once. False when either leg is
    /// unknown or the source is already listed as it is now.
    pub fn note_copy_source(&mut self, dst_uuid: &str, src_uuid: &str) -> bool {
        let Some(src) = self.replicas.iter().find(|r| r.lvol_uuid == src_uuid) else {
            return false;
        };
        let entry = CopySource {
            lvol_uuid: src.lvol_uuid.clone(),
            head_uuid: src.live_lvol_uuid().to_string(),
            since: src.since.clone(),
        };
        let Some(dst) = self.replicas.iter_mut().find(|r| r.lvol_uuid == dst_uuid) else {
            return false;
        };
        if dst.copied_from.contains(&entry) {
            return false;
        }
        dst.copied_from.push(entry);
        true
    }

    /// The source tie at admission: why `dst_uuid`'s head may NOT be
    /// admitted, or None if every source it copied from since its revert is
    /// still in_sync, still the same head, never marked stale since the
    /// copy, and among `attached` (the legs this assembly holds). One that
    /// fails may have been in its detection lag when it served the copy,
    /// so the head may miss acked writes the final delta cannot re-supply
    /// (it copies only from the standby's mark on).
    pub fn source_tie_broken(&self, dst_uuid: &str, attached: &[String]) -> Option<String> {
        let dst = self.get(dst_uuid)?;
        for src in &dst.copied_from {
            let why = match self.get(&src.lvol_uuid) {
                None => "is no longer a leg of the volume".to_string(),
                Some(now) if now.sync_state != SyncState::InSync => {
                    format!("is {}", now.sync_state.as_str())
                }
                Some(now) if now.since != src.since => format!(
                    "was marked stale after the copy (in sync since {}, was {})",
                    now.since.as_deref().unwrap_or("?"),
                    src.since.as_deref().unwrap_or("?")
                ),
                Some(now) if now.live_lvol_uuid() != src.head_uuid => format!(
                    "has a new head {} (was {})",
                    now.live_lvol_uuid(),
                    src.head_uuid
                ),
                Some(_) if !attached.iter().any(|a| *a == src.lvol_uuid) => {
                    "is not attached to this assembly".to_string()
                }
                Some(_) => continue,
            };
            return Some(format!("copy source {} {}", src.lvol_uuid, why));
        }
        None
    }


    /// Transition a replica to standby: caught up through `last_epoch` and
    /// chasing (§6). Stamps last_epoch unconditionally — the chase also uses
    /// this to advance an existing standby's high-water mark. Returns true
    /// if anything changed.
    pub fn mark_standby(
        &mut self,
        lvol_uuid: &str,
        last_epoch: &str,
        reason: &str,
        now_rfc3339: &str,
    ) -> bool {
        match self.replicas.iter_mut().find(|r| r.lvol_uuid == lvol_uuid) {
            Some(rec) => {
                let mut changed = false;
                if rec.sync_state != SyncState::Standby {
                    rec.sync_state = SyncState::Standby;
                    rec.since = Some(now_rfc3339.to_string());
                    rec.reason = Some(reason.to_string());
                    changed = true;
                }
                if rec.last_epoch.as_deref() != Some(last_epoch) {
                    rec.last_epoch = Some(last_epoch.to_string());
                    changed = true;
                }
                // A standby is built through `last_epoch`: no longer empty.
                if rec.empty_head {
                    rec.empty_head = false;
                    changed = true;
                }
                changed
            }
            None => false,
        }
    }

    /// Admit a replica back to in_sync (phase 4: the fenced final delta at
    /// reassembly equalized its head with the survivors'). Stamps
    /// `last_epoch` with the final epoch and ALWAYS clears `reverted_to` —
    /// from now on the head takes raid writes, so a later catch-up must
    /// revert again (the documented phase-3 obligation). `active_lvol_uuid`
    /// is kept: the post-revert head stays the live lvol from here on.
    /// Returns true if anything changed.
    pub fn mark_in_sync(
        &mut self,
        lvol_uuid: &str,
        last_epoch: &str,
        reason: &str,
        now_rfc3339: &str,
    ) -> bool {
        let mut changed = match self.replicas.iter_mut().find(|r| r.lvol_uuid == lvol_uuid) {
            Some(rec) => {
                let mut changed = false;
                if rec.sync_state != SyncState::InSync {
                    rec.sync_state = SyncState::InSync;
                    rec.since = Some(now_rfc3339.to_string());
                    rec.reason = Some(reason.to_string());
                    changed = true;
                }
                if rec.last_epoch.as_deref() != Some(last_epoch) {
                    rec.last_epoch = Some(last_epoch.to_string());
                    changed = true;
                }
                if rec.reverted_to.is_some() {
                    rec.reverted_to = None;
                    changed = true;
                }
                if rec.empty_head {
                    rec.empty_head = false;
                    changed = true;
                }
                // The stale episode is over.
                if !rec.copied_from.is_empty() || rec.base_floor.is_some() || rec.must_revert {
                    rec.copied_from.clear();
                    rec.base_floor = None;
                    rec.must_revert = false;
                    changed = true;
                }
                // Hot-rejoin localization complete (or ordinary admission
                // superseded it): the head's chain is local from here — the
                // hot-rejoin reconciler's claim on this replica ends.
                if rec.hot_rejoin.is_some() {
                    rec.hot_rejoin = None;
                    rec.hot_rejoin_at = None;
                    changed = true;
                }
                changed
            }
            None => return false,
        };
        // F36c: an admitted leg joins the serving assembly and starts taking
        // raid writes — grow the writer set. Too-large is the safe direction
        // (it only defers a later assembly longer); the next wholesale
        // assembly stamp trues it up. No writer_set yet = gate inert, leave
        // it that way until an assembly stamps membership.
        if let Some(ws) = &mut self.writer_set {
            if !ws.lvol_uuids.iter().any(|u| u == lvol_uuid) {
                ws.lvol_uuids.push(lvol_uuid.to_string());
                ws.lvol_uuids.sort();
                ws.since = now_rfc3339.to_string();
                changed = true;
            }
        }
        // §10-14: the retention pin is held until ADMISSION, not copy
        // completion — retiring a standby chain's base just makes the
        // node-side epoch GC grind against the chain (the campaign's
        // per-minute warnings). Release it only when no replica still
        // depends on a pinned base: a standby (resumes/admits from its
        // copied chain) or a mid-catch-up write-virgin head
        // (`reverted_to` set — its revert base must outlive a crash).
        // A merely-stale replica has no claim: its next catch-up
        // selects and pins a fresh base.
        if self.retention_pin.is_some()
            && !self.replicas.iter().any(|r| {
                r.sync_state == SyncState::Standby
                    || (r.sync_state == SyncState::Stale && r.reverted_to.is_some())
            })
        {
            self.retention_pin = None;
            changed = true;
        }
        changed
    }

    /// Hot-rejoin intent (Tier-2 7b): claim a replica for the quiesce window
    /// about to open, recording the E_f epoch name the window will cut.
    /// Written BEFORE the window so every crash point afterwards is
    /// recoverable by the marker-driven reconciler (leg live → complete the
    /// flip; leg absent → scrub the stranded artifacts).
    ///
    /// A STANDBY target (the 7b-2 trigger's class: chased to convergence,
    /// stuck waiting for a reassembly that never comes) is demoted to stale
    /// in the SAME record write — the marker state machine stays exact:
    /// stale+marker always means "window not yet flipped" (adopt/scrub),
    /// standby+marker always means "flipped, localizing" (resume/promote/
    /// demote). The demote keeps `last_epoch` and `reverted_to`: if the
    /// window unwinds, the untouched chain re-heals to standby cheaply.
    /// Refuses in_sync replicas and replicas already carrying a marker.
    /// Returns true if anything changed.
    pub fn mark_hot_rejoin_intent(
        &mut self,
        lvol_uuid: &str,
        ef_epoch: &str,
        now_rfc3339: &str,
    ) -> bool {
        // Maintenance belt: a leg under a live drain mark belongs to the
        // roll, not to a rejoin window — refuse at the record layer so
        // every intent path (planner-driven or inline) hits one door.
        if self
            .replicas
            .iter()
            .any(|r| r.lvol_uuid == lvol_uuid && r.maint_drain_live(now_rfc3339))
        {
            return false;
        }
        match self.replicas.iter_mut().find(|r| r.lvol_uuid == lvol_uuid) {
            Some(rec) if rec.sync_state == SyncState::Standby && rec.hot_rejoin.is_none() => {
                rec.sync_state = SyncState::Stale;
                rec.since = Some(now_rfc3339.to_string());
                rec.reason =
                    Some("hot-rejoin window opening (converged standby target)".to_string());
                rec.hot_rejoin = Some(ef_epoch.to_string());
                rec.hot_rejoin_at = Some(now_rfc3339.to_string());
                true
            }
            Some(rec) if rec.sync_state == SyncState::Stale => {
                if rec.hot_rejoin.as_deref() != Some(ef_epoch) {
                    rec.hot_rejoin = Some(ef_epoch.to_string());
                    rec.hot_rejoin_at = Some(now_rfc3339.to_string());
                    return true;
                }
                false
            }
            _ => false,
        }
    }

    /// Hot-rejoin record flip (Tier-2 7b, after `bdev_raid_add_base_bdev
    /// --skip-rebuild` succeeded): the E_f cut becomes a recorded common
    /// epoch, and the replica becomes a standby whose live head is the esnap
    /// clone — the marker (set at intent time) rides along until
    /// localization. Returns true if anything changed.
    pub fn mark_hot_rejoined(
        &mut self,
        lvol_uuid: &str,
        ef_epoch: &str,
        cut_lvol_uuids: &[String],
        head_uuid: &str,
        now_rfc3339: &str,
    ) -> bool {
        // Always a change: at minimum current_epoch advances to E_f.
        self.apply_epoch_cut(ef_epoch, cut_lvol_uuids, now_rfc3339);
        let mut changed = true;
        changed |= self.mark_standby(
            lvol_uuid,
            ef_epoch,
            "hot rejoined at E_f via skip_rebuild; localizing the esnap chain",
            now_rfc3339,
        );
        if let Some(rec) = self.replicas.iter_mut().find(|r| r.lvol_uuid == lvol_uuid) {
            if rec.active_lvol_uuid.as_deref() != Some(head_uuid) {
                rec.active_lvol_uuid = Some(head_uuid.to_string());
                changed = true;
            }
            if rec.hot_rejoin.as_deref() != Some(ef_epoch) {
                rec.hot_rejoin = Some(ef_epoch.to_string());
                changed = true;
            }
            // Refresh the marker clock at the flip: localization starts
            // now, and the F50 reconcile grace should count from here.
            if changed {
                rec.hot_rejoin_at = Some(now_rfc3339.to_string());
            }
            // The esnap head is brand new — no write-virgin resume claim.
            if rec.reverted_to.is_some() {
                rec.reverted_to = None;
                changed = true;
            }
        }
        changed
    }

    /// The window's OWNER hands its committed rejoin to the reconciler: it
    /// tried to localize inline, could not (the source is unreachable, or
    /// the leg failed under it), and stops touching the chain. The marker
    /// stays (the reconciler's resume arm owns the rejoin from here); its
    /// clock goes, so the next catch-up tick reconciles it instead of
    /// waiting out the F50 grace. The grace guards a LIVE window in ANOTHER
    /// process. After the flip, the only process that could be working on
    /// this marker is its owner, and the owner is saying it is done: waiting
    /// the grace out only keeps a dead leg in the record as a standby for
    /// up to five minutes (gate167, 2026-12-11: a leg lost 23:50:53, demoted
    /// 23:55:25). Only a STANDBY carrying exactly this window's marker
    /// qualifies: a stale+marker is what a live pre-flip window looks like
    /// and keeps its clock, and a newer window's marker is not this owner's
    /// to release. Returns true if anything changed.
    pub fn hand_off_hot_rejoin(&mut self, lvol_uuid: &str, ef_epoch: &str) -> bool {
        match self.replicas.iter_mut().find(|r| r.lvol_uuid == lvol_uuid) {
            Some(rec)
                if rec.sync_state == SyncState::Standby
                    && rec.hot_rejoin.as_deref() == Some(ef_epoch)
                    && rec.hot_rejoin_at.is_some() =>
            {
                rec.hot_rejoin_at = None;
                true
            }
            _ => false,
        }
    }

    /// Drop a replica's hot-rejoin marker without completing localization:
    /// an uncommitted window was scrubbed, or a committed rejoin was demoted
    /// (`demote_to_stale`) because its leg or its E_f source is gone.
    /// Returns true if anything changed.
    pub fn clear_hot_rejoin(
        &mut self,
        lvol_uuid: &str,
        reason: &str,
        demote_to_stale: bool,
        now_rfc3339: &str,
    ) -> bool {
        let mut changed = false;
        if demote_to_stale {
            changed |= self.mark_stale(lvol_uuid, reason, now_rfc3339);
        }
        if let Some(rec) = self.replicas.iter_mut().find(|r| r.lvol_uuid == lvol_uuid) {
            if rec.hot_rejoin.is_some() {
                rec.hot_rejoin = None;
                rec.hot_rejoin_at = None;
                changed = true;
            }
        }
        changed
    }

    /// The hot rejoin's source tie broke while the leg was in the live raid
    /// (formal/FlintCatchupN.tla, HotRefuse); the caller has taken it out of
    /// the raid. The leg goes stale and must revert again: its head holds
    /// copies no in-sync member of the raid vouches for. The tie list and
    /// the marker go with it. Unlike [`Self::mark_stale`] this demotes from
    /// Stale too, because the intent turns a standby target stale without
    /// the forced re-revert. Like a demotion it keeps `since`, the floor and
    /// `reverted_to`, and the leg leaves the writer set. Returns true if
    /// anything changed.
    pub fn refuse_hot_rejoin(&mut self, lvol_uuid: &str, reason: &str, now_rfc3339: &str) -> bool {
        let Some(rec) = self.replicas.iter_mut().find(|r| r.lvol_uuid == lvol_uuid) else {
            return false;
        };
        let before = rec.clone();
        rec.sync_state = SyncState::Stale;
        if rec.since.is_none() {
            rec.since = Some(now_rfc3339.to_string());
        }
        rec.reason = Some(reason.to_string());
        rec.must_revert = true;
        rec.copied_from.clear();
        rec.hot_rejoin = None;
        rec.hot_rejoin_at = None;
        let mut changed = *rec != before;
        if let Some(ws) = &mut self.writer_set {
            let n = ws.lvol_uuids.len();
            ws.lvol_uuids.retain(|u| u != lvol_uuid);
            if ws.lvol_uuids.len() != n {
                ws.since = now_rfc3339.to_string();
                changed = true;
            }
        }
        changed
    }

    /// Lower the retention pin to `epoch` (§5 retention pinning). A pin only
    /// ever moves toward older epochs here — an existing older (or
    /// unparseable, i.e. pin-everything) pin is kept. Returns true if the
    /// pin changed.
    pub fn pin_retention(&mut self, volume_id: &str, epoch: &str) -> bool {
        let new_seq = epoch_seq(volume_id, epoch);
        let keep_existing = match (&self.retention_pin, new_seq) {
            (None, _) => false,
            // Unparseable existing pin pins everything already.
            (Some(existing), Some(new)) => match epoch_seq(volume_id, existing) {
                Some(old) => old <= new,
                None => true,
            },
            // Unparseable new pin: only "upgrade" if there is no pin at all.
            (Some(_), None) => true,
        };
        if keep_existing {
            return false;
        }
        self.retention_pin = Some(epoch.to_string());
        true
    }

    /// Clear the retention pin if it is exactly `epoch` (the pin this
    /// catch-up set). A different pin belongs to someone else — leave it.
    pub fn clear_pin_if(&mut self, epoch: &str) -> bool {
        if self.retention_pin.as_deref() == Some(epoch) {
            self.retention_pin = None;
            return true;
        }
        false
    }

    /// §10-14 follow-up: advance the retention pin to the oldest epoch a
    /// dependent replica still needs. A standby resumes base-inclusively
    /// from its chase mark, so it needs nothing older than `last_epoch`;
    /// a mid-catch-up write-virgin head (`reverted_to: <epoch>`) needs
    /// its revert base; a full build (`reverted_to: "empty"`) anchors at
    /// the oldest recorded epoch and blocks all advance. Advance-only:
    /// never moves the pin backward, never touches an unparseable
    /// (pin-everything) pin, and leaves the pin alone when no dependent
    /// is visible — the pin is set *before* the revert is recorded, and
    /// that window must not lose it. Without this, a standby that cannot
    /// admit (e.g. an ineffective cutover bounce) holds retention at its
    /// original base and the epoch list grows unbounded — one blob per
    /// cut, cluster-wide after a node event (observed live 2026-06-12:
    /// 23 epochs against K=6 in 18 minutes on one volume).
    pub fn advance_retention_pin(&mut self, volume_id: &str) -> bool {
        let Some(current) = self.retention_pin.as_deref() else {
            return false;
        };
        let Some(current_seq) = epoch_seq(volume_id, current) else {
            return false;
        };
        let mut needs: Vec<u64> = Vec::new();
        for r in &self.replicas {
            match r.sync_state {
                SyncState::Standby => {
                    match r.last_epoch.as_deref().and_then(|e| epoch_seq(volume_id, e)) {
                        Some(seq) => needs.push(seq),
                        None => return false, // unparseable mark: hold everything
                    }
                }
                SyncState::Stale => {
                    if let Some(base) = r.reverted_to.as_deref() {
                        match epoch_seq(volume_id, base) {
                            Some(seq) => needs.push(seq),
                            // "empty" (full build mid-flight) or
                            // unparseable: anchored, no advance.
                            None => return false,
                        }
                    }
                }
                SyncState::InSync => {}
            }
        }
        let Some(min_need) = needs.into_iter().min() else {
            return false;
        };
        if min_need <= current_seq {
            return false;
        }
        self.retention_pin = Some(epoch_name(volume_id, min_need));
        true
    }

    /// Highest epoch sequence number recorded for this volume (0 if none).
    /// The next cut uses this + 1, so a sequence number is never reused even
    /// after old epochs are retired.
    pub fn latest_epoch_seq(&self, volume_id: &str) -> u64 {
        self.epochs
            .iter()
            .filter_map(|e| epoch_seq(volume_id, &e.name))
            .max()
            .unwrap_or(0)
    }

    /// Name of the newest recorded epoch (by sequence number), if any —
    /// the target of every copy session (§11 lineage walk).
    pub fn latest_epoch(&self, volume_id: &str) -> Option<&str> {
        self.epochs
            .iter()
            .filter_map(|e| epoch_seq(volume_id, &e.name).map(|seq| (seq, e.name.as_str())))
            .max_by_key(|(seq, _)| *seq)
            .map(|(_, name)| name)
    }

    /// Name of the oldest recorded epoch, if any — the retention-pin anchor
    /// for a full build (§9-5): the lineage replay walks to the source's
    /// chain root, so nothing retained may retire mid-build.
    pub fn oldest_epoch(&self, volume_id: &str) -> Option<&str> {
        self.epochs
            .iter()
            .filter_map(|e| epoch_seq(volume_id, &e.name).map(|seq| (seq, e.name.as_str())))
            .min_by_key(|(seq, _)| *seq)
            .map(|(_, name)| name)
    }

    /// Record a tombstone for a deleted user snapshot whose copy could not
    /// be removed from every replica (§11 deletion). Only names strictly
    /// parseable as this volume's user snapshots are accepted — reaping is
    /// tombstone-driven and the tombstone set must never be able to name
    /// anything we don't own. Returns true if newly added.
    pub fn add_snapshot_tombstone(&mut self, volume_id: &str, name: &str) -> bool {
        if user_snapshot_ts(volume_id, name).is_none() {
            return false;
        }
        if self.deleted_snapshots.iter().any(|t| t == name) {
            return false;
        }
        self.deleted_snapshots.push(name.to_string());
        true
    }

    /// Drop a tombstone once every current replica has confirmed the copy
    /// is gone. Returns true if it was present.
    pub fn clear_snapshot_tombstone(&mut self, name: &str) -> bool {
        let before = self.deleted_snapshots.len();
        self.deleted_snapshots.retain(|t| t != name);
        self.deleted_snapshots.len() < before
    }

    /// Record a common epoch after its snapshot was cut on every in-sync
    /// replica: append the entry, advance current_epoch, and stamp
    /// last_epoch on the replicas that were cut AND are still in_sync when
    /// the record is written. A stale replica's last_epoch stays frozen at
    /// the last epoch it participated in. A replica planned in_sync can
    /// leave in_sync before the cut is recorded: marked stale, reverted,
    /// copied and made a standby at the previous epoch while the snapshots
    /// were taken. For a standby, last_epoch is the mark the chase and the
    /// final delta start from, so stamping the new epoch over it would skip
    /// the previous one (formal/FlintCatchupT.tla, CutStampsAll).
    /// Idempotent — the resourceVersion-guarded writer may re-apply.
    pub fn apply_epoch_cut(&mut self, epoch: &str, cut_lvol_uuids: &[String], now_rfc3339: &str) {
        if !self.epochs.iter().any(|e| e.name == epoch) {
            self.epochs.push(EpochEntry {
                name: epoch.to_string(),
                recorded_at: now_rfc3339.to_string(),
            });
        }
        self.current_epoch = Some(epoch.to_string());
        for rec in &mut self.replicas {
            if rec.sync_state == SyncState::InSync
                && cut_lvol_uuids.iter().any(|u| *u == rec.lvol_uuid)
            {
                rec.last_epoch = Some(epoch.to_string());
            }
        }
    }

    /// Drop retired epochs from the record, oldest-first, refusing to retire
    /// the current epoch, the pinned epoch or anything newer (§5 retention
    /// pinning — the pin may have appeared between plan and write, so this
    /// re-checks), or anything once an unparseable name is hit (epochs merge
    /// from the oldest end; skipping would break that discipline). Returns
    /// the names actually removed — node-side snapshot deletion is the GC
    /// pass's job, keyed off the updated record.
    pub fn retire_epochs(&mut self, volume_id: &str, names: &[String]) -> Vec<String> {
        let pin_seq = match &self.retention_pin {
            // An unparseable pin pins everything (conservative).
            Some(pin) => match epoch_seq(volume_id, pin) {
                Some(seq) => Some(seq),
                None => return Vec::new(),
            },
            None => None,
        };

        let mut retired = Vec::new();
        for name in names {
            if self.current_epoch.as_deref() == Some(name.as_str()) {
                break;
            }
            let Some(seq) = epoch_seq(volume_id, name) else { break };
            if let Some(pin) = pin_seq {
                if seq >= pin {
                    break;
                }
            }
            let before = self.epochs.len();
            self.epochs.retain(|e| e.name != *name);
            if self.epochs.len() < before {
                retired.push(name.clone());
            }
        }
        retired
    }
}

/// Common-epoch snapshot name: `epoch-<volume>-<seq>` (§5). The lvol name
/// limit is 63 chars: "epoch-" + a 40-char PV name + "-" + seq leaves 16
/// digits of headroom, far beyond any realistic sequence number.
pub fn epoch_name(volume_id: &str, seq: u64) -> String {
    crate::identity::epoch_snapshot_name(volume_id, seq)
}

/// Parse the sequence number out of one of this volume's epoch names.
/// None for anything else (other volumes' epochs, user snapshots) — callers
/// use this as the "is it ours" filter, so it must stay strict.
/// The lower of a base floor and a new revert base. [`FULL_BUILD_MARKER`]
/// is below every epoch, and so is anything that does not parse as one of
/// this volume's epochs (a floor that cannot be compared must not admit a
/// newer base).
pub fn lower_base(volume_id: &str, floor: Option<&str>, base: &str) -> String {
    let Some(floor) = floor else { return base.to_string() };
    match (epoch_seq(volume_id, floor), epoch_seq(volume_id, base)) {
        (Some(f), Some(b)) if b < f => base.to_string(),
        (Some(_), Some(_)) => floor.to_string(),
        (None, _) => floor.to_string(),
        (_, None) => base.to_string(),
    }
}

pub fn epoch_seq(volume_id: &str, name: &str) -> Option<u64> {
    let rest = name.strip_prefix("epoch-")?.strip_prefix(volume_id)?;
    let digits = rest.strip_prefix('-')?;
    if digits.is_empty() {
        return None;
    }
    digits.parse().ok()
}

/// Parse the timestamp/id suffix out of one of this volume's user snapshot
/// names (`snap_<volume>_<suffix>`, snapshot_csi.rs). None for anything
/// else — like `epoch_seq`, callers use this as the "is it ours" filter
/// (alignment and tombstone reaping must never touch foreign names), so it
/// must stay strict.
pub fn user_snapshot_ts(volume_id: &str, name: &str) -> Option<u64> {
    let rest = name.strip_prefix("snap_")?.strip_prefix(volume_id)?;
    let digits = rest.strip_prefix('_')?;
    if digits.is_empty() {
        return None;
    }
    digits.parse().ok()
}

/// Split a name-shaped CSI snapshot id (`snap_<volume>_<suffix>`) into its
/// volume id and suffix. Multi-replica snapshots use the NAME as the CSI
/// snapshot id (phase 5b) — there is one copy per replica, each with its
/// own uuid, so only the common name identifies the snapshot; conveniently
/// it also embeds the source volume. Single-replica snapshot ids are SPDK
/// uuids and never parse here.
pub fn parse_user_snapshot_id(snapshot_id: &str) -> Option<(&str, u64)> {
    let rest = snapshot_id.strip_prefix("snap_")?;
    let (volume_id, suffix) = rest.rsplit_once('_')?;
    if volume_id.is_empty() {
        return None;
    }
    suffix.parse().ok().map(|ts| (volume_id, ts))
}

/// The base bdev name `connect_to_nvmeof_target` produces for a remote
/// replica: "nvme_" + per-replica NQN with ':' and '.' mangled to '_', plus
/// the "n1" namespace suffix. Local replicas need no equivalent — an lvol
/// bdev's name is its uuid.
pub fn expected_remote_base_bdev(
    volume_id: &crate::identity::StorageId,
    replica_index: usize,
) -> String {
    let nqn = crate::identity::replica_export_nqn(volume_id, replica_index);
    format!("nvme_{}n1", nqn.replace(':', "_").replace('.', "_"))
}

/// In-sync replicas of `record` not backed by a configured base of `raid`
/// (a `bdev_raid_get_bdevs` entry), i.e. replicas newly missing acknowledged
/// writes. Returns None unless the raid is online: only an online raid
/// serves writes, so a CONFIGURING phantom or an offline leftover implies
/// nothing about replica data.
///
/// Only `in_sync` replicas are reported: a stale or standby replica is
/// already recorded as missing writes, and "not in the raid" is its expected
/// condition — reporting it would let the health monitor demote a chasing
/// standby back to stale on every tick (phase 4).
///
/// Matching is by set difference against the *healthy* bases — when a leg
/// fails on an online raid, SPDK nulls both the slot's name and uuid
/// (raid_bdev_free_base_bdev_resource), so the failed slot itself is
/// unidentifiable. A configured base matches a replica by uuid (lvols expose
/// their uuid as the bdev uuid, and the NVMe-oF target propagates the
/// backing bdev's uuid into the namespace, subsystem.c:2608), by name equal
/// to the lvol uuid (local base), or by the deterministic remote bdev name.
/// The *live* uuid is matched as well as the identity uuid: after a
/// catch-up revert the head carries `active_lvol_uuid`, and that is the
/// uuid a base admitted at reassembly (phase 4) exposes.
pub fn replicas_missing_from_raid(
    raid: &Value,
    volume_id: &str,
    record: &VolumeSyncRecord,
) -> Option<Vec<String>> {
    let state = raid.get("state").and_then(|s| s.as_str()).unwrap_or("unknown");
    if state != "online" {
        return None;
    }

    let configured = configured_bases(raid);

    // Callers hold whichever handle their path gave them (NodeStage, the
    // health monitor) — cross into the inner domain once, here.
    let sid = crate::identity::StorageId::of_handle(volume_id);
    let missing = record
        .replicas
        .iter()
        .enumerate()
        .filter(|(_, rec)| rec.sync_state == SyncState::InSync)
        .filter(|(index, rec)| {
            !configured.iter().any(|base| base_backs_replica(base, &sid, *index, rec))
        })
        .map(|(_, rec)| rec.lvol_uuid.clone())
        .collect();
    Some(missing)
}

/// The membership barrier's stale set (design §12, "The record shape, as
/// built"): in-sync replicas of `record` not backed by a *healthy* base of
/// `raid`, a configured base whose slot `lost_slots` does not name. A lost
/// base's removal waits for the very writes the barrier holds, so until the
/// confirm it still reads configured, and a plain set difference
/// ([`replicas_missing_from_raid`]) would leave it in sync. `base_bdevs_list`
/// is in slot order (SPDK writes it slot by slot). Err names a healthy base
/// that backs no replica of the record: the raid and the record disagree, and
/// nothing may be confirmed on that evidence.
pub fn replicas_unbacked_by_healthy_bases(
    raid: &Value,
    volume_id: &str,
    record: &VolumeSyncRecord,
    lost_slots: &[usize],
) -> Result<Vec<String>, String> {
    let sid = crate::identity::StorageId::of_handle(volume_id);
    let healthy: Vec<&Value> = raid
        .get("base_bdevs_list")
        .and_then(|b| b.as_array())
        .map(|bases| {
            bases
                .iter()
                .enumerate()
                .filter(|(slot, _)| !lost_slots.contains(slot))
                .filter(|(_, b)| b.get("is_configured").and_then(|c| c.as_bool()).unwrap_or(false))
                .map(|(_, b)| b)
                .collect()
        })
        .unwrap_or_default();

    for base in &healthy {
        let backs_one = record
            .replicas
            .iter()
            .enumerate()
            .any(|(index, rec)| base_backs_replica(base, &sid, index, rec));
        if !backs_one {
            return Err(format!(
                "healthy base {} of {} backs no replica of the sync record",
                base.get("name").and_then(|n| n.as_str()).unwrap_or("(unnamed)"),
                raid.get("name").and_then(|n| n.as_str()).unwrap_or("(raid)")
            ));
        }
    }

    Ok(record
        .replicas
        .iter()
        .enumerate()
        .filter(|(_, rec)| rec.sync_state == SyncState::InSync)
        .filter(|(index, rec)| !healthy.iter().any(|base| base_backs_replica(base, &sid, *index, rec)))
        .map(|(_, rec)| rec.lvol_uuid.clone())
        .collect())
}

/// The configured entries of a raid's `base_bdevs_list`.
fn configured_bases(raid: &Value) -> Vec<&Value> {
    raid.get("base_bdevs_list")
        .and_then(|b| b.as_array())
        .map(|bases| {
            bases
                .iter()
                .filter(|b| b.get("is_configured").and_then(|c| c.as_bool()).unwrap_or(false))
                .collect()
        })
        .unwrap_or_default()
}

/// Does `base` (a `base_bdevs_list` entry) carry replica `index`? By
/// identity or live uuid, by name equal to either (local base), or by
/// the deterministic remote bdev name. See [`replicas_missing_from_raid`].
fn base_backs_replica(
    base: &Value,
    sid: &crate::identity::StorageId,
    index: usize,
    rec: &ReplicaSyncRecord,
) -> bool {
    let uuid = base.get("uuid").and_then(|u| u.as_str()).unwrap_or("");
    let name = base.get("name").and_then(|n| n.as_str()).unwrap_or("");
    let live = rec.live_lvol_uuid();
    uuid == rec.lvol_uuid
        || uuid == live
        || name == rec.lvol_uuid
        || name == live
        || name == expected_remote_base_bdev(sid, index)
}

/// The configured base of `raid` that carries record replica `index`
/// (`rec`), by its base name, if the raid holds it.
pub fn raid_base_of_replica(
    raid: &Value,
    volume_id: &str,
    index: usize,
    rec: &ReplicaSyncRecord,
) -> Option<String> {
    let sid = crate::identity::StorageId::of_handle(volume_id);
    configured_bases(raid)
        .into_iter()
        .find(|base| base_backs_replica(base, &sid, index, rec))
        .and_then(|base| base.get("name").and_then(|n| n.as_str()).map(String::from))
}

/// Does `raid` hold record replica `index` (`rec`) as a configured base?
pub fn raid_holds_replica(
    raid: &Value,
    volume_id: &str,
    index: usize,
    rec: &ReplicaSyncRecord,
) -> bool {
    raid_base_of_replica(raid, volume_id, index, rec).is_some()
}

/// The record replicas `raid` holds as configured bases, by identity uuid:
/// the live raid's membership as the hot rejoin's source and tie checks
/// read it (formal/FlintCatchupN.tla, `members`).
pub fn configured_replicas(raid: &Value, volume_id: &str, record: &VolumeSyncRecord) -> Vec<String> {
    record
        .replicas
        .iter()
        .enumerate()
        .filter(|(index, rec)| raid_holds_replica(raid, volume_id, *index, rec))
        .map(|(_, rec)| rec.lvol_uuid.clone())
        .collect()
}

/// What a NodeUnstage may record from the raid it is about to delete
/// (design §5 "Source trust", the unstage capture).
#[derive(Debug, Clone, PartialEq)]
pub enum UnstageCapture {
    /// In-sync legs the raid does not hold as configured bases: they
    /// miss writes the raid acknowledged. Marked stale in one write.
    Mark(Vec<String>),
    /// Nothing may be written; the reason is for the log.
    Skip(String),
}

/// The unstage capture's verdict on `raid`, read after serving stopped
/// and before `bdev_raid_delete`. A clean unstage drains every write
/// first, so this base list is the volume's last observation of which
/// legs hold every acked write — the one the monitor's tick can miss.
///
/// The caller has checked that the attached VolumeAttachment names this
/// node. This checks the other half of "still the consumer": every
/// configured base is a leg of the record's writer set (a subset, not
/// equality — legs the raid lost are the point). A late unstage on a
/// former consumer holds a raid missing exactly the healthy legs fenced
/// off from it, and it must write nothing: so must any raid whose
/// configured bases are not all writers, or that is not online.
pub fn unstage_capture(raid: &Value, volume_id: &str, record: &VolumeSyncRecord) -> UnstageCapture {
    let state = raid.get("state").and_then(|s| s.as_str()).unwrap_or("unknown");
    if state != "online" {
        return UnstageCapture::Skip(format!("raid is {}, not online", state));
    }
    // No writer set (never assembled) leaves every base outside it.
    let writers = record.writer_uuids();
    let sid = crate::identity::StorageId::of_handle(volume_id);
    for base in configured_bases(raid) {
        let leg = record
            .replicas
            .iter()
            .enumerate()
            .find(|(index, rec)| base_backs_replica(base, &sid, *index, rec));
        let name = base.get("name").and_then(|n| n.as_str()).unwrap_or("?");
        match leg {
            None => {
                return UnstageCapture::Skip(format!(
                    "configured base {} is no replica of the record",
                    name
                ))
            }
            Some((_, rec)) if !writers.contains(&rec.lvol_uuid) => {
                return UnstageCapture::Skip(format!(
                    "configured base {} is replica {}, outside the writer set",
                    name, rec.lvol_uuid
                ))
            }
            Some(_) => {}
        }
    }
    UnstageCapture::Mark(replicas_missing_from_raid(raid, volume_id, record).unwrap_or_default())
}

/// The PV that holds a volume's replica record. RWX/ROX volumes stage
/// through a synthetic PV whose volumeHandle is "nfs-server-<volume>"
/// (rwx_nfs.rs); the replicas — and therefore the sync record — live on the
/// user volume's PV. Everything keyed off a volumeHandle (NodeStage, the
/// health monitor's raid-name strip) must resolve through this before
/// touching the record.
pub fn record_pv_name(volume_id: &str) -> &str {
    crate::identity::storage_id_of_handle(volume_id)
}

/// Volume-expansion belt (F43 ordering constraint, C2): replicas from the
/// authoritative identity list whose sync record is missing or not
/// `in_sync`. Growing while a leg lags makes the raid grow on the serving
/// legs only; the lagging leg then returns undersized, and although the
/// leg-size admission guard (F43 item #8) refuses it loudly, the volume is
/// left needing a full re-placement — so the expand path refuses up front
/// instead. A replica mid-hot-rejoin sits in stale/standby and is refused
/// here too (its head is an esnap clone mid-localization; growing under it
/// belongs to nobody's choreography). Pure; callers decide severity.
pub fn replicas_not_in_sync(record: &VolumeSyncRecord, replicas: &[ReplicaInfo]) -> Vec<String> {
    replicas
        .iter()
        .filter_map(|r| match record.get(&r.lvol_uuid) {
            Some(rec) if rec.sync_state == SyncState::InSync => None,
            Some(rec) => Some(format!(
                "{} on {} is {}",
                r.lvol_uuid,
                r.node_name,
                rec.sync_state.as_str()
            )),
            None => Some(format!("{} on {} has no sync record", r.lvol_uuid, r.node_name)),
        })
        .collect()
}

/// `Some(parent_pv_name)` when this PV is the synthetic backing PV behind an
/// RWX volume's NFS server (volumeHandle `nfs-server-<parent>`). The backing
/// PV carries the same replica volumeAttributes as the parent, so every
/// control-plane orchestrator that iterates "flint multi-replica PVs" would
/// otherwise run a second, alias-named control stream (epochs, sync record,
/// catch-up) against the same lvols — the two streams corrupt each other's
/// snapshot lineage. Orchestrators must skip these and key everything on the
/// parent PV; the node-side data plane (stage, export, raid names) keys on
/// the synthetic volumeHandle.
pub fn nfs_backing_parent(pv: &PersistentVolume) -> Option<String> {
    let handle = pv.spec.as_ref()?.csi.as_ref()?.volume_handle.as_str();
    handle
        .strip_prefix("nfs-server-")
        .map(|parent| parent.to_string())
}

/// Why the export-rehydration pass treats a PV as NFS-served (its VAs are
/// NFS clients, not block consumers), or `None` for a block-consumed PV.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NfsServedBy {
    /// [`is_nfs_shared_pv`]: RWX or ROX access modes.
    AccessModes,
    /// The PV's modes read as block, but a synthetic backing PV
    /// (`nfs-server-<its handle>`) exists, so ControllerPublish did route it
    /// through an NFS server. Classification and routing disagree: a safety
    /// net, never expected to fire.
    BackingPv,
}

/// The rehydration pass's NFS test: [`is_nfs_shared_pv`], backed by the
/// independent evidence of a backing PV. `backed` holds the parent handle
/// of every backing PV in the same listing ([`nfs_backing_parent`]). The
/// pass rewrites export host lists, so a misclassified user PV there cuts
/// the NFS server off from its disk: it gets a second signal.
pub fn nfs_served_by(
    pv: &PersistentVolume,
    backed: &std::collections::HashSet<String>,
) -> Option<NfsServedBy> {
    if is_nfs_shared_pv(pv) {
        return Some(NfsServedBy::AccessModes);
    }
    if nfs_backing_parent(pv).is_some() {
        return None;
    }
    let handle = pv.spec.as_ref()?.csi.as_ref()?.volume_handle.as_str();
    backed.contains(handle).then_some(NfsServedBy::BackingPv)
}

/// A user PV that flint serves through an NFS server pod: ReadWriteMany
/// AND ReadOnlyMany (flint's only shared implementation is the NFS path;
/// ControllerPublish routes both there). Its consumers NFS-mount it: a
/// workload node holds a VolumeAttachment but never connects the block
/// device or assembles a raid. The one block consumer is the NFS server's
/// node, staged through the synthetic backing PV (handle `nfs-server-…`,
/// RWO, so never NFS-shared itself). Every export, raid-presence and
/// consumer decision keyed on this PV's attachments is structurally wrong
/// and must use the backing PV instead.
///
/// This is the CSI RPCs' own classification
/// ([`crate::identity::RoleResolver::role_from_modes`]). Until 2026-12-08
/// the background loops used an RWX-only check, so a ROX volume's reader
/// attachments read as block consumers: the export rehydration pass fenced
/// the volume's NVMe-oF export to a reader's node and removed the NFS
/// server's own node, cutting the server off from its disk.
pub fn is_nfs_shared_pv(pv: &PersistentVolume) -> bool {
    if nfs_backing_parent(pv).is_some() {
        return false;
    }
    let modes = pv
        .spec
        .as_ref()
        .and_then(|s| s.access_modes.as_deref())
        .unwrap_or(&[]);
    matches!(
        crate::identity::RoleResolver::role_from_modes(modes),
        crate::identity::Role::NfsShared { .. }
    )
}

/// The authoritative replica-identity JSON for this PV: the re-placement
/// override annotation when present (identity swapped after permanent node
/// loss, U11), else the immutable CreateVolume attribute.
/// Pure: may the stage's forced-stale fallback admit this stale leg? Never a
/// hot-rejoin artifact or a leg under a live maintenance mark (the 07-29
/// StaleFloor guards), and — 2026-10-27 — never a head that does not hold
/// the volume's lineage ([`ReplicaSyncRecord::head_not_built`]). A leg with
/// no record entry keeps the legacy answer (admissible). It gates the
/// fallback's last-resort serve (one admitted leg serving alone; see
/// [`forced_stale_quota`] for when, and how many).
pub fn forced_stale_admissible(rec: Option<&ReplicaSyncRecord>, now_rfc3339: &str) -> bool {
    match rec {
        None => true,
        Some(r) => r.hot_rejoin.is_none() && !r.maint_drain_live(now_rfc3339) && !r.head_not_built(),
    }
}

/// Pure: how many stale legs may the stage's forced-stale fallback admit
/// when `attached` legs (in-sync, or standbys the stage equalized) are
/// already in the assembly? One, and only when none is; else none.
///
/// raid1 spreads reads across its members, so a stale member beside an
/// attached one serves neither image. On EC2 (2026-12-07, a 2-replica
/// filesystem volume restaged right after one leg was recorded stale) the
/// stage's `fsck -fp` read the root directory from the in-sync leg and the
/// inode table from the stale one (whose copy predates those inodes),
/// CLEARED all 201 entries, and raid1 wrote that repair to BOTH legs: the
/// in-sync copy lost every file. The fallback filled to two bases because
/// assembly once needed two; since ea948edb (2026-07-17) one attached leg
/// assembles alone, so filling to two only ever mixed. With nothing attached, ONE
/// stale leg serving alone is a consistent older image (its missed tail is
/// the evented availability trade); a second stale leg would mix again.
pub fn forced_stale_quota(attached: usize) -> usize {
    if attached == 0 {
        1
    } else {
        0
    }
}

/// The lvol uuids a CreateVolume seeded STALE ([`SEEDED_STALE_ATTRIBUTE`]),
/// empty when the attribute is absent.
pub fn seeded_stale_from_pv(pv: &PersistentVolume) -> Vec<String> {
    pv.spec
        .as_ref()
        .and_then(|s| s.csi.as_ref())
        .and_then(|c| c.volume_attributes.as_ref())
        .and_then(|a| a.get(SEEDED_STALE_ATTRIBUTE))
        .map(|v| {
            v.split(',')
                .map(str::trim)
                .filter(|u| !u.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub fn raw_replicas_json(pv: &PersistentVolume) -> Option<&String> {
    if let Some(j) = pv
        .metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(REPLICAS_OVERRIDE_ANNOTATION))
    {
        return Some(j);
    }
    pv.spec
        .as_ref()?
        .csi
        .as_ref()?
        .volume_attributes
        .as_ref()?
        .get(REPLICAS_ATTRIBUTE)
}

/// Extract the replica identity list from a PV (override-aware).
/// Ok(None) for single-replica volumes (no sync record applies).
pub fn replicas_from_pv(
    pv: &PersistentVolume,
) -> Result<Option<Vec<ReplicaInfo>>, Box<dyn std::error::Error + Send + Sync>> {
    let attrs = pv
        .spec
        .as_ref()
        .ok_or("PV has no spec")?
        .csi
        .as_ref()
        .ok_or("PV has no CSI spec")?
        .volume_attributes
        .as_ref()
        .ok_or("PV has no volumeAttributes")?;

    let replica_count = attrs
        .get(REPLICA_COUNT_ATTRIBUTE)
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(1);
    if replica_count <= 1 {
        return Ok(None);
    }

    let replicas_json =
        raw_replicas_json(pv).ok_or("Multi-replica volume missing replicas attribute")?;
    let replicas: Vec<ReplicaInfo> = serde_json::from_str(replicas_json)?;
    Ok(Some(replicas))
}

/// The record a PV with no readable sync record stands for: every leg in
/// sync but a restore's seeded-stale legs. `update_sync_record` writes it
/// on the volume's first transition; [`record_or_initial`] reads it.
fn initial_from_pv(pv: &PersistentVolume, replicas: &[ReplicaInfo]) -> VolumeSyncRecord {
    VolumeSyncRecord::initial_seeded(replicas, &seeded_stale_from_pv(pv), &now_rfc3339())
}

/// The sync record a reader acts on: the PV's annotation, or, when it is
/// absent or unparseable, the initial record that the volume's first
/// transition writes ([`update_sync_record`]). A replicated volume that has
/// never been staged has no annotation yet: CreateVolume's seed is best
/// effort and usually runs before the provisioner has written the PV.
/// Ok(None) for a single-replica PV; Err when its replica list is unreadable.
pub fn record_or_initial(
    pv: &PersistentVolume,
) -> Result<Option<VolumeSyncRecord>, Box<dyn std::error::Error + Send + Sync>> {
    let Some(replicas) = replicas_from_pv(pv)? else {
        return Ok(None);
    };
    let parsed = pv
        .metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(SYNC_STATE_ANNOTATION))
        .and_then(|s| VolumeSyncRecord::from_annotation(s).ok());
    Ok(Some(parsed.unwrap_or_else(|| initial_from_pv(pv, &replicas))))
}

/// Read-modify-write the volume's sync record. Loads the record from the PV
/// annotation (synthesizing the initial record from volumeAttributes when
/// absent or unparseable), reconciles membership, applies `mutate`, and
/// patches it back guarded by resourceVersion — a concurrent writer costs a
/// conflict retry, never a lost transition. `mutate` may therefore run more
/// than once and must be idempotent. Ok(None) for single-replica volumes.
pub async fn update_sync_record<F>(
    client: &kube::Client,
    volume_id: &str,
    mut mutate: F,
) -> Result<Option<VolumeSyncRecord>, Box<dyn std::error::Error + Send + Sync>>
where
    F: FnMut(&mut VolumeSyncRecord),
{
    const MAX_ATTEMPTS: usize = 3;
    let pvs: Api<PersistentVolume> = Api::all(client.clone());
    // RWX synthetic handles ("nfs-server-<vol>") resolve to the user PV.
    let volume_id = record_pv_name(volume_id);

    for attempt in 1..=MAX_ATTEMPTS {
        let pv = pvs.get(volume_id).await?;
        let Some(replicas) = replicas_from_pv(&pv)? else {
            return Ok(None);
        };

        let annotation = pv
            .metadata
            .annotations
            .as_ref()
            .and_then(|a| a.get(SYNC_STATE_ANNOTATION));
        let parsed = annotation.map(|s| VolumeSyncRecord::from_annotation(s));
        if let Some(Err(e)) = &parsed {
            warn!(
                volume_id, error = %e,
                "[REPLICA_SYNC] Unparseable sync record annotation — rebuilding from volumeAttributes"
            );
        }
        let baseline = parsed.and_then(|p| p.ok());
        let mut record = baseline.clone().unwrap_or_else(|| initial_from_pv(&pv, &replicas));
        record.reconcile_membership(&replicas);
        mutate(&mut record);

        if baseline.as_ref() == Some(&record) {
            return Ok(Some(record));
        }

        // resourceVersion in a merge patch makes the API server reject the
        // write if the PV changed since our read.
        let patch = json!({
            "metadata": {
                "resourceVersion": pv.metadata.resource_version,
                "annotations": { SYNC_STATE_ANNOTATION: record.to_annotation() }
            }
        });
        match pvs
            .patch(volume_id, &PatchParams::default(), &Patch::Merge(&patch))
            .await
        {
            Ok(_) => return Ok(Some(record)),
            Err(kube::Error::Api(ae)) if ae.code == 409 && attempt < MAX_ATTEMPTS => {
                debug!(volume_id, attempt, "[REPLICA_SYNC] Sync record write conflict — retrying");
                continue;
            }
            Err(e) => return Err(format!("Failed to patch sync record: {}", e).into()),
        }
    }
    Err(format!(
        "Sync record for {} did not converge after {} attempts",
        volume_id, MAX_ATTEMPTS
    )
    .into())
}

/// Best-effort Kubernetes event attached to a PV (shared by the node agent's
/// health monitor and the driver's NodeStage path).
pub async fn emit_pv_event(
    client: &kube::Client,
    reporting_instance: &str,
    pv_name: &str,
    event_type: &str,
    reason: &str,
    message: &str,
) {
    use k8s_openapi::api::core::v1::Event;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::{MicroTime, ObjectMeta};
    use kube::api::PostParams;

    let pv_name = record_pv_name(pv_name);
    let now_nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let event = Event {
        metadata: ObjectMeta {
            // Unique-enough name; events are best effort
            name: Some(format!("{}.{:x}", pv_name, now_nanos)),
            namespace: Some("default".to_string()),
            ..Default::default()
        },
        involved_object: k8s_openapi::api::core::v1::ObjectReference {
            api_version: Some("v1".to_string()),
            kind: Some("PersistentVolume".to_string()),
            name: Some(pv_name.to_string()),
            ..Default::default()
        },
        type_: Some(event_type.to_string()),
        reason: Some(reason.to_string()),
        message: Some(message.to_string()),
        reporting_component: Some("disk.chert.us/node-agent".to_string()),
        reporting_instance: Some(reporting_instance.to_string()),
        event_time: Some(MicroTime(k8s_openapi::jiff::Timestamp::now())),
        action: Some("HealthCheck".to_string()),
        ..Default::default()
    };

    let events: Api<Event> = Api::namespaced(client.clone(), "default");
    if let Err(e) = events.create(&PostParams::default(), &event).await {
        debug!(pv_name, error = %e, "[REPLICA_SYNC] Failed to emit event (non-fatal)");
    }
}

/// ── Chain generation (contract R1, wave-2 item 9) ──────────────────────
/// A monotonic per-volume authority counter in its OWN annotation key —
/// deliberately separate from the sync record, whose unparseable-rebuild
/// path silently resets to initial (a corrupt record write must not reset
/// the generation). Bumped BEFORE any authority change (ControllerPublish
/// attach grant); multi-step destructive flows capture it at decision time
/// and re-check before commit — a bump in between means the authority
/// changed under them and the destruction is refused (C3's TOCTOU closure:
/// correctness rests on this CAS token, clocks only affect availability).
pub const CHAIN_GEN_ANNOTATION: &str = "chert.us/chain-gen";

/// Pure bump rule: absent → 1; parseable → +1; corrupt → refuse (fail
/// closed — a corrupted authority counter is manual-intervention territory,
/// never silently re-minted).
pub fn next_chain_generation(current: Option<&str>) -> Result<u64, String> {
    match current {
        None => Ok(1),
        Some(s) => s
            .trim()
            .parse::<u64>()
            .map(|g| g.saturating_add(1))
            .map_err(|_| format!("chain-gen annotation is corrupt ({s:?}) — refusing to re-mint")),
    }
}

pub async fn read_chain_generation(
    client: &kube::Client,
    volume_id: &str,
) -> Result<Option<u64>, String> {
    use k8s_openapi::api::core::v1::PersistentVolume;
    let pvs: kube::Api<PersistentVolume> = kube::Api::all(client.clone());
    let pv = pvs
        .get(record_pv_name(volume_id))
        .await
        .map_err(|e| format!("chain-gen read: PV get failed: {e}"))?;
    match pv
        .metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(CHAIN_GEN_ANNOTATION))
    {
        None => Ok(None),
        Some(s) => s
            .trim()
            .parse::<u64>()
            .map(Some)
            .map_err(|_| format!("chain-gen annotation is corrupt ({s:?})")),
    }
}

/// Bump with resourceVersion CAS + bounded backoff (C5: 3 bare attempts is
/// thin for a write that gates attach grants — this one backs off).
pub async fn bump_chain_generation(
    client: &kube::Client,
    volume_id: &str,
) -> Result<u64, String> {
    use k8s_openapi::api::core::v1::PersistentVolume;
    use kube::api::{Patch, PatchParams};
    let pvs: kube::Api<PersistentVolume> = kube::Api::all(client.clone());
    let pv_name = record_pv_name(volume_id);
    for attempt in 0..5u32 {
        let pv = pvs
            .get(pv_name)
            .await
            .map_err(|e| format!("chain-gen bump: PV get failed: {e}"))?;
        let current = pv
            .metadata
            .annotations
            .as_ref()
            .and_then(|a| a.get(CHAIN_GEN_ANNOTATION))
            .map(|s| s.as_str());
        let next = next_chain_generation(current)?;
        let rv = pv.metadata.resource_version.clone();
        let patch = serde_json::json!({
            "metadata": {
                "resourceVersion": rv,
                "annotations": { CHAIN_GEN_ANNOTATION: next.to_string() }
            }
        });
        match pvs
            .patch(pv_name, &PatchParams::default(), &Patch::Merge(&patch))
            .await
        {
            Ok(_) => return Ok(next),
            Err(kube::Error::Api(ae)) if ae.code == 409 => {
                tokio::time::sleep(std::time::Duration::from_millis(50 * (1 << attempt))).await;
                continue;
            }
            Err(e) => return Err(format!("chain-gen bump: patch failed: {e}")),
        }
    }
    Err("chain-gen bump: CAS contention exhausted 5 attempts".to_string())
}

pub fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn replica(node: &str, uuid: &str) -> ReplicaInfo {
        ReplicaInfo {
            node_name: node.to_string(),
            node_uid: format!("uid-{}", node),
            disk_pci_address: "0000:00:1e.0".to_string(),
            lvol_uuid: uuid.to_string(),
            lvol_name: format!("lvol-{}", uuid),
            lvs_name: "lvs0".to_string(),
            nqn: None,
            target_ip: None,
            target_port: None,
            health: "online".to_string(),
        }
    }

    fn three_replica_record() -> VolumeSyncRecord {
        VolumeSyncRecord::initial(&[
            replica("node-a", "uuid-a"),
            replica("node-b", "uuid-b"),
            replica("node-c", "uuid-c"),
        ])
    }

    // ── the source tie and the base floor (FlintCatchupN, 2026-10-28) ───

    fn ep(seq: u64) -> String {
        epoch_name("vol1", seq)
    }

    /// b stale at t1, reverted to epoch 4 (floor 4), copied from a, standby
    /// at t2 through epoch 5.
    fn b_standby_from_a() -> VolumeSyncRecord {
        let mut r = three_replica_record();
        r.mark_stale("uuid-b", "leg failed", "t1");
        assert!(r.apply_revert("vol1", "uuid-b", &ep(4), "uuid-b-v2"));
        assert!(r.note_copy_source("uuid-b", "uuid-a"));
        r.mark_standby("uuid-b", &ep(5), "caught up", "t2");
        r
    }

    #[test]
    fn a_demoted_standby_keeps_its_since_and_floor_and_must_revert() {
        let mut r = b_standby_from_a();
        assert!(r.mark_stale("uuid-b", "source tie broken", "t3"));
        let b = r.get("uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::Stale);
        // Keeps `since` (the model's Demote). Not a safety property on its
        // own: the floor is what bounds the next base (see mark_stale).
        assert_eq!(b.since.as_deref(), Some("t2"));
        assert!(b.must_revert, "the next catch-up must revert, not resume");
        assert_eq!(b.reverted_to.as_deref(), Some(ep(4).as_str()));
        assert!(b.head_not_built(), "a demoted head stays out of the forced-stale fallback");
        assert_eq!(b.base_floor.as_deref(), Some(ep(4).as_str()));
        assert!(b.copied_from.is_empty());
    }

    #[test]
    fn stale_to_stale_changes_nothing() {
        // A repeated monitor mark mid-copy must not clear the list while the
        // revert marker stays: a resume would then skip that source.
        let mut r = three_replica_record();
        r.mark_stale("uuid-b", "leg failed", "t1");
        r.apply_revert("vol1", "uuid-b", &ep(4), "uuid-b-v2");
        r.note_copy_source("uuid-b", "uuid-a");
        let before = r.get("uuid-b").unwrap().clone();
        assert!(!r.mark_stale("uuid-b", "raid leg missing again", "t9"));
        assert_eq!(r.get("uuid-b").unwrap(), &before);
    }

    #[test]
    fn in_sync_ends_the_episode_and_a_new_one_starts_clean() {
        let mut r = b_standby_from_a();
        r.mark_in_sync("uuid-b", &ep(6), "admitted", "t3");
        let b = r.get("uuid-b").unwrap();
        assert!(b.copied_from.is_empty() && b.base_floor.is_none() && !b.must_revert);
        r.mark_stale("uuid-b", "leg failed again", "t4");
        let b = r.get("uuid-b").unwrap();
        assert_eq!(b.since.as_deref(), Some("t4"), "a new episode stamps since");
        assert!(b.base_floor.is_none() && b.copied_from.is_empty() && !b.must_revert);
    }

    #[test]
    fn the_floor_is_the_min_over_the_episodes_reverts() {
        let mut r = three_replica_record();
        r.mark_stale("uuid-b", "leg failed", "t1");
        let floor = |r: &VolumeSyncRecord| r.get("uuid-b").unwrap().base_floor.clone();
        r.apply_revert("vol1", "uuid-b", &ep(5), "h1");
        assert_eq!(floor(&r), Some(ep(5)));
        r.apply_revert("vol1", "uuid-b", &ep(4), "h2");
        assert_eq!(floor(&r), Some(ep(4)));
        // A later revert to a NEWER base must not raise it: a full build in
        // between can align a copy under that name.
        r.apply_revert("vol1", "uuid-b", &ep(6), "h3");
        assert_eq!(floor(&r), Some(ep(4)));
        r.apply_revert("vol1", "uuid-b", FULL_BUILD_MARKER, "h4");
        assert_eq!(floor(&r), Some(FULL_BUILD_MARKER.to_string()));
        r.apply_revert("vol1", "uuid-b", &ep(3), "h5");
        assert_eq!(floor(&r), Some(FULL_BUILD_MARKER.to_string()), "nothing is below a full build");
        // The revert itself clears the list and the demotion flag.
        r.note_copy_source("uuid-b", "uuid-a");
        r.get_mut_for_tests("uuid-b").must_revert = true;
        r.apply_revert("vol1", "uuid-b", &ep(3), "h6");
        let b = r.get("uuid-b").unwrap();
        assert!(b.copied_from.is_empty() && !b.must_revert);
    }

    #[test]
    fn lower_base_orders_epochs_with_full_build_and_garbage_lowest() {
        assert_eq!(lower_base("vol1", None, &ep(5)), ep(5));
        assert_eq!(lower_base("vol1", Some(&ep(5)), &ep(4)), ep(4));
        assert_eq!(lower_base("vol1", Some(&ep(4)), &ep(5)), ep(4));
        assert_eq!(lower_base("vol1", Some(&ep(4)), FULL_BUILD_MARKER), FULL_BUILD_MARKER);
        assert_eq!(lower_base("vol1", Some(FULL_BUILD_MARKER), &ep(2)), FULL_BUILD_MARKER);
        assert_eq!(lower_base("vol1", Some("garbage"), &ep(2)), "garbage");
        assert_eq!(lower_base("vol1", Some(&ep(2)), "epoch-other-vol-1"), "epoch-other-vol-1");
    }

    #[test]
    fn the_tie_holds_only_while_every_source_vouches() {
        let attached = vec!["uuid-a".to_string(), "uuid-c".to_string()];
        let r = b_standby_from_a();
        assert_eq!(r.source_tie_broken("uuid-b", &attached), None);

        // Not attached to this assembly.
        let only_c = vec!["uuid-c".to_string()];
        let why = r.source_tie_broken("uuid-b", &only_c).unwrap();
        assert!(why.contains("uuid-a") && why.contains("not attached"), "{}", why);

        // Marked stale (the record caught up with its lag).
        let mut s = r.clone();
        s.mark_stale("uuid-a", "leg failed", "t5");
        assert!(s.source_tie_broken("uuid-b", &attached).unwrap().contains("is stale"));

        // Stale and back in sync since the copy: `since` moved.
        s.mark_in_sync("uuid-a", &ep(6), "admitted", "t6");
        let why = s.source_tie_broken("uuid-b", &attached).unwrap();
        assert!(why.contains("marked stale after the copy"), "{}", why);

        // A new head (only a revert does that).
        let mut h = r.clone();
        h.get_mut_for_tests("uuid-a").active_lvol_uuid = Some("uuid-a-v2".to_string());
        assert!(h.source_tie_broken("uuid-b", &attached).unwrap().contains("new head"));
    }

    #[test]
    fn a_source_is_listed_once_per_state_it_was_copied_in() {
        let mut r = b_standby_from_a();
        assert!(!r.note_copy_source("uuid-b", "uuid-a"), "same source, same state: listed once");
        r.mark_stale("uuid-a", "leg failed", "t5");
        r.mark_in_sync("uuid-a", &ep(6), "admitted", "t6");
        assert!(r.note_copy_source("uuid-b", "uuid-a"), "a later copy from it is a new entry");
        assert_eq!(r.get("uuid-b").unwrap().copied_from.len(), 2);
        assert!(!r.note_copy_source("uuid-b", "uuid-zzz"), "unknown source");
    }

    // ── expansion belt (v1.21.0) ─────────────────────────────────────────

    #[test]
    fn expansion_belt_flags_lagging_and_unrecorded_replicas() {
        let mut r = three_replica_record();
        let ids = [
            replica("node-a", "uuid-a"),
            replica("node-b", "uuid-b"),
            replica("node-c", "uuid-c"),
        ];
        // Freshly seeded record: everything in_sync, belt passes.
        assert!(replicas_not_in_sync(&r, &ids).is_empty());
        // A stale leg is named with its state and node.
        r.mark_stale("uuid-b", "leg failed", "t1");
        let lagging = replicas_not_in_sync(&r, &ids);
        assert_eq!(lagging.len(), 1);
        assert!(lagging[0].contains("uuid-b") && lagging[0].contains("stale"));
        // Standby (caught up, not yet admitted) still refuses — the raid
        // has not re-admitted the leg, so a grow would skip it.
        r.mark_standby("uuid-b", "epoch-1", "caught up; chasing epochs", "t2");
        assert_eq!(replicas_not_in_sync(&r, &ids).len(), 1);
        // An identity the record has never seen counts as lagging, not as
        // a pass — absence of evidence refuses.
        let unknown = [replica("node-d", "uuid-d")];
        let missing = replicas_not_in_sync(&r, &unknown);
        assert_eq!(missing.len(), 1);
        assert!(missing[0].contains("no sync record"));
    }

    // ── F36c writer set ──────────────────────────────────────────────────

    #[test]
    fn writer_set_starts_absent_and_stamps_wholesale() {
        let mut r = three_replica_record();
        assert!(r.writer_set.is_none());
        assert!(r.writer_uuids().is_empty());
        assert!(r.set_writer_set(
            &["uuid-b".to_string(), "uuid-a".to_string(), "uuid-b".to_string()],
            "t1"
        ));
        assert_eq!(r.writer_uuids(), &["uuid-a".to_string(), "uuid-b".to_string()]);
        // Same membership again: no change, `since` keeps the original stamp.
        assert!(!r.set_writer_set(&["uuid-a".to_string(), "uuid-b".to_string()], "t2"));
        assert_eq!(r.writer_set.as_ref().unwrap().since, "t1");
        // New membership re-stamps.
        assert!(r.set_writer_set(&["uuid-a".to_string()], "t3"));
        assert_eq!(r.writer_set.as_ref().unwrap().since, "t3");
    }

    #[test]
    fn mark_stale_is_the_only_writer_set_removal_path() {
        let mut r = three_replica_record();
        r.set_writer_set(&["uuid-a".to_string(), "uuid-b".to_string()], "t1");
        // Stale leg leaves the serving set; return value stays
        // transition-only.
        assert!(r.mark_stale("uuid-b", "leg failed", "t2"));
        assert_eq!(r.writer_uuids(), &["uuid-a".to_string()]);
        // Idempotent re-mark: no transition, set unchanged.
        assert!(!r.mark_stale("uuid-b", "leg failed again", "t3"));
        assert_eq!(r.writer_uuids(), &["uuid-a".to_string()]);
    }

    #[test]
    fn mark_in_sync_grows_the_writer_set_but_never_creates_it() {
        let mut r = three_replica_record();
        // No writer set stamped yet: admission must NOT invent one (the
        // gate stays inert until an assembly stamps membership).
        r.mark_stale("uuid-b", "leg failed", "t1");
        assert!(r.mark_in_sync("uuid-b", &epoch_name("vol1", 3), "admitted", "t2"));
        assert!(r.writer_set.is_none());
        // With a stamped set, live-grow admission joins it.
        r.set_writer_set(&["uuid-a".to_string()], "t3");
        r.mark_stale("uuid-c", "leg failed", "t4");
        assert!(r.mark_in_sync("uuid-c", &epoch_name("vol1", 4), "admitted", "t5"));
        assert_eq!(
            r.writer_uuids(),
            &["uuid-a".to_string(), "uuid-c".to_string()]
        );
    }

    #[test]
    fn reconcile_membership_never_touches_the_writer_set() {
        // C2 laundering pin: membership drift (a bad replicas-override
        // write, an intent bug) must not silently drop a writer and silence
        // the F36c gate. Only the replacement flow prunes.
        let mut r = three_replica_record();
        r.set_writer_set(&["uuid-a".to_string(), "uuid-b".to_string()], "t1");
        let changed = r.reconcile_membership(&[
            replica("node-a", "uuid-a"),
            replica("node-d", "uuid-d"),
            replica("node-c", "uuid-c"),
        ]);
        assert!(changed);
        assert_eq!(
            r.writer_uuids(),
            &["uuid-a".to_string(), "uuid-b".to_string()],
            "uuid-b left membership but must remain a writer until replacement prunes it"
        );
    }

    #[test]
    fn replacement_prune_is_the_only_writer_set_exit_besides_mark_stale() {
        let mut r = three_replica_record();
        r.set_writer_set(&["uuid-a".to_string(), "uuid-b".to_string()], "t1");
        assert!(r.prune_writers_for_replacement(&["uuid-b".to_string()]));
        assert_eq!(r.writer_uuids(), &["uuid-a".to_string()]);
        // Idempotent: pruning an absent uuid is a no-op.
        assert!(!r.prune_writers_for_replacement(&["uuid-b".to_string()]));
        // No writer set at all: no-op, no panic.
        let mut fresh = three_replica_record();
        assert!(!fresh.prune_writers_for_replacement(&["uuid-a".to_string()]));
    }

    #[test]
    fn reconcile_membership_enters_new_identities_stale() {
        // C2 laundering pin: an unknown identity appearing in membership must
        // NOT be trusted — it reaches in_sync only via the fenced final-delta
        // admission. The old in_sync default let one membership write launder
        // an arbitrary lvol into the trusted set with zero copies.
        let mut r = three_replica_record();
        let changed = r.reconcile_membership(&[
            replica("node-a", "uuid-a"),
            replica("node-d", "uuid-d"),
            replica("node-c", "uuid-c"),
        ]);
        assert!(changed);
        let entered = r.get("uuid-d").expect("new identity present");
        assert_eq!(entered.sync_state, SyncState::Stale);
        assert!(entered.reason.as_deref().unwrap_or("").contains("fenced admission"));
        // Known identities keep their states untouched.
        assert_eq!(r.get("uuid-a").unwrap().sync_state, SyncState::InSync);
    }

    #[test]
    fn writer_set_survives_annotation_roundtrip_and_old_records_parse() {
        let mut r = three_replica_record();
        r.set_writer_set(&["uuid-a".to_string()], "t1");
        let parsed = VolumeSyncRecord::from_annotation(&r.to_annotation()).unwrap();
        assert_eq!(parsed, r);
        // A pre-F36c record (no writer_set key) still parses, gate inert.
        let old = three_replica_record().to_annotation();
        assert!(!old.contains("writer_set"));
        let parsed = VolumeSyncRecord::from_annotation(&old).unwrap();
        assert!(parsed.writer_set.is_none());
    }

    fn pv_with(handle: &str, access_modes: &[&str]) -> PersistentVolume {
        use k8s_openapi::api::core::v1::{CSIPersistentVolumeSource, PersistentVolumeSpec};
        PersistentVolume {
            spec: Some(PersistentVolumeSpec {
                access_modes: Some(access_modes.iter().map(|s| s.to_string()).collect()),
                csi: Some(CSIPersistentVolumeSource {
                    driver: "disk.csi.chert.us".to_string(),
                    volume_handle: handle.to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn initial_seeded_enters_the_listed_legs_stale_and_the_rest_in_sync() {
        let replicas = vec![
            replica("n1", "u1"),
            replica("n2", "u2"),
            replica("n3", "u3"),
        ];
        let record = VolumeSyncRecord::initial_seeded(
            &replicas,
            &["u2".to_string(), "u3".to_string(), "unknown".to_string()],
            "2026-10-27T21:00:00Z",
        );
        let states: Vec<(&str, SyncState)> =
            record.replicas.iter().map(|r| (r.lvol_uuid.as_str(), r.sync_state.clone())).collect();
        assert_eq!(
            states,
            vec![("u1", SyncState::InSync), ("u2", SyncState::Stale), ("u3", SyncState::Stale)]
        );
        let u2 = record.get("u2").unwrap();
        assert_eq!(u2.reason.as_deref(), Some(SEEDED_STALE_REASON));
        assert_eq!(u2.since.as_deref(), Some("2026-10-27T21:00:00Z"));
        assert!(record.epochs.is_empty());
        // No list: exactly the plain initial record.
        assert_eq!(VolumeSyncRecord::initial_seeded(&replicas, &[], "t"), VolumeSyncRecord::initial(&replicas));
    }

    #[test]
    fn a_restore_placeholder_is_empty_until_built() {
        let replicas = vec![replica("n1", "u1"), replica("n2", "u2")];
        let mut record = VolumeSyncRecord::initial_seeded(&replicas, &["u2".to_string()], "t0");
        assert!(!record.get("u1").unwrap().empty_head);
        assert!(record.get("u2").unwrap().empty_head);
        assert!(record.get("u2").unwrap().head_not_built());
        // Built to standby: the flag clears (and stays clear at in_sync).
        assert!(record.mark_standby("u2", "epoch-v-1", "caught up", "t1"));
        assert!(!record.get("u2").unwrap().empty_head);
        record.replicas.iter_mut().find(|r| r.lvol_uuid == "u2").unwrap().empty_head = true;
        assert!(record.mark_in_sync("u2", "epoch-v-2", "admitted", "t2"));
        assert!(!record.get("u2").unwrap().empty_head);
    }

    #[test]
    fn the_forced_stale_fallback_never_mixes_a_stale_leg_into_an_assembly() {
        // Nothing attached: one stale leg may serve alone (never two).
        assert_eq!(forced_stale_quota(0), 1);
        // Any attached leg serves alone; a stale one beside it mixes images.
        assert_eq!(forced_stale_quota(1), 0);
        assert_eq!(forced_stale_quota(2), 0);
    }

    #[test]
    fn the_forced_stale_fallback_never_admits_an_unbuilt_head() {
        // Inv_NoVirginServing (formal/FlintReplication.tla): EmptyHeadRestore
        // (a restore placeholder) and EmptyHeadU11 (a replacement leg on a
        // two-leg volume, PRE-EXISTING) both served an empty head through
        // this fallback; a full build in progress (reverted_to = "empty")
        // is the same hazard half-way, and a delta catch-up in flight is
        // torn (below).
        let mut rec = VolumeSyncRecord::initial(&[replica("n1", "u1")]).replicas.remove(0);
        rec.sync_state = SyncState::Stale;
        assert!(forced_stale_admissible(Some(&rec), "2026-10-27T22:00:00Z"));
        assert!(forced_stale_admissible(None, "2026-10-27T22:00:00Z"));

        let mut empty = rec.clone();
        empty.empty_head = true;
        assert!(!forced_stale_admissible(Some(&empty), "2026-10-27T22:00:00Z"));

        let mut building = rec.clone();
        building.reverted_to = Some(FULL_BUILD_MARKER.to_string());
        assert!(!forced_stale_admissible(Some(&building), "2026-10-27T22:00:00Z"));

        // A delta catch-up in flight is torn, not behind: reverted to an
        // OLDER epoch, then copied cluster by cluster in address order.
        let mut delta = rec.clone();
        delta.reverted_to = Some("epoch-v-3".to_string());
        assert!(!forced_stale_admissible(Some(&delta), "2026-10-27T22:00:00Z"));

        let mut marked = rec.clone();
        marked.hot_rejoin = Some("epoch-v-3".to_string());
        assert!(!forced_stale_admissible(Some(&marked), "2026-10-27T22:00:00Z"));
    }

    #[test]
    fn empty_head_is_omitted_when_false_and_round_trips_when_true() {
        // Records written before the flag existed parse; an unflagged record
        // serializes exactly as before.
        let mut record = VolumeSyncRecord::initial(&[replica("n1", "u1")]);
        let plain = record.to_annotation();
        assert!(!plain.contains("empty_head"));
        assert_eq!(VolumeSyncRecord::from_annotation(&plain).unwrap(), record);
        record.replicas[0].empty_head = true;
        let flagged = record.to_annotation();
        assert!(flagged.contains("\"empty_head\":true"));
        assert_eq!(VolumeSyncRecord::from_annotation(&flagged).unwrap(), record);
    }

    #[test]
    fn seeded_stale_attribute_is_read_from_the_pv() {
        let mut pv = pv_with("pvc-abc", &["ReadWriteOnce"]);
        assert!(seeded_stale_from_pv(&pv).is_empty());
        let attrs: std::collections::BTreeMap<String, String> =
            [(SEEDED_STALE_ATTRIBUTE.to_string(), " u2, u3,,".to_string())].into_iter().collect();
        pv.spec.as_mut().unwrap().csi.as_mut().unwrap().volume_attributes = Some(attrs);
        assert_eq!(seeded_stale_from_pv(&pv), vec!["u2".to_string(), "u3".to_string()]);
    }

    #[test]
    fn a_pv_without_a_record_reads_as_its_initial_record() {
        let replicas = vec![replica("n1", "u1"), replica("n2", "u2"), replica("n3", "u3")];
        let mut pv = pv_with("pvc-abc", &["ReadWriteOnce"]);
        let attrs: std::collections::BTreeMap<String, String> = [
            (REPLICA_COUNT_ATTRIBUTE.to_string(), "3".to_string()),
            (REPLICAS_ATTRIBUTE.to_string(), serde_json::to_string(&replicas).unwrap()),
        ]
        .into_iter()
        .collect();
        pv.spec.as_mut().unwrap().csi.as_mut().unwrap().volume_attributes = Some(attrs.clone());

        // Never staged: no annotation. Every leg is in sync.
        let record = record_or_initial(&pv).unwrap().expect("a replicated PV has a record");
        assert!(replicas_not_in_sync(&record, &replicas).is_empty());
        assert_eq!(record.replicas.len(), 3);

        // A restore's placeholder legs stay stale until their full builds.
        let mut seeded = attrs.clone();
        seeded.insert(SEEDED_STALE_ATTRIBUTE.to_string(), "u2,u3".to_string());
        pv.spec.as_mut().unwrap().csi.as_mut().unwrap().volume_attributes = Some(seeded);
        let record = record_or_initial(&pv).unwrap().unwrap();
        assert_eq!(replicas_not_in_sync(&record, &replicas).len(), 2);

        // A written record wins over the synthesis.
        pv.spec.as_mut().unwrap().csi.as_mut().unwrap().volume_attributes = Some(attrs);
        let mut written = VolumeSyncRecord::initial(&replicas);
        written.mark_stale("u1", "test", "2026-12-10T00:00:00Z");
        pv.metadata.annotations = Some(
            [(SYNC_STATE_ANNOTATION.to_string(), written.to_annotation())].into_iter().collect(),
        );
        let record = record_or_initial(&pv).unwrap().unwrap();
        assert_eq!(record, written);
        assert_eq!(replicas_not_in_sync(&record, &replicas).len(), 1);

        // Single-replica: no record applies.
        let mut single = pv_with("pvc-one", &["ReadWriteOnce"]);
        single.spec.as_mut().unwrap().csi.as_mut().unwrap().volume_attributes =
            Some([(REPLICA_COUNT_ATTRIBUTE.to_string(), "1".to_string())].into_iter().collect());
        assert!(record_or_initial(&single).unwrap().is_none());
    }

    #[test]
    fn nfs_backing_parent_only_for_nfs_server_handles() {
        let backing = pv_with("nfs-server-pvc-abc", &["ReadWriteOnce"]);
        assert_eq!(nfs_backing_parent(&backing).as_deref(), Some("pvc-abc"));
        let regular = pv_with("pvc-abc", &["ReadWriteOnce"]);
        assert_eq!(nfs_backing_parent(&regular), None);
        let rwx = pv_with("pvc-abc", &["ReadWriteMany"]);
        assert_eq!(nfs_backing_parent(&rwx), None);
    }

    #[test]
    fn rehydrate_nfs_test_has_a_second_signal() {
        let backed: std::collections::HashSet<String> =
            ["pvc-shared".to_string()].into_iter().collect();
        let none = std::collections::HashSet::new();
        // Modes decide first.
        assert_eq!(
            nfs_served_by(&pv_with("pvc-rox", &["ReadOnlyMany"]), &none),
            Some(NfsServedBy::AccessModes)
        );
        // Modes read as block but a backing PV exists: still NFS-served.
        assert_eq!(
            nfs_served_by(&pv_with("pvc-shared", &["ReadWriteOnce"]), &backed),
            Some(NfsServedBy::BackingPv)
        );
        // The backing PV itself is the block consumer, never skipped.
        assert_eq!(nfs_served_by(&pv_with("nfs-server-pvc-shared", &["ReadWriteOnce"]), &backed), None);
        // A plain RWO volume with no backing PV is block.
        assert_eq!(nfs_served_by(&pv_with("pvc-rwo", &["ReadWriteOnce"]), &backed), None);
    }

    #[test]
    fn nfs_shared_pv_is_rwx_or_rox() {
        let cases: &[(&str, &[&str], bool)] = &[
            ("pvc-abc", &["ReadWriteMany"], true),
            ("pvc-abc", &["ReadWriteOnce", "ReadWriteMany"], true),
            // ROX is NFS-served too: before 2026-12-08 the loops missed it.
            ("pvc-abc", &["ReadOnlyMany"], true),
            ("pvc-abc", &["ReadWriteOnce", "ReadOnlyMany"], true),
            ("pvc-abc", &["ReadOnlyMany", "ReadWriteMany"], true),
            ("pvc-abc", &["ReadWriteOnce"], false),
            ("pvc-abc", &["ReadWriteOncePod"], false),
            ("pvc-abc", &[], false),
            // The synthetic backing PV is the block consumer: never shared,
            // even if its modes ever said otherwise.
            ("nfs-server-pvc-abc", &["ReadWriteOnce"], false),
            ("nfs-server-pvc-abc", &["ReadOnlyMany"], false),
        ];
        for (handle, modes, want) in cases {
            let pv = pv_with(handle, modes);
            assert_eq!(is_nfs_shared_pv(&pv), *want, "{handle} {modes:?}");
            // The CSI RPCs' classification agrees on every user PV.
            if nfs_backing_parent(&pv).is_none() {
                assert_eq!(
                    matches!(
                        crate::identity::RoleResolver::role_from_modes(modes),
                        crate::identity::Role::NfsShared { .. }
                    ),
                    *want,
                    "diverges from RoleResolver for {modes:?}"
                );
            }
        }
    }

    #[test]
    fn sync_state_wire_format_is_stable() {
        // These strings are the §6 state machine vocabulary and end up in PV
        // annotations — changing them breaks records written by older builds.
        assert_eq!(serde_json::to_string(&SyncState::InSync).unwrap(), "\"in_sync\"");
        assert_eq!(serde_json::to_string(&SyncState::Stale).unwrap(), "\"stale\"");
        assert_eq!(serde_json::to_string(&SyncState::Standby).unwrap(), "\"standby\"");
    }

    #[test]
    fn initial_record_all_in_sync_in_order() {
        let record = three_replica_record();
        assert_eq!(record.current_epoch, None);
        assert_eq!(record.replicas.len(), 3);
        let uuids: Vec<&str> = record.replicas.iter().map(|r| r.lvol_uuid.as_str()).collect();
        assert_eq!(uuids, vec!["uuid-a", "uuid-b", "uuid-c"]);
        assert!(record.replicas.iter().all(|r| r.sync_state == SyncState::InSync));
    }

    #[test]
    fn annotation_roundtrip() {
        let mut record = three_replica_record();
        record.current_epoch = Some("epoch-vol-7".to_string());
        record.mark_stale("uuid-b", "test", "2026-06-11T00:00:00Z");
        let parsed = VolumeSyncRecord::from_annotation(&record.to_annotation()).unwrap();
        assert_eq!(parsed, record);
    }

    #[test]
    fn mark_stale_transitions_once() {
        let mut record = three_replica_record();
        assert!(record.mark_stale("uuid-b", "leg failed", "t0"));
        assert_eq!(record.get("uuid-b").unwrap().sync_state, SyncState::Stale);
        assert_eq!(record.get("uuid-b").unwrap().since.as_deref(), Some("t0"));

        // Already stale: no transition, original timestamp/reason preserved.
        assert!(!record.mark_stale("uuid-b", "leg failed again", "t1"));
        assert_eq!(record.get("uuid-b").unwrap().since.as_deref(), Some("t0"));
        assert_eq!(record.get("uuid-b").unwrap().reason.as_deref(), Some("leg failed"));

        // Unknown replica: no-op.
        assert!(!record.mark_stale("uuid-zz", "?", "t2"));

        // standby → stale is a legal transition (standby failed again).
        record.replicas[2].sync_state = SyncState::Standby;
        assert!(record.mark_stale("uuid-c", "standby lost", "t3"));
    }

    #[test]
    fn reconcile_membership_adds_drops_and_orders() {
        let mut record = three_replica_record();
        record.mark_stale("uuid-b", "leg failed", "t0");

        // uuid-c replaced by uuid-d; order comes from the identity list.
        let replicas = vec![
            replica("node-b", "uuid-b"),
            replica("node-a", "uuid-a"),
            replica("node-d", "uuid-d"),
        ];
        assert!(record.reconcile_membership(&replicas));
        let uuids: Vec<&str> = record.replicas.iter().map(|r| r.lvol_uuid.as_str()).collect();
        assert_eq!(uuids, vec!["uuid-b", "uuid-a", "uuid-d"]);
        // Known state survives reordering; the new identity enters STALE
        // (C2 laundering pin — trusted only via fenced admission).
        assert_eq!(record.get("uuid-b").unwrap().sync_state, SyncState::Stale);
        assert_eq!(record.get("uuid-d").unwrap().sync_state, SyncState::Stale);

        // Idempotent.
        assert!(!record.reconcile_membership(&replicas));
    }

    fn raid_json(state: &str, bases: Vec<Value>) -> Value {
        json!({
            "name": "raid_vol1",
            "state": state,
            "num_base_bdevs": bases.len(),
            "base_bdevs_list": bases,
        })
    }

    #[test]
    fn missing_none_when_all_configured() {
        let record = three_replica_record();
        let raid = raid_json(
            "online",
            vec![
                json!({"name": "uuid-a", "uuid": "uuid-a", "is_configured": true}),
                json!({"name": expected_remote_base_bdev(&crate::identity::StorageId::of_handle("vol1"), 1), "uuid": "uuid-b", "is_configured": true}),
                json!({"name": expected_remote_base_bdev(&crate::identity::StorageId::of_handle("vol1"), 2), "uuid": "uuid-c", "is_configured": true}),
            ],
        );
        assert_eq!(replicas_missing_from_raid(&raid, "vol1", &record).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn missing_detects_failed_slot_with_nulled_identity() {
        // When a leg fails on an online raid, SPDK frees the slot's name and
        // nulls its uuid — the failed slot itself cannot identify the
        // replica. Set difference against healthy bases must find it.
        let record = three_replica_record();
        let raid = raid_json(
            "online",
            vec![
                json!({"name": "uuid-a", "uuid": "uuid-a", "is_configured": true}),
                json!({"name": null, "uuid": "00000000-0000-0000-0000-000000000000", "is_configured": false}),
                json!({"name": expected_remote_base_bdev(&crate::identity::StorageId::of_handle("vol1"), 2), "uuid": "uuid-c", "is_configured": true}),
            ],
        );
        assert_eq!(
            replicas_missing_from_raid(&raid, "vol1", &record).unwrap(),
            vec!["uuid-b".to_string()]
        );
    }

    #[test]
    fn missing_detects_replica_never_attached() {
        // Degraded creation: the raid has slots only for the bases it was
        // created with; an excluded replica has no slot at all.
        let record = three_replica_record();
        let raid = raid_json(
            "online",
            vec![
                json!({"name": "uuid-a", "uuid": "uuid-a", "is_configured": true}),
                json!({"name": expected_remote_base_bdev(&crate::identity::StorageId::of_handle("vol1"), 1), "uuid": "uuid-b", "is_configured": true}),
            ],
        );
        assert_eq!(
            replicas_missing_from_raid(&raid, "vol1", &record).unwrap(),
            vec!["uuid-c".to_string()]
        );
    }

    #[test]
    fn missing_is_none_unless_online() {
        // A CONFIGURING phantom (examine hook) or offline leftover serves no
        // writes — it implies nothing about replica staleness.
        let record = three_replica_record();
        let raid = raid_json("configuring", vec![]);
        assert!(replicas_missing_from_raid(&raid, "vol1", &record).is_none());
    }

    // ── the unstage capture (design §5 "Source trust") ──────────────────

    fn base_of(index: usize, uuid: &str) -> Value {
        let sid = crate::identity::StorageId::of_handle("vol1");
        let name = if index == 0 { uuid.to_string() } else { expected_remote_base_bdev(&sid, index) };
        json!({"name": name, "uuid": uuid, "is_configured": true})
    }

    fn failed_slot() -> Value {
        json!({"name": null, "uuid": "00000000-0000-0000-0000-000000000000", "is_configured": false})
    }

    fn assembled(writers: &[&str]) -> VolumeSyncRecord {
        let mut r = three_replica_record();
        let w: Vec<String> = writers.iter().map(|s| s.to_string()).collect();
        r.set_writer_set(&w, "t0");
        r
    }

    /// The consumer's raid lost b before the monitor's tick: the capture
    /// marks it, and only it.
    /// The live raid's membership as the hot rejoin reads it: by base, a
    /// failed slot holds nothing, and the base name comes back for removal.
    #[test]
    fn configured_replicas_and_their_base_names() {
        let record = assembled(&["uuid-a", "uuid-b", "uuid-c"]);
        let raid = raid_json("online", vec![base_of(0, "uuid-a"), failed_slot(), base_of(2, "uuid-c")]);
        assert_eq!(
            configured_replicas(&raid, "vol1", &record),
            vec!["uuid-a".to_string(), "uuid-c".to_string()]
        );
        let (b, c) = (record.get("uuid-b").unwrap(), record.get("uuid-c").unwrap());
        assert!(raid_holds_replica(&raid, "vol1", 2, c));
        assert!(!raid_holds_replica(&raid, "vol1", 1, b));
        assert_eq!(
            raid_base_of_replica(&raid, "vol1", 2, c),
            base_of(2, "uuid-c")["name"].as_str().map(String::from)
        );
        assert_eq!(raid_base_of_replica(&raid, "vol1", 1, b), None);
    }

    /// HotRefuse, from stale with a marker (the inline window's intent turns
    /// a standby stale without the forced re-revert) and from standby with
    /// a marker (after the flip): stale, must revert again, the tie list and
    /// the marker gone, `since` and the floor kept, out of the writer set.
    #[test]
    fn a_refused_hot_rejoin_demotes_from_stale_and_from_standby() {
        for flipped in [false, true] {
            let mut r = assembled(&["uuid-a", "uuid-b", "uuid-c"]);
            r.mark_stale("uuid-b", "leg failed", "t1");
            r.replicas[1].base_floor = Some("e1".into());
            r.mark_standby("uuid-b", "e2", "chased", "t2");
            assert!(r.mark_hot_rejoin_intent("uuid-b", "e3", "t3"));
            r.note_copy_source("uuid-b", "uuid-a");
            if flipped {
                r.mark_hot_rejoined("uuid-b", "e3", &["uuid-a".into(), "uuid-c".into()], "uuid-head", "t4");
            }
            r.set_writer_set(&["uuid-a".into(), "uuid-b".into(), "uuid-c".into()], "t4");
            let since = r.get("uuid-b").unwrap().since.clone();

            assert!(r.refuse_hot_rejoin("uuid-b", "tie broke", "t5"));
            let b = r.get("uuid-b").unwrap();
            assert_eq!(b.sync_state, SyncState::Stale, "flipped={flipped}");
            assert!(b.must_revert, "flipped={flipped}");
            assert!(b.copied_from.is_empty() && b.hot_rejoin.is_none(), "flipped={flipped}");
            assert_eq!(b.since, since, "flipped={flipped}");
            assert_eq!(b.base_floor.as_deref(), Some("e1"), "flipped={flipped}");
            assert!(!r.writer_uuids().contains(&"uuid-b".to_string()), "flipped={flipped}");
        }
    }

    #[test]
    fn capture_marks_the_legs_the_consumers_raid_lost() {
        let record = assembled(&["uuid-a", "uuid-b", "uuid-c"]);
        let raid = raid_json("online", vec![base_of(0, "uuid-a"), failed_slot(), base_of(2, "uuid-c")]);
        assert_eq!(
            unstage_capture(&raid, "vol1", &record),
            UnstageCapture::Mark(vec!["uuid-b".to_string()])
        );
        let whole = raid_json("online", vec![base_of(0, "uuid-a"), base_of(1, "uuid-b"), base_of(2, "uuid-c")]);
        assert_eq!(unstage_capture(&whole, "vol1", &record), UnstageCapture::Mark(vec![]));
    }

    /// A former consumer's late unstage: the fence flip marked its
    /// co-located leg a stale (so a left the writer set), and its raid
    /// lost exactly the healthy legs fenced off from it. Marking those
    /// would demote the volume's only complete copies.
    #[test]
    fn capture_writes_nothing_for_a_former_consumers_raid() {
        let mut record = assembled(&["uuid-a", "uuid-b", "uuid-c"]);
        record.mark_stale("uuid-a", "fenced", "t1");
        assert_eq!(record.writer_uuids(), ["uuid-b".to_string(), "uuid-c".to_string()]);
        let raid = raid_json("online", vec![base_of(0, "uuid-a"), failed_slot(), failed_slot()]);
        assert!(matches!(unstage_capture(&raid, "vol1", &record), UnstageCapture::Skip(_)));
        // The same raid read without the gate would demote b and c.
        assert_eq!(
            replicas_missing_from_raid(&raid, "vol1", &record).unwrap(),
            vec!["uuid-b".to_string(), "uuid-c".to_string()]
        );
    }

    /// Within the writer set, not equal to it: legs the raid lost are the
    /// point, and a configured base must still be a writer.
    #[test]
    fn capture_requires_every_configured_base_to_be_a_writer() {
        let record = assembled(&["uuid-a", "uuid-c"]);
        let raid = raid_json("online", vec![base_of(0, "uuid-a"), base_of(1, "uuid-b"), failed_slot()]);
        assert!(matches!(unstage_capture(&raid, "vol1", &record), UnstageCapture::Skip(_)));
        let foreign = raid_json(
            "online",
            vec![base_of(0, "uuid-a"), json!({"name": "stray", "uuid": "stray", "is_configured": true})],
        );
        let record = assembled(&["uuid-a", "uuid-b", "uuid-c"]);
        assert!(matches!(unstage_capture(&foreign, "vol1", &record), UnstageCapture::Skip(_)));
    }

    #[test]
    fn capture_writes_nothing_without_a_writer_set_or_an_online_raid() {
        let raid = raid_json("online", vec![base_of(0, "uuid-a"), failed_slot(), failed_slot()]);
        assert!(matches!(
            unstage_capture(&raid, "vol1", &three_replica_record()),
            UnstageCapture::Skip(_)
        ));
        let record = assembled(&["uuid-a", "uuid-b", "uuid-c"]);
        let offline = raid_json("offline", vec![base_of(0, "uuid-a"), failed_slot(), failed_slot()]);
        assert!(matches!(unstage_capture(&offline, "vol1", &record), UnstageCapture::Skip(_)));
    }

    #[test]
    fn missing_matches_remote_base_by_name_when_uuid_differs() {
        // Belt-and-braces: if uuid propagation over NVMe-oF ever fails, the
        // deterministic remote bdev name still matches.
        let record = three_replica_record();
        let raid = raid_json(
            "online",
            vec![
                json!({"name": "uuid-a", "uuid": "uuid-a", "is_configured": true}),
                json!({"name": expected_remote_base_bdev(&crate::identity::StorageId::of_handle("vol1"), 1), "uuid": "some-nguid", "is_configured": true}),
                json!({"name": expected_remote_base_bdev(&crate::identity::StorageId::of_handle("vol1"), 2), "uuid": "other-nguid", "is_configured": true}),
            ],
        );
        assert_eq!(replicas_missing_from_raid(&raid, "vol1", &record).unwrap(), Vec::<String>::new());
    }

    // ── the membership barrier's stale set (§12, the record shape) ──────

    #[test]
    fn healthy_set_marks_a_lost_slot_still_configured() {
        // A lost base whose removal waits on the held writes still reads
        // configured: only its slot in the barrier's lost list tells.
        let record = three_replica_record();
        let raid = raid_json("online", vec![base_of(0, "uuid-a"), base_of(1, "uuid-b"), base_of(2, "uuid-c")]);
        assert_eq!(
            replicas_unbacked_by_healthy_bases(&raid, "vol1", &record, &[1]).unwrap(),
            vec!["uuid-b".to_string()]
        );
        // the plain set difference would have called it in sync
        assert!(replicas_missing_from_raid(&raid, "vol1", &record).unwrap().is_empty());
    }

    #[test]
    fn healthy_set_marks_a_removed_slot_and_keeps_local_and_remote_legs() {
        let record = three_replica_record();
        let raid = raid_json("online", vec![base_of(0, "uuid-a"), failed_slot(), base_of(2, "uuid-c")]);
        assert_eq!(
            replicas_unbacked_by_healthy_bases(&raid, "vol1", &record, &[1]).unwrap(),
            vec!["uuid-b".to_string()]
        );
        assert_eq!(
            replicas_unbacked_by_healthy_bases(&raid, "vol1", &record, &[]).unwrap(),
            vec!["uuid-b".to_string()]
        );
    }

    #[test]
    fn healthy_set_leaves_legs_the_record_already_holds_stale() {
        let mut record = three_replica_record();
        assert!(record.mark_stale("uuid-b", "earlier", "t0"));
        let raid = raid_json("online", vec![base_of(0, "uuid-a"), failed_slot(), base_of(2, "uuid-c")]);
        assert!(replicas_unbacked_by_healthy_bases(&raid, "vol1", &record, &[1]).unwrap().is_empty());
    }

    #[test]
    fn healthy_set_refuses_a_healthy_base_no_replica_backs() {
        // The raid and the record disagree: nothing may be confirmed.
        let record = three_replica_record();
        let raid = raid_json(
            "online",
            vec![base_of(0, "uuid-a"), json!({"name": "stranger", "uuid": "uuid-x", "is_configured": true})],
        );
        let err = replicas_unbacked_by_healthy_bases(&raid, "vol1", &record, &[]).unwrap_err();
        assert!(err.contains("stranger"), "{err}");
        // a stranger in a lost slot is no evidence either way
        assert_eq!(
            replicas_unbacked_by_healthy_bases(&raid, "vol1", &record, &[1]).unwrap(),
            vec!["uuid-b".to_string(), "uuid-c".to_string()]
        );
    }

    #[test]
    fn expected_remote_base_bdev_matches_connect_convention() {
        // Mirrors connect_to_nvmeof_target: "nvme_" + NQN with ':' and '.'
        // replaced by '_', plus namespace suffix "n1".
        assert_eq!(
            expected_remote_base_bdev(&crate::identity::StorageId::of_handle("pvc-123"), 1),
            "nvme_nqn_2024-11_com_flint_volume_pvc-123_1n1"
        );
    }

    #[test]
    fn corrupt_annotation_fails_parse() {
        assert!(VolumeSyncRecord::from_annotation("not json").is_err());
        // Unknown fields from a newer build must not break older parsers.
        let forward = r#"{"current_epoch":null,"replicas":[],"future_field":1}"#;
        assert!(VolumeSyncRecord::from_annotation(forward).is_ok());
    }

    #[test]
    fn phase1_record_without_epoch_fields_parses() {
        // Records written by phase-1 builds have no epochs/retention_pin.
        let phase1 = r#"{"current_epoch":null,"replicas":[{"node_name":"n","node_uid":"u","lvol_uuid":"x","sync_state":"in_sync"}]}"#;
        let record = VolumeSyncRecord::from_annotation(phase1).unwrap();
        assert!(record.epochs.is_empty());
        assert_eq!(record.retention_pin, None);
    }

    #[test]
    fn epoch_naming_roundtrip_and_strictness() {
        let name = epoch_name("pvc-123", 7);
        assert_eq!(name, "epoch-pvc-123-7");
        assert_eq!(epoch_seq("pvc-123", &name), Some(7));
        // Other volumes' epochs — including ones whose id is a prefix of
        // ours extended by '-' — must not match.
        assert_eq!(epoch_seq("pvc-123", "epoch-pvc-456-7"), None);
        assert_eq!(epoch_seq("pvc-123", "epoch-pvc-123-extra-7"), None);
        // User snapshots and junk must not parse.
        assert_eq!(epoch_seq("pvc-123", "snap_pvc-123_170000"), None);
        assert_eq!(epoch_seq("pvc-123", "epoch-pvc-123-"), None);
        assert_eq!(epoch_seq("pvc-123", "epoch-pvc-123-7x"), None);
    }

    #[test]
    fn apply_epoch_cut_records_and_freezes_stale_last_epoch() {
        let mut record = three_replica_record();
        record.mark_stale("uuid-c", "leg failed", "t0");

        let cut = vec!["uuid-a".to_string(), "uuid-b".to_string()];
        record.apply_epoch_cut("epoch-vol1-1", &cut, "t1");
        assert_eq!(record.current_epoch.as_deref(), Some("epoch-vol1-1"));
        assert_eq!(record.epochs.len(), 1);
        assert_eq!(record.latest_epoch_seq("vol1"), 1);
        assert_eq!(record.get("uuid-a").unwrap().last_epoch.as_deref(), Some("epoch-vol1-1"));
        // The stale replica did not participate: last_epoch stays frozen.
        assert_eq!(record.get("uuid-c").unwrap().last_epoch, None);

        // Idempotent re-apply (resourceVersion conflict retry).
        record.apply_epoch_cut("epoch-vol1-1", &cut, "t2");
        assert_eq!(record.epochs.len(), 1);
        assert_eq!(record.epochs[0].recorded_at, "t1");

        record.apply_epoch_cut("epoch-vol1-2", &cut, "t3");
        assert_eq!(record.latest_epoch_seq("vol1"), 2);
        assert_eq!(record.epochs.len(), 2);
    }

    /// A cut planned while a replica was in sync, recorded after it became
    /// a standby, leaves the standby's mark where catch-up put it.
    #[test]
    fn a_cut_recorded_after_a_leg_became_standby_keeps_its_mark() {
        let mut record = three_replica_record();
        let all = vec![
            "uuid-a".to_string(),
            "uuid-b".to_string(),
            "uuid-c".to_string(),
        ];
        record.apply_epoch_cut("epoch-vol1-1", &all, "t1");
        record.mark_stale("uuid-b", "leg failed", "t2");
        record.mark_standby("uuid-b", "epoch-vol1-1", "chased", "t3");

        record.apply_epoch_cut("epoch-vol1-2", &all, "t4");
        assert_eq!(record.current_epoch.as_deref(), Some("epoch-vol1-2"));
        assert_eq!(
            record.get("uuid-a").unwrap().last_epoch.as_deref(),
            Some("epoch-vol1-2")
        );
        let b = record.get("uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::Standby);
        assert_eq!(b.last_epoch.as_deref(), Some("epoch-vol1-1"));
    }

    /// The same for a replica that went stale after the cut was planned:
    /// its last_epoch stays frozen.
    #[test]
    fn a_cut_recorded_after_a_leg_went_stale_leaves_it_frozen() {
        let mut record = three_replica_record();
        let all = vec![
            "uuid-a".to_string(),
            "uuid-b".to_string(),
            "uuid-c".to_string(),
        ];
        record.apply_epoch_cut("epoch-vol1-1", &all, "t1");
        record.mark_stale("uuid-c", "leg failed", "t2");

        record.apply_epoch_cut("epoch-vol1-2", &all, "t3");
        assert_eq!(
            record.get("uuid-b").unwrap().last_epoch.as_deref(),
            Some("epoch-vol1-2")
        );
        let c = record.get("uuid-c").unwrap();
        assert_eq!(c.sync_state, SyncState::Stale);
        assert_eq!(c.last_epoch.as_deref(), Some("epoch-vol1-1"));
    }

    #[test]
    fn mark_standby_transitions_and_advances() {
        let mut record = three_replica_record();
        record.mark_stale("uuid-b", "leg failed", "t0");
        record.replicas[1].active_lvol_uuid = Some("uuid-b2".to_string());
        record.replicas[1].reverted_to = Some("epoch-vol1-3".to_string());

        // stale → standby stamps state, epoch, since, reason.
        assert!(record.mark_standby("uuid-b", "epoch-vol1-5", "caught up", "t1"));
        let rec = record.get("uuid-b").unwrap();
        assert_eq!(rec.sync_state, SyncState::Standby);
        assert_eq!(rec.last_epoch.as_deref(), Some("epoch-vol1-5"));
        assert_eq!(rec.since.as_deref(), Some("t1"));
        // The revert bookkeeping survives the transition (the head is still
        // the write-virgin clone; phase 4 clears it on in_sync admission).
        assert_eq!(rec.live_lvol_uuid(), "uuid-b2");
        assert_eq!(rec.reverted_to.as_deref(), Some("epoch-vol1-3"));

        // Chase: same state, newer epoch — advances the mark only.
        assert!(record.mark_standby("uuid-b", "epoch-vol1-6", "chasing", "t2"));
        let rec = record.get("uuid-b").unwrap();
        assert_eq!(rec.last_epoch.as_deref(), Some("epoch-vol1-6"));
        assert_eq!(rec.since.as_deref(), Some("t1")); // unchanged

        // Fully idempotent re-apply.
        assert!(!record.mark_standby("uuid-b", "epoch-vol1-6", "chasing", "t3"));
        // Unknown replica: no-op.
        assert!(!record.mark_standby("uuid-zz", "epoch-vol1-6", "?", "t4"));
    }

    #[test]
    fn live_lvol_uuid_prefers_override() {
        let mut record = three_replica_record();
        assert_eq!(record.get("uuid-a").unwrap().live_lvol_uuid(), "uuid-a");
        record.replicas[0].active_lvol_uuid = Some("uuid-a2".to_string());
        assert_eq!(record.get("uuid-a").unwrap().live_lvol_uuid(), "uuid-a2");
    }

    #[test]
    fn pin_retention_only_moves_older() {
        let mut record = three_replica_record();

        // No pin: any parseable pin takes.
        assert!(record.pin_retention("vol1", &epoch_name("vol1", 4)));
        assert_eq!(record.retention_pin.as_deref(), Some("epoch-vol1-4"));

        // Newer epoch never loosens the pin.
        assert!(!record.pin_retention("vol1", &epoch_name("vol1", 6)));
        assert_eq!(record.retention_pin.as_deref(), Some("epoch-vol1-4"));

        // Older epoch tightens it.
        assert!(record.pin_retention("vol1", &epoch_name("vol1", 2)));
        assert_eq!(record.retention_pin.as_deref(), Some("epoch-vol1-2"));

        // An unparseable existing pin (pins everything) is never replaced.
        record.retention_pin = Some("garbage".to_string());
        assert!(!record.pin_retention("vol1", &epoch_name("vol1", 1)));
        assert_eq!(record.retention_pin.as_deref(), Some("garbage"));

        // clear_pin_if only clears its own pin.
        let mut record = three_replica_record();
        record.retention_pin = Some(epoch_name("vol1", 2));
        assert!(!record.clear_pin_if(&epoch_name("vol1", 3)));
        assert!(record.clear_pin_if(&epoch_name("vol1", 2)));
        assert_eq!(record.retention_pin, None);
    }

    #[test]
    fn phase2_record_without_catchup_fields_parses() {
        // Records written by phase-1/2 builds have no active_lvol_uuid or
        // reverted_to; they must parse with both absent.
        let phase2 = r#"{"current_epoch":"epoch-v-1","epochs":[{"name":"epoch-v-1","recorded_at":"t"}],"replicas":[{"node_name":"n","node_uid":"u","lvol_uuid":"x","sync_state":"stale","last_epoch":"epoch-v-1"}]}"#;
        let record = VolumeSyncRecord::from_annotation(phase2).unwrap();
        let rec = record.get("x").unwrap();
        assert_eq!(rec.active_lvol_uuid, None);
        assert_eq!(rec.reverted_to, None);
        assert_eq!(rec.live_lvol_uuid(), "x");
    }

    #[test]
    fn mark_in_sync_clears_revert_marker_and_stamps_epoch() {
        let mut record = three_replica_record();
        record.mark_stale("uuid-b", "leg failed", "t0");
        record.replicas[1].active_lvol_uuid = Some("uuid-b2".to_string());
        record.replicas[1].reverted_to = Some("epoch-vol1-3".to_string());
        record.mark_standby("uuid-b", "epoch-vol1-5", "chasing", "t1");

        // standby → in_sync: state, epoch, since, reason — and the
        // write-virgin marker MUST clear (the head takes raid writes now).
        assert!(record.mark_in_sync("uuid-b", "epoch-vol1-6", "admitted at reassembly", "t2"));
        let rec = record.get("uuid-b").unwrap();
        assert_eq!(rec.sync_state, SyncState::InSync);
        assert_eq!(rec.last_epoch.as_deref(), Some("epoch-vol1-6"));
        assert_eq!(rec.since.as_deref(), Some("t2"));
        assert_eq!(rec.reverted_to, None);
        // The live head is still the post-revert clone.
        assert_eq!(rec.live_lvol_uuid(), "uuid-b2");

        // Idempotent re-apply (resourceVersion conflict retry).
        assert!(!record.mark_in_sync("uuid-b", "epoch-vol1-6", "again", "t3"));
        assert_eq!(record.get("uuid-b").unwrap().since.as_deref(), Some("t2"));

        // A lingering marker on an already-in_sync replica still clears.
        record.replicas[0].reverted_to = Some("epoch-vol1-2".to_string());
        assert!(record.mark_in_sync("uuid-a", "epoch-vol1-6", "x", "t4"));
        assert_eq!(record.get("uuid-a").unwrap().reverted_to, None);

        // Unknown replica: no-op.
        assert!(!record.mark_in_sync("uuid-zz", "epoch-vol1-6", "?", "t5"));
    }

    #[test]
    fn pin_held_until_last_dependent_replica_admitted() {
        // §10-14: the pin survives standby and releases only when no
        // replica still depends on a pinned base.
        let mut record = three_replica_record();
        record.apply_epoch_cut("epoch-vol1-3", &[], "t0");
        record.apply_epoch_cut("epoch-vol1-4", &[], "t0");
        record.pin_retention("vol1", "epoch-vol1-3");

        // b: standby. c: mid-catch-up (stale with a write-virgin head).
        record.mark_stale("uuid-b", "leg failed", "t0");
        record.mark_standby("uuid-b", "epoch-vol1-4", "chasing", "t1");
        record.mark_stale("uuid-c", "leg failed", "t0");
        record.replicas[2].reverted_to = Some("epoch-vol1-3".to_string());

        // Admitting b releases nothing: c's revert base is still pinned.
        record.mark_in_sync("uuid-b", "epoch-vol1-4", "admitted", "t2");
        assert_eq!(record.retention_pin.as_deref(), Some("epoch-vol1-3"));

        // Admitting c (clears its reverted_to) releases the pin.
        record.mark_in_sync("uuid-c", "epoch-vol1-4", "admitted", "t3");
        assert_eq!(record.retention_pin, None);

        // A merely-stale replica holds no claim: re-pin, mark b stale
        // (no reverted_to), admit a — pin releases despite b being stale.
        record.pin_retention("vol1", "epoch-vol1-4");
        record.mark_stale("uuid-b", "leg failed again", "t4");
        record.mark_in_sync("uuid-a", "epoch-vol1-4", "x", "t5");
        assert_eq!(record.retention_pin, None);
    }

    #[test]
    fn pin_advances_with_the_chase_mark() {
        let mut record = three_replica_record();
        record.pin_retention("vol1", "epoch-vol1-2");
        record.mark_stale("uuid-b", "leg failed", "t0");
        record.mark_standby("uuid-b", "epoch-vol1-5", "chasing", "t1");

        // The standby resumes base-inclusively from its mark: nothing
        // older than epoch 5 is needed — retention may advance.
        assert!(record.advance_retention_pin("vol1"));
        assert_eq!(record.retention_pin.as_deref(), Some("epoch-vol1-5"));
        // Idempotent; never moves backward.
        assert!(!record.advance_retention_pin("vol1"));
        record.mark_standby("uuid-b", "epoch-vol1-7", "chasing", "t2");
        assert!(record.advance_retention_pin("vol1"));
        assert_eq!(record.retention_pin.as_deref(), Some("epoch-vol1-7"));
    }

    #[test]
    fn pin_advance_bounded_by_every_dependent() {
        let mut record = three_replica_record();
        record.pin_retention("vol1", "epoch-vol1-2");
        record.mark_stale("uuid-b", "leg failed", "t0");
        record.mark_standby("uuid-b", "epoch-vol1-6", "chasing", "t1");
        record.mark_stale("uuid-c", "leg failed", "t0");
        record.replicas[2].reverted_to = Some("epoch-vol1-3".to_string());

        // c's revert base (3) caps the advance, not b's mark (6).
        assert!(record.advance_retention_pin("vol1"));
        assert_eq!(record.retention_pin.as_deref(), Some("epoch-vol1-3"));

        // A full build anchors everything: no advance at all.
        record.replicas[2].reverted_to = Some("empty".to_string());
        record.retention_pin = Some("epoch-vol1-2".to_string());
        assert!(!record.advance_retention_pin("vol1"));
        assert_eq!(record.retention_pin.as_deref(), Some("epoch-vol1-2"));
    }

    #[test]
    fn pin_advance_conservative_edges() {
        let mut record = three_replica_record();
        // No pin: nothing to advance.
        assert!(!record.advance_retention_pin("vol1"));
        // No dependents: the pin→revert-record window must keep the pin
        // pin_retention just set.
        record.pin_retention("vol1", "epoch-vol1-2");
        assert!(!record.advance_retention_pin("vol1"));
        assert_eq!(record.retention_pin.as_deref(), Some("epoch-vol1-2"));
        // A standby whose frozen mark is OLDER than the pin: no backward
        // move (mark 1, pin 2).
        record.mark_stale("uuid-b", "x", "t0");
        record.mark_standby("uuid-b", "epoch-vol1-1", "behind", "t1");
        assert!(!record.advance_retention_pin("vol1"));
        assert_eq!(record.retention_pin.as_deref(), Some("epoch-vol1-2"));
        // Unparseable (pin-everything) pin: untouched.
        record.retention_pin = Some("garbage".to_string());
        record.mark_standby("uuid-b", "epoch-vol1-5", "chasing", "t2");
        assert!(!record.advance_retention_pin("vol1"));
        assert_eq!(record.retention_pin.as_deref(), Some("garbage"));
    }

    #[test]
    fn missing_skips_stale_and_standby_replicas() {
        // A standby is not in the raid by design — the monitor must not
        // demote it back to stale every tick while it chases (phase 4).
        let mut record = three_replica_record();
        record.mark_stale("uuid-b", "leg failed", "t0");
        record.mark_standby("uuid-c", "epoch-vol1-4", "chasing", "t1");
        let raid = raid_json(
            "online",
            vec![json!({"name": "uuid-a", "uuid": "uuid-a", "is_configured": true})],
        );
        assert_eq!(
            replicas_missing_from_raid(&raid, "vol1", &record).unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn missing_matches_admitted_replica_by_live_uuid() {
        // After a catch-up revert + phase-4 admission, the base in the raid
        // exposes the ACTIVE uuid, not the identity uuid — the in_sync
        // replica must still match (locally by name/uuid, remotely by
        // propagated uuid).
        let mut record = three_replica_record();
        record.replicas[1].active_lvol_uuid = Some("uuid-b2".to_string());
        let raid = raid_json(
            "online",
            vec![
                json!({"name": "uuid-a", "uuid": "uuid-a", "is_configured": true}),
                json!({"name": "uuid-b2", "uuid": "uuid-b2", "is_configured": true}),
                json!({"name": expected_remote_base_bdev(&crate::identity::StorageId::of_handle("vol1"), 2), "uuid": "uuid-c", "is_configured": true}),
            ],
        );
        assert_eq!(
            replicas_missing_from_raid(&raid, "vol1", &record).unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn record_pv_name_strips_synthetic_nfs_handle() {
        assert_eq!(record_pv_name("pvc-123"), "pvc-123");
        assert_eq!(record_pv_name("nfs-server-pvc-123"), "pvc-123");
    }

    #[test]
    fn user_snapshot_naming_roundtrip_and_strictness() {
        assert_eq!(user_snapshot_ts("pvc-123", "snap_pvc-123_1699999999"), Some(1699999999));
        // Other volumes, epochs, junk: never ours.
        assert_eq!(user_snapshot_ts("pvc-123", "snap_pvc-456_1699999999"), None);
        assert_eq!(user_snapshot_ts("pvc-123", "snap_pvc-123-extra_169"), None);
        assert_eq!(user_snapshot_ts("pvc-123", "epoch-pvc-123-7"), None);
        assert_eq!(user_snapshot_ts("pvc-123", "snap_pvc-123_"), None);
        assert_eq!(user_snapshot_ts("pvc-123", "snap_pvc-123_17x"), None);

        // Id-form parse (volume unknown a priori): splits at the LAST '_'.
        assert_eq!(
            parse_user_snapshot_id("snap_pvc-123_1699999999"),
            Some(("pvc-123", 1699999999))
        );
        // A single-replica snapshot id is an SPDK uuid: never parses.
        assert_eq!(parse_user_snapshot_id("8b2c9d7e-1234-4a5b-9c8d-7e6f5a4b3c2d"), None);
        assert_eq!(parse_user_snapshot_id("snap__1699999999"), None);
    }

    #[test]
    fn latest_epoch_names_newest_by_sequence() {
        let mut record = three_replica_record();
        assert_eq!(record.latest_epoch("vol1"), None);
        assert_eq!(record.oldest_epoch("vol1"), None);
        let all = vec!["uuid-a".to_string(), "uuid-b".to_string(), "uuid-c".to_string()];
        record.apply_epoch_cut(&epoch_name("vol1", 2), &all, "t");
        record.apply_epoch_cut(&epoch_name("vol1", 10), &all, "t");
        assert_eq!(record.latest_epoch("vol1"), Some("epoch-vol1-10"));
        assert_eq!(record.oldest_epoch("vol1"), Some("epoch-vol1-2"));
    }

    #[test]
    fn snapshot_tombstones_are_strict_and_idempotent() {
        let mut record = three_replica_record();

        // Only this volume's user-snapshot names are ever accepted.
        assert!(record.add_snapshot_tombstone("vol1", "snap_vol1_99"));
        assert!(!record.add_snapshot_tombstone("vol1", "snap_vol1_99")); // dedup
        assert!(!record.add_snapshot_tombstone("vol1", "snap_other_99"));
        assert!(!record.add_snapshot_tombstone("vol1", "epoch-vol1-3"));
        assert_eq!(record.deleted_snapshots, vec!["snap_vol1_99".to_string()]);

        // Wire format roundtrips; phase-4 records without the field parse.
        let parsed = VolumeSyncRecord::from_annotation(&record.to_annotation()).unwrap();
        assert_eq!(parsed.deleted_snapshots, vec!["snap_vol1_99".to_string()]);
        let phase4 = r#"{"current_epoch":null,"replicas":[]}"#;
        assert!(VolumeSyncRecord::from_annotation(phase4).unwrap().deleted_snapshots.is_empty());

        assert!(record.clear_snapshot_tombstone("snap_vol1_99"));
        assert!(!record.clear_snapshot_tombstone("snap_vol1_99"));
        assert!(record.deleted_snapshots.is_empty());
    }

    #[test]
    fn retire_epochs_respects_pin_and_current() {
        let mut record = three_replica_record();
        let all = vec!["uuid-a".to_string(), "uuid-b".to_string(), "uuid-c".to_string()];
        for seq in 1..=5 {
            record.apply_epoch_cut(&epoch_name("vol1", seq), &all, "t");
        }

        // No pin: requested epochs retire oldest-first.
        let retired = record.retire_epochs(
            "vol1",
            &[epoch_name("vol1", 1), epoch_name("vol1", 2)],
        );
        assert_eq!(retired, vec![epoch_name("vol1", 1), epoch_name("vol1", 2)]);
        assert_eq!(record.epochs.len(), 3);

        // Pin at epoch 4: epoch 3 (< pin) retires; 4 is blocked by the pin
        // (not by the current-epoch guard — current is 5) and blocking is
        // prefix semantics, so nothing after it is considered either.
        record.retention_pin = Some(epoch_name("vol1", 4));
        let retired = record.retire_epochs(
            "vol1",
            &[epoch_name("vol1", 3), epoch_name("vol1", 4)],
        );
        assert_eq!(retired, vec![epoch_name("vol1", 3)]);
        assert_eq!(record.epochs.len(), 2);

        // The current epoch never retires, pin or not.
        record.retention_pin = None;
        assert!(record.retire_epochs("vol1", &[epoch_name("vol1", 5)]).is_empty());

        // Unparseable pin pins everything.
        record.retention_pin = Some("garbage".to_string());
        assert!(record.retire_epochs("vol1", &[epoch_name("vol1", 4)]).is_empty());
    }

    // -- Tier-2 7b hot-rejoin marker ------------------------------------------

    #[test]
    fn hot_rejoin_intent_claims_stale_and_standby_only() {
        let mut record = three_replica_record();
        // in_sync replicas cannot be claimed.
        assert!(!record.mark_hot_rejoin_intent("uuid-b", "epoch-vol1-3", "t"));
        assert!(record.get("uuid-b").unwrap().hot_rejoin.is_none());

        record.mark_stale("uuid-b", "leg failed", "2026-07-01T00:00:00Z");
        assert!(record.mark_hot_rejoin_intent("uuid-b", "epoch-vol1-3", "t"));
        assert_eq!(
            record.get("uuid-b").unwrap().hot_rejoin.as_deref(),
            Some("epoch-vol1-3")
        );
        // Idempotent re-claim of the same E_f is not a change.
        assert!(!record.mark_hot_rejoin_intent("uuid-b", "epoch-vol1-3", "t"));
    }

    #[test]
    fn hot_rejoin_intent_demotes_a_standby_in_one_write() {
        // The 7b-2 trigger's class: a converged standby is claimed by
        // demoting it to stale AND setting the marker in the same record
        // write — stale+marker must always mean "window not yet flipped".
        let mut record = three_replica_record();
        record.mark_stale("uuid-b", "leg failed", "t0");
        record.mark_standby("uuid-b", "epoch-vol1-2", "chased", "t1");
        record
            .replicas
            .iter_mut()
            .find(|r| r.lvol_uuid == "uuid-b")
            .unwrap()
            .reverted_to = Some("epoch-vol1-1".to_string());

        assert!(record.mark_hot_rejoin_intent("uuid-b", "epoch-vol1-3", "t2"));
        let b = record.get("uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::Stale);
        assert_eq!(b.hot_rejoin.as_deref(), Some("epoch-vol1-3"));
        assert_eq!(b.since.as_deref(), Some("t2"));
        // The chain bookkeeping survives the demote: an unwound window
        // re-heals to standby cheaply.
        assert_eq!(b.last_epoch.as_deref(), Some("epoch-vol1-2"));
        assert_eq!(b.reverted_to.as_deref(), Some("epoch-vol1-1"));

        // A marked standby (post-flip, localizing) is never re-claimed.
        let mut record = three_replica_record();
        record.mark_stale("uuid-b", "leg failed", "t0");
        record.mark_hot_rejoin_intent("uuid-b", "epoch-vol1-3", "t1");
        record.mark_hot_rejoined("uuid-b", "epoch-vol1-3", &["uuid-a".into()], "uuid-head", "t2");
        assert!(!record.mark_hot_rejoin_intent("uuid-b", "epoch-vol1-4", "t3"));
        assert_eq!(
            record.get("uuid-b").unwrap().hot_rejoin.as_deref(),
            Some("epoch-vol1-3")
        );
    }

    #[test]
    fn hot_rejoin_flip_records_epoch_standby_and_head() {
        let now = "2026-07-01T00:00:00Z";
        let mut record = three_replica_record();
        record.apply_epoch_cut(
            &epoch_name("vol1", 2),
            &["uuid-a".into(), "uuid-b".into(), "uuid-c".into()],
            now,
        );
        record.mark_stale("uuid-b", "leg failed", now);
        record.mark_hot_rejoin_intent("uuid-b", &epoch_name("vol1", 3), "t");

        assert!(record.mark_hot_rejoined(
            "uuid-b",
            &epoch_name("vol1", 3),
            &["uuid-a".into(), "uuid-c".into()],
            "uuid-head",
            now,
        ));

        // E_f is a recorded common epoch, cut on exactly the survivors.
        assert_eq!(record.current_epoch.as_deref(), Some("epoch-vol1-3"));
        assert_eq!(record.get("uuid-a").unwrap().last_epoch.as_deref(), Some("epoch-vol1-3"));
        // The rejoined replica: standby at E_f, live head overridden to the
        // esnap clone, marker riding, no write-virgin resume claim.
        let b = record.get("uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::Standby);
        assert_eq!(b.last_epoch.as_deref(), Some("epoch-vol1-3"));
        assert_eq!(b.active_lvol_uuid.as_deref(), Some("uuid-head"));
        assert_eq!(b.hot_rejoin.as_deref(), Some("epoch-vol1-3"));
        assert!(b.reverted_to.is_none());
    }

    #[test]
    fn mark_in_sync_clears_hot_rejoin_marker() {
        let now = "2026-07-01T00:00:00Z";
        let mut record = three_replica_record();
        record.mark_stale("uuid-b", "leg failed", now);
        record.mark_hot_rejoined("uuid-b", &epoch_name("vol1", 3), &["uuid-a".into()], "h", now);
        assert!(record.get("uuid-b").unwrap().hot_rejoin.is_some());

        record.mark_in_sync("uuid-b", &epoch_name("vol1", 3), "localized", now);
        let b = record.get("uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::InSync);
        assert!(b.hot_rejoin.is_none());
    }

    #[test]
    fn clear_hot_rejoin_scrub_and_demote_paths() {
        let now = "2026-07-01T00:00:00Z";
        // Scrub of an uncommitted window: marker gone, state untouched.
        let mut record = three_replica_record();
        record.mark_stale("uuid-b", "leg failed", now);
        record.mark_hot_rejoin_intent("uuid-b", "epoch-vol1-3", "t");
        assert!(record.clear_hot_rejoin("uuid-b", "window died", false, now));
        let b = record.get("uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::Stale);
        assert!(b.hot_rejoin.is_none());

        // Demotion of a committed rejoin: standby → stale + marker gone.
        let mut record = three_replica_record();
        record.mark_stale("uuid-b", "leg failed", now);
        record.mark_hot_rejoined("uuid-b", "epoch-vol1-3", &["uuid-a".into()], "h", now);
        assert!(record.clear_hot_rejoin("uuid-b", "leg lost", true, now));
        let b = record.get("uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::Stale);
        assert!(b.hot_rejoin.is_none());
        assert_eq!(b.reason.as_deref(), Some("leg lost"));
    }

    #[test]
    fn hot_rejoin_intent_stamps_marker_time_and_clears_it_with_the_marker() {
        // F50: the reconcile grace needs to know how old a marker is. The
        // intent write stamps it; every marker clear removes it; legacy
        // records (no timestamp) and garbage timestamps read as "old".
        let mut record = three_replica_record();
        record.mark_stale("uuid-b", "drill", "t0");
        let now = "2026-07-27T22:03:59.700Z";
        assert!(record.mark_hot_rejoin_intent("uuid-b", "epoch-vol1-3", now));
        let b = record.get("uuid-b").unwrap();
        assert_eq!(b.hot_rejoin_at.as_deref(), Some(now));

        // Age arithmetic against a known "now".
        let later = chrono::DateTime::parse_from_rfc3339("2026-07-27T22:05:59.700Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(
            b.hot_rejoin_age(later).map(|d| d.num_seconds()),
            Some(120),
            "marker age measured from the stamp"
        );

        // Unparseable stamp (what pre-F50 fixtures wrote) → None → callers
        // reconcile immediately, the legacy behavior.
        let mut legacy = b.clone();
        legacy.hot_rejoin_at = Some("t".into());
        assert!(legacy.hot_rejoin_age(later).is_none());
        legacy.hot_rejoin_at = None;
        assert!(legacy.hot_rejoin_age(later).is_none());
        // No marker at all → None regardless of the stamp.
        legacy.hot_rejoin = None;
        legacy.hot_rejoin_at = Some(now.into());
        assert!(legacy.hot_rejoin_age(later).is_none());

        // Scrub clear removes the stamp with the marker.
        let mut rec2 = record.clone();
        assert!(rec2.clear_hot_rejoin("uuid-b", "window died", false, "t9"));
        assert!(rec2.get("uuid-b").unwrap().hot_rejoin_at.is_none());

        // Localization complete (mark_in_sync) removes it too.
        record.mark_hot_rejoined("uuid-b", "epoch-vol1-3", &["uuid-a".into()], "h", now);
        record.mark_in_sync("uuid-b", "epoch-vol1-3", "localized", "t9");
        let b = record.get("uuid-b").unwrap();
        assert!(b.hot_rejoin.is_none());
        assert!(b.hot_rejoin_at.is_none());
    }

    #[test]
    fn hot_rejoin_hand_off_drops_only_a_committed_windows_clock() {
        let now = "2026-12-11T23:49:26Z";
        let mut record = three_replica_record();
        record.mark_stale("uuid-b", "drill", "t0");
        assert!(record.mark_hot_rejoin_intent("uuid-b", "epoch-vol1-3", now));

        // Pre-flip (stale + marker): what a LIVE window looks like — the
        // clock is the F50 grace's evidence and must stay.
        assert!(!record.hand_off_hot_rejoin("uuid-b", "epoch-vol1-3"));
        assert_eq!(record.get("uuid-b").unwrap().hot_rejoin_at.as_deref(), Some(now));

        record.mark_hot_rejoined("uuid-b", "epoch-vol1-3", &["uuid-a".into()], "h", now);
        // Another window's marker is not this owner's to release.
        assert!(!record.hand_off_hot_rejoin("uuid-b", "epoch-vol1-4"));
        assert!(!record.hand_off_hot_rejoin("uuid-c", "epoch-vol1-3"));
        assert!(record.get("uuid-b").unwrap().hot_rejoin_at.is_some());

        // Post-flip, this window's marker: the clock goes, the marker and
        // the standby state stay (the reconciler's resume arm owns it).
        assert!(record.hand_off_hot_rejoin("uuid-b", "epoch-vol1-3"));
        let b = record.get("uuid-b").unwrap();
        assert_eq!(b.sync_state, SyncState::Standby);
        assert_eq!(b.hot_rejoin.as_deref(), Some("epoch-vol1-3"));
        assert!(b.hot_rejoin_at.is_none());
        assert!(
            b.hot_rejoin_age(chrono::Utc::now()).is_none(),
            "no clock reads as past the grace"
        );
        // Idempotent.
        assert!(!record.hand_off_hot_rejoin("uuid-b", "epoch-vol1-3"));
    }

    #[test]
    fn hot_rejoin_marker_survives_serde_round_trip() {
        let now = "2026-07-01T00:00:00Z";
        let mut record = three_replica_record();
        record.mark_stale("uuid-b", "leg failed", now);
        record.mark_hot_rejoin_intent("uuid-b", "epoch-vol1-3", "t");
        let round =
            VolumeSyncRecord::from_annotation(&record.to_annotation()).expect("round trip");
        assert_eq!(round, record);
        // Records written by pre-7b builds (no marker field) still parse.
        let legacy = r#"{"replicas":[{"node_name":"n","node_uid":"u","lvol_uuid":"x","sync_state":"in_sync"}]}"#;
        let parsed = VolumeSyncRecord::from_annotation(legacy).expect("legacy parse");
        assert!(parsed.replicas[0].hot_rejoin.is_none());
    }

    // ── maintenance drain (the csi-node roll fence) ──────────────────────

    const T_NOW: &str = "2026-07-01T00:00:00Z";
    const T_FUTURE: &str = "2026-07-01T00:15:00Z";
    const T_PAST: &str = "2026-06-30T23:00:00Z";

    #[test]
    fn drain_for_maintenance_is_one_record_round() {
        let mut r = three_replica_record();
        assert!(r.drain_for_maintenance("uuid-b", T_FUTURE, T_NOW));
        let b = r.get("uuid-b").unwrap();
        // Stale-mark (= writer-set exit) + suppression mark, one write.
        assert_eq!(b.sync_state, SyncState::Stale);
        assert_eq!(b.maint_drain.as_deref(), Some(T_FUTURE));
        assert!(!r.writer_uuids().contains(&"uuid-b".to_string()));
        // Idempotent re-drive only refreshes the lease.
        assert!(!r.drain_for_maintenance("uuid-b", T_FUTURE, T_NOW));
        let later = "2026-07-01T00:30:00Z";
        assert!(r.drain_for_maintenance("uuid-b", later, T_NOW));
        assert_eq!(r.get("uuid-b").unwrap().maint_drain.as_deref(), Some(later));
    }

    #[test]
    fn drain_refuses_marked_and_last_insync_legs() {
        let mut r = three_replica_record();
        // A leg claimed by a hot-rejoin window belongs to the window.
        r.mark_stale("uuid-b", "leg failed", T_NOW);
        r.mark_hot_rejoin_intent("uuid-b", "epoch-vol1-1", T_NOW);
        assert!(!r.drain_for_maintenance("uuid-b", T_FUTURE, T_NOW));
        assert!(r.get("uuid-b").unwrap().maint_drain.is_none());
        // Never drain the volume's only in-sync leg (the belt behind the
        // barrier — the model's last-serving-leg outage).
        r.mark_stale("uuid-c", "leg failed", T_NOW);
        assert!(!r.drain_for_maintenance("uuid-a", T_FUTURE, T_NOW));
        assert_eq!(r.get("uuid-a").unwrap().sync_state, SyncState::InSync);
    }

    #[test]
    fn drain_refuses_while_another_leg_is_marked_or_unhealed() {
        // The two-roller belts (model runs FlintReplicationRollerRace /
        // RollerRaceFixed — F59 candidate): a stale-snapshot drain from a
        // deposed-but-alive roller must be refused by the MUTATION itself,
        // where the rv-guarded retry re-runs it against the fresh record —
        // the planner's one-node-at-a-time and barrier reads are snapshot-
        // stale by construction.
        let mut r = three_replica_record();
        assert!(r.drain_for_maintenance("uuid-b", T_FUTURE, T_NOW));
        // Another node's leg carries a live mark: refuse (exclusivity).
        assert!(!r.drain_for_maintenance("uuid-a", T_FUTURE, T_NOW));
        assert_eq!(r.get("uuid-a").unwrap().sync_state, SyncState::InSync);
        assert!(r.get("uuid-a").unwrap().maint_drain.is_none());
        // Mark cleared but the leg not yet readmitted (still Stale): the
        // barrier half — TLC beat a marks-only belt with exactly this
        // capture→drain→roll→clear→commit erosion.
        assert!(r.set_maint_drain("uuid-b", None));
        assert!(!r.drain_for_maintenance("uuid-a", T_FUTURE, T_NOW));
        // Fully readmitted: the next node's drain is legitimate again.
        r.replicas.iter_mut().find(|x| x.lvol_uuid == "uuid-b").unwrap().sync_state =
            SyncState::InSync;
        assert!(r.drain_for_maintenance("uuid-a", T_FUTURE, T_NOW));
    }

    #[test]
    fn maint_drain_lease_expires_toward_readmission() {
        let mut r = three_replica_record();
        r.drain_for_maintenance("uuid-b", T_FUTURE, T_NOW);
        let b = r.get("uuid-b").unwrap();
        assert!(b.maint_drain_live(T_NOW));
        // Past the deadline: the mark reads as absent — SuppressExpire.
        assert!(!b.maint_drain_live("2026-07-01T01:00:00Z"));
        // Expired-at-write and garbage deadlines also read as absent
        // (fail toward readmission, never toward permanent suppression).
        let mut r2 = three_replica_record();
        r2.drain_for_maintenance("uuid-b", T_PAST, T_NOW);
        assert!(!r2.get("uuid-b").unwrap().maint_drain_live(T_NOW));
        let mut r3 = three_replica_record();
        r3.drain_for_maintenance("uuid-b", "not-a-timestamp", T_NOW);
        assert!(!r3.get("uuid-b").unwrap().maint_drain_live(T_NOW));
    }

    #[test]
    fn set_maint_drain_clears_and_renews_without_touching_state() {
        let mut r = three_replica_record();
        r.drain_for_maintenance("uuid-b", T_FUTURE, T_NOW);
        assert!(r.set_maint_drain("uuid-b", None));
        let b = r.get("uuid-b").unwrap();
        assert!(b.maint_drain.is_none());
        assert_eq!(b.sync_state, SyncState::Stale); // state untouched: hot rejoin owns readmission
        assert!(!r.set_maint_drain("uuid-b", None)); // idempotent
        assert!(r.set_maint_drain("uuid-b", Some(T_FUTURE)));
    }

    #[test]
    fn live_maint_mark_refuses_hot_rejoin_intent() {
        let mut r = three_replica_record();
        r.drain_for_maintenance("uuid-b", T_FUTURE, T_NOW);
        // The record-layer belt: a drained leg is the roll's, not a
        // window target — whatever path tries to mark it.
        assert!(!r.mark_hot_rejoin_intent("uuid-b", "epoch-vol1-1", T_NOW));
        assert!(r.get("uuid-b").unwrap().hot_rejoin.is_none());
        // Once the lease expires, intent is allowed again.
        assert!(r.mark_hot_rejoin_intent("uuid-b", "epoch-vol1-1", "2026-07-01T01:00:00Z"));
    }

    #[test]
    fn maint_mark_survives_serde_and_legacy_records_read_unmarked() {
        let mut record = three_replica_record();
        record.drain_for_maintenance("uuid-b", T_FUTURE, T_NOW);
        let round =
            VolumeSyncRecord::from_annotation(&record.to_annotation()).expect("round trip");
        assert_eq!(round, record);
        let legacy = r#"{"replicas":[{"node_name":"n","node_uid":"u","lvol_uuid":"x","sync_state":"stale"}]}"#;
        let parsed = VolumeSyncRecord::from_annotation(legacy).expect("legacy parse");
        assert!(parsed.replicas[0].maint_drain.is_none());
        assert!(!parsed.replicas[0].maint_drain_live(T_NOW));
    }
}
