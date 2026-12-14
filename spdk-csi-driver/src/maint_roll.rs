//! The maintenance roller — the csi-node roll landmine fix
//! (docs/maintenance-drain-csi-node-roll.md; formal model: the maintenance
//! tranche of formal/FlintReplication.tla).
//!
//! A DaemonSet roll restarts spdk-tgt on every node — a PLANNED data-plane
//! outage per node that the raid cannot distinguish from a failure. On
//! RollingUpdate semantics (k8s default), P4's dead-target detection faults
//! each rolled serving leg out, and rolling the next node on pod-readiness
//! while the previous leg is still un-readmitted takes the volume to
//! serving = {} with ZERO real failures — TLC finds it in 5 steps
//! (FlintReplicationRollUnfenced.cfg). The fix is three separately
//! necessary guards, each with a TLC mutation that rediscovers its loss:
//!
//!   FENCE    drain-before-restart: gracefully remove each serving leg the
//!            node hosts (one record CAS: stale-mark = writer-set exit +
//!            leased suppression mark, THEN the raid-level remove), so the
//!            restart only ever touches non-serving legs. P4 stays
//!            always-on — no maintenance awareness, nothing to hide a real
//!            reclaim behind.
//!   BARRIER  the next node waits for FULL readmission (every replica
//!            in_sync, no markers, no marks) — NOT pod-readiness, which is
//!            all the DS controller knows (FlintReplicationRollBarrier).
//!   LEASE    the suppression mark self-clears: readers treat an expired
//!            deadline as absent, so a dead roller's drain readmits
//!            (FlintReplicationRollLease's parked-standby lasso).
//!
//! The roller is level-triggered: each tick observes (DS revision, pods,
//! records) and performs ONE step — drain, delete, or clear — so a
//! controller restart resumes the campaign from the observable state
//! alone. It runs only when the DS updateStrategy is OnDelete (the chart
//! sets it with maintenance.drainRoll.enabled): under RollingUpdate the
//! DS controller deletes pods on its own schedule and a concurrent drain
//! would be uncoordinated.
//!
//! The LOCAL half of the landmine — consumers co-located with the rolled
//! tgt lose their staged device — is below this module's abstraction
//! (kernel/ublk continuity; see the design doc). The roller warns when a
//! node it is about to roll hosts consumers.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use k8s_openapi::api::apps::v1::{ControllerRevision, DaemonSet};
use k8s_openapi::api::core::v1::{Pod, PersistentVolume};
use k8s_openapi::api::storage::v1::VolumeAttachment;
use kube::api::{Api, ListParams};
use serde_json::json;
use tracing::{info, warn};

use crate::catchup::{CatchupRpc, CatchupStore, RpcError};
use crate::driver::SpdkCsiDriver;
use crate::replica_sync::{self, SyncState};

/// Pod label of the csi-node DaemonSet's pods (chart node.yaml).
pub const NODE_POD_LABEL: &str = "app=flint-csi-node";
/// The label the DS controller stamps on both pods and ControllerRevisions.
pub const REVISION_HASH_LABEL: &str = "controller-revision-hash";

// ---------------------------------------------------------------------------
// Kill switch — the S2 pattern: env-free core + thin wrapper.
// ---------------------------------------------------------------------------

/// Maintenance-drain kill switch — pure core (the F43 lesson: env-free
/// logic + a thin wrapper, so tests never mutate process env). Default ON:
/// only an explicit disabled/false/0 turns the roller off. The roller is
/// additionally inert unless the DS updateStrategy is OnDelete, so the
/// code-side default is safe on charts that never opted in.
pub fn maint_drain(setting: Option<&str>) -> bool {
    !setting
        .map(|v| {
            v.eq_ignore_ascii_case("disabled") || v.eq_ignore_ascii_case("false") || v == "0"
        })
        .unwrap_or(false)
}

/// Thin env wrapper over [`maint_drain`].
pub fn maint_drain_enabled() -> bool {
    maint_drain(std::env::var("FLINT_MAINT_DRAIN").ok().as_deref())
}

/// Whether the roller rolls a node that hosts a consumer's raid, instead of
/// refusing it (F62). Pure core, like [`maint_drain`]. Default OFF: only an
/// explicit enabled/true/1 turns it on. Design and the model's verdict:
/// `docs/roll-consumer-nodes.md`.
pub fn roll_consumer_nodes(setting: Option<&str>) -> bool {
    setting
        .map(|v| v.eq_ignore_ascii_case("enabled") || v.eq_ignore_ascii_case("true") || v == "1")
        .unwrap_or(false)
}

/// Thin env wrapper over [`roll_consumer_nodes`].
pub fn roll_consumer_nodes_enabled() -> bool {
    roll_consumer_nodes(std::env::var("FLINT_MAINT_ROLL_CONSUMER_NODES").ok().as_deref())
}

/// How many times one campaign may drain a node and abandon it before the
/// roller stops draining it ([`RollView::abandon_exhausted`]).
pub const MAX_ABANDONS: u32 = 3;

/// node -> (DaemonSet revision the count belongs to, abandons).
type Abandons = std::collections::HashMap<String, (String, u32)>;

/// Count one abandon of `node` in the campaign for `revision`; a count kept
/// for another revision starts again. Pure core of [`note_abandon`].
fn count_abandon(map: &mut Abandons, node: &str, revision: &str) -> u32 {
    let e = map
        .entry(node.to_string())
        .or_insert_with(|| (revision.to_string(), 0));
    if e.0 != revision {
        *e = (revision.to_string(), 0);
    }
    e.1 = e.1.saturating_add(1);
    e.1
}

/// The nodes abandoned at least `max` times in the campaign for `revision`,
/// sorted. Pure core of [`abandons_exhausted`].
fn exhausted_in(map: &Abandons, revision: &str, max: u32) -> Vec<(String, u32)> {
    let mut out: Vec<(String, u32)> = map
        .iter()
        .filter(|(_, (rev, n))| rev == revision && *n >= max)
        .map(|(node, (_, n))| (node.clone(), *n))
        .collect();
    out.sort();
    out
}

fn abandons() -> &'static std::sync::Mutex<Abandons> {
    static A: std::sync::OnceLock<std::sync::Mutex<Abandons>> = std::sync::OnceLock::new();
    A.get_or_init(Default::default)
}

fn note_abandon(node: &str, revision: &str) -> u32 {
    let mut m = abandons().lock().unwrap_or_else(|e| e.into_inner());
    count_abandon(&mut m, node, revision)
}

fn abandons_exhausted(revision: &str) -> Vec<(String, u32)> {
    let m = abandons().lock().unwrap_or_else(|e| e.into_inner());
    exhausted_in(&m, revision, MAX_ABANDONS)
}

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct MaintRollConfig {
    pub enabled: bool,
    /// Namespace of the csi-node DaemonSet.
    pub namespace: String,
    /// DaemonSet name (chart: flint-csi-node).
    pub ds_name: String,
    /// Suppression-mark lease. Renewed every tick by a live roller; an
    /// expired mark reads as absent (readmission resumes). Must exceed the
    /// tick by a comfortable margin.
    pub suppress_ttl: Duration,
    pub tick: Duration,
    /// Roll a node that hosts a consumer's raid, last, instead of refusing
    /// it (`FLINT_MAINT_ROLL_CONSUMER_NODES`, default off).
    pub roll_consumer_nodes: bool,
}

impl Default for MaintRollConfig {
    fn default() -> Self {
        Self {
            roll_consumer_nodes: false,
            enabled: true,
            namespace: "default".to_string(),
            ds_name: "flint-csi-node".to_string(),
            suppress_ttl: Duration::from_secs(900),
            tick: Duration::from_secs(60),
        }
    }
}

impl MaintRollConfig {
    pub fn from_env() -> Self {
        let d = Self::default();
        Self {
            enabled: maint_drain_enabled(),
            namespace: std::env::var("FLINT_NAMESPACE").unwrap_or(d.namespace),
            ds_name: std::env::var("FLINT_MAINT_DS_NAME").unwrap_or(d.ds_name),
            suppress_ttl: env_secs("FLINT_MAINT_SUPPRESS_TTL_SECS", d.suppress_ttl),
            tick: env_secs("FLINT_MAINT_TICK_SECS", d.tick),
            roll_consumer_nodes: roll_consumer_nodes_enabled(),
        }
    }
}

fn env_secs(var: &str, default: Duration) -> Duration {
    std::env::var(var)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&s| s > 0)
        .map(Duration::from_secs)
        .unwrap_or(default)
}

// ---------------------------------------------------------------------------
// The pure planner — one step per tick, mirroring the model's actions.
// ---------------------------------------------------------------------------

/// One csi-node pod as the planner sees it.
#[derive(Debug, Clone)]
pub struct RollPodView {
    pub pod_name: String,
    pub node_name: String,
    /// Pod's controller-revision-hash matches the DS's latest revision.
    pub current_rev: bool,
    pub ready: bool,
}

/// Everything the planner needs, observed by the tick.
#[derive(Debug, Clone)]
pub struct RollView {
    /// DS updateStrategy is OnDelete — the roller owns pod deletion.
    pub on_delete: bool,
    pub pods: Vec<RollPodView>,
    /// Nodes holding at least one LIVE suppression mark (expired marks
    /// read as absent — the lease).
    pub marked_nodes: Vec<String>,
    /// Marked nodes that STILL have undrained serving legs (a prior
    /// drain pass was cut short: claim skip, controller restart, a new
    /// attach landing mid-campaign). The multi-volume gap the one-leg
    /// formal model cannot express: "node drained" is per-volume in
    /// code, and the pod delete must wait for ALL of them — deleting a
    /// half-drained node's pod blackholes every leg the pass missed.
    /// Volumes whose consumer IS the node (the local half) and
    /// unattached volumes are deliberately excluded — the drain skips
    /// them by design.
    pub drain_incomplete: Vec<String>,
    /// F61: pending nodes whose drain pass has RUN and legitimately had
    /// nothing to mark — every volume with a leg here was skipped by
    /// design (`consumer == node`, i.e. the serving raid lives on this
    /// node; unattached; or no legs at all, e.g. a control plane running
    /// the DS). Found live on runao 2026-07-30 by drill 3.14's first run:
    /// `DeletePod` used to be reachable ONLY via `marked_nodes`, so such a
    /// node yielded zero marks, the planner fell through to `Drain`, and
    /// the campaign livelocked one tick per 60s forever.
    ///
    /// Kept as an observation (recomputed every tick from the same gather)
    /// rather than remembered, so the roller stays resumable from
    /// observable state alone after a restart.
    pub nothing_to_drain: Vec<String>,
    /// F61: `nothing_to_drain` nodes that are the LAST serving member of
    /// some volume — these must NOT be rolled. The local half is rolled
    /// knowingly (its tgt restarts under a live serving raid, the
    /// documented staged-device gap) but never as the last member, or the
    /// roll manufactures an outage with zero real failures. TLC found that
    /// as `Inv_PlannedRollNeverCausesOutage` the moment the F61 fix let
    /// the pod delete through. Per-node, so it can never be evaluated
    /// against a different node than the one being rolled.
    pub local_last_serving: Vec<String>,
    /// F62: nodes that CONSUME one of their own volumes. Such a node hosts
    /// that volume's raid composition inside its own spdk-tgt, so deleting
    /// its csi-node pod kills the tgt and the composition dies with it —
    /// no RPC, no base removal, no leg fault, and every leg left healthy on
    /// disk and recorded in_sync. Worse, kubelet's bookkeeping still says
    /// STAGED, so NodeStage is never called again and nothing re-creates it:
    /// a permanent outage from a planned, failure-free operation.
    ///
    /// Strictly narrower than `nothing_to_drain`, and the distinction is the
    /// point: that set also holds nodes with unattached volumes or no legs
    /// at all, where there is no composition here to lose and rolling is
    /// both safe and REQUIRED for the DaemonSet to converge. Refusing all of
    /// `nothing_to_drain` would rebuild F61's livelock; refusing none of it
    /// is F62.
    ///
    /// Note the predicate does not ask whether this node holds a leg. A node
    /// consuming a volume whose legs are all remote still hosts the raid —
    /// over NVMe-oF — and rolling it destroys that composition just the same.
    pub local_consumer_nodes: Vec<String>,
    /// The setting (`MaintRollConfig::roll_consumer_nodes`): roll
    /// `local_consumer_nodes` last instead of refusing them. The node agent
    /// rebuilds the raids in place once the pod is back, and each consumer
    /// on the node pauses until then (docs/roll-consumer-nodes.md).
    pub roll_consumer_nodes: bool,
    /// `local_consumer_nodes` on which EVERY volume consumed there passes
    /// the barrier: all replicas in_sync, none mid hot-rejoin, the serving
    /// raid present with a configured base. Read only under
    /// `roll_consumer_nodes`, and only for a MARKED node, where the global
    /// `fully_redundant` cannot be asked: the legs this roller drained on
    /// the node are stale by its own hand. Two cases look alike there and
    /// this tells them apart. A node whose mark is for a volume consumed
    /// ELSEWHERE, and which also hosts another volume's consumer, is in this
    /// set: delete its pod. A node drained while remotely consumed, onto
    /// which that same volume's consumer then moved, is not (the volume's
    /// leg here is stale): abandon it, as F63 does.
    pub local_consumers_redundant: Vec<String>,
    /// The loop stop. Nodes this roller has drained and then ABANDONED
    /// (marks lifted with the pod still on the old revision) at least
    /// [`MAX_ABANDONS`] times in this campaign, with the count. A node is
    /// abandoned when a consumer turns up on it between its drain and its
    /// delete; once is the world moving, and the planner's tests and the
    /// campaign simulation show the roller does not do it to itself. This
    /// is for what they did not think of: a node drained and abandoned over
    /// and over costs a copy's redundancy every time round, so the roller
    /// stops draining it and names it. Counted in memory, per DaemonSet
    /// revision; empty unless `roll_consumer_nodes`.
    pub abandon_exhausted: Vec<(String, u32)>,
    /// Nodes whose spdk-tgt hosts a pnfs-block export with LIVE remote
    /// initiators — the roller's blind spot until now (design §11).
    ///
    /// A block export lives in the csi-node tgt COLOCATED with its MDS
    /// shard, and its clients are kernel NVMe-oF initiators on OTHER
    /// nodes. None of that is visible anywhere else in this module's
    /// world: a block volume has no raid replicas, so it never enters
    /// `gather_volume_maint` at all, and its consumers hold no
    /// VolumeAttachment on the node being rolled. Deleting this pod
    /// therefore takes the target down under every one of them at once
    /// — with the MDS's own fallback lane dying alongside it, since the
    /// MDS drives the SAME tgt over the shared socket. There is no
    /// drain that survives that, which is why these nodes are refused
    /// rather than queued behind a barrier.
    ///
    /// Emptiness is load-bearing in the other direction too (the F61
    /// lesson): an export node with NO initiators is perfectly rollable
    /// — the MDS's startup reconcile rebuilds its subsystems — and
    /// refusing it would rebuild the livelock. So the predicate is
    /// "hosts an export AND someone is connected", never "hosts an
    /// export".
    pub block_busy_nodes: Vec<BlockBusyNode>,
    /// The barrier input: every multi-replica volume fully redundant —
    /// all replicas in_sync, no hot-rejoin markers, no live marks.
    pub fully_redundant: bool,
    /// Operator-facing note when the barrier fails (which volume, why).
    pub barrier_note: String,
}

