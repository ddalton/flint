//! The raid1 membership barrier, driver side (docs/incremental-replica-rebuild.md §12, "The
//! record shape, as built", 2026-12-05; the SPDK side is series patch 0014).
//!
//! A consumer raid1 created with `membership_barrier` holds every write that missed a lost
//! base until the loss is confirmed (`bdev_raid_confirm_membership`). This module confirms
//! only once the volume's sync record no longer calls the lost leg in sync, and only on the
//! node the volume's VolumeAttachment names, so the leg set of every acknowledged write is
//! in the record the next NodeStage reads. A raid the volume has left fails its held writes
//! instead (`bdev_raid_fail_membership`). There is no timeout of the barrier's own
//! (`barrier_hold_ms: 0`): as an md member stays `blocked` until its metadata handler
//! acknowledges the failure, the writes wait for the record, and the frontend above (the
//! NVMe-oF host's io_timeout and ctrl_loss_tmo; ublk has none) owns the timeout.
//!
//! The node agent runs [`step`] every second on its raids
//! (`NodeAgent::membership_barrier_loop`), and NodeUnstage runs it before the unmount
//! (`SpdkCsiDriver::settle_membership_before_unstage`): a raid deleted with writes still held
//! fails them, which a filesystem sees as EIO on writeback.

use async_trait::async_trait;
use serde_json::{json, Value};

/// `disabled` turns the barrier off (chart `driver.membershipBarrier`); anything else, or
/// unset, leaves it on wherever the local spdk-tgt has it.
pub const ENV: &str = "FLINT_MEMBERSHIP_BARRIER";
pub const CONFIRM: &str = "bdev_raid_confirm_membership";
pub const FAIL: &str = "bdev_raid_fail_membership";

/// Consecutive reads of no attachment before a raid's held writes are failed: one read can
/// fall between a detach and the next attach.
pub const NOWHERE_PASSES: u32 = 2;

pub fn enabled() -> bool {
    std::env::var(ENV).map(|v| v != "disabled").unwrap_or(true)
}

/// Does an `rpc_get_methods` answer (bare, or as the node agent's `{"result": ...}`) list
/// the barrier's confirm? Only an spdk-tgt with series patch 0014 does, and that one also
/// takes `bdev_raid_create`'s barrier parameters.
pub fn methods_have_barrier(resp: &Value) -> bool {
    resp.get("result")
        .unwrap_or(resp)
        .as_array()
        .map(|methods| methods.iter().any(|m| m.as_str() == Some(CONFIRM)))
        .unwrap_or(false)
}

/// `bdev_raid_create` for a consumer raid1: no superblock (see `ensure_raid1_bdev`), and with
/// `barrier`, the membership barrier holding until confirmed.
pub fn raid1_create_payload(name: &str, base_bdevs: &[String], barrier: bool) -> Value {
    let mut params = json!({
        "name": name,
        "raid_level": "1",
        "base_bdevs": base_bdevs,
        "superblock": false,
    });
    if barrier {
        params["membership_barrier"] = json!(true);
        params["barrier_hold_ms"] = json!(0);
    }
    // guarded-construct-lint: allow — only the payload: ensure_raid1_bdev sends it
    // through the node agent's /api/spdk/rpc, where the construction guard runs.
    json!({ "method": "bdev_raid_create", "params": params }) // guarded-construct-lint: allow
}

/// One entry of `membership_barrier.lost`.
#[derive(Debug, Clone, PartialEq)]
pub struct Lost {
    pub slot: usize,
    pub name: Option<String>,
    pub seq: u64,
    pub confirmed: bool,
}

/// A raid's `membership_barrier` report (`bdev_raid_get_bdevs`).
#[derive(Debug, Clone, PartialEq)]
pub struct Barrier {
    /// The losses counted, and confirmed; pending while they differ.
    pub seq: u64,
    pub confirmed_seq: u64,
    pub pending: bool,
    /// Writes held now.
    pub held: u64,
    /// `bdev_raid_fail_membership` is in force: what would be held fails.
    pub failed: bool,
    /// No loss was being noted while the report was read, so `lost` names every loss
    /// `seq` counts. Only a settled report may be confirmed.
    pub settled: bool,
    pub lost: Vec<Lost>,
}

