//! F36c — degraded-assembly freshness gate (docs/f36c-assembly-freshness-gate.md).
//!
//! Pure decision logic for `create_raid_from_replicas`: given the recorded
//! last-writer set and evidence about each missing writer's availability,
//! decide whether to assemble, defer this tick, or serve with a surfaced
//! acked-tail risk. Everything impure — node lookup, attach-reason
//! classification input, PV-annotation persistence — stays in driver.rs so
//! this module is unit-testable without a cluster.
//!
//! The invariant this protects (drill 3.6 run 3, 2026-07-21): for a
//! synchronous raid1 every acked write lives on every leg of the LAST
//! serving assembly. Assembling without one of those legs while it is only
//! TRANSIENTLY unavailable serves a trailing lineage — the 6-write-tail
//! loss. The counter-pressure (drill 2.4): a PERMANENTLY lost writer must
//! never manufacture an outage — serve the reachable survivor and surface
//! the bounded risk.

/// Availability evidence for a writer-set leg that did not attach this tick.
#[derive(Debug, Clone, PartialEq)]
pub enum LegAvailability {
    /// Attach failed with a claim-shaped error: the previous assembly's
    /// raid (live or phantom) still holds the lvol. The strongest transient
    /// signal — guard-b's phantom-raid hygiene clears it — and independent
    /// corroboration that the leg WAS in the last writer set.
    ClaimBlocked,
    /// The leg's node is Ready per the API server. F33 caveat: Ready does
    /// not guarantee a live tgt — which is one reason the defer is bounded.
    NodeReady,
    /// NotReady, with seconds since the Ready condition last transitioned.
    NodeNotReady { not_ready_secs: u64 },
    /// The Node object is gone (terminated / deleted).
    NodeGone,
}

/// A recorded (or claim-corroborated) writer leg that did not attach.
#[derive(Debug, Clone)]
pub struct MissingWriter {
    pub lvol_uuid: String,
    pub node_name: String,
    pub availability: LegAvailability,
}

#[derive(Debug, Clone, PartialEq)]
pub enum GateDecision {
    /// Every writer-set leg attached (or the gate is inert): assemble.
    Proceed,
    /// A writer-set leg is transiently unavailable: refuse this assembly
    /// tick (NodeStage error → kubelet retries; guard-b clears claims
    /// meanwhile).
    Defer,
    /// Every missing writer is permanently gone, or the defer deadline
    /// passed without progress: serve the reachable legs and surface the
    /// acked-tail risk. Never hang (the 2.4 obligation).
    ServeWithRisk,
}

#[derive(Debug, Clone)]
pub struct GateConfig {
    /// Kill switch: FLINT_F36C_GATE=disabled restores pre-F36c
    /// serve-anything assembly.
    pub enabled: bool,
    /// Wall-clock defer bound in seconds (FLINT_F36C_DEFER_SECS). Sized to
    /// the claim-clear worst case — run 3 showed clearing can require a
    /// node reboot (~90-120s) — NOT to a tick count: NodeStage retry
    /// cadence belongs to kubelet backoff.
    pub defer_secs: u64,
    /// NotReady duration past which a node counts as permanently lost
    /// (FLINT_F36C_NODE_GONE_SECS; default mirrors the 6-minute
    /// attach/detach forced-detach horizon).
    pub node_gone_secs: u64,
}

impl Default for GateConfig {
    fn default() -> Self {
        GateConfig {
            enabled: true,
            defer_secs: 180,
            node_gone_secs: 360,
        }
    }
}