/// One node hosting a block export that clients are actively connected
/// to, with enough detail for the refusal to be actionable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockBusyNode {
    pub node: String,
    /// Live admissions (node attachments + client-earned), all volumes.
    pub initiators: usize,
    /// The volumes they are connected for, distinct and sorted.
    pub volumes: Vec<String>,
}

/// Why the roller will not touch a node. Both causes are terminal and
/// both need an operator, but they need DIFFERENT operators: a local
/// consumer is moved by rescheduling a pod on this node, while block
/// initiators are somewhere else entirely and are cleared by draining
/// the workloads that hold them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefusalCause {
    /// F62: the node consumes one of its own volumes, so its tgt holds
    /// that volume's raid composition.
    LocalConsumer,
    /// The node's tgt serves a live pnfs-block export.
    BlockInitiators { initiators: usize, volumes: Vec<String> },
    /// The roller drained this node and had to abandon it `times` times in
    /// one campaign ([`RollView::abandon_exhausted`]).
    AbandonedRepeatedly { times: u32 },
}

impl RefusalCause {
    /// The operator-facing why, in one clause.
    pub fn describe(&self) -> String {
        match self {
            Self::LocalConsumer => "consumes its own volume — its tgt hosts the raid \
                                    composition, which the pod delete would destroy"
                .to_string(),
            Self::BlockInitiators { initiators, volumes } => format!(
                "serves a live pnfs-block export ({} initiator(s) on {}) — restarting its \
                 spdk-tgt would pull the namespace out from under every one of them",
                initiators,
                volumes.join(", ")
            ),
            Self::AbandonedRepeatedly { times } => format!(
                "was drained and then abandoned {times} times in this campaign (a consumer \
                 arrived on it between the drain and the pod delete each time) — the roller \
                 has stopped draining it so its legs are not taken out of service again. It \
                 is retried on the next DaemonSet revision or controller restart"
            ),
        }
    }
}

/// A node the campaign will not roll, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollRefusal {
    pub node: String,
    pub cause: RefusalCause,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RollStep {
    /// Nothing to do: no pending pods, no marks.
    Idle,
    /// MaintClear: `node`'s restart completed (pod current + Ready) — lift
    /// its suppression marks; the normal hot-rejoin machinery readmits.
    ClearMarks { node: String },
    /// RollStart: `node` is drained (marks live) and its pod still runs
    /// the old revision — delete it; the DS controller recreates it at
    /// the current template (OnDelete).
    DeletePod { pod: String, node: String },
    /// MaintDrain: the barrier holds and `node` awaits its roll — drain
    /// every serving leg it hosts (the marks make this observable; the
    /// pod delete happens on a later tick).
    Drain { node: String },
    /// Blocked, with the reason (barrier not satisfied, pod mid-recreate,
    /// strategy not OnDelete). The campaign resumes when the world moves.
    Blocked { reason: String },
    /// F62: every node this roller CAN roll has been rolled, and these are
    /// the ones it will not touch — each hosts something in its own tgt
    /// that the pod delete would take down: a raid composition it consumes
    /// itself (the node agent rebuilds it, and the consumer pauses until
    /// then; refused unless `roll_consumer_nodes`), or a live block export.
    /// A terminal outcome, deliberately distinct from `Idle`: reporting
    /// "done" with nodes still on the old revision is the silent give-up
    /// that F61 was, wearing better manners. The operator clears the
    /// named cause, then re-runs the campaign.
    Refused { nodes: Vec<RollRefusal> },
}

/// Decide this tick's single step. Pure — the tick owns observation and
/// execution. One node in maintenance at a time is an invariant the
/// planner PRESERVES (it never drains while marks exist) and the drain
/// step ESTABLISHES (marks before delete).
pub fn plan_roll(view: &RollView) -> RollStep {
    if !view.on_delete {
        return RollStep::Blocked {
            reason: "csi-node DS updateStrategy is not OnDelete — the roller stands down \
                     (set maintenance.drainRoll.enabled in the chart)"
                .to_string(),
        };
    }
    // A marked node is mid-roll: finish it before anything else.
    if let Some(node) = view.marked_nodes.first() {
        let pod = view.pods.iter().find(|p| &p.node_name == node);
        return match pod {
            Some(p) if p.current_rev && p.ready => RollStep::ClearMarks { node: node.clone() },
            // Half-drained (some volumes' legs still serving): finish
            // the drain before the delete — the fence is per-volume.
            Some(p) if !p.current_rev && view.drain_incomplete.iter().any(|n| n == node) => {
                RollStep::Drain { node: node.clone() }
            }
            // F63: the consumer can arrive DURING the roll. This node was
            // drained and marked while its legs were remotely consumed, and
            // in the tick since then the consumer relocated ONTO it — so it
            // now hosts the composition and deleting its pod would destroy
            // the volume. F62 through the hole in F62's own fix: fix B
            // filtered the pending-SELECTION path and left this
            // COMPLETION path untouched, which is reachable in the one-tick
            // window between a drain and its delete (a spot reclaim,
            // eviction or reschedule is enough).
            //
            // Clearing the marks is the right answer, and the only one.
            // Deleting the pod is F62. Holding the marks is worse than it
            // looks: `renew_marks` runs on the blocked/refused paths, so a
            // LIVE roller would renew this node's suppression forever and
            // park its already-drained leg at reduced redundancy
            // permanently — the MaintPark lasso, re-created by the refusal.
            // So: lift the suppression, let hot-rejoin readmit the leg, and
            // let the standing Refused report name the node (it is pending
            // and local, so it appears there on a later tick).
            //
            // Found by TLC (FlintReplicationRefusalClears.cfg) within the
            // hour of fix B being live-gated, via MaintenanceEventuallyLifts
            // — the exact converse of how F62 was found.
            //
            // Under `roll_consumer_nodes` the same node splits in two, by
            // what is consumed on it. If every volume consumed here is fully
            // redundant, the mark is for some OTHER volume's leg and the
            // node is simply a consumer node whose drain is done: delete the
            // pod (the consumers pause, the node agent rebuilds). If one is
            // not, this is F63 proper — the consumer of the very volume
            // whose leg was drained here has arrived — and the answer is
            // still to abandon: its pause must not begin with a copy
            // already out (FlintReplication.tla,
            // Inv_LocalPauseAtFullRedundancy; RollLocalNoBarrier is the run
            // that fails without this). Without the split a node hosting
            // one volume's consumer and another volume's leg would be
            // drained, abandoned and drained again for ever — the model has
            // one volume and cannot see that; plan_roll's tests can.
            Some(p) if !p.current_rev
                    && view.local_consumer_nodes.iter().any(|n| n == node) =>
            {
                if view.roll_consumer_nodes
                    && view.local_consumers_redundant.iter().any(|n| n == node)
                    && !view.block_busy_nodes.iter().any(|b| &b.node == node)
                {
                    RollStep::DeletePod {
                        pod: p.pod_name.clone(),
                        node: node.clone(),
                    }
                } else {
                    RollStep::ClearMarks { node: node.clone() }
                }
            }
            // The same completion-path hole, block edition, and reachable
            // the same way: this node was drained and marked while its
            // export was idle, and a client connected in the window
            // before the delete (a pod scheduling onto a pnfs-block PVC
            // is all it takes). F63's fix filtered the SELECTION path;
            // arriving initiators need the same treatment here or the
            // delete lands on a target with live clients on it.
            //
            // ClearMarks for F63's reason, not merely by analogy: holding
            // the marks would park an already-drained raid leg at reduced
            // redundancy for as long as the block clients stay, and
            // `renew_marks` runs on the refused path, so a live roller
            // would renew that suppression forever. Lift it, let
            // hot-rejoin readmit the leg, and let the standing Refused
            // report name the node.
            Some(p) if !p.current_rev
                    && view.block_busy_nodes.iter().any(|b| &b.node == node) =>
            {
                RollStep::ClearMarks { node: node.clone() }
            }
            Some(p) if !p.current_rev => RollStep::DeletePod {
                pod: p.pod_name.clone(),
                node: node.clone(),
            },
            Some(_) => RollStep::Blocked {
                reason: format!("waiting for {node}'s recreated pod to become Ready"),
            },
            None => RollStep::Blocked {
                reason: format!("waiting for the DS controller to recreate {node}'s pod"),
            },
        };
    }
    // No marks: pick the next pending node (stale revision), behind the
    // barrier. Sorted for a deterministic campaign order.
    //
    // F62: local-consumer nodes are REFUSED, not queued. Skipping them here
    // (rather than blocking on them) is what keeps the campaign converging
    // for every other node — the same requirement that made the model's
    // one-node-in-flight gate count maintSkipped alongside rolled.
    //
    // Under `roll_consumer_nodes` they are queued instead, LAST. The order
    // is the planner's and not a guard at the delete: the roller finishes
    // one node before it starts the next, so a consumer node taken early
    // and held would stop the campaign. No model property depends on the
    // order; its reason is that a release which cannot start shows itself
    // on a node with no consumer on it, and the barrier stops the campaign
    // there before any consumer has paused.
    let is_consumer =
        |p: &RollPodView| view.local_consumer_nodes.iter().any(|n| n == &p.node_name);
    let mut pending: Vec<&RollPodView> = view
        .pods
        .iter()
        .filter(|p| !p.current_rev)
        .filter(|p| view.roll_consumer_nodes || !is_consumer(p))
        .filter(|p| !view.block_busy_nodes.iter().any(|b| b.node == p.node_name))
        .filter(|p| !view.abandon_exhausted.iter().any(|(n, _)| n == &p.node_name))
        .collect();
    pending.sort_by(|a, b| {
        (is_consumer(a), &a.node_name).cmp(&(is_consumer(b), &b.node_name))
    });
    let Some(next) = pending.first() else {
        // Nothing left that we may roll. If refusals are what remain, SAY SO
        // — an Idle here would read as a converged campaign.
        let refused = refusals(view);
        if !refused.is_empty() {
            return RollStep::Refused { nodes: refused };
        }
        return RollStep::Idle;
    };
    if !view.fully_redundant {
        return RollStep::Blocked {
            reason: format!(
                "barrier: not fully redundant ({}) — the roll waits (readmitted, not pod-ready)",
                view.barrier_note
            ),
        };
    }
    // F61: this node's drain pass already ran and had nothing to mark, so
    // waiting for a mark that will never come is a livelock. Delete the pod.
    // The model states the same eligibility (RollStart under
    // MaintProcessedGate): the pass ran AND either the leg is out of the
    // raid, or it is a local-half leg with a survivor behind it.
    if view.nothing_to_drain.iter().any(|n| n == &next.node_name) {
        if view.local_last_serving.iter().any(|n| n == &next.node_name) {
            return RollStep::Blocked {
                reason: format!(
                    "{}'s legs are consumed locally and it is the last serving member — \
                     rolling it now would take the volume down with no failure at all; \
                     waiting for redundancy",
                    next.node_name
                ),
            };
        }
        return RollStep::DeletePod {
            pod: next.pod_name.clone(),
            node: next.node_name.clone(),
        };
    }
    RollStep::Drain {
        node: next.node_name.clone(),
    }
}

/// The two-step block read: shard statuses, then Node addresses ONLY if
/// some shard failed to name its own node. Split out of the tick so the
/// "don't list Nodes unless you must" rule lives next to the reason for
/// it, and so the error type stays one string the caller can log.
async fn read_block_busy(block: &dyn BlockRollOps) -> Result<Vec<BlockBusyNode>, String> {
    let exports = block.block_exports().await.map_err(|e| e.to_string())?;
    let needs_addrs = exports
        .iter()
        .any(|e| e.enabled && !e.initiators.is_empty() && e.export_node.is_empty());
    let addrs = if needs_addrs {
        block.node_addresses().await.map_err(|e| e.to_string())?
    } else {
        Vec::new()
    };
    resolve_block_busy(&exports, &addrs)
}

/// The standing refusal report: every PENDING node the campaign will not
/// roll, with its cause. Block initiators are reported first when a node
/// has both, because they are the surprising half — a local consumer is
/// visible in `kubectl get pods -o wide`, while the clients of a block
/// export are on other nodes entirely and hold no object here at all.
fn refusals(view: &RollView) -> Vec<RollRefusal> {
    let mut out: Vec<RollRefusal> = Vec::new();
    for pod in view.pods.iter().filter(|p| !p.current_rev) {
        let cause = if let Some(b) = view
            .block_busy_nodes
            .iter()
            .find(|b| b.node == pod.node_name)
        {
            Some(RefusalCause::BlockInitiators {
                initiators: b.initiators,
                volumes: b.volumes.clone(),
            })
        } else if let Some((_, times)) = view
            .abandon_exhausted
            .iter()
            .find(|(n, _)| n == &pod.node_name)
        {
            Some(RefusalCause::AbandonedRepeatedly { times: *times })
        } else if !view.roll_consumer_nodes
            && view.local_consumer_nodes.iter().any(|n| n == &pod.node_name)
        {
            Some(RefusalCause::LocalConsumer)
        } else {
            None
        };
        if let Some(cause) = cause {
            if !out.iter().any(|r| r.node == pod.node_name) {
                out.push(RollRefusal { node: pod.node_name.clone(), cause });
            }
        }
    }
    out.sort_by(|a, b| a.node.cmp(&b.node));
    out
}

// ---------------------------------------------------------------------------
// The block-export read: which nodes are serving live initiators.
// ---------------------------------------------------------------------------