impl Barrier {
    /// The report of one `bdev_raid_get_bdevs` entry; None for a raid without the barrier.
    pub fn of_raid(raid: &Value) -> Option<Barrier> {
        let m = raid.get("membership_barrier")?;
        let num = |k: &str| m.get(k).and_then(|v| v.as_u64()).unwrap_or(0);
        let flag = |k: &str| m.get(k).and_then(|v| v.as_bool());
        let lost = m
            .get("lost")
            .and_then(|l| l.as_array())
            .map(|entries| {
                entries
                    .iter()
                    .map(|e| Lost {
                        slot: e.get("slot").and_then(|s| s.as_u64()).unwrap_or(0) as usize,
                        name: e.get("name").and_then(|n| n.as_str()).map(String::from),
                        seq: e.get("seq").and_then(|s| s.as_u64()).unwrap_or(0),
                        confirmed: e.get("confirmed").and_then(|c| c.as_bool()).unwrap_or(false),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let seq = num("seq");
        let confirmed_seq = num("confirmed_seq");
        Some(Barrier {
            seq,
            confirmed_seq,
            pending: flag("pending").unwrap_or(seq != confirmed_seq),
            held: num("held"),
            failed: flag("failed").unwrap_or(false),
            // A report without `settled` cannot vouch for its lost list: never confirm on it.
            settled: flag("settled").unwrap_or(false),
            lost,
        })
    }

    /// The slots whose loss is not confirmed yet.
    pub fn unconfirmed_slots(&self) -> Vec<usize> {
        self.lost.iter().filter(|l| !l.confirmed).map(|l| l.slot).collect()
    }
}

/// `raid` (a `bdev_raid_get_bdevs` entry) as membership checks must read it: a base whose
/// loss is not confirmed yet is not a member, though its removal, waiting on the very writes
/// the barrier holds, still shows it configured. `base_bdevs_list` is in slot order. A raid
/// without the barrier is returned as it is.
pub fn healthy_view(raid: &Value) -> Value {
    let mut view = raid.clone();
    let Some(barrier) = Barrier::of_raid(raid) else { return view };
    if let Some(bases) = view.get_mut("base_bdevs_list").and_then(|b| b.as_array_mut()) {
        for slot in barrier.unconfirmed_slots() {
            if let Some(base) = bases.get_mut(slot) {
                base["is_configured"] = json!(false);
            }
        }
    }
    view
}

/// Does the raid hold writes for a loss not yet recorded?
pub fn holds_writes(raid: &Value) -> bool {
    Barrier::of_raid(raid).is_some_and(|b| b.pending)
}

/// Where the volume's VolumeAttachment says it is served.
#[derive(Debug, Clone, PartialEq)]
pub enum Attachment {
    Here,
    Elsewhere(String),
    Nowhere,
}

/// The attachment of `pv` from VolumeAttachment (source PV, node, attached) triples: here
/// when an attached one names `node`, whatever others say.
pub fn attachment_among<'a>(
    vas: impl IntoIterator<Item = (Option<&'a str>, &'a str, bool)>,
    pv: &str,
    node: &str,
) -> Attachment {
    let mut elsewhere = None;
    for (source, on, attached) in vas {
        if source != Some(pv) || !attached {
            continue;
        }
        if on == node {
            return Attachment::Here;
        }
        elsewhere.get_or_insert_with(|| on.to_string());
    }
    elsewhere.map(Attachment::Elsewhere).unwrap_or(Attachment::Nowhere)
}

/// The VolumeAttachment of `pv` as this node sees it. Err: the lookup failed, and nothing may
/// be concluded from it (the writes stay held).
pub async fn attachment_of(client: &kube::Client, pv: &str, node: &str) -> Result<Attachment, String> {
    use k8s_openapi::api::storage::v1::VolumeAttachment;
    use kube::api::{Api, ListParams};
    let vas: Api<VolumeAttachment> = Api::all(client.clone());
    let list = vas
        .list(&ListParams::default())
        .await
        .map_err(|e| format!("VolumeAttachment list failed: {e}"))?;
    Ok(attachment_among(
        list.items.iter().map(|va| {
            (
                va.spec.source.persistent_volume_name.as_deref(),
                va.spec.node_name.as_str(),
                va.status.as_ref().map(|s| s.attached).unwrap_or(false),
            )
        }),
        pv,
        node,
    ))
}

/// What to do for a raid this pass.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// Nothing now; the reason is for the log.
    Wait(&'static str),
    /// Record the raid's losses in the volume's sync record, then confirm `seq`.
    Record { seq: u64 },
    /// The volume has left this consumer: fail the held writes.
    Fail(String),
}

/// The decision for a raid with the barrier, given its volume's attachment and how many
/// passes in a row have read none. A failed raid the volume comes back to is recorded and
/// confirmed like any other, which ends the failing.
pub fn decide(b: &Barrier, attachment: &Attachment, nowhere_passes: u32) -> Action {
    if !b.pending && !b.failed {
        return Action::Wait("nothing pending");
    }
    if !b.settled {
        return Action::Wait("a loss is being noted");
    }
    match attachment {
        Attachment::Here => Action::Record { seq: b.seq },
        _ if b.failed => Action::Wait("failing already"),
        Attachment::Elsewhere(node) => Action::Fail(format!("the volume is attached to {node}")),
        Attachment::Nowhere if nowhere_passes + 1 >= NOWHERE_PASSES => {
            Action::Fail("the volume is attached nowhere".to_string())
        }
        Attachment::Nowhere => Action::Wait("attached nowhere on this read"),
    }
}

/// SPDK on this node: the node agent's own socket client, or the driver's call through the
/// node agent at unstage.
#[async_trait]
pub trait Spdk: Sync {
    async fn call(&self, method: &str, params: Value) -> Result<Value, String>;
}

/// What one [`step`] did for a raid.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// No barrier, or nothing pending.
    Idle,
    /// Held, nothing done this pass.
    Waiting(String),
    /// The losses are recorded and the held writes released through `seq`.
    Confirmed { seq: u64, newly_stale: Vec<String> },
    /// The held writes were failed.
    Failed(String),
    /// A record write or an RPC failed, or the raid and the record disagree: retry.
    Error(String),
}

/// The step's result, and the attachment it read (the caller counts passes of none).
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome {
    pub step: Step,
    pub attachment: Option<Attachment>,
}

impl Outcome {
    fn of(step: Step) -> Self {
        Outcome { step, attachment: None }
    }
}

/// Whether NodeUnstage may go on after a [`step`] for a raid whose barrier
/// read `b`. A raid failed earlier, for a consumer the volume has left, has
/// nothing to wait for: its held writes failed, and every later write that
/// would be held fails too. Its step waits ("failing already") because the
/// node agent's loop must not fail it again each tick, but an unstage that
/// waited on it would wait for ever (the kind drill, 2026-12-05).
pub fn unstage_may_proceed(b: &Barrier, step: &Step) -> bool {
    match step {
        Step::Idle | Step::Failed(_) => true,
        Step::Waiting(_) => b.failed,
        Step::Confirmed { .. } | Step::Error(_) => false,
    }
}

fn pv_gone(e: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
    matches!(e.downcast_ref::<kube::Error>(), Some(kube::Error::Api(ae)) if ae.code == 404)
}

/// One pass of the barrier for `raid` (a `bdev_raid_get_bdevs` entry) on `node`.
pub async fn step(
    spdk: &dyn Spdk,
    client: &kube::Client,
    node: &str,
    raid: &Value,
    nowhere_passes: u32,
) -> Outcome {
    use crate::replica_sync;

    let Some(barrier) = Barrier::of_raid(raid) else {
        return Outcome::of(Step::Idle);
    };
    if !barrier.pending && !barrier.failed {
        return Outcome::of(Step::Idle);
    }
    let name = raid.get("name").and_then(|n| n.as_str()).unwrap_or_default();
    let uuid = raid.get("uuid").and_then(|u| u.as_str()).unwrap_or_default();
    let Some(handle) = crate::identity::parse_raid_name(name) else {
        return Outcome::of(Step::Waiting(format!("{name} is not a volume's raid")));
    };
    if !barrier.settled {
        return Outcome::of(Step::Waiting("a loss is being noted".to_string()));
    }

    let pv = crate::identity::pv_name_of_handle(handle);
    let attachment = match attachment_of(client, &pv, node).await {
        Ok(a) => a,
        Err(e) => return Outcome::of(Step::Waiting(e)),
    };
    let target = json!({ "name": name, "uuid": uuid });
    let step = match decide(&barrier, &attachment, nowhere_passes) {
        Action::Wait(why) => Step::Waiting(why.to_string()),
        Action::Fail(why) => match spdk.call(FAIL, target).await {
            Ok(_) => Step::Failed(why),
            Err(e) => Step::Error(format!("{FAIL}: {e}")),
        },
        Action::Record { seq } => {
            let lost_slots = barrier.unconfirmed_slots();
            let why = format!("lost from the serving raid on {node} (membership barrier seq {seq})");
            let now = replica_sync::now_rfc3339();
            let mut newly_stale = Vec::new();
            let mut disagreement = None;
            let written = replica_sync::update_sync_record(client, handle, |record| {
                // The closure may run more than once on write conflicts.
                newly_stale.clear();
                disagreement = None;
                match replica_sync::replicas_unbacked_by_healthy_bases(raid, handle, record, &lost_slots) {
                    Ok(stale) => {
                        for uuid in stale {
                            if record.mark_stale(&uuid, &why, &now) {
                                newly_stale.push(uuid);
                            }
                        }
                    }
                    Err(e) => disagreement = Some(e),
                }
            })
            .await;
            match written {
                Ok(Some(_)) => match disagreement {
                    Some(e) => Step::Error(e),
                    None => {
                        let mut params = target;
                        params["seq"] = json!(seq);
                        match spdk.call(CONFIRM, params).await {
                            Ok(_) => Step::Confirmed { seq, newly_stale },
                            Err(e) => Step::Error(format!("{CONFIRM}: {e}")),
                        }
                    }
                },
                Ok(None) => Step::Error(format!("no sync record applies to {handle}")),
                Err(e) if pv_gone(e.as_ref()) => match spdk.call(FAIL, target).await {
                    Ok(_) => Step::Failed(format!("the PV of {handle} is gone")),
                    Err(e) => Step::Error(format!("{FAIL}: {e}")),
                },
                Err(e) => Step::Error(format!("sync record write: {e}")),
            }
        }
    };
    Outcome { step, attachment: Some(attachment) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(seq: u64, confirmed: u64, settled: bool, failed: bool, lost: Value) -> Value {
        json!({"name": "raid_pvc-1", "uuid": "r-1", "state": "online",
               "membership_barrier": {"hold_ms": 0, "seq": seq, "confirmed_seq": confirmed,
                   "pending": seq != confirmed, "held": 1, "expired": 0, "lost": lost,
                   "failed": failed, "settled": settled}})
    }

    #[test]
    fn the_report_parses() {
        let raid = report(2, 1, true, false, json!([
            {"slot": 1, "name": "nvme_x_1n1", "uuid": "u-b", "seq": 1, "confirmed": true},
            {"slot": 2, "name": null, "uuid": "u-c", "seq": 2, "confirmed": false}]));
        let b = Barrier::of_raid(&raid).unwrap();
        assert_eq!((b.seq, b.confirmed_seq, b.pending, b.held), (2, 1, true, 1));
        assert!(b.settled && !b.failed);
        assert_eq!(b.lost[0].name.as_deref(), Some("nvme_x_1n1"));
        assert_eq!(b.lost[1].name, None);
        assert_eq!(b.unconfirmed_slots(), vec![2]);
        assert_eq!(Barrier::of_raid(&json!({"name": "raid_pvc-1"})), None);
    }

    #[test]
    fn a_report_without_settled_never_confirms() {
        // An spdk-tgt from before the settled snapshot: its lost list may miss a loss.
        let mut raid = report(1, 0, true, false, json!([]));
        raid["membership_barrier"].as_object_mut().unwrap().remove("settled");
        let b = Barrier::of_raid(&raid).unwrap();
        assert!(!b.settled);
        assert_eq!(decide(&b, &Attachment::Here, 0), Action::Wait("a loss is being noted"));
    }

    #[test]
    fn the_decision_table() {
        let b = |seq, confirmed, settled, failed| {
            Barrier::of_raid(&report(seq, confirmed, settled, failed, json!([]))).unwrap()
        };
        let here = Attachment::Here;
        let away = Attachment::Elsewhere("node-b".into());
        let none = Attachment::Nowhere;
        // nothing pending: nothing to do, wherever the volume is
        assert_eq!(decide(&b(1, 1, true, false), &away, 0), Action::Wait("nothing pending"));
        // pending but not settled: wait for the note to finish
        assert_eq!(decide(&b(1, 0, false, false), &here, 0), Action::Wait("a loss is being noted"));
        // the consumer records, then confirms the seq it read
        assert_eq!(decide(&b(3, 1, true, false), &here, 0), Action::Record { seq: 3 });
        // the volume left: fail at once
        assert_eq!(
            decide(&b(1, 0, true, false), &away, 0),
            Action::Fail("the volume is attached to node-b".into())
        );
        // attached nowhere: on the second read in a row
        assert_eq!(decide(&b(1, 0, true, false), &none, 0), Action::Wait("attached nowhere on this read"));
        assert_eq!(
            decide(&b(1, 0, true, false), &none, 1),
            Action::Fail("the volume is attached nowhere".into())
        );
        // failing already: nothing more away from the volume...
        assert_eq!(decide(&b(2, 0, true, true), &away, 0), Action::Wait("failing already"));
        // ...and a volume that came back records and confirms, which ends the failing
        assert_eq!(decide(&b(1, 1, true, true), &here, 0), Action::Record { seq: 1 });
    }

    #[test]
    fn an_unstage_waits_only_for_a_loss_it_can_still_record() {
        let b = |failed| Barrier::of_raid(&report(2, 0, true, failed, json!([]))).unwrap();
        let waiting = Step::Waiting("failing already".into());
        // The zombie's node comes back: its raid was failed, and the unstage
        // goes on instead of waiting for a record nobody will write.
        assert!(unstage_may_proceed(&b(true), &waiting));
        assert!(unstage_may_proceed(&b(false), &Step::Failed("the volume is attached to node-b".into())));
        assert!(unstage_may_proceed(&b(false), &Step::Idle));
        // A loss still to be recorded, or a record write that failed, holds it.
        assert!(!unstage_may_proceed(&b(false), &Step::Waiting("attached nowhere on this read".into())));
        assert!(!unstage_may_proceed(&b(false), &Step::Error("record write refused".into())));
        assert!(!unstage_may_proceed(&b(true), &Step::Error("record write refused".into())));
    }

    #[test]
    fn the_attachment_is_here_when_an_attached_one_names_this_node() {
        let pv = "pvc-1";
        assert_eq!(attachment_among([(Some(pv), "node-a", true)], pv, "node-a"), Attachment::Here);
        assert_eq!(
            attachment_among([(Some(pv), "node-b", true), (Some(pv), "node-a", true)], pv, "node-a"),
            Attachment::Here
        );
        assert_eq!(
            attachment_among([(Some(pv), "node-b", true), (Some("pvc-2"), "node-a", true)], pv, "node-a"),
            Attachment::Elsewhere("node-b".into())
        );
        assert_eq!(attachment_among([(Some(pv), "node-a", false)], pv, "node-a"), Attachment::Nowhere);
        assert_eq!(attachment_among([], pv, "node-a"), Attachment::Nowhere);
    }

    #[test]
    fn the_healthy_view_drops_unconfirmed_slots_only() {
        let mut raid = report(2, 1, true, false, json!([
            {"slot": 0, "name": "u-a", "uuid": "u-a", "seq": 1, "confirmed": true},
            {"slot": 2, "name": "u-c", "uuid": "u-c", "seq": 2, "confirmed": false}]));
        raid["base_bdevs_list"] = json!([
            {"name": "u-a", "is_configured": true}, {"name": "u-b", "is_configured": true},
            {"name": "u-c", "is_configured": true}]);
        let view = healthy_view(&raid);
        let configured: Vec<bool> = view["base_bdevs_list"]
            .as_array().unwrap().iter().map(|b| b["is_configured"].as_bool().unwrap()).collect();
        assert_eq!(configured, vec![true, true, false]);
        assert!(holds_writes(&raid));
        let plain = json!({"name": "raid_pvc-1", "base_bdevs_list": [{"name": "u-a", "is_configured": true}]});
        assert_eq!(healthy_view(&plain), plain);
        assert!(!holds_writes(&plain));
    }

    #[test]
    fn the_create_payload_and_the_probe() {
        let bases = vec!["u-a".to_string(), "nvme_x_1n1".to_string()];
        let plain = raid1_create_payload("raid_pvc-1", &bases, false);
        assert_eq!(plain["method"], "bdev_raid_create");
        assert_eq!(plain["params"]["superblock"], false);
        assert!(plain["params"].get("membership_barrier").is_none());
        let held = raid1_create_payload("raid_pvc-1", &bases, true);
        assert_eq!(held["params"]["membership_barrier"], true);
        assert_eq!(held["params"]["barrier_hold_ms"], 0);
        assert_eq!(held["params"]["base_bdevs"], json!(bases));

        assert!(methods_have_barrier(&json!({"result": ["bdev_raid_create", CONFIRM]})));
        assert!(methods_have_barrier(&json!(["bdev_raid_create", CONFIRM])));
        assert!(!methods_have_barrier(&json!({"result": ["bdev_raid_create"]})));
        assert!(!methods_have_barrier(&json!({"error": "boom"})));
    }
}