impl GateConfig {
    pub fn from_env() -> Self {
        let d = GateConfig::default();
        GateConfig {
            enabled: std::env::var("FLINT_F36C_GATE")
                .map(|v| v != "disabled")
                .unwrap_or(d.enabled),
            defer_secs: std::env::var("FLINT_F36C_DEFER_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(d.defer_secs),
            node_gone_secs: std::env::var("FLINT_F36C_NODE_GONE_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(d.node_gone_secs),
        }
    }
}

impl LegAvailability {
    /// Transient = the fresher data is plausibly coming back: wait for it.
    /// Permanent = waiting protects nothing: serve and surface.
    ///
    /// Scoped to writers that FAILED TO ATTACH — `NodeReady` is transient here
    /// ("wait, it is coming"), which is why the cutover bounce preflight
    /// deliberately does NOT reuse this predicate: it asks whether a leg will
    /// survive a teardown, where Ready is the best case. The two share only
    /// `GateConfig::node_gone_secs`.
    fn is_transient(&self, cfg: &GateConfig) -> bool {
        match self {
            LegAvailability::ClaimBlocked | LegAvailability::NodeReady => true,
            LegAvailability::NodeNotReady { not_ready_secs } => {
                *not_ready_secs < cfg.node_gone_secs
            }
            LegAvailability::NodeGone => false,
        }
    }
}

/// Is this assembly headed for the single-survivor DIRECT SERVE branch —
/// `min_required = 1`, no raid layer, `chert.us/degraded-direct` stamped?
///
/// Pure so the arithmetic is pinned by test rather than read off a 700-line
/// async function. `rescuable_stale` is the count of record-Stale legs the
/// forced-stale admission further down could still admit, so a volume that
/// will be rescued does not buy a defer it does not need.
///
/// When this holds, driver.rs corroborates the unavailable legs as writers
/// whatever the sync record says — the record cannot be trusted for this
/// question, because `mark_stale` prunes a leg from the writer set and after
/// one loss the gate has nothing left to defer FOR.
pub fn headed_for_direct_serve(
    total_replicas: usize,
    attached_bases: usize,
    rescuable_stale: usize,
) -> bool {
    total_replicas > 1 && attached_bases + rescuable_stale < 2
}

/// Does the membership barrier leave the gate nothing to defer for?
///
/// Under the barrier (series patch 0014, `membership_barrier.rs`) a raid
/// acknowledges no write that missed a leg until the leg's loss is in the
/// sync record, so every leg the record calls `in_sync` holds every acked
/// write at ack time. An assembly that attaches one of them serves no
/// trailing lineage, whichever writers are missing, and that includes the
/// single-survivor direct serve. This is the configuration
/// `docs/incremental-replica-rebuild.md` §5 verified: record-before-ack with
/// the defer dropped held `Inv_NoNewLoss` on the zombie move, the consumer
/// crash and the lost mark, where the defer's wait is itself a seam.
///
/// With no `in_sync` leg attached, the stage is headed for the forced-stale
/// fallback, which serves stale legs alone. The model never stages that way,
/// so the gate keeps that case.
pub fn defer_dropped_by_barrier(barrier: bool, attached_in_sync: usize) -> bool {
    barrier && attached_in_sync > 0
}

/// The gate. `missing` is the set of recorded/corroborated writer legs that
/// did not attach this tick; `deadline_passed` is the persisted wall-clock
/// defer bound (driver.rs owns the annotation).
pub fn evaluate(missing: &[MissingWriter], deadline_passed: bool, cfg: &GateConfig) -> GateDecision {
    if !cfg.enabled || missing.is_empty() {
        return GateDecision::Proceed;
    }
    let any_transient = missing.iter().any(|m| m.availability.is_transient(cfg));
    if any_transient && !deadline_passed {
        GateDecision::Defer
    } else {
        GateDecision::ServeWithRisk
    }
}

/// Claim-shaped attach failures — corroboration that the leg was in the
/// previous serving assembly, independent of record freshness. Conservative
/// matching: a false negative only means the gate falls back to
/// node-condition evidence; a false positive defers on a leg that is not
/// coming back — bounded by the deadline either way. "Operation not
/// permitted" is the raid module's exclusive-claim EPERM shape (see
/// attach_replica_base's stale-export note).
pub fn is_claim_blocked(reason: &str) -> bool {
    let r = reason.to_ascii_lowercase();
    r.contains("claim")
        || r.contains("cannot be opened")
        || r.contains("operation not permitted")
        || r.contains("resource busy")
        // The live shape from runaa drill 3.6c (2026-07-22): exporting a
        // lvol that a foreign (zombie) raid still claims fails
        // nvmf_subsystem_add_ns with SPDK -32602 "Invalid parameters" —
        // the word "claim" never appears. Scoped to the add-ns RPC so
        // ordinary bad-parameter bugs don't read as claims.
        || (r.contains("nvmf_subsystem_add_ns")
            && (r.contains("-32602") || r.contains("invalid parameters")))
}

// ── Acked-tail-risk marker lifecycle (F36c-r1, runaa 3.6c finding) ───────
//
// rc1 cleared the marker as soon as the CURRENT writer set fully attached —
// but a ServeWithRisk assembly stamps the survivor as the sole writer, so
// the very next tick read "all writers attached" and erased the risk ~90s
// after raising it. The marker must outlive the amnesia: it clears only
// when every flagged leg has either rejoined the writer set (the fork is
// resolved in favor of the serving lineage — the tail is now a recorded
// loss, surfaced via the AckedTailResolved event, not a live risk) or left
// the membership entirely (replaced).

/// Marker value format: "<since_rfc3339>|<uuid1>,<uuid2>".
pub fn parse_risk_marker(v: &str) -> Option<(String, Vec<String>)> {
    let (since, uuids) = v.split_once('|')?;
    let flagged: Vec<String> = uuids
        .split(',')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect();
    if flagged.is_empty() {
        return None;
    }
    Some((since.to_string(), flagged))
}

/// True when every flagged leg is either back in the writer set or gone
/// from the authoritative membership. An unparseable marker reads as
/// resolved (clearable garbage — the events carry the history).
pub fn risk_marker_resolved(
    marker: &str,
    writer_uuids: &[String],
    member_uuids: &[String],
) -> bool {
    match parse_risk_marker(marker) {
        None => true,
        Some((_, flagged)) => flagged.iter().all(|u| {
            writer_uuids.iter().any(|w| w == u) || !member_uuids.iter().any(|m| m == u)
        }),
    }
}

/// One-line operator-facing description of the missing writers.
pub fn describe_missing(missing: &[MissingWriter]) -> String {
    missing
        .iter()
        .map(|m| {
            let a = match &m.availability {
                LegAvailability::ClaimBlocked => "claim-blocked".to_string(),
                LegAvailability::NodeReady => "node Ready".to_string(),
                LegAvailability::NodeNotReady { not_ready_secs } => {
                    format!("node NotReady {}s", not_ready_secs)
                }
                LegAvailability::NodeGone => "node gone".to_string(),
            };
            format!("{} on {} ({})", m.lvol_uuid, m.node_name, a)
        })
        .collect::<Vec<_>>()
        .join(", ")
}

// ── Defer-deadline marker (persisted as a PV annotation by driver.rs) ────
//
// Format: "<deadline_rfc3339>|<uuid1>,<uuid2>" with uuids sorted. The uuid
// list re-arms the deadline ONLY when the missing set strictly SHRINKS —
// partial progress (one of two writers came back) is new evidence and
// earns a fresh bound. Any other change keeps the running deadline: on
// runae drill 3.6e run 3 (F46) the NFS pod ping-ponged between two nodes
// whose leg each read claim-blocked from the other side, the missing set
// alternated {A}↔{B} faster than the bound, and "changed = re-arm" turned
// a 180s defer into a forever-wedge behind a healthy-looking record.

/// A CHANGED missing set earns a fresh defer bound only if it is a strict
/// subset of the previous one (progress). Oscillation and growth keep the
/// running deadline so the gate stays a bound, not a treadmill (F46).
pub fn change_is_progress(prev_uuids: &[String], now_uuids: &[String]) -> bool {
    now_uuids.len() < prev_uuids.len() && now_uuids.iter().all(|u| prev_uuids.contains(u))
}

pub fn encode_defer_marker(deadline_rfc3339: &str, missing_uuids: &[String]) -> String {
    let mut uuids = missing_uuids.to_vec();
    uuids.sort();
    format!("{}|{}", deadline_rfc3339, uuids.join(","))
}

pub fn parse_defer_marker(marker: &str) -> Option<(String, Vec<String>)> {
    let (deadline, uuids) = marker.split_once('|')?;
    if deadline.is_empty() {
        return None;
    }
    let uuids: Vec<String> = uuids
        .split(',')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect();
    Some((deadline.to_string(), uuids))
}

/// Deadline = now + defer_secs, RFC3339.
pub fn deadline_from(now_rfc3339: &str, defer_secs: u64) -> String {
    match chrono::DateTime::parse_from_rfc3339(now_rfc3339) {
        Ok(t) => (t + chrono::Duration::seconds(defer_secs as i64))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        // Unparseable "now" cannot happen with now_rfc3339(); degrade to a
        // marker that reads as already-passed so the gate stays bounded.
        Err(_) => now_rfc3339.to_string(),
    }
}

/// True once `now` reaches the deadline. An unparseable deadline reads as
/// passed — the gate must bound the outage, never extend it on bad data.
pub fn deadline_passed(deadline_rfc3339: &str, now_rfc3339: &str) -> bool {
    match (
        chrono::DateTime::parse_from_rfc3339(deadline_rfc3339),
        chrono::DateTime::parse_from_rfc3339(now_rfc3339),
    ) {
        (Ok(deadline), Ok(now)) => now >= deadline,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> GateConfig {
        GateConfig::default()
    }

    fn missing(availability: LegAvailability) -> MissingWriter {
        MissingWriter {
            lvol_uuid: "uuid-w".to_string(),
            node_name: "aws-1".to_string(),
            availability,
        }
    }

    #[test]
    fn no_missing_writers_proceeds() {
        assert_eq!(evaluate(&[], false, &cfg()), GateDecision::Proceed);
        assert_eq!(evaluate(&[], true, &cfg()), GateDecision::Proceed);
    }

    #[test]
    fn disabled_gate_proceeds() {
        let mut c = cfg();
        c.enabled = false;
        let m = [missing(LegAvailability::ClaimBlocked)];
        assert_eq!(evaluate(&m, false, &c), GateDecision::Proceed);
    }

    #[test]
    fn claim_blocked_defers_the_run3_shape() {
        // Drill 3.6 run 3: fresher leg claim-blocked by the dead node's
        // phantom raid, trailing leg attached — must NOT serve.
        let m = [missing(LegAvailability::ClaimBlocked)];
        assert_eq!(evaluate(&m, false, &cfg()), GateDecision::Defer);
    }

    #[test]
    fn node_ready_defers() {
        let m = [missing(LegAvailability::NodeReady)];
        assert_eq!(evaluate(&m, false, &cfg()), GateDecision::Defer);
    }

    /// F46 (runae 3.6e run 3): the defer bound must survive a ping-ponging
    /// missing set. Only a strict shrink is progress.
    #[test]
    fn defer_rearm_requires_strict_progress() {
        let s = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // The run-3 oscillation: {A} → {B} → {A} — never progress.
        assert!(!change_is_progress(&s(&["a"]), &s(&["b"])));
        assert!(!change_is_progress(&s(&["b"]), &s(&["a"])));
        // One of two writers came back: fresh evidence, fresh bound.
        assert!(change_is_progress(&s(&["a", "b"]), &s(&["a"])));
        // Growth and same-set are not progress.
        assert!(!change_is_progress(&s(&["a"]), &s(&["a", "b"])));
        assert!(!change_is_progress(&s(&["a"]), &s(&["a"])));
        // Swap at equal size is not progress either.
        assert!(!change_is_progress(&s(&["a", "b"]), &s(&["a", "c"])));
    }

    #[test]
    fn fresh_not_ready_defers_but_gone_horizon_serves() {
        let m = [missing(LegAvailability::NodeNotReady { not_ready_secs: 30 })];
        assert_eq!(evaluate(&m, false, &cfg()), GateDecision::Defer);
        let m = [missing(LegAvailability::NodeNotReady { not_ready_secs: 361 })];
        assert_eq!(evaluate(&m, false, &cfg()), GateDecision::ServeWithRisk);
    }

    #[test]
    fn node_gone_serves_immediately_the_24_shape() {
        // Drill 2.4: permanent loss never manufactures an outage — no defer
        // round-trip, serve the survivor on the first tick.
        let m = [missing(LegAvailability::NodeGone)];
        assert_eq!(evaluate(&m, false, &cfg()), GateDecision::ServeWithRisk);
    }

    #[test]
    fn deadline_expiry_falls_through_to_serve() {
        let m = [missing(LegAvailability::ClaimBlocked)];
        assert_eq!(evaluate(&m, true, &cfg()), GateDecision::ServeWithRisk);
    }

    #[test]
    fn mixed_transient_and_permanent_defers_for_the_transient_leg() {
        let m = [
            missing(LegAvailability::NodeGone),
            missing(LegAvailability::ClaimBlocked),
        ];
        assert_eq!(evaluate(&m, false, &cfg()), GateDecision::Defer);
    }

    #[test]
    fn claim_classifier_shapes() {
        assert!(is_claim_blocked(
            "NVMe-oF connection failed: bdev is already claimed by raid"
        ));
        assert!(is_claim_blocked("bdev cannot be opened, error=-1"));
        assert!(is_claim_blocked("Operation not permitted"));
        assert!(is_claim_blocked("Device or resource busy"));
        assert!(!is_claim_blocked("NVMe-oF connection failed: timeout"));
        assert!(!is_claim_blocked("Local lvol not found: no bdev"));
        // The live runaa-3.6c shape: zombie-raid claim manifests as add-ns
        // -32602, no "claim" anywhere in the message.
        assert!(is_claim_blocked(
            "NVMe-oF connection failed: Failed to add namespace 611b to nqn.x: Node agent \
             HTTP call failed: {\"error\":\"SPDK RPC call 'nvmf_subsystem_add_ns' failed: \
             SPDK RPC error: Code=-32602 Msg=Invalid parameters\"}"
        ));
        // -32602 from any OTHER rpc must NOT read as a claim.
        assert!(!is_claim_blocked(
            "SPDK RPC call 'bdev_lvol_create' failed: Code=-32602 Msg=Invalid parameters"
        ));
    }

    #[test]
    fn risk_marker_lifecycle() {
        let w = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let marker = "2026-07-22T03:03:31Z|uuid-fresh";
        // The rc1 amnesia shape: survivor-only writer set, flagged leg
        // still a stale member — must NOT resolve.
        assert!(!risk_marker_resolved(marker, &w(&["uuid-surv"]), &w(&["uuid-surv", "uuid-fresh"])));
        // Flagged leg rejoined the writer set → resolved.
        assert!(risk_marker_resolved(marker, &w(&["uuid-surv", "uuid-fresh"]), &w(&["uuid-surv", "uuid-fresh"])));
        // Flagged leg replaced (gone from membership) → resolved.
        assert!(risk_marker_resolved(marker, &w(&["uuid-surv"]), &w(&["uuid-surv", "uuid-new"])));
        // Garbage marker → clearable.
        assert!(risk_marker_resolved("garbage", &w(&[]), &w(&[])));
        let (since, flagged) = parse_risk_marker("t1|a,b").unwrap();
        assert_eq!(since, "t1");
        assert_eq!(flagged, w(&["a", "b"]));
        assert!(parse_risk_marker("t1|").is_none());
    }

    #[test]
    fn defer_marker_roundtrip() {
        let uuids = vec!["b".to_string(), "a".to_string()];
        let marker = encode_defer_marker("2026-07-21T10:00:00Z", &uuids);
        let (deadline, parsed) = parse_defer_marker(&marker).unwrap();
        assert_eq!(deadline, "2026-07-21T10:00:00Z");
        assert_eq!(parsed, vec!["a".to_string(), "b".to_string()]);
        assert!(parse_defer_marker("garbage-no-separator").is_none());
        assert!(parse_defer_marker("|a,b").is_none());
    }

    #[test]
    fn deadline_math() {
        let deadline = deadline_from("2026-07-21T10:00:00Z", 180);
        assert_eq!(deadline, "2026-07-21T10:03:00Z");
        assert!(!deadline_passed(&deadline, "2026-07-21T10:02:59Z"));
        assert!(deadline_passed(&deadline, "2026-07-21T10:03:00Z"));
        // Corrupt deadline reads as passed — bounded, never an indefinite
        // outage.
        assert!(deadline_passed("not-a-time", "2026-07-21T10:00:00Z"));
    }

    #[test]
    fn direct_serve_predicate_fires_only_where_the_degrade_would() {
        // 2 of 2 attached: the healthy case, no corroboration wanted.
        assert!(!headed_for_direct_serve(2, 2, 0));
        // 1 of 2 attached and nothing to rescue it: THIS is the degrade —
        // min_required = 1, no raid layer, chert.us/degraded-direct.
        assert!(headed_for_direct_serve(2, 1, 0));
        // 1 attached but a record-Stale leg the forced-stale admission can
        // still admit: it reaches 2 bases, so buying a defer here would be a
        // pure availability cost for no safety.
        assert!(!headed_for_direct_serve(2, 1, 1));
        // Single-replica volumes have no peer to wait for and no redundancy
        // to lose — never corroborate, never defer.
        assert!(!headed_for_direct_serve(1, 1, 0));
        assert!(!headed_for_direct_serve(1, 0, 0));
        // Three legs down to one, nothing rescuable: still the degrade.
        assert!(headed_for_direct_serve(3, 1, 0));
        assert!(!headed_for_direct_serve(3, 2, 0));
    }

    #[test]
    fn the_barrier_drops_the_defer_only_while_an_in_sync_leg_attaches() {
        // One in-sync leg attached under the barrier holds every acked
        // write: no defer, even headed for the direct serve.
        assert!(defer_dropped_by_barrier(true, 1));
        assert!(defer_dropped_by_barrier(true, 2));
        // No in-sync leg attached: the forced-stale fallback would serve
        // stale legs alone, so the gate keeps its defer.
        assert!(!defer_dropped_by_barrier(true, 0));
        // Without the barrier F36c is unchanged.
        assert!(!defer_dropped_by_barrier(false, 1));
        assert!(!defer_dropped_by_barrier(false, 0));
    }

    #[test]
    fn corroborated_writer_on_a_ready_node_defers_rather_than_degrading() {
        // The end-to-end shape of the 2026-07-30 fix: a leg whose absence
        // would force the direct serve is corroborated as a writer, and its
        // node being Ready is TRANSIENT — so the gate defers instead of
        // silently serving one leg with no raid layer.
        let cfg = GateConfig::default();
        let missing = vec![MissingWriter {
            lvol_uuid: "uuid-b".into(),
            node_name: "node-b".into(),
            availability: LegAvailability::NodeReady,
        }];
        assert_eq!(evaluate(&missing, false, &cfg), GateDecision::Defer);
        // Bound expired: serve, with the risk surfaced. A transient absence
        // must never become an unbounded outage — that is the F61 livelock
        // class by another road.
        assert_eq!(evaluate(&missing, true, &cfg), GateDecision::ServeWithRisk);
        // Genuinely gone: no wait at all, serve and surface.
        let gone = vec![MissingWriter {
            lvol_uuid: "uuid-b".into(),
            node_name: "node-b".into(),
            availability: LegAvailability::NodeGone,
        }];
        assert_eq!(evaluate(&gone, false, &cfg), GateDecision::ServeWithRisk);
    }
}