/// Fold every shard's `BlockExportStatus` into the per-node answer the
/// planner needs.
///
/// `node_addrs` is `(node, addresses)` from the Node objects, used only
/// as the fallback for a shard whose MDS predates `FLINT_NODE_NAME` and
/// so reports its listener address instead of its node name.
///
/// Returns `Err` when a shard has initiators but its export node cannot
/// be named. That is not a corner to paper over: we would know that
/// SOMEBODY loses their device to a roll without knowing whose roll it
/// is, and every node would have to be presumed safe for the campaign to
/// proceed. The caller blocks instead — the tick's error path — which
/// costs a paused upgrade and never costs a client its namespace.
pub fn resolve_block_busy(
    exports: &[crate::pnfs_csi::BlockExportView],
    node_addrs: &[(String, Vec<String>)],
) -> Result<Vec<BlockBusyNode>, String> {
    let mut by_node: std::collections::HashMap<String, (usize, Vec<String>)> =
        std::collections::HashMap::new();
    for e in exports {
        // An export nobody is connected to is rollable, and saying so is
        // what keeps the campaign converging (F61).
        if !e.enabled || e.initiators.is_empty() {
            continue;
        }
        let node = if !e.export_node.is_empty() {
            e.export_node.clone()
        } else {
            match node_addrs
                .iter()
                .find(|(_, addrs)| addrs.iter().any(|a| a == &e.export_traddr))
            {
                Some((n, _)) => n.clone(),
                None => {
                    return Err(format!(
                        "a block export with {} live initiator(s) listens on {}, which \
                         matches no node address — the roller cannot tell which node's \
                         tgt serves it (upgrade the MDS chart so it reports \
                         FLINT_NODE_NAME)",
                        e.initiators.len(),
                        if e.export_traddr.is_empty() { "<no address>" } else { &e.export_traddr },
                    ))
                }
            }
        };
        let entry = by_node.entry(node).or_insert((0, Vec::new()));
        entry.0 += e.initiators.len();
        for i in &e.initiators {
            if !entry.1.contains(&i.volume_id) {
                entry.1.push(i.volume_id.clone());
            }
        }
    }
    let mut out: Vec<BlockBusyNode> = by_node
        .into_iter()
        .map(|(node, (initiators, mut volumes))| {
            volumes.sort();
            BlockBusyNode { node, initiators, volumes }
        })
        .collect();
    out.sort_by(|a, b| a.node.cmp(&b.node));
    Ok(out)
}

