# Rolling the consumer's node: the F62 refusal, lifted

Status: **MODELLED 2026-12-12** (`formal/FlintReplication.tla`, roll-local
tranche; gate 303 → 313 runs). **CODED 2026-12-13, both settings off by
default. DRILLED on EC2 2026-12-14** (Drills, below). The design and the model's verdict were
written before the code; the "Code" section says what was built and what the
code needed that the model could not show.

## What this changes

Today the maintenance roller refuses a node whose `spdk-tgt` holds a
consumer's raid (`RollRefusal`, cause `LocalConsumer`, F62). An upgrade
therefore stops with those nodes on the old revision until an operator moves
each consumer (drill 3.14: about 95 s of write stall per consumer moved).

The proposal: the roller rolls those nodes itself. Each consumer on such a
node sees one pause while its node's pod restarts. Nothing is refused for
this cause and no operator step is needed.

## Why the refusal was right in July and can go now

The refusal and the fix that lets a restarted agent find its missing raid
landed in the same commit (3b93d6b6, 2026-07-29). The choice was deliberate:
the model showed that a repair turns a permanent outage into a transient one,
and only a refusal keeps the volume up. So unplanned restarts got the repair
and planned rolls got "never take a consumer's volume down".

What has changed is the evidence about the transient. Since 2026-10-22 every
csi-driver release is gated on restart drills on EC2, and one of them (2.11)
deletes the raid host's pod together with every other node's. In the 1.67.0
gate it passed in both runs with no acked commit lost. Same-node kernel
controllers hold I/O across the restart (`fast_io_fail` off, `ctrl_loss_tmo`
300 s), so the application sees a pause and no error.

What has not changed is how long the pause is. In the 1.67.0 gate (rc2):

| Time (UTC) | Raid host's agent, drill 2.11 |
|---|---|
| 00:48:04.8 | starts |
| 00:49:13.8 | first detector pass: "Raid bdev vanished ... in-place repair pending confirmation" |
| 00:50:14.5 | second pass: repair done, in under a second |

About 120 of the 130 s is the detector waiting for two 60 s confirmations
(`FLINT_DATA_PATH_DETECT_SECS`, `FLINT_DATA_PATH_REPAIR_STRIKES`). The drill's
only time limit is 300 s, so 138 s of commit pause passes. An upgrade adds an
image pull and up to one roller tick. That is too close to the 300 s at which
the kernel fails the I/O, so the repair's trigger has to change with the
roller.

## The design

1. **Order.** The planner sorts nodes that host a composition last. It does
   not hold such a node at the pod delete: the roller finishes one node
   before it starts the next, so a consumer node taken early and held would
   stop the campaign. No model property depends on the order (the runs stay
   green without it). Its reason is operational: a release that cannot start
   shows itself on a drained node with no consumer on it, and the barrier
   stops the campaign there, before any consumer has paused.
2. **Barrier at the delete.** A consumer node's drain is a no-op, so the pod
   delete is the step that takes every leg out of service. `plan_roll`
   already reads `fully_redundant` directly above `DeletePod` on the unmarked
   path. Full redundancy, the node's own leg included: a consumer's pause
   begins only with every copy in sync.
3. **The abandon arm stays as it is.** A node drained while remotely
   consumed, onto which the consumer then moves, has its marks cleared (the
   F63 arm). Its leg is readmitted and the node is rolled last like any other
   consumer node.
4. **The repair fires at boot, and only as a complete assembly.** For a
   volume that is attached here and staged here (`is_staged_here`), the agent
   attempts the in-place repair as soon as its target answers, without the
   two strikes:
   - it still calls `create_raid_from_replicas`, NodeStage's own assembly;
   - it still refuses unless `is_staged_here`;
   - it assembles only if every leg the record calls in sync attaches. If
     one does not, it creates nothing, records nothing, and tries again a few
     seconds later;
   - the two-strike path is left exactly as it is. It is the fallback, so the
     worst case is today's behaviour.

   The third point is the one that keeps this from being a regression. Under
   the membership barrier the assembly does not wait for a missing leg: it
   composes without it and records it stale. Two minutes after boot that is
   rarely exercised, because the other nodes are back. Seconds after boot it
   would be, in any restart that takes several nodes down together (drill
   2.11).
5. **Pre-pull.** The roller deletes a consumer node's pod only after the new
   images are on that node.
6. **Still refused.** A node with live pNFS block initiators
   (`BlockInitiators`).

The strikes stay for the unplanned path's first observation of a volume that
is attached but not yet staged, which is the race they exist for.

## What the model says

Every run was returned by TLC and by tla-mc 0.4.2 (compiled). On each run
that explores its whole space the two report the same distinct-state count.