// ---------------------------------------------------------------------------
// Kube observation ops (mockable, the KubeCutoverOps pattern).
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DsState {
    pub on_delete: bool,
    /// Latest ControllerRevision's hash; None when no revision exists yet.
    pub latest_revision: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PodInfo {
    pub name: String,
    pub node: String,
    pub revision_hash: Option<String>,
    pub ready: bool,
}

#[async_trait]
pub trait RollOps: Send + Sync {
    /// None = the DaemonSet does not exist (nothing to roll).
    async fn ds_state(&self) -> Result<Option<DsState>, RpcError>;
    async fn list_node_pods(&self) -> Result<Vec<PodInfo>, RpcError>;
    async fn delete_pod(&self, name: &str) -> Result<(), RpcError>;
}

pub struct KubeRollOps {
    pub client: kube::Client,
    pub namespace: String,
    pub ds_name: String,
}

#[async_trait]
impl RollOps for KubeRollOps {
    async fn ds_state(&self) -> Result<Option<DsState>, RpcError> {
        let api: Api<DaemonSet> = Api::namespaced(self.client.clone(), &self.namespace);
        let Some(ds) = api.get_opt(&self.ds_name).await? else {
            return Ok(None);
        };
        let on_delete = ds
            .spec
            .as_ref()
            .and_then(|s| s.update_strategy.as_ref())
            .and_then(|u| u.type_.as_deref())
            == Some("OnDelete");
        let ds_uid = ds.metadata.uid.clone().unwrap_or_default();
        // The DS controller names revisions <ds>-<hash> and labels them
        // with controller-revision-hash; latest = highest .revision owned
        // by this DS.
        let revs: Api<ControllerRevision> = Api::namespaced(self.client.clone(), &self.namespace);
        let latest_revision = revs
            .list(&ListParams::default())
            .await?
            .items
            .into_iter()
            .filter(|cr| {
                cr.metadata
                    .owner_references
                    .as_ref()
                    .map(|refs| refs.iter().any(|r| r.uid == ds_uid))
                    .unwrap_or(false)
            })
            .max_by_key(|cr| cr.revision)
            .and_then(|cr| {
                cr.metadata
                    .labels
                    .as_ref()
                    .and_then(|l| l.get(REVISION_HASH_LABEL).cloned())
                    .or_else(|| {
                        cr.metadata
                            .name
                            .as_deref()
                            .and_then(|n| n.strip_prefix(&format!("{}-", self.ds_name)))
                            .map(String::from)
                    })
            });
        Ok(Some(DsState {
            on_delete,
            latest_revision,
        }))
    }

    async fn list_node_pods(&self) -> Result<Vec<PodInfo>, RpcError> {
        let api: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        let pods = api.list(&ListParams::default().labels(NODE_POD_LABEL)).await?;
        Ok(pods
            .items
            .into_iter()
            .filter_map(|p| {
                let name = p.metadata.name.clone()?;
                let node = p.spec.as_ref().and_then(|s| s.node_name.clone())?;
                let revision_hash = p
                    .metadata
                    .labels
                    .as_ref()
                    .and_then(|l| l.get(REVISION_HASH_LABEL).cloned());
                let ready = p
                    .status
                    .as_ref()
                    .and_then(|s| s.conditions.as_ref())
                    .map(|cs| {
                        cs.iter()
                            .any(|c| c.type_ == "Ready" && c.status == "True")
                    })
                    .unwrap_or(false);
                Some(PodInfo {
                    name,
                    node,
                    revision_hash,
                    ready,
                })
            })
            .collect())
    }

    async fn delete_pod(&self, name: &str) -> Result<(), RpcError> {
        let api: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        api.delete(name, &Default::default()).await?;
        Ok(())
    }
}

/// The block-export half of observation, separate from [`RollOps`]
/// because it leaves the cluster: the answer lives in each MDS shard's
/// state DB and arrives over gRPC.
#[async_trait]
pub trait BlockRollOps: Send + Sync {
    /// Every configured shard's export posture. An `Err` means UNKNOWN
    /// and must pause the campaign — never "no initiators".
    async fn block_exports(&self) -> Result<Vec<crate::pnfs_csi::BlockExportView>, RpcError>;
    /// `(node, addresses)` for the traddr fallback. Called only when a
    /// shard fails to name its own node, so the steady state costs no
    /// Node list at all.
    async fn node_addresses(&self) -> Result<Vec<(String, Vec<String>)>, RpcError>;
}

pub struct KubeBlockRollOps {
    pub client: kube::Client,
    /// `None` = pNFS is dormant in this deployment (no MDS endpoint
    /// configured), so no block export can exist anywhere.
    pub shards: Option<crate::pnfs_csi::PnfsShards>,
}

#[async_trait]
impl BlockRollOps for KubeBlockRollOps {
    async fn block_exports(&self) -> Result<Vec<crate::pnfs_csi::BlockExportView>, RpcError> {
        let Some(shards) = self.shards.as_ref() else {
            return Ok(Vec::new());
        };
        shards
            .block_export_status_all()
            .await
            .map_err(|e| RpcError::from(format!("BlockExportStatus: {e}")))
    }

    async fn node_addresses(&self) -> Result<Vec<(String, Vec<String>)>, RpcError> {
        use k8s_openapi::api::core::v1::Node;
        let api: Api<Node> = Api::all(self.client.clone());
        Ok(api
            .list(&ListParams::default())
            .await?
            .items
            .into_iter()
            .filter_map(|n| {
                let name = n.metadata.name.clone()?;
                let addrs = n
                    .status
                    .as_ref()
                    .and_then(|s| s.addresses.as_ref())
                    .map(|a| a.iter().map(|a| a.address.clone()).collect())
                    .unwrap_or_default();
                Some((name, addrs))
            })
            .collect())
    }
}

// ---------------------------------------------------------------------------
// The drain: record round first, then the raid-level graceful remove.
// ---------------------------------------------------------------------------

/// One volume's leg on the node being drained, as the tick resolved it.
#[derive(Debug, Clone)]
pub struct DrainTarget {
    pub volume_id: String,
    /// The record-home volume id (RWX resolves to the parent PV's record).
    pub replica_uuid: String,
    /// Index of the leg in the identity list — the deterministic
    /// per-replica export NQN (and so the initiator controller / base
    /// bdev name on the consumer) derives from it.
    pub replica_index: usize,
    /// Live head uuid (post-revert override aware) for base matching.
    pub live_uuid: String,
    /// The node hosting the serving raid.
    pub consumer: String,
    /// The serving raid's name in its staged domain.
    pub raid_name: String,
}

/// Gracefully remove `target`'s leg: PROBE the serving raid first (the
/// data-plane belt), then ONE record round (stale-mark = writer-set exit
/// + leased suppression mark), then `bdev_raid_remove_base_bdev`.
///
/// Probe-BEFORE-record is load-bearing, and the formal model found why
/// (the RecordBarrier run): the record can lag the raid by one monitor
/// tick, so a record-level check can read "both insync" while the OTHER
/// leg is already deconfigured — a drain armed on that stale view
/// stale-marks and writer-prunes the SOLE serving leg holding the acked
/// tail, and the next assembly serves without it: silent loss in 7
/// model states. Ground truth must refuse before any record change.
/// Record-before-REMOVE stays (the mirror of assembly's
/// record-before-writes): a crash between them leaves a leg the record
/// already excludes — safe, and the next tick re-drives.
pub async fn drain_leg(
    rpc: &dyn CatchupRpc,
    store: &dyn CatchupStore,
    target: &DrainTarget,
    deadline_rfc3339: &str,
) -> Result<(), RpcError> {
    // Find the leg's configured base in the serving raid: by the
    // deterministic remote base name (the canonical
    // expected_remote_base_bdev) or by uuid (covers a local-alias base
    // and post-revert heads — an lvol bdev's name is its uuid).
    let sid = crate::identity::StorageId::of_handle(&target.volume_id);
    let remote_base = replica_sync::expected_remote_base_bdev(&sid, target.replica_index);
    let raids = crate::catchup::get_raids(rpc, &target.consumer).await?;
    let Some(raid) = raids.iter().find(|r| {
        r.get("name").and_then(|n| n.as_str()) == Some(target.raid_name.as_str())
    }) else {
        // No raid on the consumer: mid-transition or torn down. Ground
        // truth is unprobeable — refuse rather than mutate the record
        // on a view we cannot verify; the next tick re-observes.
        return Err(format!(
            "no serving raid {} on {} to drain from",
            target.raid_name, target.consumer
        )
        .into());
    };
    // Membership barrier (§12, the record shape): while the raid holds writes
    // for a leg loss not yet recorded, its configured bases include the lost
    // one (its removal waits on those writes), so the belt below could count
    // it as a survivor, and a removal now would wait on the same writes.
    // Refuse; the node agent confirms within a second or two and the next
    // tick re-observes.
    if crate::membership_barrier::holds_writes(raid) {
        return Err(format!(
            "{} on {} holds writes for a leg loss not yet recorded (membership barrier)",
            target.raid_name, target.consumer
        )
        .into());
    }
    let bases: Vec<&serde_json::Value> = raid
        .get("base_bdevs_list")
        .and_then(|b| b.as_array())
        .map(|v| v.iter().collect())
        .unwrap_or_default();
    let is_target = |b: &&serde_json::Value| {
        [b.get("name"), b.get("uuid")].iter().any(|v| {
            v.and_then(|x| x.as_str())
                .map(|s| s == remote_base || s == target.live_uuid)
                .unwrap_or(false)
        })
    };
    let configured = |b: &&serde_json::Value| {
        b.get("is_configured").and_then(|c| c.as_bool()).unwrap_or(false)
    };
    let target_configured = bases.iter().any(|b| is_target(b) && configured(b));
    // The unconditional last-serving-member belt, on GROUND TRUTH (the
    // model's `serving \ {l} # {}` guard): never drain the raid's last
    // configured base. A record-level check is not enough — the record
    // may still call a deconfigured survivor "insync".
    if target_configured && bases.iter().filter(|b| configured(b)).count() < 2 {
        return Err(format!(
            "refusing to drain the last configured base of {} on {}",
            target.raid_name, target.consumer
        )
        .into());
    }

    store
        .record_maint_drain(&target.volume_id, &target.replica_uuid, deadline_rfc3339)
        .await?;
    // Verify the record round actually ARMED the drain (the mutator
    // refuses a leg mid hot-rejoin window and the last recorded in-sync
    // leg; record_maint_drain reports Ok either way). Removing a leg the
    // record still counts as a writer is the exact ordering hazard
    // record-first exists to prevent — never outrun a refusing record.
    let armed = store
        .load(&target.volume_id)
        .await?
        .map(|r| {
            r.replicas.iter().any(|rec| {
                rec.lvol_uuid == target.replica_uuid
                    && rec.sync_state == SyncState::Stale
                    && rec.maint_drain.is_some()
            })
        })
        .unwrap_or(false);
    if !armed {
        return Err(format!(
            "record refused the drain of {} on {} (hot-rejoin window in progress, \
             or it is the last in-sync leg)",
            target.replica_uuid, target.volume_id
        )
        .into());
    }
    if !target_configured {
        return Ok(()); // already out — idempotent re-drive, lease refreshed
    }
    let base = bases
        .iter()
        .find(|b| is_target(b) && configured(b))
        .expect("target_configured implies a configured base");
    let base_name = base
        .get("name")
        .and_then(|n| n.as_str())
        .ok_or("configured base has no name")?;
    let payload = json!({
        "method": "bdev_raid_remove_base_bdev",
        "params": { "name": base_name }
    });
    rpc.spdk_rpc(&target.consumer, &payload).await?;
    info!(
        volume_id = %target.volume_id,
        node = %target.consumer,
        base = %base_name,
        "[MAINT] Leg drained from serving raid (planned roll)"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// The orchestrator loop.
// ---------------------------------------------------------------------------

/// Per-volume maintenance facts the tick gathered from the records.
struct VolumeMaint {
    volume_id: String,
    /// (replica_uuid, node_name) of every LIVE mark.
    marked: Vec<(String, String)>,
    /// Barrier obstruction, if any (which replica, why).
    obstruction: Option<String>,
    /// Drainable in-sync legs by node: (replica_uuid, index, live_uuid).
    insync_by_node: std::collections::HashMap<String, (String, usize, String)>,
    consumer: Option<String>,
    raid_name: String,
}

pub async fn run_maint_roll_orchestrator(driver: Arc<SpdkCsiDriver>, cfg: MaintRollConfig) {
    info!(
        namespace = %cfg.namespace,
        ds = %cfg.ds_name,
        suppress_ttl_secs = cfg.suppress_ttl.as_secs(),
        roll_consumer_nodes = cfg.roll_consumer_nodes,
        "[MAINT] Maintenance roller started"
    );
    let ops = KubeRollOps {
        client: driver.kube_client.clone(),
        namespace: cfg.namespace.clone(),
        ds_name: cfg.ds_name.clone(),
    };
    // Env read here, at the edge, so the tick and the planner stay
    // env-free (the F43 lesson).
    let block = KubeBlockRollOps {
        client: driver.kube_client.clone(),
        shards: crate::pnfs_csi::PnfsShards::from_env(),
    };
    let store = crate::catchup::KubeStore {
        client: driver.kube_client.clone(),
    };
    let mut tick = tokio::time::interval(cfg.tick);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        if !crate::orchestrator_lease::is_leader() {
            continue;
        }
        if let Err(e) = maint_roll_tick(driver.as_ref(), &ops, &block, &store, &cfg).await {
            warn!(error = %e, "[MAINT] tick failed — retrying next cycle");
        }
    }
}

/// Everything the planner reads, derived from one gather. Pure: no clock,
/// no I/O, nothing remembered between ticks — which is what lets the
/// campaign simulation in this module's tests drive the same derivation
/// the live tick uses, and not a copy of it.
fn build_view(
    on_delete: bool,
    pods: Vec<RollPodView>,
    volumes: &[VolumeMaint],
    block_busy: Vec<BlockBusyNode>,
    roll_consumer_nodes: bool,
    abandon_exhausted: Vec<(String, u32)>,
) -> RollView {
    let mut marked_nodes: Vec<String> = volumes
        .iter()
        .flat_map(|v| v.marked.iter().map(|(_, node)| node.clone()))
        .collect();
    marked_nodes.sort();
    marked_nodes.dedup();
    // A marked node still counts as UNDRAINED while any remote-consumer
    // volume keeps an in-sync (unmarked) leg on it — a cut-short drain
    // pass must finish before the pod delete (the per-volume fence).
    let drain_incomplete: Vec<String> = marked_nodes
        .iter()
        .filter(|node| {
            volumes.iter().any(|v| {
                v.insync_by_node.contains_key(node.as_str())
                    && v.consumer.as_deref().map(|c| c != node.as_str()).unwrap_or(false)
                    && !v.marked.iter().any(|(_, mn)| mn == node.as_str())
            })
        })
        .cloned()
        .collect();
    // F61: a PENDING node whose drain pass would mark nothing. Same predicate
    // as drain_incomplete's inner test, negated, over pending nodes: if no
    // volume here is both remotely consumed and holding an unmarked in-sync
    // leg, the pass is a no-op and no mark will ever appear. Waiting for one
    // is the livelock drill 3.14 found on runao.
    let drainable_at = |node: &str| {
        volumes.iter().any(|v| {
            v.insync_by_node.contains_key(node)
                && v.consumer.as_deref().map(|c| c != node).unwrap_or(false)
                && !v.marked.iter().any(|(_, mn)| mn == node)
        })
    };
    let nothing_to_drain: Vec<String> = pods
        .iter()
        .filter(|p| !p.current_rev && !drainable_at(&p.node_name))
        .map(|p| p.node_name.clone())
        .collect();
    // ...and of those, the ones that are the LAST serving member of some
    // volume. Rolling such a node restarts the tgt under a raid that has no
    // survivor: an outage with zero real failures
    // (Inv_PlannedRollNeverCausesOutage).
    let local_last_serving: Vec<String> = nothing_to_drain
        .iter()
        .filter(|node| {
            volumes.iter().any(|v| {
                v.insync_by_node.contains_key(node.as_str()) && v.insync_by_node.len() <= 1
            })
        })
        .cloned()
        .collect();
    // F62: pending nodes that consume one of their own volumes, and so hold
    // that volume's raid composition in their own tgt. Recomputed every tick
    // from the same gather, like its neighbours, so the roller stays
    // resumable from observable state alone.
    let local_consumer_nodes: Vec<String> = pods
        .iter()
        .filter(|p| !p.current_rev)
        .filter(|p| {
            volumes
                .iter()
                .any(|v| v.consumer.as_deref() == Some(p.node_name.as_str()))
        })
        .map(|p| p.node_name.clone())
        .collect();
    // Who is connected to a block export, and on which node's tgt.
    //
    // Read AFTER the volume gather on purpose: when the MDS cannot
    // answer we pause the campaign, and a node already mid-roll must
    // still get its marks renewed on the way out — otherwise an MDS
    // outage would quietly let a drained leg's suppression lapse. That
    // it lapses eventually is the LEASE working as designed; that it
    // lapses because we bailed early would be an accident.
    let local_consumers_redundant: Vec<String> = local_consumer_nodes
        .iter()
        .filter(|node| {
            volumes
                .iter()
                .filter(|v| v.consumer.as_deref() == Some(node.as_str()))
                .all(|v| v.obstruction.is_none())
        })
        .cloned()
        .collect();
    let obstruction = volumes.iter().find_map(|v| {
        v.obstruction
            .as_ref()
            .map(|o| format!("{}: {}", v.volume_id, o))
    });
    RollView {
        on_delete,
        pods,
        marked_nodes,
        drain_incomplete,
        nothing_to_drain,
        local_last_serving,
        local_consumer_nodes,
        roll_consumer_nodes,
        abandon_exhausted,
        local_consumers_redundant,
        block_busy_nodes: block_busy,
        fully_redundant: obstruction.is_none(),
        barrier_note: obstruction.unwrap_or_default(),
    }
}

pub async fn maint_roll_tick(
    driver: &SpdkCsiDriver,
    ops: &dyn RollOps,
    block: &dyn BlockRollOps,
    store: &dyn CatchupStore,
    cfg: &MaintRollConfig,
) -> Result<(), RpcError> {
    let Some(ds) = ops.ds_state().await? else {
        return Ok(()); // no csi-node DS in this namespace
    };
    let pods_raw = ops.list_node_pods().await?;
    let pods: Vec<RollPodView> = pods_raw
        .iter()
        .map(|p| RollPodView {
            pod_name: p.name.clone(),
            node_name: p.node.clone(),
            current_rev: match (&ds.latest_revision, &p.revision_hash) {
                (Some(latest), Some(hash)) => latest == hash,
                // Unknown revisions read as CURRENT: never roll on
                // missing evidence.
                _ => true,
            },
            ready: p.ready,
        })
        .collect();

    // Nothing pending and nothing marked ⇒ skip the volume scan entirely
    // (the steady-state cost of the roller is one DS + one pod list).
    let volumes = gather_volume_maint(driver).await?;
    let now = replica_sync::now_rfc3339();
    let block_busy = match read_block_busy(block).await {
        Ok(b) => b,
        Err(e) => {
            warn!(
                error = %e,
                "[MAINT] roll PAUSED — cannot read the block-export status, and an \
                 unreadable MDS is not an empty one: rolling now could restart a tgt \
                 under live pnfs-block clients. The campaign resumes when the MDS answers."
            );
            renew_marks(store, &volumes, cfg, &now).await;
            return Ok(());
        }
    };
    let abandon_exhausted = if cfg.roll_consumer_nodes {
        abandons_exhausted(ds.latest_revision.as_deref().unwrap_or(""))
    } else {
        Vec::new()
    };
    let view = build_view(
        ds.on_delete,
        pods,
        &volumes,
        block_busy,
        cfg.roll_consumer_nodes,
        abandon_exhausted,
    );
    let step = plan_roll(&view);
    match &step {
        RollStep::Idle => {}
        RollStep::Blocked { reason } => {
            if !view.marked_nodes.is_empty() || view.pods.iter().any(|p| !p.current_rev) {
                info!(reason = %reason, "[MAINT] roll blocked");
            }
            renew_marks(store, &volumes, cfg, &now).await;
        }
        RollStep::ClearMarks { node } => {
            let abandoned = view
                .pods
                .iter()
                .any(|p| &p.node_name == node && !p.current_rev);
            if abandoned {
                warn!(node = %node, "[MAINT] abandoning a drained node — a consumer or block client arrived on it before its pod delete; lifting its marks so its legs are readmitted");
            } else {
                info!(node = %node, "[MAINT] node restart complete — lifting suppression marks (MaintClear)");
            }
            for v in &volumes {
                for (uuid, mark_node) in &v.marked {
                    if mark_node == node {
                        store.record_maint_mark(&v.volume_id, uuid, None).await?;
                        store
                            .emit(
                                &v.volume_id,
                                "Normal",
                                "MaintenanceMarkCleared",
                                &format!(
                                    "csi-node roll on {node} complete; leg readmission resumes"
                                ),
                            )
                            .await;
                    }
                }
            }
            // Counted only once every mark is lifted: a tick that fails
            // part-way repeats this step, and that is one abandon, not two.
            if abandoned {
                let times = note_abandon(node, ds.latest_revision.as_deref().unwrap_or(""));
                info!(node = %node, times, max = MAX_ABANDONS, "[MAINT] abandon counted for this campaign");
            }
        }
        RollStep::DeletePod { pod, node } => {
            if view.local_consumer_nodes.iter().any(|n| n == node) {
                info!(pod = %pod, node = %node, "[MAINT] rolling a consumer node — its raids go with the pod and the node agent rebuilds them in place; consumers on it pause until then (RollStart)");
            } else {
                info!(pod = %pod, node = %node, "[MAINT] node drained — deleting csi-node pod (RollStart)");
            }
            renew_marks(store, &volumes, cfg, &now).await;
            ops.delete_pod(pod).await?;
        }
        // F62: the campaign is as far as it can get on its own. Surface the
        // refusals on every affected volume — a refusal nobody can see is
        // just a wedge with better manners, which is the whole reason this
        // is a distinct step and not a silent `continue` in the planner.
        RollStep::Refused { nodes } => {
            for r in nodes {
                warn!(
                    node = %r.node,
                    "[MAINT] roll refuses {}: it {}. Clear the cause, then re-run the campaign.",
                    r.node,
                    r.cause.describe()
                );
            }
            for v in &volumes {
                let Some(consumer) = v.consumer.as_deref() else { continue };
                if !nodes
                    .iter()
                    .any(|r| r.node == consumer && r.cause == RefusalCause::LocalConsumer)
                {
                    continue;
                }
                store
                    .emit(
                        &v.volume_id,
                        "Warning",
                        "MaintenanceNodeRefused",
                        &format!(
                            "csi-node roll skipped {consumer}: this volume is consumed on that \
                             node, so its raid bdev lives in that node's spdk-tgt. Rolling the pod \
                             takes the raid down with every replica healthy, and the consumer \
                             pauses until the node agent rebuilds it in place; this roller is set \
                             not to do that (maintenance.drainRoll.rollConsumerNodes is off). \
                             Reschedule the consumer and re-run the roll, or turn that setting on."
                        ),
                    )
                    .await;
            }
            // Block refusals have no raid record to hang an event on —
            // the volume is block-class, so it never entered `volumes`.
            // The warn above is the whole signal, which is exactly why
            // it names the volumes and the initiator count rather than
            // just the node.
            renew_marks(store, &volumes, cfg, &now).await;
        }
        RollStep::Drain { node } => {
            let deadline =
                crate::freshness_gate::deadline_from(&now, cfg.suppress_ttl.as_secs());
            let mut drained = 0usize;
            for v in &volumes {
                let Some((uuid, index, live_uuid)) = v.insync_by_node.get(node) else {
                    continue;
                };
                let Some(consumer) = v.consumer.as_deref() else {
                    continue; // unattached: no serving raid to drain from
                };
                if consumer == node {
                    // The serving raid itself lives on the rolling node —
                    // the LOCAL half (staged-device continuity), out of
                    // this roller's reach. Warn and leave the volume
                    // alone; the roll will still restart this tgt.
                    store
                        .emit(
                            &v.volume_id,
                            "Warning",
                            "MaintenanceLocalConsumer",
                            &format!(
                                "csi-node roll will restart the tgt under this volume's \
                                 serving raid on {node}; staged-device continuity is not \
                                 yet covered (docs/maintenance-drain-csi-node-roll.md)"
                            ),
                        )
                        .await;
                    continue;
                }
                let Some(_claim) = crate::volume_claims::global()
                    .try_claim(&v.volume_id, crate::volume_claims::OP_MAINT_DRAIN)
                else {
                    crate::volume_claims::log_claim_skip(
                        &v.volume_id,
                        crate::volume_claims::OP_MAINT_DRAIN,
                        crate::volume_claims::global(),
                    );
                    continue; // next tick retries; marks stay consistent
                };
                let target = DrainTarget {
                    volume_id: v.volume_id.clone(),
                    replica_uuid: uuid.clone(),
                    replica_index: *index,
                    live_uuid: live_uuid.clone(),
                    consumer: consumer.to_string(),
                    raid_name: v.raid_name.clone(),
                };
                drain_leg(driver, store, &target, &deadline).await?;
                store
                    .emit(
                        &v.volume_id,
                        "Normal",
                        "MaintenanceDrain",
                        &format!(
                            "leg on {node} drained ahead of the csi-node roll \
                             (lease until {deadline})"
                        ),
                    )
                    .await;
                drained += 1;
            }
            info!(node = %node, drained, "[MAINT] drain pass complete (pod delete on a later tick)");
        }
    }
    Ok(())
}

/// A live roller renews every mark it is holding open — the lease. A dead
/// roller renews nothing and the marks expire into readmission.
async fn renew_marks(
    store: &dyn CatchupStore,
    volumes: &[VolumeMaint],
    cfg: &MaintRollConfig,
    now: &str,
) {
    let deadline = crate::freshness_gate::deadline_from(now, cfg.suppress_ttl.as_secs());
    for v in volumes {
        for (uuid, _) in &v.marked {
            if let Err(e) = store
                .record_maint_mark(&v.volume_id, uuid, Some(&deadline))
                .await
            {
                warn!(volume_id = %v.volume_id, error = %e, "[MAINT] mark renewal failed");
            }
        }
    }
}

/// Observe every flint multi-replica volume's maintenance-relevant state.
async fn gather_volume_maint(driver: &SpdkCsiDriver) -> Result<Vec<VolumeMaint>, RpcError> {
    let pvs: Api<PersistentVolume> = Api::all(driver.kube_client.clone());
    let vas: Api<VolumeAttachment> = Api::all(driver.kube_client.clone());
    let consumers: std::collections::HashMap<String, String> = vas
        .list(&ListParams::default())
        .await?
        .items
        .into_iter()
        .filter_map(|va| {
            let pv = va.spec.source.persistent_volume_name.clone()?;
            let node = va.spec.node_name.clone();
            va.status
                .as_ref()
                .filter(|s| s.attached)
                .map(|_| (pv, node))
        })
        .collect();
    let now = replica_sync::now_rfc3339();
    let mut out = Vec::new();
    for pv in pvs.list(&ListParams::default()).await?.items {
        let Some(csi) = pv.spec.as_ref().and_then(|s| s.csi.as_ref()) else {
            continue;
        };
        if csi.driver != "disk.csi.chert.us" {
            continue;
        }
        // Synthetic RWX backing PVs: the record lives on the parent.
        if replica_sync::nfs_backing_parent(&pv).is_some() {
            continue;
        }
        let Ok(Some(replicas)) = replica_sync::replicas_from_pv(&pv) else {
            continue; // single-replica or unreadable
        };
        let volume_id = csi.volume_handle.clone();
        let Some(record) = pv
            .metadata
            .annotations
            .as_ref()
            .and_then(|a| a.get(replica_sync::SYNC_STATE_ANNOTATION))
            .and_then(|s| replica_sync::VolumeSyncRecord::from_annotation(s).ok())
        else {
            continue;
        };
        // NFS-shared (RWX or ROX): the raid serves under the backing PV on
        // the NFS server's node; this PV's own VAs are NFS clients.
        let (consumer, staged_domain) = if replica_sync::is_nfs_shared_pv(&pv) {
            let sid = crate::identity::StorageId::of_handle(&volume_id);
            (
                consumers
                    .get(&crate::identity::backing_pv_name(sid.as_str()))
                    .cloned(),
                crate::identity::StagedDomain::NfsBacking,
            )
        } else {
            (consumers.get(&volume_id).cloned(), crate::identity::StagedDomain::User)
        };
        let sid = crate::identity::StorageId::of_handle(&volume_id);
        let raid_name = crate::identity::raid_name(&staged_domain.handle_for(&sid));

        let mut marked = Vec::new();
        let mut obstruction = None;
        let mut insync_by_node = std::collections::HashMap::new();
        for rec in &record.replicas {
            if rec.maint_drain_live(&now) {
                marked.push((rec.lvol_uuid.clone(), rec.node_name.clone()));
            }
            if rec.hot_rejoin.is_some() {
                obstruction
                    .get_or_insert_with(|| format!("replica {} mid hot-rejoin", rec.lvol_uuid));
            }
            match rec.sync_state {
                SyncState::InSync => {
                    if let Some(idx) =
                        replicas.iter().position(|ri| ri.lvol_uuid == rec.lvol_uuid)
                    {
                        insync_by_node.insert(
                            rec.node_name.clone(),
                            (rec.lvol_uuid.clone(), idx, rec.live_lvol_uuid().to_string()),
                        );
                    }
                }
                _ => {
                    obstruction.get_or_insert_with(|| {
                        format!(
                            "replica {} on {} is {}",
                            rec.lvol_uuid,
                            rec.node_name,
                            rec.sync_state.as_str()
                        )
                    });
                }
            }
        }
        // F62b: THE BARRIER READS GROUND TRUTH, not just the record.
        //
        // On runao 2026-07-30 the roll of a local-consumer node destroyed the
        // serving composition, and one tick later the roller advanced to the
        // next node — because every record-level check passed. The record was
        // not even lying: it correctly described two healthy in_sync LEGS. It
        // simply has no term for the raid, and the raid was what died. On a
        // larger fleet that composes exactly like the unfenced roll TLC
        // rejected: each node's roll destroys one more composition while the
        // barrier waves the campaign through on perfect records.
        //
        // Same lesson as the 2026-07-28 RecordBarrier pass ("every
        // record-level check passes on the lying record") and the same remedy
        // drain_leg already applies: probe before trusting. One configured
        // base is enough — SPDK raid1 carries
        // CONSTRAINT_MIN_BASE_BDEVS_OPERATIONAL = 1 (raid1.c:622), so a
        // single surviving base is a degraded-but-serving raid, and only at
        // ZERO does raid_bdev_deconfigure destroy the bdev
        // (bdev_raid.c:2069-2074). An unprobeable consumer is treated as an
        // obstruction, exactly as drain_leg refuses on a view it cannot
        // verify: blocking a campaign is recoverable, destroying a volume is
        // not.
        if obstruction.is_none() {
            if let Some(c) = consumer.as_deref() {
                match crate::catchup::get_raids(driver, c).await {
                    Ok(raids) => {
                        let configured = raids
                            .iter()
                            .find(|r| {
                                r.get("name").and_then(|n| n.as_str())
                                    == Some(raid_name.as_str())
                            })
                            .map(|r| {
                                r.get("base_bdevs_list")
                                    .and_then(|b| b.as_array())
                                    .map(|bs| {
                                        bs.iter()
                                            .filter(|b| {
                                                b.get("is_configured")
                                                    .and_then(|c| c.as_bool())
                                                    .unwrap_or(false)
                                            })
                                            .count()
                                    })
                                    .unwrap_or(0)
                            });
                        match configured {
                            None => {
                                obstruction = Some(format!(
                                    "serving raid {raid_name} is ABSENT on consumer {c} \
                                     (every replica reads in_sync — the record has no term \
                                     for the composition)"
                                ))
                            }
                            Some(0) => {
                                obstruction = Some(format!(
                                    "serving raid {raid_name} on {c} has no configured base"
                                ))
                            }
                            Some(_) => {}
                        }
                    }
                    Err(e) => {
                        obstruction = Some(format!(
                            "cannot probe the serving raid on consumer {c}: {e}"
                        ))
                    }
                }
            }
        }
        out.push(VolumeMaint {
            volume_id,
            marked,
            obstruction,
            insync_by_node,
            consumer,
            raid_name,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maint_drain_kill_switch_defaults_on_opt_out_semantics() {
        assert!(maint_drain(None));
        assert!(maint_drain(Some("enabled")));
        assert!(maint_drain(Some("garbage")));
        assert!(!maint_drain(Some("disabled")));
        assert!(!maint_drain(Some("FALSE")));
        assert!(!maint_drain(Some("0")));
    }

    fn pod(node: &str, current: bool, ready: bool) -> RollPodView {
        RollPodView {
            pod_name: format!("flint-csi-node-{node}"),
            node_name: node.to_string(),
            current_rev: current,
            ready,
        }
    }

    fn view(pods: Vec<RollPodView>, marked: &[&str], redundant: bool) -> RollView {
        RollView {
            on_delete: true,
            pods,
            marked_nodes: marked.iter().map(|s| s.to_string()).collect(),
            drain_incomplete: Vec::new(),
            nothing_to_drain: Vec::new(),
            local_last_serving: Vec::new(),
            local_consumer_nodes: Vec::new(),
            roll_consumer_nodes: false,
            local_consumers_redundant: Vec::new(),
            abandon_exhausted: Vec::new(),
            block_busy_nodes: Vec::new(),
            fully_redundant: redundant,
            barrier_note: if redundant { String::new() } else { "vol1: replica x is stale".into() },
        }
    }

    /// A node serving `n` live block initiators on one volume.
    fn busy(node: &str, n: usize) -> BlockBusyNode {
        BlockBusyNode {
            node: node.to_string(),
            initiators: n,
            volumes: vec!["pvc-block-1".to_string()],
        }
    }

    fn refused_local(node: &str) -> RollRefusal {
        RollRefusal { node: node.to_string(), cause: RefusalCause::LocalConsumer }
    }

    #[test]
    fn plan_roll_finishes_half_drained_node_before_pod_delete() {
        // The multi-volume gap the one-leg formal model cannot see: marks
        // exist (volume 1 drained) but volume 2's leg on the node is
        // still serving — a pod delete now would blackhole it. The
        // planner must drain again, not delete.
        let mut v = view(vec![pod("a", false, true), pod("b", true, true)], &["a"], true);
        v.drain_incomplete = vec!["a".to_string()];
        assert_eq!(plan_roll(&v), RollStep::Drain { node: "a".into() });
        // Once the residue is drained, the delete proceeds.
        v.drain_incomplete.clear();
        assert_eq!(
            plan_roll(&v),
            RollStep::DeletePod { pod: "flint-csi-node-a".into(), node: "a".into() }
        );
    }

    #[test]
    fn plan_roll_stands_down_without_on_delete() {
        let mut v = view(vec![pod("a", false, true)], &[], true);
        v.on_delete = false;
        assert!(matches!(plan_roll(&v), RollStep::Blocked { .. }));
    }

    #[test]
    fn plan_roll_idle_when_campaign_done() {
        let v = view(vec![pod("a", true, true), pod("b", true, true)], &[], true);
        assert_eq!(plan_roll(&v), RollStep::Idle);
    }

    #[test]
    fn plan_roll_drains_first_pending_node_behind_the_barrier() {
        // Deterministic order: node "a" before "b" even listed reversed.
        let v = view(vec![pod("b", false, true), pod("a", false, true)], &[], true);
        assert_eq!(plan_roll(&v), RollStep::Drain { node: "a".into() });
    }

    // ---- F61: a node whose drain marks nothing must still roll -----------

    #[test]
    fn plan_roll_deletes_pod_of_a_node_with_nothing_to_drain() {
        // F61, found LIVE on runao 2026-07-30 (drill 3.14's first run) and
        // then reproduced in TLC as FlintReplicationRollWedge.cfg. The node
        // hosts only locally-consumed legs (the serving raid lives on it), so
        // its drain pass legitimately marks NOTHING. Keyed on marks alone the
        // planner returned Drain forever — one tick per 60s, campaign never
        // converging, DS never reaching the new revision.
        let mut v = view(vec![pod("a", false, true)], &[], true);
        v.nothing_to_drain = vec!["a".to_string()];
        assert_eq!(
            plan_roll(&v),
            RollStep::DeletePod {
                pod: "flint-csi-node-a".into(),
                node: "a".into()
            },
            "a processed-but-unmarked node must be rolled, not re-drained forever"
        );
    }

    #[test]
    fn plan_roll_refuses_to_roll_the_last_serving_member() {
        // The belt TLC insisted on: rolling an UNDRAINED local-half leg that
        // is the only serving member restarts the tgt under a raid with no
        // survivor — an outage with zero real failures
        // (Inv_PlannedRollNeverCausesOutage fired the moment the F61 fix let
        // the delete through).
        let mut v = view(vec![pod("a", false, true)], &[], true);
        v.nothing_to_drain = vec!["a".to_string()];
        v.local_last_serving = vec!["a".to_string()];
        match plan_roll(&v) {
            RollStep::Blocked { reason } => {
                assert!(reason.contains("last serving member"), "reason: {reason}")
            }
            other => panic!("expected Blocked, got {other:?}"),
        }
    }

    // ---- F62: refuse the node that hosts the raid composition ------------

    #[test]
    fn plan_roll_abandons_a_marked_node_the_consumer_moved_onto() {
        // F63, found by TLC (FlintReplicationRefusalClears.cfg) via
        // MaintenanceEventuallyLifts, within the hour of fix B being
        // live-gated. Fix B filtered the pending-SELECTION path; this is the
        // COMPLETION path, reachable in the one-tick window between a drain
        // and its pod delete if the consumer relocates onto the node.
        //
        // Deleting the pod here is F62 (the composition dies with the tgt).
        // Holding the marks is the MaintPark lasso (renew_marks runs on the
        // refused path, so a LIVE roller would suppress this already-drained
        // leg forever and park the volume at reduced redundancy). The only
        // correct step is to lift the suppression so hot-rejoin readmits it.
        let mut v = view(vec![pod("a", false, true)], &["a"], true);
        v.local_consumer_nodes = vec!["a".to_string()];
        assert_eq!(
            plan_roll(&v),
            RollStep::ClearMarks { node: "a".into() },
            "a marked node the consumer moved onto must be abandoned (marks lifted), \
             neither rolled (F62) nor left suppressed forever (parked leg)"
        );
    }

    #[test]
    fn plan_roll_still_deletes_a_marked_node_with_no_consumer_on_it() {
        // The companion: without the consumer, the marked node completes its
        // roll exactly as before. Without this the fix above could be a
        // blanket "never delete a marked pod", which would wedge every roll.
        let v = view(vec![pod("a", false, true)], &["a"], true);
        assert_eq!(
            plan_roll(&v),
            RollStep::DeletePod {
                pod: "flint-csi-node-a".into(),
                node: "a".into()
            }
        );
    }

    #[test]
    fn plan_roll_refuses_a_local_consumer_node_instead_of_rolling_it() {
        // F62, found LIVE on runao 2026-07-30 in the very roll the F61 fix
        // enabled, and reproduced in TLC as FlintReplicationRaidLifetime.cfg.
        // Deleting this node's csi-node pod kills its spdk-tgt, and the raid
        // composition dies with the process: no RPC, no base removal, no leg
        // fault, both legs left healthy on disk and recorded 2/2 in_sync —
        // and kubelet still believes the volume STAGED, so NodeStage never
        // runs again and nothing re-creates it. Permanent outage from a
        // planned, failure-free operation.
        //
        // Note the previous test one above: with nothing_to_drain alone the
        // planner DELETES this pod. That was the F61 fix, and on its own it
        // is strictly worse than the F61 bug it fixed — the livelock was the
        // only thing keeping the un-implemented local half unexercised.
        let mut v = view(vec![pod("a", false, true)], &[], true);
        v.nothing_to_drain = vec!["a".to_string()];
        v.local_consumer_nodes = vec!["a".to_string()];
        assert_eq!(
            plan_roll(&v),
            RollStep::Refused { nodes: vec![refused_local("a")] },
            "a node hosting the composition must be refused and NAMED, never rolled"
        );
    }

    // ---- the loop stop -------------------------------------------------

    #[test]
    fn abandons_are_counted_per_node_and_per_revision() {
        let mut m = Abandons::new();
        assert_eq!(count_abandon(&mut m, "a", "rev1"), 1);
        assert_eq!(count_abandon(&mut m, "a", "rev1"), 2);
        assert_eq!(count_abandon(&mut m, "b", "rev1"), 1);
        assert!(exhausted_in(&m, "rev1", 3).is_empty());
        assert_eq!(count_abandon(&mut m, "a", "rev1"), 3);
        assert_eq!(exhausted_in(&m, "rev1", 3), vec![("a".to_string(), 3)]);
        // A count belongs to its campaign: another revision reads as none,
        // and counting under it starts again.
        assert!(exhausted_in(&m, "rev2", 3).is_empty());
        assert_eq!(count_abandon(&mut m, "a", "rev2"), 1);
        assert!(exhausted_in(&m, "rev2", 3).is_empty());
    }

    #[test]
    fn plan_roll_stops_draining_a_node_abandoned_too_often_and_names_it() {
        let mut v = view(vec![pod("a", false, true), pod("b", false, true)], &[], true);
        v.roll_consumer_nodes = true;
        v.abandon_exhausted = vec![("a".to_string(), 3)];
        assert_eq!(plan_roll(&v), RollStep::Drain { node: "b".into() });
        v.pods = vec![pod("a", false, true), pod("b", true, true)];
        assert_eq!(
            plan_roll(&v),
            RollStep::Refused {
                nodes: vec![RollRefusal {
                    node: "a".into(),
                    cause: RefusalCause::AbandonedRepeatedly { times: 3 },
                }]
            },
            "never Idle with a node left behind, and never another drain of it"
        );
    }

    // ---- the campaign simulation ---------------------------------------
    //
    // plan_roll is level-triggered: every tick it reads the world and takes
    // one step. A planner like that can go round in circles without any one
    // step being wrong — drain a node, abandon it, drain it again — and a
    // test of single steps cannot see it. The formal model can, for ONE
    // volume (RollProcessedNodeRolls, RollLocalCampaignConverges). This is
    // the same question for two volumes on three nodes, where a node can
    // host one volume's consumer and another volume's leg.
    //
    // It drives the real `build_view` and the real `plan_roll` over a small
    // world: every placement of two volumes' legs and consumers, every
    // interleaving of roller ticks with the world's own moves (a pod turning
    // Ready, a raid repaired, a stale leg readmitted) and one consumer
    // rescheduled at any point, twice over. From EVERY state reached it then lets the
    // world settle with no further reschedule and requires the campaign to
    // finish: no state seen twice, no step that changes nothing, a bounded
    // number of ticks. Every pod delete is checked against the fence and,
    // for a consumer node, against full redundancy of what is consumed there.
    mod sim {
        use super::super::*;
        use std::collections::HashSet;

        pub const NODES: usize = 3;

        #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
        pub enum Leg {
            InSync,
            /// Drained by the roller: stale, under a live mark.
            Marked,
            /// Stale with no mark: hot-rejoin may readmit it.
            Stale,
        }

        #[derive(Clone, PartialEq, Eq, Hash, Debug)]
        pub struct Vol {
            pub consumer: Option<usize>,
            pub legs: Vec<(usize, Leg)>,
            /// The consumer node's pod was deleted and the raid is not back.
            pub raid_absent: bool,
        }

        #[derive(Clone, PartialEq, Eq, Hash, Debug)]
        pub struct World {
            pub current: Vec<bool>,
            pub ready: Vec<bool>,
            pub vols: Vec<Vol>,
            pub moves_left: u8,
        }

        fn node(n: usize) -> String {
            format!("n{n}")
        }
        fn index(name: &str) -> usize {
            name[1..].parse().unwrap()
        }

        impl World {
            /// What `gather_volume_maint` would report for this world.
            fn maint(&self) -> Vec<VolumeMaint> {
                self.vols
                    .iter()
                    .enumerate()
                    .map(|(vi, v)| {
                        let mut marked = Vec::new();
                        let mut obstruction = None;
                        let mut insync_by_node = std::collections::HashMap::new();
                        for (i, (n, st)) in v.legs.iter().enumerate() {
                            let uuid = format!("v{vi}-l{n}");
                            match st {
                                Leg::InSync => {
                                    insync_by_node.insert(node(*n), (uuid.clone(), i, uuid));
                                }
                                Leg::Marked => {
                                    marked.push((uuid.clone(), node(*n)));
                                    obstruction
                                        .get_or_insert_with(|| format!("replica {uuid} is stale"));
                                }
                                Leg::Stale => {
                                    obstruction
                                        .get_or_insert_with(|| format!("replica {uuid} is stale"));
                                }
                            }
                        }
                        if obstruction.is_none() {
                            if let Some(c) = v.consumer {
                                if !self.ready[c] {
                                    obstruction = Some("cannot probe the serving raid".into());
                                } else if v.raid_absent {
                                    obstruction = Some("serving raid is ABSENT".into());
                                }
                            }
                        }
                        VolumeMaint {
                            volume_id: format!("v{vi}"),
                            marked,
                            obstruction,
                            insync_by_node,
                            consumer: v.consumer.map(node),
                            raid_name: format!("raid_v{vi}"),
                        }
                    })
                    .collect()
            }

            pub fn view(&self, setting: bool) -> RollView {
                let pods = (0..NODES)
                    .map(|n| RollPodView {
                        pod_name: format!("flint-csi-node-n{n}"),
                        node_name: node(n),
                        current_rev: self.current[n],
                        ready: self.ready[n],
                    })
                    .collect();
                build_view(true, pods, &self.maint(), Vec::new(), setting, Vec::new())
            }

            /// Each thing the world can do for itself, one at a time.
            fn heals(&self) -> Vec<World> {
                let mut out = Vec::new();
                for n in 0..NODES {
                    if !self.ready[n] {
                        let mut w = self.clone();
                        w.ready[n] = true;
                        out.push(w);
                    }
                }
                for (vi, v) in self.vols.iter().enumerate() {
                    let consumer_up = v.consumer.map(|c| self.ready[c]).unwrap_or(true);
                    // The node agent rebuilds the raid once its pod is back
                    // and every in-sync leg answers.
                    if v.raid_absent
                        && v.consumer.is_some()
                        && consumer_up
                        && v.legs
                            .iter()
                            .all(|(n, st)| *st != Leg::InSync || self.ready[*n])
                    {
                        let mut w = self.clone();
                        w.vols[vi].raid_absent = false;
                        out.push(w);
                    }
                    // Hot-rejoin readmits an unmarked stale leg into a raid
                    // that is there (or heals it by catch-up when unattached).
                    for (li, (n, st)) in v.legs.iter().enumerate() {
                        if *st == Leg::Stale && self.ready[*n] && consumer_up && !v.raid_absent {
                            let mut w = self.clone();
                            w.vols[vi].legs[li].1 = Leg::InSync;
                            out.push(w);
                        }
                    }
                }
                out
            }

            fn settled(&self) -> World {
                let mut w = self.clone();
                while let Some(next) = w.heals().into_iter().next() {
                    w = next;
                }
                w
            }

            /// A consumer rescheduled: onto another node, or away altogether.
            fn reschedules(&self) -> Vec<World> {
                let mut out = Vec::new();
                if self.moves_left == 0 {
                    return out;
                }
                for vi in 0..self.vols.len() {
                    let dests = (0..NODES).map(Some).chain(std::iter::once(None));
                    for dest in dests {
                        if dest == self.vols[vi].consumer {
                            continue;
                        }
                        if dest.map(|d| !self.ready[d]).unwrap_or(false) {
                            continue; // kubelet cannot stage on a node whose csi pod is down
                        }
                        let mut w = self.clone();
                        w.moves_left -= 1;
                        w.vols[vi].consumer = dest;
                        w.vols[vi].raid_absent = false; // NodeStage builds it there
                        out.push(w);
                    }
                }
                out
            }

            /// One roller tick: plan, check the step, apply it. `tweak`
            /// edits the view first; the control test uses it to take a
            /// piece of the planner's input away.
            fn tick(
                &self,
                setting: bool,
                tweak: &dyn Fn(&mut RollView),
            ) -> Result<(RollStep, World), String> {
                let mut view = self.view(setting);
                tweak(&mut view);
                let step = plan_roll(&view);
                let mut w = self.clone();
                match &step {
                    RollStep::Idle | RollStep::Blocked { .. } | RollStep::Refused { .. } => {}
                    RollStep::Drain { node } => {
                        let n = index(node);
                        for v in w.vols.iter_mut() {
                            let Some(c) = v.consumer else { continue };
                            if c == n || v.raid_absent || !self.ready[c] {
                                continue; // local half, or no raid to drain from
                            }
                            let insync = v.legs.iter().filter(|(_, s)| *s == Leg::InSync).count();
                            for (ln, st) in v.legs.iter_mut() {
                                // drain_leg's belt: never the last serving member
                                if *ln == n && *st == Leg::InSync && insync > 1 {
                                    *st = Leg::Marked;
                                }
                            }
                        }
                    }
                    RollStep::ClearMarks { node } => {
                        let n = index(node);
                        for v in w.vols.iter_mut() {
                            for (ln, st) in v.legs.iter_mut() {
                                if *ln == n && *st == Leg::Marked {
                                    *st = Leg::Stale;
                                }
                            }
                        }
                    }
                    RollStep::DeletePod { node, .. } => {
                        let n = index(node);
                        if self.current[n] {
                            return Err(format!("deletes {node}'s pod, which is already current"));
                        }
                        for (vi, v) in self.vols.iter().enumerate() {
                            let here = v.legs.iter().find(|(ln, _)| *ln == n).map(|(_, s)| *s);
                            let insync = v.legs.iter().filter(|(_, s)| *s == Leg::InSync).count();
                            match v.consumer {
                                // THE FENCE: a leg serving a raid on another
                                // node is drained before its tgt goes down.
                                Some(c) if c != n => {
                                    if here == Some(Leg::InSync) {
                                        return Err(format!(
                                            "deletes {node}'s pod under v{vi}'s serving leg (consumer n{c})"
                                        ));
                                    }
                                }
                                // A CONSUMER NODE: only when set to, and its
                                // pause begins with every copy in sync.
                                Some(_) => {
                                    if !setting {
                                        return Err(format!(
                                            "deletes {node}'s pod, which hosts v{vi}'s raid, with the setting off"
                                        ));
                                    }
                                    if insync != v.legs.len() || v.raid_absent {
                                        return Err(format!(
                                            "deletes consumer node {node}'s pod with v{vi} not fully redundant: {v:?}"
                                        ));
                                    }
                                }
                                None => {}
                            }
                            if here == Some(Leg::InSync) && insync <= 1 {
                                return Err(format!(
                                    "deletes {node}'s pod, the last in-sync member of v{vi}"
                                ));
                            }
                        }
                        w.current[n] = true;
                        w.ready[n] = false;
                        for v in w.vols.iter_mut() {
                            if v.consumer == Some(n) {
                                v.raid_absent = true;
                            }
                        }
                    }
                }
                Ok((step, w))
            }

            fn converged(&self) -> bool {
                self.current.iter().all(|c| *c)
                    && self.ready.iter().all(|r| *r)
                    && self.vols.iter().all(|v| {
                        !v.raid_absent && v.legs.iter().all(|(_, s)| *s == Leg::InSync)
                    })
            }
        }

        /// From `start`, with no further reschedule and the world healing as
        /// fast as it can: does the campaign finish? `done` remembers states
        /// already shown to (the run is deterministic, so every state on a
        /// finishing run finishes).
        pub fn finishes(
            start: &World,
            setting: bool,
            tweak: &dyn Fn(&mut RollView),
            done: &mut HashSet<World>,
        ) -> Result<(), String> {
            const BOUND: usize = 64;
            let mut w = start.settled();
            let mut path: Vec<World> = Vec::new();
            let mut abandons = 0usize;
            for _ in 0..BOUND {
                if done.contains(&w) {
                    done.extend(path);
                    return Ok(());
                }
                if path.contains(&w) {
                    return Err(format!("LOOP: the campaign returns to {w:?}"));
                }
                path.push(w.clone());
                let (step, next) = w.tick(setting, tweak)?;
                match &step {
                    RollStep::Idle => {
                        if !w.converged() {
                            return Err(format!("reports Idle unconverged: {w:?}"));
                        }
                        done.extend(path);
                        return Ok(());
                    }
                    RollStep::Refused { nodes } => {
                        if setting {
                            return Err(format!("refuses {nodes:?} with the setting on: {w:?}"));
                        }
                        // Setting off: the refusal is terminal, names exactly
                        // the consumer nodes left behind, and parks nothing.
                        let left: Vec<String> =
                            (0..NODES).filter(|n| !w.current[*n]).map(node).collect();
                        let named: Vec<String> = nodes.iter().map(|r| r.node.clone()).collect();
                        let parked = w
                            .vols
                            .iter()
                            .any(|v| v.legs.iter().any(|(_, s)| *s != Leg::InSync));
                        if left != named || parked {
                            return Err(format!(
                                "terminal refusal of {named:?} leaves {left:?} stale, parked={parked}: {w:?}"
                            ));
                        }
                        done.extend(path);
                        return Ok(());
                    }
                    RollStep::ClearMarks { node } if !w.current[index(node)] => {
                        // Once the consumers stop moving, a node is abandoned
                        // at most once: the runtime stop (MAX_ABANDONS) is
                        // never what ends a campaign here.
                        abandons += 1;
                        if abandons > NODES {
                            return Err(format!("{abandons} abandons in one settled run from {start:?}"));
                        }
                    }
                    _ => {}
                }
                if next == w {
                    return Err(format!("STALL: {step:?} changes nothing at {w:?}"));
                }
                w = next.settled();
            }
            Err(format!("no end within {BOUND} ticks from {start:?}"))
        }

        /// Every state reachable from `init`, each checked with `finishes`.
        /// Returns how many states were visited.
        pub fn sweep(
            init: World,
            setting: bool,
            tweak: &dyn Fn(&mut RollView),
            done: &mut HashSet<World>,
        ) -> Result<usize, String> {
            let mut seen: HashSet<World> = HashSet::new();
            let mut stack = vec![init.clone()];
            seen.insert(init);
            while let Some(w) = stack.pop() {
                finishes(&w, setting, tweak, done)?;
                let (_, ticked) = w.tick(setting, tweak)?;
                let mut next = vec![ticked];
                next.extend(w.heals());
                next.extend(w.reschedules());
                for n in next {
                    if seen.insert(n.clone()) {
                        stack.push(n);
                    }
                }
            }
            Ok(seen.len())
        }

        /// Two volumes on three nodes: legs on two or three nodes each, the
        /// consumer on any node or nowhere, every pod on the old revision.
        pub fn initial_worlds(moves: u8) -> Vec<World> {
            let placements: Vec<Vec<usize>> = vec![vec![0, 1], vec![0, 2], vec![1, 2], vec![0, 1, 2]];
            let consumers: Vec<Option<usize>> =
                (0..NODES).map(Some).chain(std::iter::once(None)).collect();
            let mut out = Vec::new();
            for pa in &placements {
                for ca in &consumers {
                    for pb in &placements {
                        for cb in &consumers {
                            let vol = |p: &Vec<usize>, c: &Option<usize>| Vol {
                                consumer: *c,
                                legs: p.iter().map(|n| (*n, Leg::InSync)).collect(),
                                raid_absent: false,
                            };
                            out.push(World {
                                current: vec![false; NODES],
                                ready: vec![true; NODES],
                                vols: vec![vol(pa, ca), vol(pb, cb)],
                                moves_left: moves,
                            });
                        }
                    }
                }
            }
            out
        }
    }

    /// The whole sweep: every initial world, two reschedules allowed at any
    /// points. `Ok(states visited)`, or the first failure with its world.
    fn run_campaign_simulation(
        setting: bool,
        tweak: &dyn Fn(&mut RollView),
    ) -> Result<usize, String> {
        let mut done = std::collections::HashSet::new();
        let mut states = 0usize;
        for w in sim::initial_worlds(2) {
            states += sim::sweep(w.clone(), setting, tweak, &mut done)
                .map_err(|e| format!("from {w:?}:\n{e}"))?;
        }
        Ok(states)
    }

    #[test]
    fn campaign_simulation_today_no_loop_no_stall_no_unsafe_delete() {
        // The shipped planner: consumer nodes refused. The baseline the
        // setting is measured against, and a check that the simulation's
        // own world is not what produces a failure.
        let states = run_campaign_simulation(false, &|_| {}).unwrap_or_else(|e| panic!("{e}"));
        println!("campaign simulation, consumer nodes refused: {states} states");
        assert!(states > 10_000, "the sweep visited only {states} states — it is not exploring");
    }

    #[test]
    fn campaign_simulation_rolling_consumer_nodes_no_loop_no_stall_no_unsafe_delete() {
        let states = run_campaign_simulation(true, &|_| {}).unwrap_or_else(|e| panic!("{e}"));
        println!("campaign simulation, consumer nodes rolled: {states} states");
        assert!(states > 10_000, "the sweep visited only {states} states — it is not exploring");
    }

    #[test]
    fn campaign_simulation_catches_a_consumer_node_deleted_short_of_full_redundancy() {
        // The control for the safety half. Blind the planner's two
        // redundancy inputs — the barrier always reads satisfied and every
        // consumer node reads redundant — and the sweep must come back with
        // a consumer node's pod deleted while a volume consumed there has a
        // copy out. If it came back clean, the check in `tick` could not fire.
        let blind = |v: &mut RollView| {
            v.fully_redundant = true;
            v.local_consumers_redundant = v.local_consumer_nodes.clone();
        };
        let verdict = run_campaign_simulation(true, &blind);
        assert!(
            matches!(&verdict, Err(e) if e.contains("not fully redundant")),
            "a blinded planner must be caught deleting a consumer node short of full \
             redundancy, got {verdict:?}"
        );
    }

    #[test]
    fn campaign_simulation_catches_a_consumer_node_rolled_with_the_setting_off() {
        // ...and the control for the baseline: let the planner think the
        // setting is on while the world checks it as off.
        let lie = |v: &mut RollView| v.roll_consumer_nodes = true;
        let verdict = run_campaign_simulation(false, &lie);
        assert!(
            matches!(&verdict, Err(e) if e.contains("with the setting off")),
            "got {verdict:?}"
        );
    }

    #[test]
    fn campaign_simulation_finds_the_drain_and_abandon_loop_without_the_split() {
        // The control. Take away `local_consumers_redundant` — every
        // consumer node reads as not redundant, so a marked one is always
        // abandoned, which is the F63 arm applied unchanged with the
        // setting on — and the simulation must find the loop. If this
        // passed, the two tests above would be proving nothing.
        use sim::*;
        let w = World {
            current: vec![false; NODES],
            ready: vec![true; NODES],
            vols: vec![
                // v0: consumed on n0, legs on n0 and n1.
                Vol {
                    consumer: Some(0),
                    legs: vec![(0, Leg::InSync), (1, Leg::InSync)],
                    raid_absent: false,
                },
                // v1: consumed on n1, with a leg on n0 — so n0, a consumer
                // node, also has something to drain.
                Vol {
                    consumer: Some(1),
                    legs: vec![(0, Leg::InSync), (1, Leg::InSync)],
                    raid_absent: false,
                },
            ],
            moves_left: 0,
        };
        let mut done = std::collections::HashSet::new();
        let without_the_split = |v: &mut RollView| v.local_consumers_redundant.clear();
        let verdict = finishes(&w, true, &without_the_split, &mut done);
        assert!(
            matches!(&verdict, Err(e) if e.starts_with("LOOP")),
            "without the split the campaign must go round in circles, got {verdict:?}"
        );
        // ...and the same world, with it, finishes.
        let mut done = std::collections::HashSet::new();
        assert_eq!(finishes(&w, true, &|_| {}, &mut done), Ok(()));
    }

    // ---- roll_consumer_nodes: the refusal lifted (docs/roll-consumer-nodes.md)

    #[test]
    fn roll_consumer_nodes_setting_is_off_unless_asked_for() {
        assert!(!roll_consumer_nodes(None));
        assert!(!roll_consumer_nodes(Some("")));
        assert!(!roll_consumer_nodes(Some("disabled")));
        assert!(!roll_consumer_nodes(Some("false")));
        assert!(roll_consumer_nodes(Some("enabled")));
        assert!(roll_consumer_nodes(Some("TRUE")));
        assert!(roll_consumer_nodes(Some("1")));
        assert!(!MaintRollConfig::default().roll_consumer_nodes);
    }

    #[test]
    fn plan_roll_rolls_a_consumer_node_when_set_to() {
        // The same view plan_roll_refuses_a_local_consumer_node_instead_of_
        // rolling_it refuses, with the setting on.
        let mut v = view(vec![pod("a", false, true)], &[], true);
        v.nothing_to_drain = vec!["a".to_string()];
        v.local_consumer_nodes = vec!["a".to_string()];
        v.roll_consumer_nodes = true;
        assert_eq!(
            plan_roll(&v),
            RollStep::DeletePod { pod: "flint-csi-node-a".into(), node: "a".into() }
        );
    }

    #[test]
    fn plan_roll_takes_a_consumer_node_last() {
        // "a" sorts first by name and hosts a consumer; "b" does not. The
        // campaign starts with "b": a release that cannot start shows
        // itself there, before any consumer has paused.
        let mut v = view(vec![pod("a", false, true), pod("b", false, true)], &[], true);
        v.nothing_to_drain = vec!["a".to_string()];
        v.local_consumer_nodes = vec!["a".to_string()];
        v.roll_consumer_nodes = true;
        assert_eq!(plan_roll(&v), RollStep::Drain { node: "b".into() });
        // ...and reaches "a" once "b" is current.
        v.pods = vec![pod("a", false, true), pod("b", true, true)];
        assert_eq!(
            plan_roll(&v),
            RollStep::DeletePod { pod: "flint-csi-node-a".into(), node: "a".into() }
        );
    }

    #[test]
    fn plan_roll_orders_several_consumer_nodes_by_name_after_the_rest() {
        let mut v = view(
            vec![pod("a", false, true), pod("b", false, true), pod("c", false, true)],
            &[],
            true,
        );
        v.nothing_to_drain = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        v.local_consumer_nodes = vec!["a".to_string(), "b".to_string()];
        v.roll_consumer_nodes = true;
        assert_eq!(
            plan_roll(&v),
            RollStep::DeletePod { pod: "flint-csi-node-c".into(), node: "c".into() }
        );
        v.pods = vec![pod("a", false, true), pod("b", false, true), pod("c", true, true)];
        assert_eq!(
            plan_roll(&v),
            RollStep::DeletePod { pod: "flint-csi-node-a".into(), node: "a".into() }
        );
    }

    #[test]
    fn plan_roll_holds_a_consumer_node_behind_the_barrier() {
        // The delete is the step that takes every leg of the consumed
        // volume out of service: it waits for full redundancy like a drain.
        let mut v = view(vec![pod("a", false, true)], &[], false);
        v.nothing_to_drain = vec!["a".to_string()];
        v.local_consumer_nodes = vec!["a".to_string()];
        v.roll_consumer_nodes = true;
        assert!(matches!(plan_roll(&v), RollStep::Blocked { .. }));
    }

    #[test]
    fn plan_roll_never_rolls_a_consumer_node_that_is_the_last_serving_member() {
        let mut v = view(vec![pod("a", false, true)], &[], true);
        v.nothing_to_drain = vec!["a".to_string()];
        v.local_last_serving = vec!["a".to_string()];
        v.local_consumer_nodes = vec!["a".to_string()];
        v.roll_consumer_nodes = true;
        assert!(matches!(plan_roll(&v), RollStep::Blocked { .. }));
    }

    #[test]
    fn plan_roll_drains_a_consumer_node_that_also_serves_other_volumes() {
        // "a" hosts one volume's consumer and another volume's leg, consumed
        // elsewhere. That leg is drained like any other before the delete.
        let mut v = view(vec![pod("a", false, true)], &[], true);
        v.local_consumer_nodes = vec!["a".to_string()];
        v.roll_consumer_nodes = true;
        assert_eq!(plan_roll(&v), RollStep::Drain { node: "a".into() });
    }

    #[test]
    fn plan_roll_deletes_a_marked_consumer_node_whose_own_volumes_are_redundant() {
        // The tick after the test above: "a" is marked for the OTHER
        // volume's leg, and the volume consumed on "a" is fully redundant.
        // The F63 arm alone would lift the marks here, the next tick would
        // drain again, and the campaign would never leave this node. The
        // model has one volume and cannot produce this state.
        let mut v = view(vec![pod("a", false, true)], &["a"], false);
        v.local_consumer_nodes = vec!["a".to_string()];
        v.local_consumers_redundant = vec!["a".to_string()];
        v.roll_consumer_nodes = true;
        assert_eq!(
            plan_roll(&v),
            RollStep::DeletePod { pod: "flint-csi-node-a".into(), node: "a".into() }
        );
    }

    #[test]
    fn plan_roll_still_abandons_a_marked_node_its_own_volumes_consumer_moved_onto() {
        // F63 proper, setting on: the volume whose leg was drained on "a" is
        // now consumed on "a", so a volume consumed here has a copy out by
        // the roller's own hand. Its consumer's pause must not begin like
        // that (FlintReplication.tla, Inv_LocalPauseAtFullRedundancy): lift
        // the marks, let the leg be readmitted, and take the node last.
        let mut v = view(vec![pod("a", false, true)], &["a"], false);
        v.local_consumer_nodes = vec!["a".to_string()];
        v.roll_consumer_nodes = true;
        assert_eq!(plan_roll(&v), RollStep::ClearMarks { node: "a".into() });
    }

    #[test]
    fn plan_roll_finishes_a_half_drained_consumer_node_before_its_delete() {
        let mut v = view(vec![pod("a", false, true)], &["a"], false);
        v.drain_incomplete = vec!["a".to_string()];
        v.local_consumer_nodes = vec!["a".to_string()];
        v.local_consumers_redundant = vec!["a".to_string()];
        v.roll_consumer_nodes = true;
        assert_eq!(plan_roll(&v), RollStep::Drain { node: "a".into() });
    }

    #[test]
    fn plan_roll_reports_no_consumer_refusal_when_set_to_roll_them() {
        // Converged except for nothing: with the setting on a consumer node
        // is work to do, never a terminal refusal.
        let mut v = view(vec![pod("a", false, true)], &[], false);
        v.local_consumer_nodes = vec!["a".to_string()];
        v.roll_consumer_nodes = true;
        assert!(
            !matches!(plan_roll(&v), RollStep::Refused { .. } | RollStep::Idle),
            "behind the barrier it waits; it neither refuses nor reports done"
        );
    }

    #[test]
    fn plan_roll_still_refuses_block_initiators_when_set_to_roll_consumers() {
        let mut v = view(vec![pod("a", false, true)], &[], true);
        v.nothing_to_drain = vec!["a".to_string()];
        v.local_consumer_nodes = vec!["a".to_string()];
        v.roll_consumer_nodes = true;
        v.block_busy_nodes = vec![BlockBusyNode {
            node: "a".to_string(),
            initiators: 2,
            volumes: vec!["pvc-x".to_string()],
        }];
        assert!(matches!(plan_roll(&v), RollStep::Refused { .. }));
        // ...and a marked one is abandoned, not deleted.
        let mut m = view(vec![pod("a", false, true)], &["a"], false);
        m.local_consumer_nodes = vec!["a".to_string()];
        m.local_consumers_redundant = vec!["a".to_string()];
        m.roll_consumer_nodes = true;
        m.block_busy_nodes = v.block_busy_nodes.clone();
        assert_eq!(plan_roll(&m), RollStep::ClearMarks { node: "a".into() });
    }

    #[test]
    fn plan_roll_refusal_does_not_stall_the_other_nodes() {
        // The refusal must not rebuild F61's livelock: "b" still converges
        // while "a" is refused. This is the code half of the model's
        // one-node-in-flight gate counting maintSkipped alongside rolled.
        let mut v = view(vec![pod("a", false, true), pod("b", false, true)], &[], true);
        v.local_consumer_nodes = vec!["a".to_string()];
        assert_eq!(
            plan_roll(&v),
            RollStep::Drain { node: "b".into() },
            "the refused node must be skipped, not block the campaign"
        );
    }

    #[test]
    fn plan_roll_never_reports_idle_while_a_refused_node_is_stale() {
        // Idle means "converged". Returning it with a node still on the old
        // revision is the silent give-up F61 was, in better clothes — so the
        // terminal state must name the refusals instead.
        let mut v = view(vec![pod("a", false, true), pod("b", true, true)], &[], true);
        v.local_consumer_nodes = vec!["a".to_string()];
        let step = plan_roll(&v);
        assert_ne!(step, RollStep::Idle, "a stale refused node is not convergence");
        assert_eq!(
            step,
            RollStep::Refused { nodes: vec![refused_local("a")] }
        );
    }

    #[test]
    fn plan_roll_is_idle_only_when_everything_current() {
        // The companion to the test above: with no stale pods at all, Idle
        // is the honest answer and Refused must NOT be manufactured.
        let mut v = view(vec![pod("a", true, true), pod("b", true, true)], &[], true);
        v.local_consumer_nodes = vec!["a".to_string()];
        assert_eq!(plan_roll(&v), RollStep::Idle);
    }

    // -----------------------------------------------------------------
    // Block-export blindness (design §11).
    // -----------------------------------------------------------------

    /// The defect itself: a node whose tgt serves live block initiators
    /// must never be rolled. Nothing else in the planner's world knows
    /// about them — a block volume has no raid legs, so it contributes
    /// no marks, no in-sync map and no consumer.
    #[test]
    fn plan_roll_refuses_a_node_serving_live_block_initiators() {
        let mut v = view(vec![pod("a", false, true)], &[], true);
        // Deliberately the F61-shaped setup: the drain pass would mark
        // nothing here, so WITHOUT the block check this node is a
        // straight DeletePod.
        v.nothing_to_drain = vec!["a".to_string()];
        v.block_busy_nodes = vec![busy("a", 3)];
        let step = plan_roll(&v);
        assert_eq!(
            step,
            RollStep::Refused {
                nodes: vec![RollRefusal {
                    node: "a".into(),
                    cause: RefusalCause::BlockInitiators {
                        initiators: 3,
                        volumes: vec!["pvc-block-1".to_string()],
                    },
                }]
            },
            "a live block export must refuse the roll, not merely delay it"
        );
        let RollStep::Refused { nodes } = step else { unreachable!() };
        let why = nodes[0].cause.describe();
        assert!(
            why.contains("3 initiator(s)") && why.contains("pvc-block-1"),
            "the refusal must name what is connected and to what: {why}"
        );
    }

    /// The F61 guard, block edition: an export with NOBODY connected is
    /// rollable and must roll. The MDS's startup reconcile rebuilds its
    /// subsystems, so an idle target costs nothing to restart — and a
    /// blanket "never roll an export node" would wedge every cluster
    /// that has a block StorageClass but no block workload.
    #[test]
    fn plan_roll_still_rolls_an_export_node_with_no_initiators() {
        let mut v = view(vec![pod("a", false, true)], &[], true);
        v.nothing_to_drain = vec!["a".to_string()];
        // An idle export contributes NO entry — that is `resolve_block_busy`'s
        // job, pinned by its own test; here the planner must not invent one.
        v.block_busy_nodes = Vec::new();
        assert_eq!(
            plan_roll(&v),
            RollStep::DeletePod { pod: "flint-csi-node-a".into(), node: "a".into() },
            "an export nobody is connected to must not block the campaign"
        );
    }

    /// F63's hole, block edition: the initiators can arrive DURING the
    /// roll — between the drain that marked this node and the delete
    /// that would follow. Any pod landing on a pnfs-block PVC is enough.
    /// The completion path must refuse too, and refuse by CLEARING the
    /// marks: holding them would park the already-drained raid leg at
    /// reduced redundancy for as long as the block clients stay, because
    /// `renew_marks` runs on the refused path.
    #[test]
    fn plan_roll_clears_marks_when_block_initiators_arrive_mid_roll() {
        let mut v = view(vec![pod("a", false, true)], &["a"], true);
        v.block_busy_nodes = vec![busy("a", 1)];
        assert_eq!(
            plan_roll(&v),
            RollStep::ClearMarks { node: "a".into() },
            "a marked node that became block-busy must not be deleted"
        );
    }

    /// A block refusal must not stall the rest, exactly as F62's does
    /// not: "b" keeps converging while "a" is refused.
    #[test]
    fn plan_roll_block_refusal_does_not_stall_the_other_nodes() {
        let mut v = view(vec![pod("a", false, true), pod("b", false, true)], &[], true);
        v.block_busy_nodes = vec![busy("a", 2)];
        assert_eq!(plan_roll(&v), RollStep::Drain { node: "b".into() });
    }

    /// Both causes at once: report the block one. A local consumer is
    /// visible in `kubectl get pods -o wide`; the clients of a block
    /// export are on other nodes and hold no object here at all, so
    /// naming the invisible cause is what makes the message useful.
    #[test]
    fn a_node_refused_for_both_reasons_names_the_block_one() {
        let mut v = view(vec![pod("a", false, true)], &[], true);
        v.local_consumer_nodes = vec!["a".to_string()];
        v.block_busy_nodes = vec![busy("a", 1)];
        let RollStep::Refused { nodes } = plan_roll(&v) else {
            panic!("expected a refusal")
        };
        assert_eq!(nodes.len(), 1, "one node, one entry");
        assert!(matches!(nodes[0].cause, RefusalCause::BlockInitiators { .. }));
    }

    /// Fold shards onto nodes: two shards on the same node add up, a
    /// third on another node stays separate, and the volume list is
    /// distinct — the refusal message is only useful if it is exact.
    #[test]
    fn resolve_block_busy_folds_shards_onto_their_export_nodes() {
        use crate::pnfs_csi::{BlockExportView, BlockInitiatorView};
        let init = |vol: &str, node: &str| BlockInitiatorView {
            volume_id: vol.into(),
            host_nqn: format!("nqn.2024-11.com.flint:node:{node}"),
            node_name: node.into(),
            source: "attach".into(),
        };
        let exports = vec![
            BlockExportView {
                lvstore_free_promise_bytes: 0,
                lvstore_total_bytes: 0,
                overcommit: false,
                enabled: true,
                export_node: "tgt-1".into(),
                export_traddr: "10.0.0.1".into(),
                export_trsvcid: 4420,
                initiators: vec![init("vol-a", "w1"), init("vol-a", "w2")],
            },
            BlockExportView {
                lvstore_free_promise_bytes: 0,
                lvstore_total_bytes: 0,
                overcommit: false,
                enabled: true,
                export_node: "tgt-1".into(),
                export_traddr: "10.0.0.1".into(),
                export_trsvcid: 4420,
                initiators: vec![init("vol-b", "w1")],
            },
            BlockExportView {
                lvstore_free_promise_bytes: 0,
                lvstore_total_bytes: 0,
                overcommit: false,
                enabled: true,
                export_node: "tgt-2".into(),
                export_traddr: "10.0.0.2".into(),
                export_trsvcid: 4420,
                initiators: vec![init("vol-c", "w3")],
            },
            // Enabled but idle, and not enabled at all: neither appears.
            BlockExportView {
                lvstore_free_promise_bytes: 0,
                lvstore_total_bytes: 0,
                overcommit: false,
                enabled: true,
                export_node: "tgt-3".into(),
                export_traddr: "10.0.0.3".into(),
                export_trsvcid: 4420,
                initiators: Vec::new(),
            },
            BlockExportView::default(),
        ];
        let busy = resolve_block_busy(&exports, &[]).unwrap();
        assert_eq!(
            busy,
            vec![
                BlockBusyNode {
                    node: "tgt-1".into(),
                    initiators: 3,
                    volumes: vec!["vol-a".into(), "vol-b".into()],
                },
                BlockBusyNode {
                    node: "tgt-2".into(),
                    initiators: 1,
                    volumes: vec!["vol-c".into()],
                },
            ],
            "shards on one node add up; idle and files-only shards contribute nothing"
        );
    }

    /// An MDS too old to report its own node name still has to be
    /// usable, so the listener address resolves against the Node
    /// objects instead.
    #[test]
    fn resolve_block_busy_falls_back_to_the_listener_address() {
        use crate::pnfs_csi::{BlockExportView, BlockInitiatorView};
        let exports = vec![BlockExportView {
                lvstore_free_promise_bytes: 0,
                lvstore_total_bytes: 0,
                overcommit: false,
            enabled: true,
            export_node: String::new(),
            export_traddr: "10.0.0.7".into(),
                export_trsvcid: 4420,
            initiators: vec![BlockInitiatorView {
                volume_id: "vol-a".into(),
                host_nqn: "nqn.2024-11.com.flint:node:w1".into(),
                node_name: "w1".into(),
                source: "attach".into(),
            }],
        }];
        let addrs = vec![
            ("other".to_string(), vec!["10.0.0.6".to_string()]),
            ("tgt-1".to_string(), vec!["10.0.0.7".to_string(), "ip-10-0-0-7".to_string()]),
        ];
        assert_eq!(
            resolve_block_busy(&exports, &addrs).unwrap(),
            vec![BlockBusyNode {
                node: "tgt-1".into(),
                initiators: 1,
                volumes: vec!["vol-a".into()],
            }]
        );
    }

    /// The one case that must NOT degrade to "nobody is connected": we
    /// know somebody would lose their device, but not on whose roll. If
    /// this returned an empty list the campaign would presume every node
    /// safe — the exact inversion of the bug being fixed.
    #[test]
    fn an_unnameable_export_node_is_an_error_not_an_empty_answer() {
        use crate::pnfs_csi::{BlockExportView, BlockInitiatorView};
        let exports = vec![BlockExportView {
                lvstore_free_promise_bytes: 0,
                lvstore_total_bytes: 0,
                overcommit: false,
            enabled: true,
            export_node: String::new(),
            export_traddr: "10.9.9.9".into(),
                export_trsvcid: 4420,
            initiators: vec![BlockInitiatorView {
                volume_id: "vol-a".into(),
                host_nqn: "nqn.2024-11.com.flint:node:w1".into(),
                node_name: "w1".into(),
                source: "attach".into(),
            }],
        }];
        let err = resolve_block_busy(&exports, &[("n".into(), vec!["10.0.0.1".into()])])
            .expect_err("an unresolvable busy export must be an error");
        assert!(err.contains("10.9.9.9") && err.contains("FLINT_NODE_NAME"), "{err}");
    }

    /// An idle export that cannot be resolved is NOT an error: nobody
    /// is connected to it, so no roll can hurt anyone through it, and
    /// erroring would wedge every campaign on a chart-version skew that
    /// costs nothing.
    #[test]
    fn an_unnameable_but_idle_export_is_not_an_error() {
        use crate::pnfs_csi::BlockExportView;
        let exports = vec![BlockExportView {
                lvstore_free_promise_bytes: 0,
                lvstore_total_bytes: 0,
                overcommit: false,
            enabled: true,
            export_node: String::new(),
            export_traddr: "10.9.9.9".into(),
                export_trsvcid: 4420,
            initiators: Vec::new(),
        }];
        assert!(resolve_block_busy(&exports, &[]).unwrap().is_empty());
    }

    // -----------------------------------------------------------------
    // The read seam: unreachable ≠ empty.
    // -----------------------------------------------------------------

    struct FakeBlockOps {
        exports: std::sync::Mutex<Result<Vec<crate::pnfs_csi::BlockExportView>, String>>,
        addrs: std::sync::Mutex<Vec<(String, Vec<String>)>>,
        addr_calls: std::sync::atomic::AtomicUsize,
    }

    impl FakeBlockOps {
        fn ok(exports: Vec<crate::pnfs_csi::BlockExportView>) -> Self {
            Self {
                exports: std::sync::Mutex::new(Ok(exports)),
                addrs: std::sync::Mutex::new(Vec::new()),
                addr_calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }
        fn broken() -> Self {
            Self {
                exports: std::sync::Mutex::new(Err("connect refused".into())),
                addrs: std::sync::Mutex::new(Vec::new()),
                addr_calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl BlockRollOps for FakeBlockOps {
        async fn block_exports(&self) -> Result<Vec<crate::pnfs_csi::BlockExportView>, RpcError> {
            self.exports
                .lock()
                .unwrap()
                .clone()
                .map_err(RpcError::from)
        }
        async fn node_addresses(&self) -> Result<Vec<(String, Vec<String>)>, RpcError> {
            self.addr_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(self.addrs.lock().unwrap().clone())
        }
    }

    /// An MDS that cannot be reached must propagate as an error, which
    /// the tick turns into a paused campaign. Silently reading it as
    /// "no initiators" would roll a live target on the one day the
    /// control plane is unhealthy — precisely when it hurts most.
    #[tokio::test]
    async fn an_unreachable_shard_is_an_error_not_an_absence() {
        let err = read_block_busy(&FakeBlockOps::broken())
            .await
            .expect_err("an unreachable MDS must not read as an idle one");
        assert!(err.contains("connect refused"), "{err}");
    }

    /// The Node list is a cluster-wide read; the steady state must not
    /// pay for it. It is only needed when a shard failed to name its own
    /// node, which no current chart does.
    #[tokio::test]
    async fn the_node_list_is_only_read_when_a_shard_cannot_name_itself() {
        use crate::pnfs_csi::{BlockExportView, BlockInitiatorView};
        let one = |node: &str, traddr: &str| BlockExportView {
                lvstore_free_promise_bytes: 0,
                lvstore_total_bytes: 0,
                overcommit: false,
            enabled: true,
            export_node: node.into(),
            export_traddr: traddr.into(),
                export_trsvcid: 4420,
            initiators: vec![BlockInitiatorView {
                volume_id: "vol-a".into(),
                host_nqn: "nqn.2024-11.com.flint:node:w1".into(),
                node_name: "w1".into(),
                source: "attach".into(),
            }],
        };

        let modern = FakeBlockOps::ok(vec![one("tgt-1", "10.0.0.1")]);
        assert_eq!(read_block_busy(&modern).await.unwrap().len(), 1);
        assert_eq!(
            modern.addr_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a shard that names its node needs no Node list"
        );

        let legacy = FakeBlockOps::ok(vec![one("", "10.0.0.1")]);
        *legacy.addrs.lock().unwrap() = vec![("tgt-1".into(), vec!["10.0.0.1".into()])];
        assert_eq!(read_block_busy(&legacy).await.unwrap()[0].node, "tgt-1");
        assert_eq!(
            legacy.addr_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the fallback path reads it exactly once"
        );
    }

    #[test]
    fn plan_roll_still_rolls_a_nothing_to_drain_node_that_hosts_no_composition() {
        // The distinction fix B turns on. nothing_to_drain also holds nodes
        // whose volumes are unattached, or which host no legs at all: there
        // is no composition there to lose, and rolling them is REQUIRED for
        // the DaemonSet to converge. Refusing all of nothing_to_drain would
        // be F61 again.
        let mut v = view(vec![pod("a", false, true)], &[], true);
        v.nothing_to_drain = vec!["a".to_string()];
        v.local_consumer_nodes = Vec::new();
        assert_eq!(
            plan_roll(&v),
            RollStep::DeletePod {
                pod: "flint-csi-node-a".into(),
                node: "a".into()
            },
            "no composition here — this node must still roll"
        );
    }

    #[test]
    fn plan_roll_still_prefers_draining_when_there_is_something_to_drain() {
        // The fix must not short-circuit the fence: a node with drainable
        // legs is NOT in nothing_to_drain, so it drains first as before.
        let v = view(vec![pod("a", false, true)], &[], true);
        assert_eq!(plan_roll(&v), RollStep::Drain { node: "a".into() });
    }

    #[test]
    fn plan_roll_barrier_blocks_drain_not_pod_readiness() {
        // Every pod Ready — exactly the pod-level view k8s acts on — yet
        // the barrier (readmitted, not pod-ready) blocks: the TLC
        // RollBarrier counterexample as a unit test.
        let v = view(vec![pod("a", true, true), pod("b", false, true)], &[], false);
        match plan_roll(&v) {
            RollStep::Blocked { reason } => assert!(reason.contains("barrier")),
            other => panic!("expected Blocked, got {other:?}"),
        }
    }

    #[test]
    fn plan_roll_finishes_marked_node_before_any_drain() {
        // Marked node's pod still on the old revision: delete it (the
        // drain already happened) — never drain a second node meanwhile.
        let v = view(vec![pod("a", false, true), pod("b", false, true)], &["a"], true);
        assert_eq!(
            plan_roll(&v),
            RollStep::DeletePod { pod: "flint-csi-node-a".into(), node: "a".into() }
        );
    }

    #[test]
    fn plan_roll_clears_marks_when_pod_current_and_ready() {
        let v = view(vec![pod("a", true, true), pod("b", false, true)], &["a"], true);
        assert_eq!(plan_roll(&v), RollStep::ClearMarks { node: "a".into() });
    }

    #[test]
    fn plan_roll_waits_while_recreated_pod_not_ready() {
        let v = view(vec![pod("a", true, false), pod("b", false, true)], &["a"], true);
        assert!(matches!(plan_roll(&v), RollStep::Blocked { .. }));
        // Pod gone entirely (mid-recreate): also wait.
        let v2 = view(vec![pod("b", false, true)], &["a"], true);
        assert!(matches!(plan_roll(&v2), RollStep::Blocked { .. }));
    }
}