| Run | World | Verdict |
|---|---|---|
| `RollLocal` | 2 legs, no failure, immobile consumer | holds (91 states): every invariant, the pause ends, the campaign converges with every node rolled |
| `RollLocalMobile` | consumer may move at any point, attacher lags | holds (139,243) |
| `RollLocalEager` | repair fires before its node's own leg answers | holds (91): the assembly defers |
| `RollLocalCrash` | mobile consumer, one real failure anywhere | holds (6,543,126), safety only |
| `RollLocalUnguarded` | the post-F61 roller, none of the guards | must fail, fails: outage with no excuse |
| `RollLocalNoBarrier` | no barrier, mobile consumer | must fail, fails: the pause begins with one copy already stale |
| `RollLocalNoBelt` | repair without `is_staged_here` | must fail, fails: composition re-created on the node the consumer left |
| `RollLocalEagerShortcut` | eager repair that composes from whatever answers | must fail, fails: composition without the local copy |
| `RollLocalShortcut` | the same shortcut, one failure | must fail, fails: a stale leg served silently |
| `RollLocalNoRepair` | the repair has no obligation to run | must fail, fails: composition absent forever |

`Inv_PlannedRollNeverCausesOutage` is false under this design and no run
carries it. It is replaced by:

- `Inv_PlannedOutageOnlyLocalPause`: with no failure and no relocation in
  flight, the volume is down only while the composition is absent on the
  consumer's own node and that node is being rolled or has been;
- `Inv_LocalPauseAtFullRedundancy`: the pause begins with every copy in
  sync;
- `Inv_LocalRollRebuildsFull`: the repair rebuilds every leg;
- `Inv_PlannedRollBoundedImpactLocal`: outside the pause, at most one leg is
  out of service;
- `RaidEventuallyReassembled`: the pause ends;
- `RollLocalCampaignConverges`: every node rolled, full redundancy, for good.

## What the model changed in the design

Four things, each found by a run.

1. **The barrier at the delete needs the abandon arm.** The first draft
   demanded full redundancy at the delete and nothing else. Both checkers
   returned a campaign that stops: the roller drains a node, the consumer is
   rescheduled onto it before its pod is deleted, and its own leg is stale by
   the roller's hand and suppressed, so full redundancy never returns. Item 3
   above is the answer, and it is code that already exists.
2. **The repair must stay on NodeStage's assembly.** The model's repair
   composed from whatever answered and recorded nothing. With no failure that
   cannot be told from the real thing. With one it serves stale data
   silently: a leg that drops off during the pause is left out, stays recorded
   in sync at the current generation, misses the next write, and is assembled
   as current by the next NodeStage. The code is on the right side
   (`repair_data_path` calls `create_raid_from_replicas`). The mutation exists
   so that a fast path can never be written the other way.
3. **Under a gate that defers, an eager repair is harmless. The shipped gate
   does not defer here.** A run written to show that an eager repair comes
   back without the local copy held instead: the model's assembly will not
   proceed without a recorded writer that is neither answering nor known
   dead. That is the gate as it was before the membership barrier. With the
   barrier (1.65.0 on), an assembly that attaches one in-sync leg goes ahead
   without the missing one and records it stale. So this run licenses nothing
   in the code, and design item 4's "complete assembly or nothing" is what
   stands in for it. The code already waits up to 60 s for the node's own
   lvstore before it judges a local leg; nothing waits for a remote one.
4. **`is_staged_here` is load-bearing on this path.** Without it, a lagging
   VolumeAttachment makes the repair re-create the composition on a node the
   consumer has left.

Two more were about the model and not the design. Its `processed` set is a
latch where `plan_roll` recomputes every tick, which wedged a case the code
handles. And the repair carried no fairness, so no earlier run could say the
shipped repair recovers anything.

## What the model cannot say

- **How long the pause lasts.** The model has no clock. This is the property
  the design stands on, and it is a drill oracle.
- **The membership barrier.** This module's assembly defers for a missing
  recorded writer. The shipped one, under the barrier, composes without it
  and records it stale. That arm's safety is a result of the catch-up model
  (`docs/incremental-replica-rebuild.md` §5), not of these runs. What these
  runs establish holds either way: the repair must go through the assembly,
  must check `is_staged_here`, and the roller must keep the abandon arm.
- **A leg that fails during the pause.** With the barrier it does not
  stretch the pause; it costs a copy until catch-up heals it. The local
  lvstore is waited for, up to 60 s. Both need a drill to confirm.
- **Several consumers on one node.** The model has one volume. The pause is
  per node, so they pause together; the repair must not serialize them.
- **Mixed versions.** The new raid host reassembles against replica nodes
  that rolled earlier in the same campaign, which is why it goes last.
- **ublk.** The in-place repair already recovers a quiesced ublk device
  (`UBLK_F_USER_RECOVERY`). A planned roll of a node with ublk consumers has
  not been drilled.
- **pNFS block.** Out of scope; refused as today.

## Code

Two settings, both off by default, each rendered into the chart only when on
(so a chart that leaves them off renders exactly as before).

**`maintenance.drainRoll.rollConsumerNodes`** (`FLINT_MAINT_ROLL_CONSUMER_NODES`
on the controller), `maint_roll.rs`:

- `plan_roll` queues consumer nodes last where it filtered them out. The
  barrier and `local_last_serving` stand in front of the delete as before.
- **Several volumes on one node, which the model cannot express.** A node can
  host one volume's consumer and another volume's leg. That leg is drained
  like any other, and the node is then marked. The F63 arm, applied
  unchanged, would abandon it (it hosts a consumer), the next tick would
  drain it again, and the campaign would never leave the node. So a marked
  consumer node is split by what is consumed on it
  (`RollView::local_consumers_redundant`): if every volume consumed there is
  fully redundant, the mark is for some other volume and the pod is deleted;
  if one is not, it is F63 proper and the node is abandoned.
- **A simulation, because a planner that reads the world every tick can go
  round in circles without any one step being wrong.** The tests drive the
  real view derivation (`build_view`, lifted out of the tick) and the real
  `plan_roll` over two volumes on three nodes: every placement, every
  interleaving of roller ticks with the world's own moves, a consumer
  rescheduled at any point, twice over. From every state reached the campaign must
  finish, with no state seen twice and no step that changes nothing, and
  every pod delete is checked against the fence and against full redundancy
  of what is consumed on the node. Three controls show it can fail: without
  the split it reports the loop; with the planner's redundancy inputs
  blinded it reports the unsafe delete; with the setting misreported it
  reports a consumer node rolled.
- **A stop for what that did not think of.** A node drained and then
  abandoned three times in one campaign is no longer drained, and is
  reported (`AbandonedRepeatedly`). Counted in memory per DaemonSet
  revision, and only under this setting.
- The refusal's text no longer says nothing rebuilds the raid.

**`maintenance.bootRepair.enabled`** (`FLINT_DATA_PATH_BOOT_REPAIR` on the
node agent), `node_agent.rs` and `driver.rs`:

- `create_raid_from_replicas_mode` with `AssemblyMode::CompleteOnly`: it
  returns before anything is created or written unless every replica is
  recorded in sync and every one attaches. It does not wait for the local
  lvstore; it looks once and declines. `create_raid_from_replicas` is the
  other mode and is unchanged; NodeStage, the detector's repair and the two
  10 s export detectors all still use it.
- `run_boot_repair`: from the moment the detector's clock starts, every five
  seconds, each volume attached here with no raid is tried through
  `repair_data_path` in that mode. It stops ten seconds before the
  detector's repair is due, or as soon as nothing owed is missing.
- This is the nvmeof backend's gap. On ublk the startup rehydrate seeds the
  consumer chain and that backend's detector already repairs within
  seconds, in the ordinary mode.

Not built: the pre-pull. Whether the image pull matters was for the drill to
say. On EC2 (2026-12-14) it did not: the new pod's agent was up 4 to 7 s after
the old pod stopped serving, 34 to 37 s after the delete, the rest being the old
pod's termination grace. A slower registry could change that.

## Drills

- `drill-upgrade.sh` (gate stage 0): expect no refusal and no operator step;
  fail if any consumer node's commit pause exceeds a bound well under 300 s.
- 2.11 gets the same bound once the boot trigger exists.
- New: a remote leg made unreachable during the consumer node's restart.
- New: two consumers on the rolled node.

Results, EC2 2026-12-14 (3 x i4i.2xlarge; a three-replica postgres under a
ledger load; every run upgraded from the published 1.67.0; the numbers are on
PR #132):

- Drill U converge, three runs (one of them the gate's stage 0): no refusal; the
  consumer's node rolled last, each node once; the consumer never moved or
  restarted; every copy in sync at the delete and after it. The boot repair
  rebuilt the raid 35 to 38 s after the delete, and the commit pause was 9, 7
  and 7 s. Drill U now bounds the pause at 60 s (#130).
- The same with `bootRepair.enabled=false` (the control): the detector repaired
  the raid at +156 s, a 127 s pause, and the drill failed on the pause.
- The restart gate with both settings on: every drill passed but stage 0, which
  failed a sampling race in the drill's own barrier check (fixed in #130). 2.11
  stalled 18 s (138 s in the 1.67.0 gate).
- Not drilled yet: the two new drills above, more than one volume on the rolled
  node, one- and two-replica volumes there, and an RWX consumer during the roll.
