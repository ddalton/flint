#!/usr/bin/env bash
# TLC gate for the formal models (formal/FlintReplication.tla — the
# replica-lifecycle / writer-set machine; formal/FlintSnapshots.tla — the
# epoch-chain / delta-copy protocol at block-content level).
#
# Three hundred and thirteen runs, ALL required.
#
# (Counted as invocations — `grep -c '^strict_run \|^mutation_run \|^liveness_mutation_run '`
# with the trailing spaces, so the three function DEFINITIONS don't inflate
# the count; that miscount is how this header once briefly read wrong.
#
# The tally is PER MODULE, not per tranche, because the per-tranche
# version drifted silently: it summed to 114 while the file held 116, and
# nothing could notice — a tranche breakdown has no command that
# regenerates it.  This one does:
#
#   awk '/^(strict_run|mutation_run|liveness_mutation_run)[ ]/ {print $2}' \
#     scripts/check-tla.sh | sort | uniq -c | sort -rn
#
#  107 FlintReplication    33 FlintComposition    31 ForgeSync
#   15 FlintExtents        15 FlintClientIdentity  12 FlintCsiMount
#   12 FlintCatchup        11 FlintExtentsProbe    11 FlintDelegRecall
#    9 FlintLocalLeg        8 FlintTierEpoch        7 FlintTruncate
#    7 FlintTierSession     7 FlintTierMarker       7 FlintShareDisk
#    6 FlintClaims          5 FlintAdmission        4 FlintSnapshots
#    3 ForgeMergeChain      3 FlintA2Probe)
#
# FlintTruncate.tla — the pNFS truncate gate; the tranche is documented at the
# bottom of this file, next to its runs.
#
# FlintExtents.tla — the block-layout extent allocator (tranche 1: grant/
# fence/reuse core, modelling code that DOES NOT EXIST YET — the module
# comes before the allocator, deliberately); documented at the bottom of
# this file, next to its runs.
#
# FlintComposition.tla — the block-tier serving-composition machine
# (replication failover: serving-target record + epoch, model-before-code
# like FlintExtents was); documented at the bottom of this file, next to
# its runs.
#
# FlintTierEpoch.tla — the flint-lite S3-tier volume epoch (A8 fencing:
# claim/sweep/heartbeat/publish over the bucket's CAS cell; model AFTER
# code AFTER the chaos drills); documented at the bottom of this file,
# next to its runs.
#
# ForgeSync.tla — flint forge's push path (hook -> batch -> pack upload ->
# ONE snapshot CAS -> ref update -> ack) beside the lease's progress-gated
# renewer, a challenger, and a successor's claim/rotation/sweep/restore;
# model AFTER code AFTER the runbw/runbx scale drills. Its first two
# strict runs each found a code gap in the takeover rotation (fixed the
# same day, with tests); documented at the bottom of this file, next to
# its runs.
#
# FlintTierMarker.tla — the flint-lite eviction-marker visibility
# protocol (evict/hydrate/read/crash over one file; chaos bugs 3+4 as
# mutations); documented at the bottom of this file, next to its runs.
#
# FlintClientIdentity.tla — the NFSv4.1 client-record lifecycle keyed on a
# co_ownerid that is NOT unique, plus (ModelLease) the 90s lease and its
# two-phase sweep; model AFTER code AFTER the many-clusters drill, which
# found three defects in this one machine by hand in an afternoon.
# Documented at the bottom of this file, next to its runs.
#
# FlintDelegRecall.tla — NFSv4.1 READ-delegation grant/recall/revoke (the
# GATING step 0 of docs/plans/nfs-delegations-design.md — model BEFORE
# code, the FlintExtents/FlintTierSession posture; the design's four
# fatal verification holes are its mutations); documented at the bottom
# of this file, next to its runs.
#
# FlintCsiMount.tla — the s3.csi.chert.us CSI node driver's volume lifecycle
# across CLUSTERS SHARING ONE BUCKET PREFIX, with the mount test modelled
# as an UNRELIABLE SENSOR rather than as ground truth; model AFTER code
# AFTER the kind drills, which found a data loss no state-machine model
# could have caught because the state machine was right and a predicate
# was wrong.  Documented at the bottom of this file, next to its runs.
#
# FlintTierSession.tla — the multi-volume hub's TWO-LEVEL LEASE (one
# session cell per hub, volume cells naming {hub, session generation};
# model BEFORE code — step 0 of docs/plans/multi-volume-hub-design.md,
# the FlintExtents posture); documented at the bottom of this file,
# next to its runs.
#
# FlintReplication:
#   1. FlintReplication.cfg       strict 3-leg breadth — every invariant and
#      the post-storm liveness must HOLD.
#   2. FlintReplicationDeep.cfg   strict 2-leg deep budget (torn writes,
#      hot-rejoin divergence, Scrub demotion all reachable) — must HOLD.
#   3. FlintReplicationF36c.cfg   GateStrict=FALSE  — TLC must FIND an
#      Inv_NoSilentLoss violation (the 6-write-tail loss).
#   4. FlintReplicationRejoin.cfg RejoinGuard=FALSE — TLC must FIND an
#      Inv_NoDivergentServing violation (dead-lineage phantom served).
#   5. FlintReplicationF48.cfg    FenceZombie=FALSE — TLC must FIND a
#      zombie-head violation (silent loss or split-brain divergence).
#   5b. FlintReplicationF43.cfg   ClaimArb=FALSE — TLC must FIND the
#      admission-starvation lasso (the F43 parked standby).
#   5c. FlintReplicationResurrect.cfg EvidenceStrict=FALSE — TLC must FIND
#      an Inv_NoFalseRisk violation (hollow surfaced risk).
#   5d. FlintReplicationP4.cfg    SpecNoP4 — TLC must FIND the unbounded
#      write-stall lasso (pre-P4 detection).
#
# Maintenance tranche (the csi-node roll landmine):
#   5e. FlintReplicationMaint.cfg        strict 3-leg breadth — drain+
#      barrier+lease ON, rolls enabled: all invariants (incl. planned-
#      roll-never-causes-outage, fence-holds) and all liveness (incl.
#      maintenance-eventually-lifts) must HOLD.
#   5e'. FlintReplicationMaintDeep.cfg   strict 2-leg content depth —
#      torn writes, scrub, zombies and roller death reachable across a
#      roll campaign; its first run found the dead-leg counterexample
#      that forced the per-leg, death-escaped statement of the lifts
#      property.  Must HOLD.
#   5f. FlintReplicationRollUnfenced.cfg MaintFence=FALSE (today's world) —
#      TLC must FIND Inv_PlannedRollNeverCausesOutage violated: a routine
#      DS roll with ZERO real failures drives serving to {}.
#   5g. FlintReplicationRollBarrier.cfg  MaintBarrier=FALSE (pod-ready is
#      not readmitted) — TLC must FIND Inv_PlannedRollBoundedImpact
#      violated at 3 legs: with the last-serving-member belt stopping the
#      direct outage, the barrier's necessity is redundancy EROSION (two
#      legs out of service under planned maintenance alone).
#   5h. FlintReplicationRollLease.cfg    MaintLease=FALSE — TLC must FIND
#      the MaintenanceEventuallyLifts lasso: a dead roller's suppression
#      mark parks the drained leg forever.
#   5i. FlintReplicationRollRecordBarrier.cfg BarrierRaidAware=FALSE — the
#      barrier the IMPLEMENTATION has (record-only). Strict: must HOLD.
#      Its first run (no ground-truth belt) found a REAL silent-loss
#      composition — drain armed on a record lagging the raid prunes the
#      sole serving leg from the writer set — which forced the
#      unconditional last-serving-member belt (probe-first in code).
#   5j. FlintReplicationRollWedged.cfg   SpecWedgedKubelet (the roll's pod
#      never comes back) — strict: every invariant + writability on the
#      survivor must HOLD (a wedged restart degrades one leg, nothing
#      else; the parked mark is the honest operational state).
#
# Expansion tranche (the F56 size dimension):
#   5n. FlintReplicationExpand.cfg      strict 2-leg (SizeGuard + SizeHeal
#      ON, maintenance off) — every core invariant, Inv_NoDeviceShrink,
#      ExpansionCompletes (the F56 theorem) and AdmissionNotStarved must
#      HOLD.  This property is the module's first per-leg progress
#      obligation, and its first runs found: the ghost-epoch model bug
#      (EpochCut cutting acked instead of held content), the missing
#      ReleaseAdmission (a deferral wedging the claim), the WF
#      acquire/release trap for same-class claimants (ExpandLeg now SF —
#      the persistent-retrier abstraction), and CANDIDATE F57 (a standby
#      whose node dies parks forever: no demotion, no replacement —
#      escaped honestly in the property, fix owed in code).
#   5o. FlintReplicationExpandWedge.cfg SizeHeal=FALSE (the shipped
#      pre-F56 code) — TLC must FIND the ExpansionCompletes lasso: leg
#      lost mid-fan-out, survivors grown, device grown, the leg returns
#      as a live content-warm size-old standby — admission size-guard
#      defers it forever, the C2 belt refuses the expand retry, the
#      retention pin holds the full-build escape shut.
#   5p. FlintReplicationExpandGuard.cfg SizeGuard=FALSE (pre-F43-#8) —
#      TLC must FIND Inv_NoDeviceShrink violated: the pre-expand leg
#      admitted under the grown device — the silent shrink.
#
# Availability-envelope tranche (2026-07-29 conformance audit — the
# automatic arms the model previously idealized away while claiming
# correspondence; constants GateDeadline/StaleFloor/MonitorCurrent):
#   10a. FlintReplicationGateReal.cfg    strict — BOTH shipped arms ON
#      (the gate's 180s defer deadline + the forced-stale admission):
#      InvCore (everything except Inv_NoFalseRisk, which only the
#      idealization satisfies) + Inv_StaleServesAlone + post-storm
#      liveness must HOLD over the forced-stale serving states.
#   10b. FlintReplicationGateRealHollow.cfg GateDeadline teeth — TLC must
#      FIND Inv_NoFalseRisk violated: the deadline arm excuses a merely
#      BLACKHOLED (recoverable) writer — the hollow risk the code
#      deliberately trades for "Never hang" (drill 2.4).
#   10c. FlintReplicationGateRealStale.cfg StaleFloor teeth — TLC must
#      FIND Inv_NoStaleServe violated: a record-Stale leg auto-admitted
#      with no in-sync leg attached, serving alone, gate reads Proceed,
#      NO risk marker (only the StaleReplicaAdmitted event).
#   10c'. FlintReplicationGateRealStaleMix.cfg the fill's teeth (2026-12-07)
#      — with StaleFloorMixes (the fill to two bases as it shipped until
#      then) TLC must FIND Inv_StaleServesAlone violated: the stale leg
#      admitted BESIDE the in-sync survivor, a mix raid1 serves reads from
#      (on EC2 the stage's fsck wrote its repair of that mix to both legs).
#   10d. FlintReplicationMonitorLag.cfg   MonitorCurrent=FALSE teeth —
#      TLC must FIND the one-monitor-tick silent stale-read: a
#      deconfigured-not-yet-marked leg recovers and re-enters a fresh
#      superblock:false raid content-behind (no SPDK examine belt
#      exists; the strict runs' NewestOf is a TIMING AXIOM, not code).
#
# Expansion (audit continuation):
#   10e. FlintReplicationExpandShrinkReal.cfg DeviceFloor=FALSE (the
#      shipped PV-capacity-only belt floor) — TLC must FIND
#      Inv_NoDeviceShrink violated: PV capacity lags the device after a
#      partial fan-out and a lone pre-expand leg passes the old floor —
#      the volumeMode:Block silent shrink.  DeviceFloor=TRUE in the
#      Expand strict cfg is the wave-2 fix.
#
# Maintenance (audit continuation):
#   10f. FlintReplicationMaintPark.cfg    SuppressScoped=FALSE (the
#      shipped volume-wide plan_hot_rejoin gate) + wedged roll at 3 legs
#      — TLC must FIND the StandbyAdmissionNotParked lasso: a warm
#      standby on an UNMARKED node parks forever behind another node's
#      forever-renewed mark.
#   10g. FlintReplicationMaintParkFixed.cfg SuppressScoped=TRUE (per-leg
#      marks, the design semantics — the wave-2 fix): the same world
#      must HOLD StandbyAdmissionNotParked; also the tranche's first
#      3-leg liveness coverage.
#   10h. FlintReplicationRollNoBelt.cfg   DrainBelt=FALSE (the pre-fix
#      record-level last-serving-member check) — TLC must FIND the
#      RecordBarrier silent loss, restoring that bug class's mutation
#      (the fix had erased the pre-fix world from the config space).
#   10i. FlintReplicationRollRecordBarrier3.cfg strict — the record-only
#      barrier the implementation SHIPS, at 3-leg arity (invariants).
#   10j. FlintReplicationRollRecordBarrierDeep.cfg strict — the
#      record-only barrier under the deep 2-leg budget, full liveness.
#      (10i/10j were first run green by the audit verifier; now gated.)
#
# Two-roller tranche (2026-07-29 — is the roller's lease safety-load-
# bearing?  Answer, machine-checked: NO — the belt is, and it was
# missing; constants RollerRace/RollerLeaderGate/DrainMarksBelt):
#   10k. FlintReplicationRollerRace.cfg    gate ON, shipped mutator —
#      TLC must FIND Inv_PlannedRollBoundedImpact violated at 3 legs
#      with zero failures: a deposed-but-alive roller's in-flight drain
#      lands after the new leader's drain marked a different node (F59
#      candidate; one-node-at-a-time and the barrier are planner-only
#      snapshot reads; the lease is checked before the work, not at the
#      commit).
#   10l. FlintReplicationRollerRaceUngated.cfg no leadership at all —
#      TLC must FIND the same violation (the F50 split-process shape
#      applied to the roller; the gate changes nothing the belt does
#      not already decide).
#   10m. FlintReplicationRollerRaceFixed.cfg DrainMarksBelt=TRUE with NO
#      leader gate — strict, must HOLD: exclusivity AND record
#      redundancy re-verified inside drain_for_maintenance (where the
#      rv-guarded retry makes them race-proof) carry planned-maintenance
#      safety ALONE.  Its first run beat a marks-only belt with the
#      capture→drain→roll→clear→commit erosion — the barrier had to
#      move into the mutation too.  The roller's lease buys pacing, not
#      safety: the FlintClaimsNoLeader verdict, extended to the roller.
#
# Cutover tranche (the RWX bounce — cutover.rs, the one protocol-shaped
# subsystem that had no model at all until 2026-07-29):
#   11a. FlintReplicationBounce.cfg     strict — the controller-initiated
#      ZERO-FAILURE teardown with the PROPOSED commit-time preflight ON,
#      plus admit_standbys_at_stage (the bounce's return path, which the
#      existing Admit cannot represent: it runs in the NODE process, under
#      no claim, and grows the writer set BEFORE the gate rules).  Must
#      HOLD, with the post-bounce liveness.
#   11b. FlintReplicationBounceRisk.cfg BouncePreflight=FALSE (the SHIPPED
#      planner: VolumeCutoverView carries no leg health, no serving
#      membership, no writer set) — TLC must FIND Inv_NoBounceInducedRisk
#      violated: ONE bouncer, lease honored, no race, tears down a volume
#      on a STALE data-path flag and the reassembly has to excuse an acked
#      tail that was recoverable all along.  Cutover has no DrainBelt.
#   11c. FlintReplicationBounceRace.cfg the same with a deposed-but-alive
#      second bouncer and the leader gate ON — TLC must FIND it again:
#      is_leader() is read once per tick (the single occurrence in 1548
#      lines) while the tick's work is unbounded.  Unlike the roller,
#      cutover has NO CAS anywhere to move a belt into.
#   11d. FlintReplicationBounceRaceFixed.cfg belt ON, NO leader gate at
#      all — strict.  The sharp theorem: the preflight ALONE carries
#      bounce safety; the lease buys pacing, not safety (a third instance
#      of the FlintClaimsNoLeader / RollerRaceFixed verdict).
#   12a. FlintReplicationBouncePod.cfg   the POD LAYER, brought in after
#      the first tranche abstracted it away: the bare flint-nfs-<vol> pod
#      has TWO independent creators (execute_cutover's recreate and
#      rwx_nfs.rs's liveness reconciler) and nothing mutually excludes
#      them.  With the bouncer IDEALIZED (it recreates only after the
#      unstage it waited for), TLC must still FIND
#      Inv_BounceNotSilentlyDefeated violated: the reconciler recreates
#      the pod inside the detach wait, kubelet reuses the staged volume,
#      no NodeStage runs, and the warm standby stays parked.  Eight
#      states, no partition/zombie/second failure/leader change.
#   12b. FlintReplicationBouncePodFixed.cfg ReconcilerBelt=TRUE (hold off
#      while a window is open — one creator at a time): strict, and the
#      volume must still converge.
#   12c. FlintReplicationBounceTimeout.cfg the SECOND door, with the
#      reconciler already belted: DetachWaitHonored=FALSE is the shipped
#      timeout path where await_detached returning false only WARNS and
#      execute_cutover recreates anyway.  TLC must FIND the same
#      violation — the bouncer defeats its own wait, so the reconciler
#      fix ALONE is insufficient.
#   12d. FlintReplicationBouncePlanner.cfg plan_cutover applies NEITHER
#      of plan_hot_rejoin's admission filters — TLC must FIND
#      Inv_NoDoomedBounce violated (3 legs, pre-fix volume-wide
#      suppression): a full teardown whose only purpose the stage
#      admission is guaranteed to refuse.  Checked on its OWN ghost, not
#      the shared churn canary — an A/B showed the canary fires with the
#      filter ON as well as OFF, so it cannot test this fix.
#   12f. FlintReplicationBounceStarve.cfg   THE BELT'S OWN LIVENESS, and the
#      one gap in this model a CODE review had to find instead: because
#      BouncePreflight is a GUARD, a blocked bounce is merely a disabled
#      action, and nothing here asked whether the remediation it blocks ever
#      happens.  WriterLimbo makes the missing world reachable (a flapping
#      node costs no failure budget, so a writer can stay neither answering
#      nor verifiably gone forever — under a budget it always resolves, which
#      is precisely why the model was blind).  TLC must FIND the
#      RemediationNotStarved lasso.
#   12g. FlintReplicationBounceBounded.cfg RefusalBounded=TRUE (the shipped
#      bound): strict, must HOLD — the remediation is never starved by its
#      own belt, and buying that liveness costs no safety.
#   12e. FlintReplicationBouncePlannerScoped.cfg the same with
#      SuppressScoped=TRUE (the shipped per-leg marks) and the planner
#      still unfiltered — strict, must HOLD.  The wave-2 per-leg fix
#      already closed this door, so plan_cutover needs no suppression
#      filter: a tranche result that says DO NOT write the code.
#   11e. FlintReplicationBounceLoop.cfg  the pointless-rebounce CANARY —
#      with every individual bounce belted safe, TLC must still FIND
#      Inv_NoPointlessRebounce violated: no attempt counter, no backoff,
#      and a data-path flag only its (possibly dead) flagging node may
#      clear.  The fix is owed in CODE, not in the model.
#
# FlintClaims (the multi-process claims/window layer — the F50/F53 axis):
#   5k. FlintClaims.cfg          strict — Lease + marker grace ON, two
#      processes, deaths + spurious leadership moves: Inv_NoColdAdmission
#      and both liveness properties (window resolves; eventually serves,
#      incl. the owner-dies-mid-window recovery story) must HOLD.
#   5l. FlintClaimsNoGrace.cfg   MarkerGrace=FALSE (pre-F50), Lease still
#      ON — TLC must FIND the cold-admission loss: a deposed-but-alive
#      leader's in-flight dispatch scrubs the new leader's young window
#      and the blind flip commits a cold leg. Proves grace and Lease are
#      complementary layers (the Lease gates ticks, not in-flight ops).
#   5m. FlintClaimsNoLeader.cfg  LeaderGate=FALSE (the F53 world, grace
#      ON) — strict, must HOLD: safety never depended on the process
#      singleton (the record CAS + grace carry it); the Lease buys
#      ownership determinism and churn-freedom, not safety.
#   Since 2026-12-12 the module carries the POST-FLIP phase (standby +
#   marker, inline localization, defer, LegLoss, resume_standby's
#   localize/demote/promote) and the v1.67.0 hand-off (HandOff = "on" in
#   5k-5m); Inv adds Inv_NoReconcileUnderLiveOwner, the liveness adds
#   LostLegResolves.
#   5r. FlintClaimsNoHandOff.cfg  HandOff="off" (the pre-fix world) —
#      strict, must HOLD: the gate167 defect is a TIME bound (296 s, not
#      the next tick), which TLA does not express; same 404 states as 5k.
#   5s. FlintClaimsHandOffAtIntent.cfg  HandOff="atIntent" (the clock
#      dropped from a live pre-flip stale+marker) — TLC must FIND
#      Inv_NoColdAdmission violated (F50's scrub-then-blind-flip).
#   5t. FlintClaimsHandOffLive.cfg  HandOff="whileLocalizing" (the clock
#      dropped while the owner keeps localizing) — TLC must FIND
#      Inv_NoReconcileUnderLiveOwner violated (another process's resume
#      arm acts under the live owner).
#
# Raid-composition lifetime tranche (F62, found LIVE on runao 2026-07-30 in
# the very roll the F61 fix enabled).  The module had only `serving`, whose
# own comment admitted the conflation — "{} = down" folding together "the
# members left" and "the composition does not exist".  Those have different
# LIFETIMES: the lvols live for the life of the PV, the volume is staged for
# as long as a consumer wants it, and the raid lives exactly as long as ONE
# spdk-tgt process on the node hosting the consumer — the most-restarted
# component in the system.  Nothing else in the model had that lifetime, so
# nothing else could express the composition being gone while every leg is
# healthy, on disk, and recorded in_sync.  Three destroyers, and the
# discriminator is whether kubelet still believes the volume STAGED:
#   consumer pod deleted -> NodeUnstage -> bdev_raid_delete: staged clears,
#     so the next attach re-creates it.  PAIRED.
#   node destroyed -> consumer relocates -> NodeStage on the new host:
#     staged clears.  PAIRED (and the host is mobile).
#   csi-node tgt dies, node and consumer stay put: no RPC, staged untouched,
#     NodeStage never called again.  UNPAIRED — and that is all of F62.
#   13a. FlintReplicationRaidLifetime.cfg  RaidLifetimeArm=TRUE on the
#      F61-FIXED world — TLC must FIND Inv_PlannedRollNeverCausesOutage
#      violated in 4 states.  The single most uncomfortable run here: the
#      cfg it mutates is green and blessed the F61 fix.  F61's livelock was
#      LOAD-BEARING — the only thing keeping the un-implemented local half
#      from being exercised.
#   13b. FlintReplicationRaidLost.cfg      the same world, liveness — TLC
#      must FIND RaidEventuallyReassembled violated: Assemble is the only
#      creator and kubelet stages only what it believes unstaged, so the
#      one creator is disabled while the one thing it creates is missing.
#      Nothing but a liveness claim could have caught this; the state trips
#      no safety invariant forever-after and every other property is
#      satisfied by a volume that is merely quiet.
#   13c. FlintReplicationRaidFenceAB.cfg   the A/B bug side — TLC must FIND
#      Inv_MaintFenceStrict violated.  Exists because the first draft of
#      that invariant was conditioned on the very arm it evaluates, making
#      it vacuous on the bug side: a tooth that could never fail.
#   13d. FlintReplicationRaidRefuse.cfg    fix B strict — refuse the
#      local-consumer node and SURFACE it (maintSkipped).  Prevention, not
#      repair; the campaign still converges; and the fence recovers FULL
#      strength, with no LocalLegs carve-out.
#   13e. FlintReplicationRaidReconcile.cfg repair A2 strict — the agent
#      re-creates the composition on boot from the record.  NOT a
#      superblock: flint passes "superblock": false on purpose (the
#      phantom-assembly class, and the 1 MiB payload shift that silently
#      formatted restored snapshots on 2026-06-12).  Deliberately does NOT
#      carry the outage invariant — a repair cannot prevent the outage, and
#      that asymmetry is why fix B is needed as well.
#   13f/g. FlintReplicationRaidSeenBlind/Fixed.cfg  the trigger A/B.  The
#      repair path is not missing, it is UNREACHABLE: CollapseEvent::Lost
#      needs data_path_raid_seen.contains(pv) and that HashSet dies with
#      the process that took the composition.  Rehydrate it from the
#      STAGED set — not from live SPDK, which reads empty in exactly the
#      situation that matters — and the shipped bounce-and-restage chain
#      suffices.  That is what makes A1 the first thing to code.
#   13h. FlintReplicationA2Naive.cfg  THE A2 TRANCHE.  A2 modelled as a
#      MECHANISM instead of as a relaxed guard on somebody else's action.
#      Through 13e this arm did exactly one thing — drop Assemble's ~staged
#      conjunct — which answers "would a repair of this SHAPE restore the
#      volume?" and was then cited as "A2 is modelled green".  It never was:
#      A2's hazard is a SECOND CREATOR, and while raidHost was a SCALAR the
#      state "two compositions exist" could not be written down, so TLC was
#      structurally unable to refute the one property A2 is most likely to
#      break.  Third instance of the pod layer's lesson — the abstraction
#      was the bug — and the creators here are NodeStage and the agent's own
#      boot pass.  raidHosts is now a SET; every other creator assigns a
#      singleton, so a cardinality violation is attributable to A2.
#      TLC must FIND, in 4 states, A2 assembling on a node the consumer has
#      LEFT: the VA still names it (VaCanLag), nothing is assembled there,
#      so the guard the implementation actually has is satisfied.  Not an
#      invented pessimism — node_agent.rs:3219 gives the ublk reaper's
#      reason for existing as cleaning up "the local disk a STALE VA made us
#      rebuild after the consumer moved away".  On that single-replica path
#      staleness leaks a disk and the reaper takes it; over a raid on shared
#      lvols the same trigger is a SECOND WRITER, and no reaper undoes a
#      write.
#   13i. FlintReplicationA2SoleOwner.cfg  the belt everyone reaches for
#      first, REFUTED.  "Refuse to assemble if any other host already holds
#      one" is check-then-act: A2 defeats it by going FIRST, and the
#      legitimate NodeStage — which has no such belt and should not need one
#      — supplies the second host afterwards.  TLC must still FIND the
#      violation.  Kept as a run so the refutation is standing evidence
#      rather than a paragraph of reasoning in a design note.
#   13j. FlintReplicationA2Staging.cfg  ⚠️ RELABELLED 2026-07-30 — NOT a
#      test of A2.  It was headed THE DELIVERABLE and cited for the
#      local-staging belt.  AgentBootReconcile fires ZERO times in it, over
#      the COMPLETE state graph (7,375,538 generated / 1,261,953 distinct /
#      0 left on queue).  Verified directly: ProbeA2Fires == a2Created = {}
#      HOLDS, and a2Created has exactly one writer.
#        WHY: A2 answers a CLASS-3 destroyer, which by definition leaves
#      kubelet's `staged` belief SET, and the belt requires exactly that.
#      This cfg pins UncontrolledTgtDeath = FALSE, so the only reachable
#      destroyers are the ones that CLEAR staging.  Belt precondition and
#      available destroyers were mutually exclusive: unsatisfiable by
#      construction, not merely unexercised.
#        HOW IT GOT PAST A PROBE THAT EXISTED FOR THIS: the old probe
#      (ProbeA2WouldHaveFired) tests whether the NAIVE guard becomes
#      satisfiable, i.e. whether the SITUATION arises.  It does not test
#      whether the BELTED ACTION fires.  Those differ exactly where it
#      matters, because the naive guard wants vaNode # VaTruth and the belt
#      refuses precisely that.  A non-vacuity probe must name the ACTION.
#        What this run still honestly proves: the four roll theorems hold
#      under a roller with the A2 constant set.  A statement about the
#      ROLLER, not about A2.
#   13j'. FlintReplicationA2Armed.cfg + FlintA2ProbeArmed.cfg  THE PAIR THAT
#      REPLACES IT.  One constant differs (UncontrolledTgtDeath = TRUE) and
#      MaintEnabled = FALSE, which is the SHIPPED DEFAULT path — OnDelete is
#      emitted only inside the drainRoll conditional, default false — and
#      which makes the roll theorems vacuous rather than suppressed.  The
#      belt HOLDS over the complete graph and the probe VIOLATES in three
#      states (Init -> TgtDie -> AgentBootReconcile).
#        THE STANDING RULE: no cfg may claim to exercise A2 without a paired
#      ProbeA2Fires run the gate requires TLC to VIOLATE.  A green safety
#      run and its non-vacuity probe prove nothing apart.
#   13k-m. FlintReplicationUncontrolled{Blind,A1,A2}.cfg  THE DESTROYER
#      NOBODY CAN REFUSE.  Until now class-3 destruction lived ONLY inside
#      RollStart, gated on the roller's own arms — so every F62/F63 run was
#      asking "can flint's roller destroy a composition?" about a feature
#      that is OFF BY DEFAULT and which, in that default configuration,
#      declines to act at all (plan_roll returns Blocked when !on_delete,
#      maint_roll.rs:248).  The chart emits updateStrategy: OnDelete only
#      inside the maintenance.drainRoll.enabled conditional
#      (node.yaml:13-24), so the shipped DaemonSet takes k8s's RollingUpdate
#      default and a routine `helm upgrade` rolls every node pod, killing
#      tgts under live consumers — with OOM kills, kubelet restarts,
#      evictions, node-image upgrades and GitOps syncs arriving by the same
#      door.  Fixes B and B' cannot reach ANY of it.
#      Blind: green, but SCOPED — with the collapse-event detector as the
#      ONLY trigger nothing recovers. NOT a statement about the shipped
#      world: the layer-2 repair needs no seeded state, and
#      UncontrolledStrike.cfg shows it recovering with A1 off, A2 off and no
#      bounces. (non-vacuity: FlintA2ProbeDeath.cfg must VIOLATE
#      ProbeTgtDeathReachable, so the death really happens).
#      A1: must FIND the recovery. A1 has ALREADY SHIPPED; it makes the
#      COLLAPSE-EVENT path reachable, which is a second independent trigger
#      alongside the strike-based repair — not, as first written here, the
#      only one.
#      A2: must FIND the recovery with MaxBounces=0 — no bounce, no pod
#      delete, no unstage, so the consumer is never disrupted, and the cost
#      is one tgt restart per NODE regardless of how many consumers that
#      node hosts.  Contrast B', whose cost is one relocation per CONSUMER
#      POD, with re-relocation as the campaign advances.
#
# FlintSnapshots:
#   6. FlintSnapshots.cfg           strict — every completed copy session
#      delivers exactly the cut (Inv_SessionFaithful) — must HOLD.
#   7. FlintSnapshotsSplit.cfg      WalkFull=FALSE — the delta-split bug;
#      TLC must FIND the loss.
#   8. FlintSnapshotsOrder.cfg      OrderedWalk=FALSE — walk-order bug
#      (what chain.reverse() enforces); TLC must FIND the loss.
#   9. FlintSnapshotsBareDelete.cfg RelinkOnDelete=FALSE — the finding-#1
#      class (bare snapshot delete); TLC must FIND the loss.
#
# A model that cannot rediscover the bug classes it exists for proves
# nothing; the mutation runs are the models' own regression tests.
#
# tla2tools.jar is fetched on first use (cached; override with TLA_TOOLS_JAR).
set -euo pipefail
cd "$(dirname "$0")/../formal"

JAR=${TLA_TOOLS_JAR:-.tla2tools.jar}
if [ ! -f "$JAR" ]; then
  echo "fetching tla2tools.jar..."
  # Pinned (2026-07-29 audit): the pass/fail greps below match TLC's exact
  # output phrases, which are version-sensitive — "releases/latest" could
  # silently change them and turn every mutation run vacuous.  v1.7.4 is
  # the version this gate was validated against.
  curl -fsSL -o "$JAR" \
    https://github.com/tlaplus/tlaplus/releases/download/v1.7.4/tla2tools.jar
fi

# Per-run wall-clock profile. The gate's cost grows with every tranche and
# the cost is NOT evenly spread — a couple of runs dominate. Recorded for
# every run whether it passes or fails (a failing run's cost matters too),
# and summarised at the end, sorted. Override the location with
# TLA_PROFILE_FILE; set TLA_PROFILE=0 to skip the summary.
# `mktemp -t <prefix>` is BSD-only: macOS appends its own suffix, GNU
# coreutils REFUSES a template with fewer than three trailing X's
# ("too few X's in template"). Under `set -euo pipefail` that killed
# this script at startup, in under a second, before TLC ran once — so
# the whole hub gate was macOS-only and nobody could tell, because the
# only machine it ran on was a macOS workstation. An explicit template
# is accepted identically by both.
PROFILE_FILE=${TLA_PROFILE_FILE:-$(mktemp "${TMPDIR:-/tmp}/tlaprofile.XXXXXX")}
export PROFILE_FILE
: > "$PROFILE_FILE"

run_tlc() { # <module> <cfg>
  # Per-cfg -metadir: TLC's default scratch dir is named by wall-clock
  # second, so two fast runs starting within the same second collide and
  # the later one aborts before checking anything.
  local t0 rc=0
  t0=$(date +%s)
  java -XX:+UseParallelGC -cp "$JAR" tlc2.TLC -workers auto \
    -metadir "states/${2%.cfg}" -config "$2" "$1.tla" 2>&1 || rc=$?
  # stdout is CAPTURED by the callers, so the timing goes to a file, never
  # to stdout — printing it here would corrupt every pass/fail match below.
  printf '%s\t%s\n' "$(( $(date +%s) - t0 ))" "$2" >> "$PROFILE_FILE"
  return $rc
}

# Called on the way out (success or failure) so a red gate still profiles.
print_profile() {
  [ "${TLA_PROFILE:-1}" = "0" ] && return 0
  [ -s "$PROFILE_FILE" ] || return 0
  local total n
  total=$(awk -F'\t' '{s+=$1} END{print s+0}' "$PROFILE_FILE")
  n=$(wc -l < "$PROFILE_FILE" | tr -d ' ')
  echo ""
  echo "── gate profile: ${n} runs, ${total}s of TLC (wall clock, sequential) ──"
  sort -rn -k1,1 "$PROFILE_FILE" | awk -F'\t' -v tot="$total" '
    { c++ }
    c<=12 { printf "  %6ds  %5.1f%%  %s\n", $1, ($1/tot)*100, $2; shown+=$1 }
    END { if (c>12) printf "  (%d further runs, %ds total)\n", c-12, tot-shown }'
  # Cheap-run tail: how much of the gate is runs that cost ~nothing.
  awk -F'\t' '$1<=2 {c++; s+=$1} END{ if (c) printf "  %d runs at <=2s (%ds total) — the cheap tail\n", c, s }' "$PROFILE_FILE"
}
trap print_profile EXIT

# Pass/fail checks use bash substring/regex matching on the captured
# output — NOT `echo | grep -q` pipelines: grep -q exits at first match,
# and under `set -o pipefail` the writer's SIGPIPE turns a PASSING run
# into a spurious red (the harness SIGPIPE class that bit two chaos
# checks on runaj).  The failure-path `tail -30` pipes are safe (tail
# consumes all input).

# ── SHARDING: which modules does THIS process check? ───────────────────
#
# The gate is 302 TLC runs.  On the 4-vCPU CI runner that does not fit in
# a job, so the workflow splits it across a matrix and each process is
# handed a group of modules in TLA_MODULES (space-separated).  Empty or
# unset means the whole gate, which is what a developer running this by
# hand gets and what the file has always meant.
#
# An entry may also name ONE run, as `Module/Config.cfg`.  A module whose
# single heaviest run is most of a job (ForgeSync.cfg: 49-76 min on the
# runner, 2026-09-30 and 2026-10-03) cannot be balanced at module
# granularity, so scripts/tla-shards.sh splits such a module into its
# runs, and a shard is handed those by name.
#
# A FILTER'S CHARACTERISTIC FAILURE IS A SHARD THAT CHECKS NOTHING AND
# REPORTS IT IN GREEN — one typo'd module name and the road is empty.
# Two things stop that, and neither is a comment:
#
#   * here, the tail of this script asserts the EXACT number of runs this
#     process was supposed to execute (TLA_EXPECT_RUNS).  Every call
#     below is unconditional and at column 0, so that number is knowable
#     statically and any drift is an error rather than a judgement call.
#   * in the workflow, the matrix is GENERATED from this file by
#     scripts/tla-shards.sh.  A module added below therefore cannot be
#     left out of the matrix by forgetting to list it somewhere else.
RAN=0
SKIPPED=0
want_run() { # <module> <cfg>
  [ -z "${TLA_MODULES:-}" ] && return 0
  case " ${TLA_MODULES} " in
    *" $1 "*|*" $1/$2 "*) return 0 ;;
    *)                    return 1 ;;
  esac
}

strict_run() { # <module> <cfg> <label>
  want_run "$1" "$2" || { SKIPPED=$((SKIPPED+1)); return 0; }
  RAN=$((RAN+1))
  echo "== $3 ($2): invariants must hold =="
  local OUT
  OUT=$(run_tlc "$1" "$2") || { echo "$OUT" | tail -30; echo "FAIL: $3 errored"; exit 1; }
  [[ "$OUT" == *"Model checking completed. No error has been found."* ]] \
    || { echo "$OUT" | tail -30; echo "FAIL: $3 did not verify"; exit 1; }
  awk '/distinct states|depth/ && c < 2 { print; ++c }' <<<"$OUT"
}

mutation_run() { # <module> <cfg> <label> <expected-violation-regex>
  want_run "$1" "$2" || { SKIPPED=$((SKIPPED+1)); return 0; }
  RAN=$((RAN+1))
  echo "== $3 ($2): TLC must FIND the loss =="
  local MOUT PAT
  MOUT=$(run_tlc "$1" "$2" || true)
  PAT="Invariant $4 is violated"
  [[ "$MOUT" =~ $PAT ]] \
    || { echo "$MOUT" | tail -30; echo "FAIL: $3 did NOT find the loss — the model lost its teeth"; exit 1; }
  echo "counterexample found (as required)"
}

# A probe stated as an ACTION property ([][~A]_vars) must be violated: the
# step it names is reachable (non-vacuity). TLC reports these as "Action
# property X is violated", which mutation_run's invariant pattern misses.
action_mutation_run() { # <module> <cfg> <label> <expected-property-regex>
  want_run "$1" "$2" || { SKIPPED=$((SKIPPED+1)); return 0; }
  RAN=$((RAN+1))
  echo "== $3 ($2): TLC must REACH the step =="
  local MOUT PAT
  MOUT=$(run_tlc "$1" "$2" || true)
  PAT="Action property $4 is violated"
  [[ "$MOUT" =~ $PAT ]] \
    || { echo "$MOUT" | tail -30; echo "FAIL: $3 never reached the step — the probe is vacuous"; exit 1; }
  echo "step reached (as required)"
}

liveness_mutation_run() { # <module> <cfg> <label>
  want_run "$1" "$2" || { SKIPPED=$((SKIPPED+1)); return 0; }
  RAN=$((RAN+1))
  echo "== $3 ($2): TLC must FIND the starvation lasso =="
  local MOUT
  MOUT=$(run_tlc "$1" "$2" || true)
  [[ "$MOUT" == *"Temporal properties were violated"* ]] \
    || { echo "$MOUT" | tail -30; echo "FAIL: $3 did NOT find the starvation — the model lost its teeth"; exit 1; }
  echo "temporal counterexample found (as required)"
}

strict_run FlintReplication FlintReplication.cfg     "replication strict breadth (all guards TRUE)"
strict_run FlintReplication FlintReplicationDeep.cfg "replication strict deep budget (scrub/divergence reachable)"

mutation_run FlintReplication FlintReplicationF36c.cfg   "F36c mutation (GateStrict=FALSE)"    "Inv_NoSilentLoss"
mutation_run FlintReplication FlintReplicationRejoin.cfg "rejoin mutation (RejoinGuard=FALSE)"  "Inv_NoDivergentServing"
mutation_run FlintReplication FlintReplicationF48.cfg    "F48 mutation (FenceZombie=FALSE)"    "Inv_(NoSilentLoss|NoDivergentServing)"

liveness_mutation_run FlintReplication FlintReplicationF43.cfg "F43 mutation (ClaimArb=FALSE, admission starvation)"

mutation_run FlintReplication FlintReplicationResurrect.cfg "resurrection mutation (EvidenceStrict=FALSE, hollow risk)" "Inv_NoFalseRisk"

liveness_mutation_run FlintReplication FlintReplicationP4.cfg "P4 mutation (SpecNoP4: unbounded detection, write stall)"

strict_run FlintReplication FlintReplicationGateReal.cfg "availability envelope strict (GateDeadline+StaleFloor: the shipped NodeStage arms)"

mutation_run FlintReplication FlintReplicationGateRealHollow.cfg "deadline-arm teeth (GateDeadline: hollow risk excused on transient evidence)" "Inv_NoFalseRisk"
mutation_run FlintReplication FlintReplicationGateRealStale.cfg "forced-stale teeth (StaleFloor: a stale leg served alone, no marker)" "Inv_NoStaleServe"
mutation_run FlintReplication FlintReplicationGateRealStaleMix.cfg "the fill's teeth (StaleFloorMixes: a stale leg served beside the in-sync survivor, as shipped until 2026-12-07)" "Inv_StaleServesAlone"
mutation_run FlintReplication FlintReplicationMonitorLag.cfg "record-currency-axiom teeth (MonitorCurrent=FALSE: the one-tick stale-read window)" "Inv_NoSilentLoss"

strict_run FlintReplication FlintReplicationMaint.cfg "maintenance strict breadth (drain+barrier+lease, rolls enabled)"
strict_run FlintReplication FlintReplicationMaintDeep.cfg "maintenance strict content depth (torn/scrub/zombie/roller-death across a roll)"

mutation_run FlintReplication FlintReplicationRollUnfenced.cfg "roll-fence mutation (MaintFence=FALSE, the csi-node roll landmine)" "Inv_PlannedRollNeverCausesOutage"
mutation_run FlintReplication FlintReplicationRollBarrier.cfg  "roll-barrier mutation (MaintBarrier=FALSE, redundancy erosion at 3 legs)" "Inv_PlannedRollBoundedImpact"

liveness_mutation_run FlintReplication FlintReplicationRollLease.cfg "roll-lease mutation (MaintLease=FALSE, the mark outlives its roller)"

# F61, found LIVE on runao 2026-07-30 (drill 3.14's first ever run) because no
# property in this module could fail on it: a wedged roll leaves the volume
# perfectly healthy, so the four maintenance properties all held — and
# MaintenanceEventuallyLifts held VACUOUSLY, since the wedge never mints a
# mark. The fairness comment declined "the campaign completes" as a theorem
# on the grounds that STARTING a drain is operator-paced; correct about
# pacing, but it also erased any way to tell "not started" from "cannot
# finish". RollProcessedNodeRolls obligates the ROLLER instead.
liveness_mutation_run FlintReplication FlintReplicationRollWedge.cfg "roll-progress mutation (MaintProcessedGate=FALSE: the shipped predicate gates the pod delete on a MARK, so a node whose drain legitimately marks nothing — the local half, unattached, or no legs — can never be rolled: F61's livelock)"
strict_run FlintReplication FlintReplicationRollProcessed.cfg "roll-progress strict (the F61 fix: eligibility = the drain PASS ran AND the leg is out of the raid, or is a local-half leg with a survivor behind it)"

# ---------------------------------------------------------------------------
# F62 — the raid-composition lifetime tranche.  Read the first run's label
# twice: the world it mutates is not the shipped code, it is the code AS
# FIXED BY F61.  The composition became an object with its own lifetime, and
# that alone turned the run directly above (green, and the one that blessed
# the F61 fix) into a permanent outage.  F61's bug was load-bearing.
# ---------------------------------------------------------------------------
mutation_run FlintReplication FlintReplicationRaidLifetime.cfg "raid-lifetime mutation (F61-fixed code + RaidLifetimeArm: the roll deletes the pod hosting the composition, the tgt dies with it, and zero real failures produce a permanent outage with both legs healthy and recorded in_sync)" "Inv_PlannedRollNeverCausesOutage"
liveness_mutation_run FlintReplication FlintReplicationRaidLost.cfg "raid-lifetime liveness (nothing re-creates it: Assemble is the only creator, kubelet stages only what it believes UNSTAGED, and a tgt death clears nothing)"
mutation_run FlintReplication FlintReplicationRaidFenceAB.cfg "strict-fence A/B, bug side (the post-F61 roller restarts a local half's tgt while it serves — why Inv_MaintFenceHolds needs its LocalLegs carve-out)" "Inv_MaintFenceStrict"
strict_run FlintReplication FlintReplicationRaidRefuse.cfg "F62 fix B strict (refuse + surface the local-consumer node: the outage is PREVENTED not repaired, the campaign still converges, and the fence recovers full strength with no carve-out)"
strict_run FlintReplication FlintReplicationRaidReconcile.cfg "F62 repair A2 with an INSTANTANEOUS attacher (VaCanLag=FALSE — the world where A2 looks safe, kept as the diagnostic that attributes the A2 tranche's hazard to the attacher's LAG and not to A2 itself; establishes recovery only, never safety)"

# The trigger half, A/B.  The repair path is not missing, it is UNREACHABLE:
# CollapseEvent::Lost needs data_path_raid_seen.contains(pv), and that HashSet
# dies with the same process that takes the composition.
liveness_mutation_run FlintReplication FlintReplicationRaidSeenBlind.cfg "F62a trigger mutation (shipped detector: whole repair chain armed and willing, blinded by one un-rehydrated HashSet)"
strict_run FlintReplication FlintReplicationRaidSeenFixed.cfg "F62a repair A1 strict (rehydrate data_path_raid_seen from the STAGED set — not from live SPDK, which reads empty exactly when it matters — and the shipped bounce-and-restage chain suffices)"

# ---------------------------------------------------------------------------
# Consumer mobility (2026-07-29) — forced by the runap live gate, not by the
# model.  The F62 tranche held LocalLegs CONSTANT, so a refused node was
# refused in every reachable state and "refuses forever" was
# indistinguishable from "re-examines every tick".  The shipped code does the
# second; the model only demanded the first.  A model WEAKER than its
# implementation is the direction that lets a regression land green.
#
# Making the consumer mobile also found F63 — a hole in fix B's own fix: fix B
# filtered the pending-SELECTION path and left the marked-node COMPLETION path
# untouched, so a consumer relocating in the one-tick window between a drain
# and its pod delete got the pod deleted anyway, destroying the composition.
# ---------------------------------------------------------------------------
mutation_run FlintReplication FlintReplicationRefusalClears.cfg "refusal-clears reachability (shipped gate reads the LIVE condition: TLC must FIND a node that was refused, whose consumer then left, and which then ROLLED — the 14s behaviour measured on runap)" "Inv_RefusalNeverClears"
strict_run FlintReplication FlintReplicationRefusalSticky.cfg "refusal-sticky A/B, bug side (gate reads the REMEMBERED maintSkipped set: the refusal is permanent, the node keeps an old driver forever, and Inv_RefusalNeverClears HOLDS — that green is the bug)"
strict_run FlintReplication FlintReplicationMobileStrict.cfg "mobile-consumer strict (the roller acts DURING a relocation — the unattached window I had only ASSERTED was harmless; full state space, every roll invariant armed, and the roll-while-relocating state verified REACHABLE so the green is not vacuous)"

# ---------------------------------------------------------------------------
# THE A2 TRANCHE (2026-07-29).  Two findings, and the first one is about this
# file rather than about the code.
#
# 1. `raidHost` was a SCALAR for the whole F62/F63 cycle, so "two compositions
#    exist" was UNREPRESENTABLE, so FlintReplicationRaidReconcile.cfg went
#    green against A2 on a hazard it was structurally unable to see — and that
#    green was cited as "A2 is modelled".  The pod-layer tranche's lesson for
#    the third time: THE ABSTRACTION WAS THE BUG, two independent creators of
#    one object.  Here they are NodeStage and the agent's own boot pass.
#
# 2. Class-3 destruction existed ONLY inside RollStart, an action gated on the
#    roller's arms.  So every F62/F63 run asked "can flint's roller destroy a
#    composition?" — about a feature that is OFF BY DEFAULT and which, in that
#    default configuration, refuses to act at all (plan_roll returns Blocked
#    when !on_delete).  The chart emits updateStrategy: OnDelete only inside
#    the drainRoll.enabled conditional, so the shipped DaemonSet takes k8s's
#    RollingUpdate default: a routine `helm upgrade` rolls every node pod and
#    kills tgts under live consumers, with OOM kills, kubelet restarts and
#    evictions arriving by the same door.  Fixes B and B' cannot reach ANY of
#    it.  UncontrolledTgtDeath makes that path expressible.
# ---------------------------------------------------------------------------
mutation_run FlintReplication FlintReplicationA2Naive.cfg "A2 naive (the only input the implementation has is the VA, and node_agent.rs:3219 documents the ublk reaper's reason for existing as cleaning up what a STALE VA made it rebuild — here the same staleness assembles a raid on a node the consumer has left, in 4 states)" "Inv_A2AssemblesOnlyAtTruth"
mutation_run FlintReplication FlintReplicationA2SoleOwner.cfg "A2 + sole-ownership belt (the belt everyone reaches for first, REFUTED: it is check-then-act, so A2 defeats it by going FIRST and the legitimate NodeStage supplies the second host afterwards)" "Inv_A2AssemblesOnlyAtTruth"
strict_run FlintReplication FlintReplicationA2Staging.cfg "the roll theorems with the A2 arm set — NOT a test of A2 (RELABELLED 2026-07-30: this run was headed THE DELIVERABLE and cited for the local-staging belt, but AgentBootReconcile fires ZERO times in it over the complete 1,261,953-state graph — UncontrolledTgtDeath=FALSE leaves only destroyers that CLEAR staging, while the belt requires staging SET, so the guard is unsatisfiable by construction. What it still honestly proves is that the four roll theorems hold under a roller with the A2 constant set)"
strict_run FlintReplication FlintReplicationA2Armed.cfg "A2 + local-staging belt strict, ACTUALLY EXERCISED — the run A2Staging was supposed to be (UncontrolledTgtDeath=TRUE arms the class-3 death the belt exists to admit; MaintEnabled=FALSE because the SHIPPED DEFAULT path has no roller, which also makes the roll theorems vacuous rather than suppressed. Safety only: the two liveness properties are dropped, one vacuous without a roller and temporal checking being ~94% of the flagship run's cost)"
mutation_run FlintA2Probe FlintA2ProbeArmed.cfg "A2-fires non-vacuity probe for A2Armed (a2Created has exactly ONE writer, so a violation is a witness that AgentBootReconcile really executes: Init -> TgtDie -> AgentBootReconcile. THE STANDING RULE — no cfg may claim to exercise A2 without this pairing, because a green safety run and its non-vacuity probe prove nothing apart)" "ProbeA2Fires"

# The destroyer nobody can refuse, A/B/C.  The green run is the indictment.
#
# THE PROBE RUNS FIRST, and it did not run at all until 2026-07-31: the
# Blind green below CITES FlintA2ProbeDeath.cfg as its non-vacuity licence
# (and so does the catalogue at the top of this file), but no invocation
# ever executed it.  A green whose licence is a run the gate does not
# perform is exactly the thing FlintA2Probe.tla:24-25 declares a standing
# rule against — asserted inside the gate that declares it.
mutation_run FlintA2Probe FlintA2ProbeDeath.cfg "tgt-death reachability probe for UncontrolledBlind (raidLostOnce has one writer, so a violation witnesses the class-3 death actually occurring; without it the Blind green could mean 'nothing ever died' rather than 'nothing could recover')" "ProbeTgtDeathReachable"

strict_run FlintReplication FlintReplicationUncontrolledBlind.cfg "uncontrolled tgt death, UNREPAIRED (a routine helm upgrade in the DEFAULT configuration; Inv_RaidRecoveryUnreachable HOLDS = the volume can never come back, and the tgt death is verified REACHABLE via FlintA2ProbeDeath.cfg so the green is a real permanent outage and not a vacuous one)"
mutation_run FlintReplication FlintReplicationUncontrolledA1.cfg "uncontrolled tgt death repaired by A1 (ALREADY SHIPPED, and in the default configuration the only thing standing between a routine helm upgrade and a permanent outage — fixes B and B' cannot reach this path)" "Inv_RaidRecoveryUnreachable"
mutation_run FlintReplication FlintReplicationUncontrolledA2.cfg "uncontrolled tgt death recovered with the A2 arm set — ⚠️ CONFOUNDED A/B, DO NOT CITE AS 'A2 RECOVERS' (2026-07-30: the required violation is produced by Assemble, not AgentBootReconcile — trace Init -> TgtDie -> Assemble. FlintReplication.tla:1633 is (RaidLifetimeArm => (~staged \\/ RaidReconcileArm)), so the A2 constant ALSO relaxes ordinary NodeStage on a still-staged volume and the A/B against UncontrolledBlind moves two things at once. The credited recoverer is the stronger, UNBELTED one. De-confounding this needs a separate constant for the staged-reassemble relaxation — owed, tracked in the A2 doc)" "Inv_RaidRecoveryUnreachable"
mutation_run FlintReplication FlintReplicationUncontrolledStrike.cfg "the SHIPPED periodic repair suffices — the run that corrected this tranche (A1 off, A2 off, zero bounces: detect_lost_data_paths -> repair_data_path needs NO seeded state, so UncontrolledBlind's green scopes to the COLLAPSE-DETECTOR path only and never to the shipped world; note repair_data_path already carries the is_staged_here belt this tranche derived for A2 from first principles)" "Inv_RaidRecoveryUnreachable"

# ---------------------------------------------------------------------------
# THE ROLL-LOCAL TRANCHE (2026-12-12) — the roller rolls the consumer's node.
#
# The F62 refusal lifted on purpose: a node hosting a composition is rolled
# LAST, its pod delete re-reads the barrier, and the shipped in-place repair
# re-creates the composition when the pod is back.  Model before code.
#
# What the theorem set gives up, stated here and not left to be found:
# Inv_PlannedRollNeverCausesOutage is FALSE under this arm — the composition
# is gone from the pod delete to the repair — and no run below carries it.
# In its place: Inv_PlannedOutageOnlyLocalPause (that pause is the only
# planned outage), Inv_LocalPauseAtFullRedundancy (it begins with every copy
# in sync), Inv_LocalRollRebuildsFull, Inv_PlannedRollBoundedImpactLocal,
# RaidEventuallyReassembled (the pause ends) and RollLocalCampaignConverges
# (every node rolled, full redundancy, no operator step).
#
# WHAT NO RUN HERE CAN SAY: how long the pause lasts.  The module has no
# clock, and the consumer's kernel fails I/O at ctrl_loss_tmo (300 s).  That
# bound is a drill oracle (tests/chaos/drills/drill-upgrade.sh), not a theorem.
#
# Four things these runs changed, each found by a run and none by review:
#
# 1. THE BARRIER AT THE DELETE NEEDS F63'S ABANDON.  First draft: demand
#    full redundancy at the consumer node's pod delete.  Both checkers
#    returned the wedge — the roller drains l1, the consumer is rescheduled
#    ONTO l1 before its pod is deleted, and the node now hosts the
#    composition with its own leg stale by the roller's hand and suppressed,
#    so full redundancy can never return.  The answer is the arm
#    maint_roll.rs already has for that state (ClearMarks), kept as it is:
#    lift the marks, readmit the leg, roll the node last.  MaintClear's
#    third disjunct, and the un-processing beside it.
# 2. THE MODEL LATCHED WHAT THE CODE RECOMPUTES.  `processed` is a set the
#    model remembers; plan_roll reads the world every tick.  A node
#    processed by a no-op pass whose consumer then left was wedged in the
#    model and is simply drained by the code.  Under the refusal the same
#    node sits in maintSkipped, which is why no earlier run met it.
# 3. THE REPAIR HAD NO FAIRNESS AND THE WRONG BODY.  StrikeRepair carried no
#    WF, so no run could say the shipped repair RECOVERS anything
#    (FlintReplicationRaidReconcile.cfg's green is WF(Assemble) under a
#    relaxed guard).  And it composed from whatever answered, recording
#    nothing — where the code calls create_raid_from_replicas, NodeStage's
#    own assembly.  With zero failures the two are indistinguishable, and
#    zero failures was the only world it had been run in.  With one, the
#    shortcut serves a stale leg silently (RollLocalShortcut, 17 states).
#    RepairThroughGate = TRUE is the code; FALSE is kept as the mutation, and
#    as the exact graph UncontrolledStrike has always run.
# 4. UNDER A DEFER GATE AN EAGER REPAIR IS HARMLESS — AND THE SHIPPED GATE IS
#    NOT A DEFER GATE HERE.  RollLocalEager was written as a mutation and
#    came back green: a recorded writer that is not answering and not known
#    dead makes this module's assembly defer, and the hazard belongs to the
#    shortcut (RollLocalEagerShortcut).  But under the membership barrier
#    (series patch 0014) the shipped assembly does not defer once one
#    in-sync leg attaches: it composes without the missing leg and records
#    it stale (freshness_gate::defer_dropped_by_barrier).  That arm is not
#    modelled in this module (its safety is FlintCatchup's result).  So
#    RollLocalEager licenses nothing in the code: a boot-time attempt has to
#    be a complete assembly or nothing.  Also not covered: the deadline arm
#    (GateDeadline = FALSE in all of these).
#
# Every verdict below was returned by TLC and by tla-mc 0.4.3, interpreted
# and compiled (2026-12-16; 0.4.2 compiled before it), with the same
# distinct-state count on every run that explores its whole space:
# 91 / 139,243 / 91 / 6,543,126.
# ---------------------------------------------------------------------------
strict_run FlintReplication FlintReplicationRollLocal.cfg "roll-local strict (the roller rolls the consumer's node LAST, behind the barrier; the in-place repair rebuilds every leg; the campaign converges with every node rolled and no operator step)"
strict_run FlintReplication FlintReplicationRollLocalMobile.cfg "roll-local strict, mobile consumer + lagging attacher (the consumer may be rescheduled at any point, the pause included; the abandon arm and the repair's is_staged_here belt carry it)"
strict_run FlintReplication FlintReplicationRollLocalEager.cfg "roll-local strict, EAGER repair under this module's DEFER gate (the repair fires before its own node's leg answers and the assembly defers — written as a mutation, came back green; the shipped membership barrier drops that defer and is NOT modelled here)"
strict_run FlintReplication FlintReplicationRollLocalCrash.cfg "roll-local strict with ONE real failure, mobile consumer (a leg may fail at any point, the pause included, when nothing is there to notice it; safety only)"

mutation_run FlintReplication FlintReplicationRollLocalUnguarded.cfg "roll-local control (RollLocalArm=FALSE: the post-F61 roller has no excuse for the outage — if this were green the pause invariant could not fail)" "Inv_PlannedOutageOnlyLocalPause"
mutation_run FlintReplication FlintReplicationRollLocalNoBarrier.cfg "roll-local without the barrier, mobile consumer (MaintBarrier=FALSE: the roller deletes the pod of a node it had drained and the consumer then moved onto — the pause begins with one copy already stale)" "Inv_LocalPauseAtFullRedundancy"
mutation_run FlintReplication FlintReplicationRollLocalNoBelt.cfg "repair without is_staged_here (RepairStagingBelt=FALSE: the VA lags a relocation and the repair re-creates the composition on the node the consumer LEFT)" "Inv_(A2AssemblesOnlyAtTruth|SingleComposition)"
mutation_run FlintReplication FlintReplicationRollLocalEagerShortcut.cfg "eager repair through the shortcut (RepairThroughGate=FALSE: the composition comes back WITHOUT the local copy, zero failures)" "Inv_LocalRollRebuildsFull"
mutation_run FlintReplication FlintReplicationRollLocalShortcut.cfg "repair through the shortcut with one failure (RepairThroughGate=FALSE: a leg that blackholes during the pause is left out unrecorded, misses a write, and the next NodeStage assembles it as current)" "Inv"

liveness_mutation_run FlintReplication FlintReplicationRollLocalNoRepair.cfg "roll-local without the repair's obligation (SpecRollLocalNoRepair: the composition stays absent forever — attributes the recovery to the in-place repair and to nothing else)"

# ---------------------------------------------------------------------------
# THE ADOPT (2026-07-29, added on the question "does the fix cause flapping?").
# `ensure_raid1_bdev` (driver.rs:3105) REUSES any raid of this name in state
# "online" without comparing its base set to the one NodeStage intended. That
# is correct today — NodeStage is the only creator, so the object it finds is
# one it built from the same PV replica record — and becomes a hazard the
# moment A2 is a second creator. Three runs decide the code:
#   blind      -> the adopt happens (NodeStage inherits A2's object whole)
#   validated  -> the adopt is closed and the two creators FIGHT: A2 rebuilds
#                 what validation deleted, NodeStage's own create then hits
#                 EEXIST and its 3-attempt retry gives up — "RAID bdev did not
#                 converge after 3 attempts (phantom kept re-appearing)", a
#                 string the code already has. A remedy that DELETES the other
#                 creator's object can be undone by that creator.
#   belted     -> the local-staging belt closes it by REFUSING instead, so
#                 there is no object to fight over and no cycle to enter.
# Verdict: the ensure_raid1_bdev change is defence in depth, NOT a prerequisite.
# ---------------------------------------------------------------------------
mutation_run FlintReplication FlintReplicationA2AdoptBlind.cfg "A2 adopt, unguarded (NodeStage short-circuits onto A2's composition and inherits serving/writerSet/lineage whole — members chosen by a boot-time snapshot taken while the volume was somebody else's; the F44/F46 adopt-or-mint family by a new road)" "Inv_NoAdoptOfA2Composition"
mutation_run FlintReplication FlintReplicationA2AdoptValidated.cfg "the VALIDATING fix FLAPS (its remedy is to DELETE the other creator's object, so A2 puts it back and NodeStage's create hits EEXIST — stated as an ORDER not a count, because the count form was answered with build/build/delete and proved nothing)" "Inv_NoValidateFlap"
strict_run FlintReplication FlintReplicationA2AdoptBelted.cfg "A2 adopt + local-staging belt strict, ARM SET BUT UNREACHED (RELABELLED 2026-07-30: same single cause as A2Staging — UncontrolledTgtDeath=FALSE, so over the complete graph NEITHER AgentBootReconcile NOR AssembleAdopt fires and both adopt theorems were green on a state space with no A2 composition to adopt)"
strict_run FlintReplication FlintReplicationA2AdoptArmed.cfg "A2 adopt + local-staging belt strict, ACTUALLY EXERCISED (class-3 death armed; the belt closes the adopt by REFUSING rather than deleting, so it cannot buy safety at the price of a create/delete loop — this is the run that had to show that, and now does)"
mutation_run FlintA2Probe FlintA2ProbeAdoptArmed.cfg "A2-fires non-vacuity probe for A2AdoptArmed (NECESSARY, NOT SUFFICIENT and deliberately recorded as such: it witnesses A2 firing, but a dedicated AssembleAdopt-fired probe needs a ghost this module lacks — adoptedA2 cannot serve, being false both when the adopt never runs and when it runs on a non-A2 composition, so probing it would be probing Inv_NoAdoptOfA2Composition itself. The adopt theorems are PARTIALLY gated until that ghost exists)" "ProbeA2Fires"

strict_run FlintReplication FlintReplicationRollRecordBarrier.cfg "record-only barrier strict (the implementation's barrier; belt holds safety)"
strict_run FlintReplication FlintReplicationRollWedged.cfg "wedged-restart strict (kubelet never returns; survivor stays writable)"

strict_run FlintReplication FlintReplicationRollRecordBarrier3.cfg "record-only barrier strict, 3-leg arity (audit 10i)"
strict_run FlintReplication FlintReplicationRollRecordBarrierDeep.cfg "record-only barrier strict, deep liveness (audit 10j)"

mutation_run FlintReplication FlintReplicationRollNoBelt.cfg "drain-belt mutation (DrainBelt=FALSE: the RecordBarrier silent loss, rediscoverable again)" "Inv_NoSilentLoss"

mutation_run FlintReplication FlintReplicationRollerRace.cfg "two-roller race, gate ON (deposed roller's stale drain lands — the lease cannot close it; F59 candidate)" "Inv_PlannedRollBoundedImpact"
mutation_run FlintReplication FlintReplicationRollerRaceUngated.cfg "two-roller race, no leadership (the split-process shape on the roller)" "Inv_PlannedRollBoundedImpact"

strict_run FlintReplication FlintReplicationRollerRaceFixed.cfg "drain-mutation belts strict (exclusivity + record redundancy in the CAS; no leader gate at all)"

liveness_mutation_run FlintReplication FlintReplicationMaintPark.cfg "volume-wide-parking mutation (SuppressScoped=FALSE + wedged roll: the parked standby, F43's third door)"

strict_run FlintReplication FlintReplicationMaintParkFixed.cfg "per-leg suppression strict (the parking fix; first 3-leg liveness run)"

strict_run FlintReplication FlintReplicationExpand.cfg "expansion strict (SizeGuard+SizeHeal; the F56 theorem + no-device-shrink)"

liveness_mutation_run FlintReplication FlintReplicationExpandWedge.cfg "F56 mutation (SizeHeal=FALSE: the expand x chase size livelock)"

mutation_run FlintReplication FlintReplicationExpandGuard.cfg "size-guard mutation (SizeGuard=FALSE: silent device shrink)" "Inv_NoDeviceShrink"

mutation_run FlintReplication FlintReplicationExpandShrinkReal.cfg "shipped-floor mutation (DeviceFloor=FALSE: PV-capacity belt lags the device — Block-mode shrink)" "Inv_NoDeviceShrink"

# Cutover tranche (the RWX bounce: cutover.rs plan→bounce→verify→judge).
strict_run FlintReplication FlintReplicationBounce.cfg "bounce strict (commit-time preflight + the at-stage admission; both planner arms, two failures)"

mutation_run FlintReplication FlintReplicationBounceRisk.cfg "bounce-preflight mutation (BouncePreflight=FALSE: the shipped planner reads no leg health — the manufactured outage and its hollow risk)" "Inv_NoBounceInducedRisk"

mutation_run FlintReplication FlintReplicationBounceRace.cfg "two-bouncer race, gate ON (deposed bouncer's captured plan lands; cutover has NO CAS to belt — F59's shape without F59's remedy)" "Inv_NoBounceInducedRisk"

strict_run FlintReplication FlintReplicationBounceRaceFixed.cfg "bounce-preflight strict, no leader gate at all (the belt alone carries bounce safety)"

mutation_run FlintReplication FlintReplicationBounceLoop.cfg "pointless-rebounce canary (a flag only a dead node could clear, no attempt counter anywhere — the belt does not close churn)" "Inv_NoPointlessRebounce"

# Cutover pod layer (the double-creator race: two independent creators of
# one bare pod, no mutual exclusion anywhere).
mutation_run FlintReplication FlintReplicationBouncePod.cfg "double-creator race (the liveness reconciler recreates the server INSIDE the detach wait — the bounce is silently defeated, standby stays parked)" "Inv_BounceNotSilentlyDefeated"

strict_run FlintReplication FlintReplicationBouncePodFixed.cfg "single-creator strict (ReconcilerBelt: no recreate while a bounce window is open; the volume still converges)"

mutation_run FlintReplication FlintReplicationBounceTimeout.cfg "detach-timeout door (the bouncer defeats its OWN wait: await_detached only warns — so the reconciler fix alone is insufficient)" "Inv_BounceNotSilentlyDefeated"

mutation_run FlintReplication FlintReplicationBouncePlanner.cfg "two-planner disjointness, pre-fix world (plan_cutover honours none of plan_hot_rejoin's filters — a teardown whose purpose the stage admission will refuse)" "Inv_NoDoomedBounce"

strict_run FlintReplication FlintReplicationBouncePlannerScoped.cfg "two-planner disjointness, SHIPPED world (per-leg suppression already closes it — the planner filter is NOT owed)"

# The belt's own liveness — the gap a CODE review exposed that the model could
# not express (WriterLimbo makes indefinite limbo reachable).
liveness_mutation_run FlintReplication FlintReplicationBounceStarve.cfg "unbounded-belt starvation (RefusalBounded=FALSE: a flapping writer never becomes honestly excusable, so the safety belt starves the terminal remediation forever)"

strict_run FlintReplication FlintReplicationBounceBounded.cfg "bounded-refusal strict (the shipped bound: the remediation is never starved by its own belt, at no cost in safety)"

strict_run FlintClaims FlintClaims.cfg "claims strict (two processes, Lease + marker grace; F50/F53 layer)"

# ---- the kube-DS tooth (2026-07-30). THE ANTI-CROSS-NODE GUARD. ----
# Not a claim that a readinessProbe is safe — a claim about WHICH predicate
# it may compute. The design's whole safety rests on "no cross-node term,
# ever", which was a comment a reviewer had to remember. These four make it
# MECHANICAL: any future predicate that reddens a LIVE pod fails the gate.
#
# The pair that matters is the last one. "selfLive" is self-scoped and
# carries no cross-node term — it is simply not LATCHING — i.e. it is the
# predicate a careful reviewer would write believing they had followed the
# design. It fails in 51 states.
#
# SCOPE LIMIT, STATED SO THIS IS NOT OVER-CITED: all four pin
# UncontrolledTgtDeath = FALSE. So these runs say the LATCHING predicate never
# reddens a live pod; they say NOTHING about what the latch does when the data
# path dies UNDER it after latching. It cannot re-redden — a separate
# adversarial run found the stale green in 1,496 states — which is craft rule 8
# and a TRUE property of the proposed probe, not a modelling artifact. Arming
# UncontrolledTgtDeath here would NOT settle it either: TgtDie conflates process
# death with composition destruction, so that green would be void the way the
# scalar-raidHost green was void. The honest claim is about WHICH PREDICATE may
# be computed, never that a readinessProbe is safe to ship.
#
# Lean by construction: RaidLifetimeArm/UncontrolledTgtDeath FALSE and two
# legs, because the claim is about ProbeEval alone. Carrying the raid
# lifetime pushed one arm past 18M states while contributing nothing to it —
# a cfg should carry the arms its claim needs and no more.
strict_run   FlintReplication FlintReplicationKubeToothSocket.cfg  "kube-DS tooth: shipped socket probe never reddens a live pod"
strict_run   FlintReplication FlintReplicationKubeToothLatched.cfg "kube-DS tooth: the LATCHING self-scoped predicate never reddens a live pod"
mutation_run FlintReplication FlintReplicationKubeToothVolume.cfg   "kube-DS tooth mutation (ReadyScope=volume: a CROSS-NODE term)"      "Inv_ProbeNeverReddensLive"
mutation_run FlintReplication FlintReplicationKubeToothSelfLive.cfg "kube-DS tooth mutation (ReadyScope=selfLive: self-scoped but NOT latching)" "Inv_ProbeNeverReddensLive"

# ── 2026-10-27: REPLACEMENT, RESTORE AND THE FORCED-STALE FALLBACK ──────────
#
# Four tranches from one day, each forced by a live finding on dash1 or by
# the run before it, plus one model-fidelity correction that every run
# below depends on.
#
# THE CORRECTION.  Admit's source, WarmLeg and WarmWaiting(For) now require
# a RECORD-in_sync serving leg (hot_rejoin.rs pick_source /
# select_covering_source / in_sync_sources).  Until 2026-10-27 any serving
# member qualified, so a forced-stale member (StaleFloor) could source an
# admission and mint an in_sync leg missing the tail — the model was WEAKER
# than the code, and the 3-leg gate-policy and empty-head runs reported
# losses the code cannot have.  The StaleFloor legacy runs change counts.
#
# GONE-NODE: a leg whose node is gone is re-placed and rebuilt even on a
# volume nobody stages (GoneLegRebuilt).  Shipped, the replacer took stale
# legs only and waited for an epoch; without a raid nothing marks an
# in_sync leg stale, and a never-staged volume gets no epoch — three
# lassos, one per missing part of the fix.  Widening the candidates
# unguarded swaps out the writer-set member holding the acked tail
# (GoneLoss); the guard (an in_sync writer-set member is never swapped)
# holds, served and detached, with one documented residual
# (GoneDetachedServed).
#
# GATE POLICY: the shipped F36c deadline serves a stale leg with a hollow
# risk marker (GateRolling); the policy (wait for the writer, node-gone
# evidence or the operator) holds safety and EventuallyAvailable at 2 and
# 3 legs, and GatePolicyCost is its price stated as a lasso: a Ready-but-
# wedged writer keeps the volume down until the operator acts.
#
# STAGE ENFORCEMENT + EMPTY HEADS (d788db50, reverted as d55e3ba5): the
# restore stamped empty placeholders in_sync (RestoreLoss); an epoch-less
# record lets a stale leg that missed acked writes stage in_sync
# (FreshStaleLoss, older than the restore); and the forced-stale fallback
# serves an EMPTY head — a U11 replacement on main today (EmptyHeadU11),
# a restore placeholder under the broader rule alone (EmptyHeadRestore).
# The fix the *Fixed/*Enforced runs hold, on main as 4dfd3878: record-Stale
# legs excluded at stage with no epoch precondition, the fallback skipping
# empty and half-built heads, the writer-set guard.
#
# CONSUMER NODE: the replacement ranking never excluded the consumer's
# node, and clear_head_sb (catchup.rs) refuses any catch-up onto a node
# where the volume's raid is online — a replacement placed there is never
# built (GoneConsumerNode).  Excluding the node holds (GoneConsumerFixed,
# on main as 4dfd3878);
# its price is a blocked replacement until capacity exists
# (GoneConsumerBlocked).
liveness_mutation_run FlintReplication FlintReplicationGoneDetached.cfg "gone-node, detached, shipped replacer (stale legs only: the dead in_sync leg parks forever)"
liveness_mutation_run FlintReplication FlintReplicationGoneDetachedNoGuard.cfg "gone-node, detached, widened replacer still waiting for an epoch nobody cuts"
liveness_mutation_run FlintReplication FlintReplicationGoneDetachedNoCut.cfg "gone-node, detached, no on-demand epoch cut (the replaced leg's full build has no target)"
liveness_mutation_run FlintReplication FlintReplicationGoneDetachedServed.cfg "gone-node fix's documented residual (a detached volume's dead writer-set leg is spared: only the next assembly's F36c gate can judge it)"
strict_run FlintReplication FlintReplicationGoneDetachedFixed.cfg "gone-node fix, detached (any-state candidacy + on-demand cut + writer-set guard)"
mutation_run FlintReplication FlintReplicationGoneLoss.cfg "gone-node widening UNGUARDED (swaps out the writer-set leg holding the acked tail)" "Inv_NoSilentLoss"
strict_run FlintReplication FlintReplicationGoneResurrect.cfg "gone-node fix under fallible node-gone evidence (the content invariants hold; the evidence ones are FlintReplicationResurrect.cfg's teeth)"
strict_run FlintReplication FlintReplicationGoneFixed.cfg "gone-node fix, served 3-leg breadth (every invariant and property, GoneLegRebuilt)"
liveness_mutation_run FlintReplication FlintReplicationGoneConsumerNode.cfg "consumer-node placement (the ranking picks the consumer's node; clear_head_sb refuses the build forever)"
liveness_mutation_run FlintReplication FlintReplicationGoneConsumerBlocked.cfg "consumer-node exclusion's price (no other node: ReplicaReplacementBlocked until capacity is added)"
strict_run FlintReplication FlintReplicationGoneConsumerFixed.cfg "consumer-node exclusion strict (GoneLegRebuilt with a spare and capacity re-added)"
mutation_run FlintReplication FlintReplicationGateRolling.cfg "shipped F36c deadline, rolling upgrade (serves the stale leg with a hollow risk marker)" "Inv_NoFalseRisk"
strict_run FlintReplication FlintReplicationGatePolicy.cfg "gate policy strict, 2 legs (wait for the writer, evidence or the operator)"
liveness_mutation_run FlintReplication FlintReplicationGatePolicyCost.cfg "gate policy's price (a Ready-but-wedged writer keeps the volume down until the operator)"
strict_run FlintReplication FlintReplicationGateDeadlineAvail.cfg "what the shipped deadline arm buys (EventuallyAvailable in the persistent-blackhole world)"
mutation_run FlintReplication FlintReplicationRestoreLoss.cfg "restore as in d788db50 (empty placeholders stamped in_sync: the restored data lost)" "Inv_NoSilentLoss"
strict_run FlintReplication FlintReplicationRestoreFixed.cfg "restore, narrow fix (seeded-stale excluded at stage + replacer cuts first)"
strict_run FlintReplication FlintReplicationRestoreEnforced.cfg "restore, broader stage rule (record-Stale excluded, epochs or not)"
mutation_run FlintReplication FlintReplicationFreshReplaceLoss.cfg "fresh volume, d788db50's replacer (no epochs yet: the swapped-in empty leg stages in_sync)" "Inv_NoSilentLoss"
mutation_run FlintReplication FlintReplicationFreshStaleLoss.cfg "fresh volume, narrow fix only (an epoch-less record stages a stale leg that missed acked writes)" "Inv_NoSilentLoss"
strict_run FlintReplication FlintReplicationFreshEnforced.cfg "fresh volume, broader stage rule (every invariant and the post-storm liveness)"
mutation_run FlintReplication FlintReplicationEmptyHeadU11.cfg "forced-stale fallback serves an EMPTY U11 replacement (main today)" "Inv_NoVirginServing"
mutation_run FlintReplication FlintReplicationEmptyHeadRestore.cfg "broader stage rule alone: the fallback attaches an empty restore placeholder" "Inv_NoVirginServing"
strict_run FlintReplication FlintReplicationEmptyHeadU11Fixed.cfg "fallback skips empty heads, U11 world (liveness included)"
strict_run FlintReplication FlintReplicationEmptyHeadRestoreFixed.cfg "fallback skips empty heads + broader rule, restore (the clone serves alone until the placeholders are built)"
# NOT IN THIS GATE: two strict worlds whose liveness TLC cannot finish in a
# shard — FlintReplicationEmptyHeadFreshFixed.cfg (the fallback skipping empty
# heads + the broader rule, fresh volume) and FlintReplicationGateRollingPolicy.cfg
# (the gate policy, 3-leg rolling upgrade: a writer down while another leg
# catches up).  TLC's safety pass on the first is 4 min; its temporal check
# was still running after an hour (box, 2 workers, 2026-10-27).  tla-mc 0.1.2
# compiled, model 7f12bd11, 4 workers on the box (2026-10-28): both HOLD,
# every invariant and the three properties — 828,445 distinct, depth 31, 106 s;
# 1,565,366 distinct, depth 31, 183 s.  Their safety is in the gate through
# EmptyHeadU11Fixed / EmptyHeadRestoreFixed and GatePolicy above.

# ── FlintCatchup.tla: the §5 catch-up at block-content level (2026-10-27) ───
#
# FlintReplication models content as a write-set and a cut as one event;
# FlintSnapshots gives the target no snapshots of its own.  Neither can state
# §5's argument (F75's write-up §7).  This module can: two replicas, each
# with its OWN epoch snapshots (content, allocated clusters, parent), skewed
# per-replica cuts, raid1 writes landing leg by leg, zombie writes, the
# blobstore's absorb-on-delete GC, and the catch-up exactly as catchup_stale /
# chase_standby / admit_one_standby run it.  The back-off premise (A2) is a
# ghost bound; the real T_back is wall-clock, so the selector may pick ANY
# eligible base, or none (the full build).
#
# Its first runs found two data paths in shipped code, both fixed on main
# (8da1efb5, c8f6c784):
#   * admit_one_standby's final cut is named latest+1 — the scheduler's next
#     name — and execute_cut takes EEXIST as the cut, so an aborted
#     scheduler cut's leftover on the source (older than its head) became
#     the "final" epoch and the standby was admitted without the writes after
#     it (FinalCutLeftover; fix: the strict cut, defer).
#   * F75 through the FULL BUILD: revert_head_to_empty left D's snapshots
#     under retained names, one of them cut in the detection lag with a
#     zombie write; the align took it as converged and a second failure's
#     time back-off chose it as the base (NoFullBuildReap; fix: reap the
#     retained names on the full build too).
#
# Two bounds, both complete in minutes: one failure / two writes / three
# epochs / one retained, and the two-failure bound (one write, four epochs,
# two retained) the F75 corners need.  FlintCatchupProof.tla proves the
# safety theorems for EVERY bound (TLAPS, 2026-10-28: Spec => []Inv under
# the shipped guards, PinRetention free; record and the seven controls in
# formal/results/2026-10-28-flintcatchup-tlaps/).  The Probe runs check that
# proof's inductive invariant IndInv at both bounds, and NoPinRetention
# checks it without the pin.  PinRetention is NOT a safety guard: the
# lineage-coverage check is (NoPinRetention must HOLD).
strict_run FlintCatchup FlintCatchup.cfg "catch-up strict (every §5 guard, both reaps, the strict final cut)"
strict_run FlintCatchup FlintCatchupF75.cfg "catch-up strict, two-failure bound (the second-failure corners)"
strict_run FlintCatchup FlintCatchupProbe.cfg "catch-up inductive invariant IndInv (FlintCatchupProof.tla) and the blob-chain probe"
strict_run FlintCatchup FlintCatchupProbeF75.cfg "catch-up inductive invariant IndInv, two-failure bound"
strict_run FlintCatchup FlintCatchupNoPinRetention.cfg "catch-up without the retention pin (the lineage-coverage check is the safety; the pin buys progress), IndInv included"
mutation_run FlintCatchup FlintCatchupNoBackoff.cfg "catch-up mutation (Backoff=FALSE: a base holding a zombie or missing a write)" "Inv"
mutation_run FlintCatchup FlintCatchupNoRevert.cfg "catch-up mutation (Revert=FALSE: D keeps its own tail)" "Inv"
mutation_run FlintCatchup FlintCatchupNoBaseInclusive.cfg "catch-up mutation (BaseInclusive=FALSE: the base's own delta is skipped)" "Inv"
mutation_run FlintCatchup FlintCatchupNoFinalDelta.cfg "catch-up mutation (FinalDelta=FALSE: admission on the last chase alone)" "Inv"
mutation_run FlintCatchup FlintCatchupFinalCutLeftover.cfg "SHIPPED admission (FinalCutStrict=FALSE: the final cut adopts an aborted cut's leftover)" "Inv"
mutation_run FlintCatchup FlintCatchupNoReapNewer.cfg "pre-F75 revert (ReapNewer=FALSE: a pre-failure leftover becomes a later base)" "Inv"
mutation_run FlintCatchup FlintCatchupNoFullBuildReap.cfg "SHIPPED full build (FullBuildReaps=FALSE: F75 through the full build)" "Inv"

# ── FlintLocalLeg.tla: a stale leg on the CONSUMER'S node (2026-10-28) ──────
#
# FlintReplication's consumer-node residual: a consumer that moves onto a
# stale leg's node.  catchup_stale runs F36 (head_live_consumer: nvmf
# exports with live controllers ONLY) -> revert (bdev_lvol_delete: v26.05
# unregisters with no claim check, so a configured LOCAL base is hot-removed
# from the live raid) -> clear_head_sb (any ONLINE raid on the node refuses)
# -> copy.  A record-Stale leg the forced-stale fallback serves on the
# consumer's own node is invisible to F36, and the refusal comes after the
# revert: in the detection lag (the in_sync member faulted out, its record
# not yet marked) the catch-up takes the raid's last base and the only copy
# of a write acked since (ShippedLoss); and a Stale leg under the consumer
# is never rebuilt while the pod stays (ShippedStuck).  The fix needs BOTH
# halves: the membership check before the revert (F36 reads the replica
# node's raid bases) and the precise refusal in clear_head_sb (only a raid
# holding THIS head), which must never delete the online raid.  SPDK's
# examine is a no-op on the live raid: consumer raids are superblock:false.
mutation_run FlintLocalLeg FlintLocalLegShipped.cfg "SHIPPED local stale leg (F36 blind to a local raid base; clear_head_sb refuses only after the revert)" "Inv"
mutation_run FlintLocalLeg FlintLocalLegShippedLoss.cfg "SHIPPED local stale leg, loss probe (the revert under the live raid destroys a last acked copy in the detection lag)" "Inv_NoCatchupLoss"
liveness_mutation_run FlintLocalLeg FlintLocalLegShippedStuck.cfg "SHIPPED local stale leg, liveness (any online raid on the node refuses: never rebuilt while the pod stays)"
mutation_run FlintLocalLeg FlintLocalLegPreciseOnly.cfg "precise clear_head_sb alone (after the revert, so no protection)" "Inv"
liveness_mutation_run FlintLocalLeg FlintLocalLegF36Only.cfg "F36 sees local bases, blanket clear_head_sb kept (safe, still stuck)"
strict_run FlintLocalLeg FlintLocalLegFixed.cfg "local stale leg fixed (membership check before the revert + precise clear_head_sb), 2 legs, liveness included"
mutation_run FlintLocalLeg FlintLocalLegDeleteOnline.cfg "fixed but the precise path's phantom-delete loop deletes the online raid" "Inv"
mutation_run FlintLocalLeg FlintLocalLegShipped3.cfg "SHIPPED local stale leg, 3 legs" "Inv"
strict_run FlintLocalLeg FlintLocalLegFixed3.cfg "local stale leg fixed, 3 legs (a stale leg serves only alone), liveness included"

mutation_run FlintClaims FlintClaimsNoGrace.cfg "F50 mutation (MarkerGrace=FALSE: scrub under a live window, cold admission)" "Inv_NoColdAdmission"

strict_run FlintClaims FlintClaimsNoLeader.cfg "no-leader strict (F53 world: safety never depended on the singleton)"

strict_run FlintClaims FlintClaimsNoHandOff.cfg "pre-hand-off strict (HandOff=off: a deferred post-flip marker ages out the grace; safe and convergent, the fix is a time bound)"

mutation_run FlintClaims FlintClaimsHandOffAtIntent.cfg "hand-off pre-flip mutation (HandOff=atIntent: a clockless live stale+marker is scrubbed, cold admission)" "Inv_NoColdAdmission"

mutation_run FlintClaims FlintClaimsHandOffLive.cfg "hand-off while localizing mutation (HandOff=whileLocalizing: the resume arm acts under a live owner)" "Inv_NoReconcileUnderLiveOwner"

strict_run FlintSnapshots FlintSnapshots.cfg "snapshots strict (full ordered walk, blobstore relink)"

mutation_run FlintSnapshots FlintSnapshotsSplit.cfg      "delta-split mutation (WalkFull=FALSE)"       "Inv_SessionFaithful"
mutation_run FlintSnapshots FlintSnapshotsOrder.cfg      "walk-order mutation (OrderedWalk=FALSE)"     "Inv_SessionFaithful"
mutation_run FlintSnapshots FlintSnapshotsBareDelete.cfg "bare-delete mutation (RelinkOnDelete=FALSE)" "Inv_SessionFaithful"

# ---- the pNFS truncate gate (2026-07-31). ----
# The one correctness invariant the pNFS layer holds in its OWN hands: the
# window between the MDS stub's size changing and N data servers being cut.
#
# READ THIS BEFORE CITING ANY RUN BELOW. The gate's own theorem holds. The
# theorem that matters to a user — no client is ever SERVED content past the
# MDS size — still does NOT hold on shipped code, and the shipped cfg
# deliberately does not list it. Audit C1/C2/C3 (malformed recall, scored as
# an ack) and C6 (non-atomic grant) are FIXED; what remains is that
# server-side revocation cannot bind a client the recall never reached. C5 is
# fixed, so a session's other bound transports are now tried, but a client with
# no live back-channel at all is still unreachable — that needs the DS to
# refuse, not the MDS to ask. See
# spdk-csi-driver/docs/f65-truncate-does-not-recall-held-layouts.md.
strict_run   FlintTruncate FlintTruncate.cfg               "truncate gate strict, SHIPPED — Theorem 1 only (Inv_NoStaleServe is NOT claimed; see the cfg)"
mutation_run FlintTruncate FlintTruncateBlindClear.cfg     "blind-clear mutation (GateClearGuarded=FALSE: a shallower confirm lifts a deeper cut's mark)" "Inv_ClearImpliesFlushed"

# The REFUTED half. Keeping the min looks like the other load-bearing piece and
# is not: overwriting only ever RAISES the mark, and the mark can only rise on a
# SETATTR that also raised the size, so the exposure is unreachable. Kept as a
# run so the claim cannot be quietly re-asserted later.
strict_run   FlintTruncate FlintTruncateMarkOverwrite.cfg  "min-keeping refutation (MarkKeepsMin=FALSE still holds — safety is carried by clear_truncate_dirty_if alone)"

# Three INDEPENDENT ways Inv_NoStaleServe is lost. Each isolates one cause, so
# fixing one and watching its run go green is a real signal rather than a
# guess. All three must keep FAILING until their cause is repaired.
mutation_run FlintTruncate FlintTruncateHeldLayout.cfg     "F65 itself (RecallOnTruncate=FALSE: no recall at all, so the gate covers only clients without a layout yet)" "Inv_NoStaleServe"
mutation_run FlintTruncate FlintTruncateLostRecall.cfg     "unreached-recall residual (RecallReaches=FALSE: server-side revocation does not bind a client the callback never reached; C5 is fixed so a session's other transports are tried, but a client with NO live back-channel still cannot be bound)" "Inv_NoStaleServe"
mutation_run FlintTruncate FlintTruncateGrantRace.cfg      "audit C6 REGRESSION (PublishRecheck=FALSE: without the publish-time recheck a grant escapes both the gate and the recall snapshot)" "Inv_NoStaleServe"

# The TARGET state, not the current one. What closing F65 requires, stated as a
# green so the remaining work has a specification. Cite it as a goal; citing it
# as a property of shipped code would be exactly the mistake the audit caught.
strict_run   FlintTruncate FlintTruncateNoStaleServe.cfg   "truncate target state (recall fires AND is honoured AND the publish rechecks) — Inv_NoStaleServe holds"

# ---- the block-layout extent allocator, tranche 1 (2026-08-09). ----
# docs/plans/pnfs-block-layout-design.md §9. Models code that DOES NOT EXIST
# YET — the module and its runs come first, and the allocator must be
# implemented against them. The theorem is the WRITE: a block-layout client
# holds raw LBAs and writes them with the MDS nowhere on the path, so a stale
# holder after reuse corrupts the NEW owner's bytes. Both stale theorems are
# deliberately absent from the shipped cfg (FenceReaches=FALSE until spdk-tgt
# reservation enforcement is proven on real hardware — LostFence is the run
# that keeps that honest), exactly the FlintTruncate.cfg pattern.
#
# TRANCHE-1 FINDING, made before any code: the design's grant-side belts
# (PublishRecheck / RecallBlocksGrant) CANNOT close the grant-vs-reclaim
# races — a grant published after the reclaim's holder snapshot escapes it,
# and the reclaim can complete-and-free between that grant's insert and any
# recheck. Nothing at grant-time can see a freed block either (the free
# destroys the very rows the transaction validates against). Safety belongs
# to the FREE side: the free transaction re-validates the grants table
# (FreeRevalidates). StaleSnapshotFree pins the refuted sketch permanently,
# MarkOverwrite-style; the grant-side arms return in a liveness tranche as
# progress belts.
strict_run   FlintExtents FlintExtents.cfg "extents shipped-design strict (all belts ON incl. FreeRequiresDelivered and the merge arm — both stale theorems claimed in the fences-CAN-fail world with quiescent-merge gen coarsening live; FenceReaches stays FALSE because the code's preempt arm is best-effort)"
mutation_run FlintExtents FlintExtentsMergeHeld.cfg "merge-quiescence mutation (MergeChecksHolders=FALSE: the merge coarsens gen under a live unfenced grant — the exact clause of Inv_RecallCompletesBeforeReuse, and why the code's merge window demands ZERO grant rows on every row it swallows)" "Inv_RecallCompletesBeforeReuse"
strict_run   FlintExtents FlintExtentsMergeMin.cfg "merge gen-choice A/B (MergeTakesMin=TRUE, full theorem stack: GREEN = the machine-checked REDUNDANCY verdict — under quiescence + the shipped belts the merged-gen choice is safety-irrelevant at block granularity; the code keeps MAX as free-list monotonicity hygiene, a cross-incarnation property this representation cannot state)"
mutation_run FlintExtents FlintExtentsReuseUnderGrant.cfg "reuse-under-grant mutation (RecallBeforeReuse=FALSE: the F65-of-extents — freed under a live grant, re-granted, and the old holder's raw NVMe write lands in the new owner's bytes)" "Inv_NoStaleExtentWrite"
mutation_run FlintExtents FlintExtentsGrantOverlap.cfg "grant-overlap mutation (GrantsExclusive=FALSE: §8's PK-does-not-police-overlap landmine — two two-step windows race to one free block and both publish)" "Inv_NoConflictingGrants"
mutation_run FlintExtents FlintExtentsStaleSnapshotFree.cfg "stale-snapshot-free mutation (FreeRevalidates=FALSE: THE TRANCHE-1 FINDING — the doc's original grant-side-belts-only design, refuted and pinned; the free trusts the reclaim's start-time holder snapshot and frees under a grant the snapshot never saw)" "Inv_RecallCompletesBeforeReuse"
mutation_run FlintExtents FlintExtentsLostFence.cfg "lost-fence A/B (FreeRequiresDelivered=FALSE, otherwise the shipped constants: a fence that silently fails to land while the MDS frees anyway — the single-flag mutation licensing the shipped cfg's graduated theorems, pinned permanently)" "Inv_NoStaleExtentWrite"
mutation_run FlintExtents FlintExtentsTgtAmnesia.cfg "tgt-amnesia mutation (PersistReservations=FALSE with FenceReaches=TRUE: §5's 'PTPL is mandatory' with teeth — the fence lands, spdk-tgt restarts, the exclusion dies with the process, single-flag attributable)" "Inv_NoStaleExtentWrite"
strict_run   FlintExtents FlintExtentsTarget.cfg "extents TARGET state (FenceReaches + PTPL on top of the shipped belts: both stale theorems hold) — cite as a goal ONLY; as a property of shipped code it would be exactly the mistake the F65 audit caught"

# Non-vacuity probes (the A2Probe standing rule: no strict green is citable
# without a paired probe TLC must VIOLATE, and a probe names the ACTION via a
# single-writer ghost, never the situation).
mutation_run FlintExtentsProbe FlintExtentsProbeReuse.cfg "extents reuse probe (GrantInsert really re-cycles a previously-owned block in the shipped state space — without this the strict green could mean nothing was ever reused)" "ProbeReuseFires"
mutation_run FlintExtentsProbe FlintExtentsProbeFence.cfg "extents fence probe (Fence really executes — a state space where every holder politely returns never exercises the machinery the module exists for)" "ProbeFenceFires"
mutation_run FlintExtentsProbe FlintExtentsProbeRestart.cfg "extents tgt-restart probe (TgtRestart really occurs in the shipped world, so the strict green holds ACROSS a restart and TgtAmnesia is an A/B over one flag, not over reachability)" "ProbeTgtRestarts"
mutation_run FlintExtentsProbe FlintExtentsProbeResnapshot.cfg "extents resnapshot probe (the retry re-read really finds holders the snapshot missed — the exact world FreeRevalidates refuses frees in; without this its green is a statement about a disabled guard)" "ProbeResnapshotGrows"
mutation_run FlintExtentsProbe FlintExtentsProbeDelivered.cfg "extents delivered-free probe (ReclaimComplete really frees blocks a fenced+CONFIRMED holder still held in the graduated shipped world — without this the shipped green could be the quarantine world wearing the flip's label)" "ProbeDeliveredFreeFires"
mutation_run FlintExtentsProbe FlintExtentsProbeMerge.cfg "extents merge probe (Merge really coarsens — unequal gens, quiescent blocks — in the shipped state space; without this the merge-armed green says nothing about merging)" "ProbeMergeFires"

# ---- extents tranche 2 (2026-08-09, same day): LAYOUTCOMMIT, size, scrub. ----
# Behind CommitEnabled=FALSE in every tranche-1 cfg — bit-identical by
# construction, VERIFIED by distinct-count match on the flagship (1,958,126
# before and after). Three more spec corrections, same species as tranche 1's
# (a harm the mechanism cannot produce, or a predicate legal behaviour
# violates): SizeCommitCoupled is TRANSACTIONAL (hole-filling makes the
# sketched state predicate false on legal behaviour); ForgedCommit violates
# its own theorem, never NoStaleExtentWrite (a commit writes no bytes);
# BlindCommit is renamed BlindProvision (the hazard is scrub-at-allocation —
# deleted-data resurrection, not cross-tenant: reuse is intra-volume).
# AND ONE SELF-CORRECTION: adding the committed state broke tranche 1's
# GrantInsert `occupied` predicate ("provisional /\ held" stopped seeing
# committed-and-held blocks — two live grants overlapped in 6 states); a
# predicate enumerating states goes stale the day the state set grows, so it
# now reads "not free /\ held". The Rust transaction had it right already.
strict_run   FlintExtents FlintExtentsCommit.cfg "extents commit strict (CommitEnabled + all three commit belts on the shipped base: size never advances without its range promotion, no invalid commit applies, no fresh provisional extent serves a prior incarnation's bytes)"
mutation_run FlintExtents FlintExtentsUngatedSize.cfg "half-stub mutation (CommitGatesSize=FALSE: the size half of LAYOUTCOMMIT lands while the range half refuses — F67's silent-zeros lineage, and exactly what shipping the size path before the extent path would produce)" "Inv_SizeCommitCoupled"
mutation_run FlintExtents FlintExtentsForgedCommit.cfg "forged-commit mutation (CommitChecksGen=FALSE: reservations fence only the NVMe data path, the NFS control path stays open, and an unvalidated LAYOUTCOMMIT promotes extents the committer no longer owns)" "Inv_NoForgedCommit"
mutation_run FlintExtents FlintExtentsBlindProvision.cfg "unscrubbed-provision mutation (ProvisionalInvisible=FALSE: a fresh INVALID extent on a reused range still carries the previous incarnation's bytes — deleted-data resurrection; the code belt is extent_alloc's needs_scrub contract)" "Inv_NoPriorOwnerDisclosure"
mutation_run FlintExtentsProbe FlintExtentsProbeCommit.cfg "extents commit probe (LayoutCommit really executes in the commit-strict world)" "ProbeCommitFires"
mutation_run FlintExtentsProbe FlintExtentsProbeCommitAfterReturn.cfg "commit-grace probe (a LAYOUTCOMMIT validated through graceG — the client returned its layout first, which is what Linux does)" "ProbeCommitAfterReturn"
strict_run   FlintExtentsProbe FlintExtentsNoCommitGrace.cfg "commit-grace A/B (CommitGraceEnabled=FALSE reproduces the shipped-until-2026-08-11 world: no behaviour can reach a commit-after-return, so the probe HOLDS — this is what makes the probe run above mean something)"
mutation_run FlintExtents FlintExtentsQuarantineBlindRelease.cfg "quarantine-sweep A/B (QuarantineChecksDelivered=FALSE: the sweep hands a PARKED range back to the allocator without re-checking that its remembered holders are confirmed-excluded — LostFence's corruption arriving by the other door, the free correctly refused at reclaim time taken later without the check)" "Inv_NoStaleExtentWrite"
mutation_run FlintExtents FlintExtentsQuarantineVisible.cfg "quarantine-isolation A/B (QuarantineIsolated=FALSE: the parked range keeps its extents row instead of moving to the third table, so it looks like an ORPHAN — allocated, no live holder — and the grant path re-hands it to a new owner at its old generation. THE ANSWER TO CONSTRAINT 5: the trace that was filed as an open hole in the two-step grant window was the model's abstraction, not the design's)" "Inv_RecallCompletesBeforeReuse"
mutation_run FlintExtentsProbe FlintExtentsProbeQuarantineRelease.cfg "quarantine-sweep probe (a PARKED range really is released once its exclusion is confirmed — without this the shipped green is compatible with nothing ever being quarantined, or nothing ever swept: the leak wearing the sweep's label)" "ProbeQuarantineReleaseFires"
mutation_run FlintExtentsProbe FlintExtentsProbeTruncate.cfg "extents truncate probe (TruncateStart really executes — and with it the committed-block reclaim path it alone unlocks)" "ProbeTruncateFires"

# ---- admission tranche (2026-08-10): the same-node zombie, machine-checked.
# FlintAdmission.tla models the block-layout ADMISSION layer around the lease
# sweep: per-Host-NQN allow-list, durable fence records, the volume-wide
# EA-RO, and the sweep's fence -> delivered-gated revoke -> auto-unfence.
# The tranche's job is to state EXACTLY which assumption carries safety after
# the auto-unfence reopens the door: the shipped green (same-host successor,
# door wide open) rests on ClientHonorsLease — the kernel discarding layout
# state at lease expiry, which every userspace write must traverse.  The
# Zombie run is the documented same-node residual AS A COUNTEREXAMPLE (a
# frozen-past-its-lease client writes a successor's re-granted extent);
# CrossHost proves the eviction barrier real at per-host granularity even
# against that client.  Scope limits (sweep path only; no zombie
# self-re-admission; always-evict coarsening) are argued in the module head.
strict_run   FlintAdmission FlintAdmission.cfg "admission strict (shipped world: client honours lease, same-host successor — the door is open and the invariant holds anyway)"
mutation_run FlintAdmission FlintAdmissionZombie.cfg "same-node zombie mutation (ClientHonorsLease=FALSE + same-host readmit: the sweep's auto-unfence + NQN re-admission lets a frozen client's stale mapping write the successor's extent — THE residual, machine-checked)" "Inv_NoStaleDeviceWrite"
strict_run   FlintAdmission FlintAdmissionCrossHost.cfg "admission cross-host strict (ClientHonorsLease=FALSE but the successor is elsewhere: the per-host eviction barrier alone holds the line)"
mutation_run FlintAdmission FlintAdmissionProbeSweep.cfg "admission sweep probe (the fence->revoke chain really runs in the shipped state space)" "ProbeSweepFires"
mutation_run FlintAdmission FlintAdmissionProbeReadmit.cfg "admission readmit probe (the same-host door is really walked through post-sweep — the shipped green exercised the exact door the Zombie run proves dangerous)" "ProbeReadmitFires"

# ---- the block-tier serving-composition machine (2026-08-12). ----
# docs/plans/pnfs-block-layout-design.md §12 "Replication for the block
# tier".  Models code that DOES NOT EXIST YET — the 17-agent replication
# review's verdict was that SPDK raid1 is the disk arm only, and the missing
# arbiter is an MDS-CAS'd serving-target record [epoch, composer] enforced at
# the survivor's leg-export, the composer's serving lease, and the export
# mouth.  The victim class FlintReplication has no vocabulary for is modelled
# here: pNFS block clients holding DIRECT nvme-tcp sessions to a composer the
# MDS cannot reach ("part" is MDS-unreachable, client-reachable — the
# fallible dead-vs-partitioned verdict is built into PromoteCAS's guard).
#
# FOUR FINDINGS BEFORE ANY CODE (module header carries the full argument):
# (1) eviction must not precede the lease horizon (severing a still-acking
# zombie's fan-in manufactures silent loss — the order is CAS -> horizon ->
# evict -> assemble -> replay -> redirect); (2) the review's three-arm
# arbiter had no answer to a DEGRADED-WINDOW failover — electing the stale
# leg discards every acked solo write, so promotion needs ElectInSync +
# DegradeBarrier (FlintReplication's GateStrict + RecordBarrier arriving at
# the serving-target record; stock raid1 acks on any-one-leg and records the
# miss async, bdev_raid.c:705-718, 2440-2444, so flint interposes on leg
# failure); (3) an epoch-valid fence confirmation is not yet a free license —
# the deposed composer's fan-in still reaches the surviving leg until
# assembly, under the COMPOSER'S inter-tgt hostnqn no per-client preempt can
# distinguish (FreeWaitsActive); (4) the review's "delivered_unix keyed by
# epoch" is the WRONG ENFORCEMENT POINT — a legally-freed range's victim
# re-attaches to the survivor unfenced because PTPL never travels, and no
# keying closes a free that was legal when it happened.  The belt is the
# export MOUTH (FenceReplayOnAssemble: allow-list = admissions minus fenced,
# converged before the listener exists, fail-closed), and under it the
# keying is machine-checked redundant (EpochKeyedToo explores the IDENTICAL
# distinct-state graph as the shipped strict cfg (128,939 after tranche 3's
# lease correction; 102,962 when first proven) — the guard is never the
# deciding guard anywhere).
strict_run   FlintComposition FlintComposition.cfg "composition strict (all belts on, DeliveredEpochKeyed=FALSE as shipped: one full failover with a fallible verdict, a zombie composer, direct-session clients, and every theorem holding)"
strict_run   FlintComposition FlintCompositionEpochKeyedToo.cfg "composition epoch-keyed A/B (DeliveredEpochKeyed=TRUE, full theorem stack: GREEN = the machine-checked REDUNDANCY verdict — with the fence replay at the export mouth and the free waiting on ActiveNew, the review's schema refinement changes nothing; identical distinct-state count is the receipt)"
mutation_run FlintComposition FlintCompositionSkew.cfg "synchrony-axiom price (DeadmanCertain=FALSE: the late self-suspend serves stale READS after the survivor is active — writes already contained by eviction + the degrade barrier; the documented residual of leasing without consensus)" "Inv_NoStaleServe"
mutation_run FlintComposition FlintCompositionLegGate.cfg "eviction mutation in the skew world (LegAdmissionGate=FALSE where the deadman can be late — the base world is where eviction stops being redundant: the zombie fans an innocent write INTO the serving leg; with eviction ON divergence is unreachable there, which is the attribution)" "Inv_NoDivergentServing"
mutation_run FlintComposition FlintCompositionDeadman.cfg "dead-man mutation (DeadmanGate=FALSE: the partitioned composer serves an abandoned lineage FOREVER — the local leg and the read path are what no admission gate can reach, and why the arbiter is three parts)" "Inv_NoStaleServe"
mutation_run FlintComposition FlintCompositionAssembly.cfg "record-is-the-only-door mutation (RecordAssemblyOnly=FALSE: the healed composer's reconciler re-converges the same subnqn+NGUID over the stale leg and serves it — the review's 'nothing tears down A's export' finding as a counterexample)" "Inv_NoStaleServe"
mutation_run FlintComposition FlintCompositionElectStale.cfg "election-gate mutation (ElectInSync=FALSE: the degraded-window failover — promote the leg the record already knows is stale and the assembly discards every acked solo write; with the gate ON the volume waits for the good leg instead, availability spent on durability)" "Inv_NoDoomedAck"
mutation_run FlintComposition FlintCompositionDegradeBlind.cfg "mark-then-degrade mutation (DegradeBarrier=FALSE = stock raid1's actual ack path: the un-marked solo ack leaves the election gate reading insync for a leg already missing acked bytes — the barrier is what makes ElectInSync's data honest)" "Inv_NoDoomedAck"
mutation_run FlintComposition FlintCompositionFreeEarly.cfg "free-waits-active mutation (FreeWaitsActive=FALSE: an epoch-current, honestly-keyed confirmation licenses a free in the CAS-to-assembly interregnum, and the victim's writes arrive at the surviving leg under the composer's inter-tgt hostnqn)" "Inv_NoStaleExtentWrite"
mutation_run FlintComposition FlintCompositionNoReplay.cfg "fence-replay mutation (FenceReplayOnAssemble=FALSE: a client fenced, confirmed and LEGALLY freed at epoch 1 re-attaches to the survivor unfenced — PTPL never travels, and no delivered-keying closes a free that was legal; the belt is the export mouth, fail-closed)" "Inv_NoStaleExtentWrite"
mutation_run FlintComposition FlintCompositionProbeFailover.cfg "composition failover probe (a COMPLETE promotion — CAS, horizon, evict, assemble — really occurs in the strict state space; without this every green could mean the guards deadlock it)" "ProbeFailoverCompletes"
mutation_run FlintComposition FlintCompositionProbeZombie.cfg "composition zombie probe (a deposed composer really accepts a write — the divergence green means 'contained', not 'never fired')" "ProbeZombieWriteReachable"
mutation_run FlintComposition FlintCompositionProbeFree.cfg "composition post-failover free probe (a fenced holder's range really is freed and re-granted after a failover under every belt — the quarantine tranche's vacuity lesson, not repeated)" "ProbePostFailoverFreeReachable"

# ---- composition tranche 2 (2026-08-12, same day): record-driven
# rebuild/rejoin, behind RejoinEnabled — every tranche-1 cfg's state space
# verified BIT-IDENTICAL at the then-flagship count (102,962 twice; the
# count moved to 128,939 when tranche 3 corrected the lease semantics).
# members becomes real state, MaxEpoch=3 makes the record machine's round
# trip reachable, and the sticky stale marks from tranche 1 earn their one
# clearing door.  Three belts, each a FlintReplication shape arriving at the
# serving record: RecordRejoinOnly (stale clears only via record-driven
# rebuild — the mutation is auto-examine seq arbitration declaring a leg
# clean with no copy, corrupting the bookkeeping the honest election gate
# reads); UncleanResync (the write-hole belt: stock raid1 reassembles
# equal-seq DIVERGENT legs as clean equals with no resync, bdev_raid.c:
# 3390-3396, and the code cannot see divergence — only "died serving" — so
# an unclean composer death comes back solo, peer stale, rebuild-only);
# AncestryGuard (the RejoinGuard transfer: the delta-rejoin door opens only
# for a leg provably AT its cut, because the delta copies the SOURCE'S
# dirty regions and cannot erase bytes the target wrote alone).  New
# theorem Inv_NoSplitRead: no read served through divergent member legs
# (raid1's least-loaded balancer coin-flips those, raid1.c:227-233).
# RebuildStart doubles as the epoch-checked leg-admission grant.  The full
# rebuild is flint-driven and sparse-aware per §12's decided engine —
# raid1's allocation-blind full-arena process is never the copy.
strict_run   FlintComposition FlintCompositionRejoin.cfg "composition tranche-2 strict (RejoinEnabled, MaxEpoch=3: torn deaths, rebuilds, both rejoin doors and the full fail-back round trip, every theorem incl. NoSplitRead holding over the complete 468k-state graph)"
mutation_run FlintComposition FlintCompositionSelfRejoin.cfg "self-rejoin mutation (RecordRejoinOnly=FALSE: auto-examine wins seq arbitration and declares the stale leg clean — no copy — so the honest election gate elects it in good faith and its assembly discards the survivor's acked bytes; never let auto-examine arbitrate, now with teeth)" "Inv_NoDoomedAck"
mutation_run FlintComposition FlintCompositionUncleanBlind.cfg "write-hole mutation (UncleanResync=FALSE = stock raid1 crash recovery: equal-seq divergent legs reassemble as clean equals and the balancer read-flaps LAYOUTCOMMIT-confirmed bytes — the belt is flint's conservative died-serving => solo+rebuild, because no code can see the divergence itself)" "Inv_NoSplitRead"
mutation_run FlintComposition FlintCompositionAncestryBlind.cfg "delta-ancestry mutation (AncestryGuard=FALSE: the incremental rejoin door opened to a leg with bytes of its own — the delta brings the source's dirty regions and leaves the target's divergence live in the composition; the RejoinGuard transfer, and why delta-rejoin needs the admission-gate provenance proof)" "Inv_NoSplitRead"
mutation_run FlintComposition FlintCompositionProbeRejoin.cfg "composition rejoin probe (a stale leg really re-enters the composition — without this every NoSplitRead green is compatible with nothing ever rejoining)" "ProbeRejoinCompletes"
mutation_run FlintComposition FlintCompositionProbeTorn.cfg "composition torn-death probe (the write hole really occurs in the checked space — separates 'contained' from 'never happened')" "ProbeTornReachable"
mutation_run FlintComposition FlintCompositionProbeFailBack.cfg "composition fail-back probe (the record machine's full round trip: promote away, rebuild record-driven, lose the survivor, promote BACK to an in-sync mark EARNED by a completed rebuild)" "ProbeFailBackCompletes"

# ---- composition tranche 3 (2026-08-12, same day): LIVENESS. ----
# SpecLive puts WF on exactly the components that are retried loops in the
# design (the reconcile pipeline, lease timers, rebuild driver) plus the
# redirect actor; every antecedent is conditioned on the exhausted crash
# budget (post-storm progress — under a budget "transiently down forever"
# is unrepresentable, the WriterLimbo lesson).  THE TRANCHE'S FINDING, both
# halves from counterexamples: THE LEASE BELONGS TO THE EPOCH, NOT THE
# NODE.  (a) Renewal is record-conditioned — the first strict-liveness
# lasso was a deposed composer RECOVERING and re-arming its lease, leaving
# eviction waiting on a horizon that never comes and promotion wedged with
# every process healthy.  (b) Assembly IS the lease grant — fixing (a)
# alone let a composer serve on a lease that lapsed under an earlier
# epoch, and when IT was deposed, promotion read that ancient lapse as an
# already-passed horizon and assembled over a still-serving zombie
# (Inv_NoStaleServe caught it in the safety re-run).  The lease names
# (volume, epoch, composer): Assemble writes it, renewal validates against
# the record, and the deadman horizon is that lease's lapse — never a
# node-liveness heartbeat.  The lease correction legitimately moved the
# flagship counts (see the tranche-1/2 comments above).
strict_run FlintComposition FlintCompositionLive.cfg "composition liveness strict (SpecLive: promotion completes to an in-sync survivor, fences confirm against the current composition, clients re-attach, stale legs rejoin — all in the post-storm quiet, 287k states)"
liveness_mutation_run FlintComposition FlintCompositionNoActor.cfg "no-redirect-actor mutation (SpecNoRedirect withholds exactly one obligation — the actor the review found does not exist: the csi-node session record replays the dead traddr with a deliberate 'No MDS call' — and TLC produces the parked-client lasso; ClientEventuallyRedirected is the actor's acceptance test when it gets built)"
liveness_mutation_run FlintComposition FlintCompositionStaticTraddr.cfg "static-traddr mutation (PreemptFollowsRecord=FALSE = the shipped constructor-traddr shape, block_export.rs:55-59: after a failover every preempt dials the dead node forever, delivered stays 0, and every parked range the quarantine sweep guards stays parked — the review's FORWARD livelock as a lasso, and the target-registry requirement with teeth)"
liveness_mutation_run FlintComposition FlintCompositionWaitsPrice.cfg "election-wait price (REQUIRED TO FAIL with shipped constants: PromotionCompletesUnconditional drops the in-sync conjunct and TLC bills ElectInSync — a degraded volume whose composer then partitions is DOWN until that composer recovers, availability spent on durability; the operator override is the undesigned LastResortServe analog)"

# FlintComposition TRANCHE 4 (2026-08-14) — THE WITNESS.  The
# implementation found the record this module CAS's does not exist
# (9fcdd05: MDS shards share nothing, so every fact a survivor's election
# reads lives in the dead composer's sqlite), and the arbiter fork was
# decided for the etcd witness — at which point the module's own history
# became the argument: tranches 1-3 had ALWAYS modelled a store both
# targets reach independently of each other's health, which sqlite on one
# of them cannot be and etcd rv-CAS can.  The tranche adds the witness's
# REACHABILITY (apiCut — a target loses the control plane; peerCut — the
# tgt<->tgt wire cut with both nodes healthy, the symmetric partition
# that refuted peer-arbitrated leases) and lets TLC referee the fork:
# the Witness strict green carries the serialization argument (both
# sides race to the witness, whoever lands second is refused), LocalMark
# is peer-arbitration's degraded window as a counterexample, FenceLocal
# corrected the decision's own first scoping (fence IDENTITIES must be
# witness-carried; the enforcement lane stays sqlite-local and
# witness-free), and ProbeBill collects the availability cost the
# decision signs up for.  The first LiveWitness run FOUND A PROTOCOL
# HOLE in the tranche itself — a healthy composer suspended by an API
# outage had no road back after the heal — which forced ResumeServing
# (the un-suspend), whose implementation half was already written into
# the lease commit ("a successful renewal is what repairs the expiry").
strict_run   FlintComposition FlintCompositionWitness.cfg "composition tranche-4 strict (the witness world: apiCut + peerCut live, every belt on, all six theorems over the complete cut graph — incl. the symmetric-partition race the witness serializes)"
mutation_run FlintComposition FlintCompositionLocalMark.cfg "local-mark mutation (MarkAtWitness=FALSE: the degrade's stale mark lands in the composer's own record — available exactly when the witness is not, which is the temptation and the whole peer-arbitration design — and the election reads a witness that was never told; the arbiter fork's refutation as a run)" "Inv_NoDoomedAck"
mutation_run FlintComposition FlintCompositionFenceLocal.cfg "fence-locality mutation (FenceAtWitness=FALSE = the decision's first scoping: fence rows live only in the home shard, the survivor's fail-closed replay reads an EMPTY table, and the fenced victim re-attaches — the NoReplay counterexample arriving through fact locality with the belt armed)" "Inv_NoStaleExtentWrite"
mutation_run FlintComposition FlintCompositionWitnessDeadman.cfg "dead-man in the pure-partition world (DeadmanGate=FALSE at MaxCrashes=0: a cut cable condemns the composer, the witness seats its peer, and with no dead-man the refusal never becomes a suspension — an abandoned lineage served with every process healthy)" "Inv_NoStaleServe"
mutation_run FlintComposition FlintCompositionProbeCutFailover.cfg "composition pure-partition failover probe (a COMPLETE failover really runs at MaxCrashes=0, driven by nothing but a peer cut — the new axis's non-vacuity; without it every cut-world green is compatible with cuts never enabling anything)" "ProbeCutFailoverCompletes"
mutation_run FlintComposition FlintCompositionProbeMarkFirst.cfg "composition mark-first race probe (the OTHER order of the symmetric-partition race: the composer's stale mark lands at the witness while the seat still reads epoch 1, and the peer's election is refused by ElectInSync in good faith — only this probe plus CutFailover together license the 'both orders explored' claim)" "ProbeMarkFirst"
mutation_run FlintComposition FlintCompositionProbeBill.cfg "composition witness bill probe (the etcd decision's availability cost COLLECTED by TLC at MaxCrashes=0: a healthy composer suspended because only its path to the witness failed — the WaitsPrice pattern in probe form; the TTL is the knob, replicas=1 never pays)" "ProbeHealthySuspend"
strict_run   FlintComposition FlintCompositionLiveWitness.cfg "composition tranche-4 liveness strict (SpecLiveW = SpecLive + cuts HEAL: all four progress theorems hold with a cut in the world — promotions, rebuilds, fences and redirects all complete after the control plane returns; the run whose first execution forced ResumeServing)"
liveness_mutation_run FlintComposition FlintCompositionNoWitness.cfg "no-witness mutation (SpecLive withholding exactly the heal obligation = the shipped two-sqlite world, where a witness that never heals is a witness that never existed: the survivor is healthy, in-sync, client-reachable and witnessless, and promotion parks forever — the 9fcdd05 finding as a lasso, the NoActor pattern)"

# ── FlintShareDisk.tla — the operator's ladder over one share's PVC ────
#
# Two features now destroy or resize a volume (hibernate; reprovision-on-
# shrink) and a third changes the size under both (auto-expand), driven by
# a level-triggered reconciler against a hub that can die, a front door
# that stamps wakes, and a user editing spec. The kind drill samples one
# interleaving per leg; this enumerates them.
#
# What it established that review did not: the rpoClean poll is NOT what
# makes the delete safe — the DRAIN is. Dropping the poll gate with the
# drain intact loses nothing, so there is deliberately no NoVerify run
# (a mutation that cannot lose proves nothing).
strict_run FlintShareDisk FlintShareDisk.cfg "share-disk strict breadth (drain-before-delete, verify, oscillation + adopt guards ON: no unverified delete, no discarded shrink, no adopted delete)"
strict_run FlintShareDisk FlintShareDiskLive.cfg "share-disk liveness (a started rebuild reaches Active on a claim at the requested size)"
mutation_run FlintShareDisk FlintShareDiskVacuity.cfg "share-disk VACUITY PROBE (required-fail: a rebuild must be reachable, or every rebuild theorem passes by never firing — the first config of this module did exactly that)" "NoRebuildEverHappened"
mutation_run FlintShareDisk FlintShareDiskNoDrain.cfg "share-disk drain mutation (DrainFirst=FALSE: delete as soon as replicas hit zero, without waiting the pod out — a live project's unflushed bytes go with the claim)" "Inv_NoUnverifiedDelete"
mutation_run FlintShareDisk FlintShareDiskNoGuard.cfg "share-disk oscillation mutation (GuardOscillation=FALSE: auto-expand grows the rebuild straight back, so the outage bought nothing and the user's shrink was silently discarded)" "Inv_ShrinkHonoured"
mutation_run FlintShareDisk FlintShareDiskNoAdoptGuard.cfg "share-disk adopted mutation (AdoptGuard=FALSE: a claim the operator never created is deleted by the rebuild path)" "Inv_NeverDeleteAdopted"
liveness_mutation_run FlintShareDisk FlintShareDiskAbortOnWake.cfg "share-disk abort mutation (AbortOnWake=TRUE = hibernation's behaviour: a front door keepaliving on its own cadence cancels the rebuild forever, and the share sits on the disk it was told to shrink)"

# ── FlintTierEpoch.tla — the flint-lite S3-tier volume epoch (A8) ──────
# Model-after-code-after-drill: L2 step 7 shipped (f9bc737), chaos phases
# A/B/H drilled it live, THEN this module enumerated what the drills
# sample.  The store CAS semantics come from store/memory.rs, which the
# real-S3 acceptance gate holds equal to S3.  Theorems: the claim-time
# MPU abort-sweep fences every assembly that exists when the sweep RUNS
# (its first strict counterexample corrected the module itself: the
# acquire and the sweep are separate store requests, so the guarantee
# starts when the sweep returns, not at the CAS); token rotation makes a
# renewing holder undeposable (real-S3 gate bug 1 as a mutation); the
# heartbeat's 412 fence bounds every stale-publish window (liveness).
# The ProbeStale run is a required-fail RESIDUAL of the shipped protocol
# (the phase-H wake-up window stated exactly: a deposed create has no
# base etag for CAS to fence).  The successor-overwrite class BEGAN as
# the second probe and FORCED A CODE FIX the same day: TLC found two
# routes sharper than the drill intuition — the 412 rediscovery arm
# adopting the successor's etag, and a FRESH-world hub frozen mid-claim
# whose wake-up import ingests the successor's etag so its first flush
# lands with a SUCCEEDING condition (no 412 ever fires).  The fix is
# two-legged (flush.rs successor_check: a stamp above ours store-
# verifies then fences, and a FABRICATED stamp — store still ours —
# keeps local-wins so outside writers cannot crash-loop a healthy hub;
# epoch.rs startup_reverify: serve() refuses to proceed past a store
# epoch ahead of the claim).  Inv_NoSuccessorOverwrite is now a STRICT
# THEOREM and the NoStampCheck mutation preserves the pre-fix
# counterexample as the regression test.  Two documented non-runs, per
# the dropped-5q rule (a mutation that cannot lose proves nothing): the
# pre-publish guard consult (its necessity is timing — ProbeStale shows
# the window open with it on) and the quiet-wait seize (the takeover
# CAS structurally subsumes it for RENEWING holders; what the wait buys
# a live-but-stalled holder is time, a quantitative axiom).
strict_run FlintTierEpoch FlintTierEpoch.cfg "tier-epoch strict breadth (sweep+rotation+fence ON: pre-sweep assemblies never land, renewing holders never deposed)"
strict_run FlintTierEpoch FlintTierEpochLive.cfg "tier-epoch liveness depth (deposed incarnations eventually stop believing; dead-holder watches resolve)"
mutation_run FlintTierEpoch FlintTierEpochNoSweep.cfg "tier-epoch sweep mutation (Sweep=FALSE: a deposed Complete lands — chaos phase E's orphan class)" "Inv_NoPreSweepMpuLand"
mutation_run FlintTierEpoch FlintTierEpochNoRotate.cfg "tier-epoch rotation mutation (TokenRotate=FALSE: real-S3 gate bug 1 — a renewing holder judged quiet and deposed)" "Inv_NoRenewingHolderDeposed"
liveness_mutation_run FlintTierEpoch FlintTierEpochNoFence.cfg "tier-epoch fence mutation (FenceOn412=FALSE: the immortal zombie — a deposed incarnation believes forever)"
mutation_run FlintTierEpoch FlintTierEpochProbeStale.cfg "tier-epoch stale-publish probe (RESIDUAL required-fail: the phase-H wake-up window — a deposed create lands before the first heartbeat CAS)" "Inv_NoStalePublishLand"
mutation_run FlintTierEpoch FlintTierEpochNoStampCheck.cfg "tier-epoch stamp-check mutation (StampCheck=FALSE = the pre-fix world: the zombie's If-Match lands over the live successor — the probe that forced successor_check + startup_reverify, kept as the regression test)" "Inv_NoSuccessorOverwrite"
# The clean handoff (CleanRelease / ClaimReleased). A shutting-down hub
# marks its cell released so the NEXT hub — which after a hibernate has a
# fresh server_id and cannot self-recognize — claims without waiting out
# a lease nobody holds. The mark is a BARRIER: the mutation below marks
# before fencing and must be caught, or the strict run's theorem is
# vacuous and the code's drain -> flush -> fence -> release ordering is
# unmodelled.
mutation_run FlintTierEpoch FlintTierEpochReleaseBeforeFence.cfg "tier-epoch release-order mutation (FenceBeforeRelease=FALSE: the released mark invites a successor while the outgoing reign can still publish)" "Inv_NoPostReleaseLand"

# ── ForgeSync.tla — flint forge's push path and its lease ──────────────
# Model-after-code-after-drill: the syncer shipped (forge/syncer), the
# runbw drill opened the §5 takeover window on the wire and the runbx
# campaign confirmed the fixes, THEN this module enumerated what the
# drills sample. Two syncers, two pushes, the batch decomposed at
# store-request granularity (judge, renew, hash, multipart init and
# complete, the snapshot CAS, update-ref, the report), a client that can
# hang up, git's .idx-last quarantine migration, and the renewer's
# progress SENSOR kept distinct from real movement. Theorems: told ok
# => the ref landed and the pack is complete WITH its index; every
# landed pack is complete; the renewer never skips a heartbeat over a
# moving holder (the sensor is honest); no CAS lands from a deposed
# syncer after its successor restored; a restore never refuses. The
# first two strict runs each refuted the module against the CODE and
# the code was fixed: (1) a takeover of a repository nobody had
# published skipped the rotation, so a straggler's If-None-Match:*
# create landed after the successor served and fenced it — the
# rotation now CREATES the empty snapshot; (2) a successor that died
# between its takeover CAS and its rotation restarted through
# self-recognition, which skipped the rotation — every claim but a
# released cell's rotates now. Both are unit tests with controls
# (forge/syncer/src/tests.rs). The liveness run's first two executions
# refuted the MODULE, not the code: a clean release left a queued push
# "sent" for ever, where the process's exit closes every hook socket
# (Fall fails every push waiting on the syncer now); and the
# NoSuchUpload exit after a sweep drew on the crash budget, so with
# the budget spent a deposed holder's batch could neither finish nor
# fall. The mutations are the drill and
# exploration findings kept as regression tests: EarlyAck (option B1),
# NoIdxGate (X1), NoTickOnHash (run 3 finding 1), NoRotate, and the
# reversed §4 ordering; the ProbeToldFailed run is a required-fail
# RESIDUAL — the client hangs up and the push lands anyway (run 3
# finding 3), which the retry converges on. Documented non-run: the
# claim-time sweep (SweepAtClaim=FALSE cannot lose — a straggler's
# completed pack is content-named and unnamed; the sweep is cost, not
# integrity). The scheduling axiom PollsNoFasterThanHeartbeat is the
# module's one quantitative assumption (the challenger's polls and the
# holder's heartbeats share a period), stated in the header.
# THE SHIPPED BASELINE (2026-09-27). Every gated ForgeSync world below runs
# with the five rules the code runs by default ON — NameAcceptedSet,
# ReclaimAtRestore, ReclaimBySet, ReclaimUnlinks, RestoreLosesQueue
# (forge/syncer/src/lib.rs `ForgeConfig::default`) — and the model now has
# the code's per-push fallback (a lost hook record names the DIRECTORY for
# that push, 4af0f309; ForgetPushPack is the unnoticed loss). Before this
# the gate checked all five OFF and the combination that ships was a single
# hand run. ReclaimAtRestore and ReclaimBySet are rebased as the reclaim
# WITHOUT the unlink; ReclaimUnlinksServing is now the same world as
# ReclaimWhileServing. Expectations: formal/WORLDS-ForgeSyncShipped.tsv.
strict_run ForgeSync ForgeSync.cfg "forge-sync strict breadth, SHIPPED rules on (index gate, ticking hash, rotation on every claim, ack after CAS, packs before CAS: told ok => durable, landed packs complete, the sensor honest, no straggler after a restore, always restorable, and a proof taken only over the packs the snapshot names)"
strict_run ForgeSync ForgeSyncLive.cfg "forge-sync liveness depth (a watch over a crashed holder resolves; a push that reached a serving syncer is answered one way or the other — the process falling out from under its hooks is an answer)"
mutation_run ForgeSync ForgeSyncEarlyAck.cfg "forge-sync early-ack mutation (AckAfterCas=FALSE, simplification option B1: the client holds ok for a push the bucket never saw)" "Inv_AckedIsDurable"
mutation_run ForgeSync ForgeSyncNoIdxGate.cfg "forge-sync index-gate mutation (IdxGate=FALSE, X1: a neighbour's pack listed before its .idx is named without it, and its push lands into a pack git cannot see; the SHORTER loss TLC actually reaches is the listing naming a pack still migrating and so not uploaded, which is why this takes the alternation and not LandedPackComplete alone -- pinned to the latter, this run was RED at HEAD and had been)" "Inv_(NamedIsUploaded|LandedPackComplete)"
mutation_run ForgeSync ForgeSyncNoTickOnHash.cfg "forge-sync sensor mutation (TickOnHash=FALSE, run 3 finding 1: the checksum pass moves and ticks nothing, the renewer skips over a moving holder)" "Inv_NoSkipOverMovement"
mutation_run ForgeSync ForgeSyncNoRotate.cfg "forge-sync rotation mutation (RotateOnTakeover=FALSE: the straggler's If-Match outlives the successor's restore and its batch lands)" "Inv_NoStragglerLandAfterRestore"
mutation_run ForgeSync ForgeSyncCasBeforePacks.cfg "forge-sync ordering mutation (PacksBeforeCas=FALSE, design §4 reversed: a crash between the CAS and the upload leaves the snapshot naming a pack the bucket lacks)" "Inv_LandedPackComplete"
mutation_run ForgeSync ForgeSyncProbeToldFailed.cfg "forge-sync told-failed probe (RESIDUAL required-fail: the client hangs up before the report and the push lands anyway — run 3 finding 3 on the wire)" "Inv_NoToldFailedButDurable"
# Compaction tiers (X18, fold.rs; docs/plans/forge-compaction-tiers-design.md
# §5.3 and §13.6). A pack now HOLDS a set of pushes, the fold's task runs
# beside the loop and its commit on it, and the sweep that DELETES became
# load-bearing. THE FIRST RUN OF THIS EXTENSION FOUND A CODE DEFECT (the
# third a model has found here): the fold's commit was the ONE CAS on the
# loop that never revalidated the lease, so a holder deposed WHILE ITS
# RESTORE RAN — whose restore then read the successor's rotated snapshot —
# landed its fold after the successor served. `fold::commit` now renews
# first, as every batch does at its step 3, and FoldNoRenew is the
# regression. The run also refuted the design's own claim that the age
# could be abstracted away: with every orphan deletable, a deposed holder
# sweeps a live uploader's pack between its Complete and its CAS, so the
# grace is now an AXIOM (GraceOutlivesUpload, lean's LeanChunkGCRacyGrace
# rule: orphan_grace_secs must outlive the LONGEST upload) and RacyGrace
# is its mutation.
mutation_run ForgeSync ForgeSyncFoldNoRenew.cfg "forge-sync fold-renewal mutation (FoldNoRenew=TRUE: the fold's commit does not revalidate the lease, and a holder deposed during its restore lands a CAS after its successor served — THE DEFECT THIS MODULE FOUND)" "Inv_NoStragglerLandAfterRestore"
mutation_run ForgeSync ForgeSyncRacyGrace.cfg "forge-sync racy-grace mutation (GraceOutlivesUpload=FALSE, lean's LeanChunkGCRacyGrace on forge's sweep: an object an in-flight batch or fold uploaded is deletable, and a deposed holder takes a live uploader's pack between its Complete and its CAS)" "Inv_(AckedIsDurable|NamedIsUploaded|LandedPackComplete)"
mutation_run ForgeSync ForgeSyncFoldCasBeforeUpload.cfg "forge-sync fold-ordering mutation (FoldCasBeforeUpload=TRUE, the fold twin of CasBeforePacks: the commit names a roll-up the bucket does not hold)" "Inv_(AckedIsDurable|NamedIsUploaded|LandedPackComplete)"
mutation_run ForgeSync ForgeSyncFoldCasFromDisk.cfg "forge-sync fold-formula mutation (FoldCasFromDisk=TRUE, the drafts' formula: the commit names localPacks \\ S ∪ {f} and so names a pack landed since the last batch that nothing uploaded)" "Inv_NamedIsUploaded"
mutation_run ForgeSync ForgeSyncProveFromDiskRetention.cfg "forge-sync proof-scope mutation NARROWED TO RETENTION (ProveFromDisk=TRUE checking only the narrow witness: the general run stops at a push's pack that its batch has not named yet, which is the same defect but not audit F2 — this one must find fold -> retention -> checkpoint)" "Inv_ProofNeverRestsOnRetention"
mutation_run ForgeSync ForgeSyncListingKeepsRetained.cfg "forge-sync retention-listing mutation (ListingKeepsRetained=TRUE: a batch lists the packs a fold superseded and retention holds on disk, so the snapshot names one the ledger sweep already took — the first draft of this module's retention, refuted before the rule was written)" "Inv_NamedIsUploaded"
mutation_run ForgeSync ForgeSyncProveFromDisk.cfg "forge-sync proof-scope mutation (ProveFromDisk=TRUE, audit F2: the proof walks the object DIRECTORY, so it rests on packs a fold retained for readers and the ledger sweep is on its way to deleting — the verdict means the disk while every caller reads it as the bucket)" "Inv_ProofIsOfTheBucket"
mutation_run ForgeSync ForgeSyncFoldCommitMidBatch.cfg "forge-sync mid-batch-commit mutation (FoldCommitMidBatch=TRUE: the fold commits beside a live batch, whose CAS then writes a listing taken BEFORE the fold retained its inputs and so re-names a retained pack -- recorded here as a harmless NON-RUN until retention was modelled, which gave it teeth)" "Inv_ProofNeverRestsOnRetention"
mutation_run ForgeSync ForgeSyncFoldSupersedesArrivals.cfg "forge-sync fold-arrivals mutation (FoldSupersedesArrivals=TRUE: the commit unnames EVERY input, held or not, so a push whose objects the roll-up could not reach is unnamed and stranded -- THIS IS runcd, and until 2026-09-07 it had a cfg and no run here at all)" "Inv_LandedPackComplete"
mutation_run ForgeSync ForgeSyncFoldReachableCoverage.cfg "forge-sync reachable-coverage mutation (FoldReachableCoverage=TRUE: supersede an input when everything it holds that the REFS REACH is in the roll-up -- 'direction 1' of the runcl pack-pinning finding, where three unreachable objects from a correctly refused push pinned 58% of the snapshot's named bytes. It is runcd with the arrow reversed: a queued push's pack is named a batch before its ref moves, so in that gap its objects ARE unreachable-objects-in-a-named-pack and no test separates them from a refusal's residue)" "Inv_LandedPackComplete"
# 2026-09-27: either invariant — the rebased world is one loss, an acked push
# whose objects no named complete pack holds; the tiny smoke reported the first.
mutation_run ForgeSync ForgeSyncReclaimWhileServing.cfg "forge-sync reclaim-placement mutation (ReclaimWhileServing=TRUE: the reclaiming base rebuild -- 'direction 4', pack-objects --all naming only its own output -- is taken while the syncer SERVES instead of in the Importing->Serving window, so a push whose pack migrated before its hook queued is collected and stranded. The strict placement ReclaimAtRestore is ALSO a required-fail now, below: what once looked like a 47,449,859-state green was VACUOUS -- FoldInit/FoldComplete excluded the reclaim window, so the atRest arm could never commit)" "Inv_(AckedIsDurable|LandedPackComplete)"
mutation_run ForgeSync ForgeSyncForgetPushPack.cfg "forge-sync accepted-listing mutation (NameAcceptedSet=TRUE with ForgetPushPack=TRUE: 'direction 5' -- name only the packs of pushes something was ACCEPTED from, recorded at pre-receive where the quarantine pack is still identifiable -- with the push->pack mapping LOST, so the in-flight push's pack is not carried and runcd returns. The strict form (ForgetPushPack=FALSE) HOLDS at 25,203,710 distinct states in 22min 12s and is not in this gate; this control is what gives that green a meaning, and it violates immediately)" "Inv_LandedPackComplete"
# 2026-09-27: either invariant — the rebased world is one loss, an acked push
# whose objects no named complete pack holds; the tiny smoke reported the first.
mutation_run ForgeSync ForgeSyncReclaimUnlinksServing.cfg "forge-sync RECLAIM-UNLINK PLACEMENT (ReclaimUnlinks=TRUE with ReclaimWhileServing=TRUE, 72s: the SALVAGED direction 4 -- unlink what the reclaim drops instead of retaining it -- taken OUTSIDE the Importing->Serving window. The strict placement HOLDS at 86,039,237 distinct states, depth 62, 1h 33min, and is deliberately not in this gate; THIS is what says the window is load-bearing rather than the unlinking being universally safe. It violates Inv_AckedIsDurable, not LandedPackComplete: outside the window, unlinking destroys a pack an ACKED push needed. The two arms differ in exactly one constant)" "Inv_(AckedIsDurable|LandedPackComplete)"
mutation_run ForgeSync ForgeSyncReclaimAtRestore.cfg "forge-sync RECLAIM REFUTED (ReclaimAtRestore=TRUE with RestoreLosesQueue=TRUE, ~4min: 'direction 4' -- take the relaxed supersede rule ONLY between the restore and the first served hook, where no push can arrive. It loses anyway, and the reason is the whole finding: the window stops pushes ARRIVING, not the client RETRYING afterwards. The reclaim retains a refused push's pack; the client retries; the retry reuses the pack NAME because pack names are many-to-one on real git (identical content, identical checksum, measured 2026-09-08); Listing == localPacks \\ retained excludes it; the push lands with its objects in nothing the snapshot names. This run was VACUOUS until 2026-09-08 -- FoldPlan allowed a fold in the window but FoldInit/FoldComplete did not, so it could never commit, and it was caught only because a neighbouring mutation returned byte-identical state counts)" "Inv_LandedPackComplete"
mutation_run ForgeSync ForgeSyncReclaimBySet.cfg "forge-sync FREE-RECLAIM REFUTED (ReclaimBySet=TRUE, ~4min: the reclaim without the repack -- the coverer is the KEPT SET rather than a fresh pack, which measurement showed collects 100% of the residue at every base cadence while building nothing and uploading nothing. It is the version anyone would actually want to build, and it dies for exactly the same reason as the placement above. Keep both: this one pins the CHEAP form, which is the tempting one)" "Inv_LandedPackComplete"
mutation_run ForgeSync ForgeSyncFoldTicksBatchSensor.cfg "forge-sync fold-sensor mutation (FoldTicksBatchSensor=TRUE, design rule 3: the fold's upload ticks the HOLD's counter and a wedged batch's holder keeps renewing through a base rebuild)" "Inv_NoRenewOverWedge"

# THE CODE'S COMBINATION (2026-10-05). The two rules the shipped code runs
# beyond the baseline above, merged from their sandboxes into ForgeSync.tla:
# NameNeeded (381bcc90 — a batch names the packs its pushes NEED, read off
# git; formal/pending/forge-needed) and ReclaimKeptSet (restore.rs
# reclaim_at_rest — the reclaim builds nothing and drops what the KEPT named
# packs cover; formal/pending/forge-keptset). The 24 runs above keep both OFF
# and reproduce the 09-28 gate exactly (ForgeSync.cfg 89,146,934 distinct).
# Generated by formal/gen-forgesync-code.sh; expectations
# formal/WORLDS-ForgeSyncCode.tsv. With needed packs and packs that do not
# overlap the kept-set reclaim never commits (no named pack is covered by
# the others), so its teeth run with PacksOverlap — a push's pack also
# carrying an earlier push's object, as real packs do — and symmetry over
# syncers only. NOT IN THIS GATE: ForgeSyncCodeOverlap.cfg, the hold with
# overlapping packs (tla-mc, see formal/tla-mc-gate: ~1-2 min on a c8g; TLC: hours, past a CI
# shard) — run on a box, results in formal/results/2026-10-05-forgesync-code/.
# Also NOT IN THIS GATE: the six ForgeSyncCodeRewind* worlds (ref rewinds on
# the code's combination; ~1.5 billion distinct states each, minutes on a c8g
# with tla-mc, far past a CI shard on TLC) — results in
# formal/results/2026-10-05-forgesync-rewind/.
strict_run ForgeSync ForgeSyncCode.cfg "forge-sync on the CODE's rules (shipped baseline + NameNeeded + ReclaimKeptSet): every claim, and nothing named that no ref reaches"
strict_run ForgeSync ForgeSyncCodeLive.cfg "forge-sync liveness on the CODE's rules"
mutation_run ForgeSync ForgeSyncCodeNeededQueued.cfg "forge-sync needed-packs mutation (NeededNamesQueued=TRUE: the rev-list taken over a QUEUED push's tip too — its pack named before its ref moves, the runcd gap)" "Inv_NamedIsLanded"
mutation_run ForgeSync ForgeSyncCodeKeptSetAnyDrop.cfg "forge-sync kept-set mutation (KeptSetAnyDrop=TRUE: the reclaim drops without the coverage test)" "Inv_(AckedIsDurable|LandedPackComplete)"
mutation_run ForgeSync ForgeSyncCodeKeptSetVsOriginal.cfg "forge-sync kept-set mutation, overlapping packs (KeptSetVsOriginal=TRUE: each drop tested against the ORIGINAL named set — two packs covering each other both go)" "Inv_(AckedIsDurable|LandedPackComplete)"
mutation_run ForgeSync ForgeSyncCodeKeptSetWhileServing.cfg "forge-sync kept-set mutation, overlapping packs (KeptSetWhileServing=TRUE: the reclaim runs between batches on a serving syncer)" "Inv_(AckedIsDurable|LandedPackComplete)"
mutation_run ForgeSync ForgeSyncCodeKeptSetNoRenew.cfg "forge-sync kept-set mutation, overlapping packs (KeptSetNoRenew=TRUE: the reclaim's CAS without the renewal before it)" "Inv_NoStragglerLandAfterRestore"
action_mutation_run ForgeSync ForgeSyncCodeProbeKeptSetCommits.cfg "forge-sync kept-set probe, overlapping packs: a kept-set reclaim commits" "ProbeKeptSetCommits"
action_mutation_run ForgeSync ForgeSyncCodeProbeKeptSetResidue.cfg "forge-sync kept-set probe, overlapping packs: it drops a pack holding an object no ref reaches" "ProbeKeptSetDropsResidue"
action_mutation_run ForgeSync ForgeSyncCodeProbeKeptSetCovered.cfg "forge-sync kept-set probe, overlapping packs: it drops a pack BECAUSE the kept packs cover it" "ProbeKeptSetDropsCovered"

# ── ForgeMergeChain.tla — SERVER-BUILT COMMITS AND ANCESTRY ────────────
#
# The dimension ForgeSync does not have. It models client Pushes and
# FoldIds and has NO merge, no commit_tree, no refs/for, and no parent
# relation — so its Restore refuses only when the TIP is in no named
# pack, while the shipped syncer walks the whole reachable graph. It
# would have called runcj's corrupt bucket restorable.
#
# Both mutations are defects F14 found on the wire on 2026-09-08 and
# 8381b557 fixed. Each must trip the SPECIFIC invariant it is about: a
# combined one would let a run "find the loss" by breaking something
# else.
strict_run ForgeMergeChain ForgeMergeChain.cfg "forge merge-chain strict (excludes only what the bucket holds, one ref-transaction entry per ref: every commit reachable from the published tip is in a named, uploaded pack, and the pod agrees with the bucket)"
mutation_run ForgeMergeChain ForgeMergeChainExcludeBase.cfg "forge merge-chain exclude-base mutation (ExcludeMergeBase=TRUE, runcj/F14: a second merge's base is the FIRST merge's tip, so pack-objects is handed M ^M and drops M from its own pack; the snapshot then names a commit whose parent reached no pack and every restart refuses with exit 78)" "Inv_RestorableFromBucket"
mutation_run ForgeMergeChain ForgeMergeChainNoCoalesce.cfg "forge merge-chain coalesce mutation (CoalesceRefUpdates=FALSE, runcj/F14: update-ref refuses two updates to one ref at STEP 6 -- after the pack, the upload and the CAS -- so a batch git rejects is published first and errors after, which is why seq 52 has no log entry while the snapshot moved past it)" "Inv_LocalAgreesWithBucket"
# FoldCommitMidBatch was one of these until 2026-09-07 and is now a run
# above. The entry read: "TLC says nothing is lost ... the between-batches
# rule is the loop's structure, not a safety property." That was true of a
# model with no retention in it. Once a fold's superseded inputs stay on
# disk, the batch's CAS -- carrying a listing taken before the fold
# retained them -- re-names a retained pack, and the snapshot then names a
# pack a countdown is about to unlink. The between-batches rule IS a
# safety property; it just had nothing to protect until retention existed.
# (The code is safe by the serving loop's `select!` arms, and since
# b44d6446 by an explicit guard in `unlink_retained` as well.)
#
# Documented NON-RUNS (a mutation that cannot lose proves nothing), all
# checked and all green, which is the finding:
#   FoldNoCoverageCheck — the pre-upload coverage check in
#     `fold::run_task`, off. Ran to completion for the first time on
#     2026-09-07 and found VACUOUS on BOTH the current model and HEAD's
#     (35.5M distinct, 0 left on queue, depth 57, 40 min) — so this is
#     not something the retention work did. It is a structural no-op:
#     the constant gates only the PRECONDITION
#     `(FoldNoCoverageCheck \/ FoldCovers(s))`, while the set of inputs
#     the commit unnames is filtered independently by
#     `D == {q \in S : holds[q] \subseteq holds[f]}`. With the filter
#     still in place nothing uncovered is ever unnamed, so nothing can
#     strand however the precondition is set.
#
#     That is not a modelling accident, it is the finding: runcd was
#     fixed TWICE OVER, and the two halves are not equal. The commit's
#     filter — keep named any input holding an object that became
#     reachable after the rebuild read its refs — is load-bearing on its
#     own. The pre-upload check is a belt over braces that already hold.
#     The mutation that removes the LOAD-BEARING half is
#     FoldSupersedesArrivals, which reproduces runcd's exact loss
#     (Inv_LandedPackComplete) in 72 seconds and is now run above.
#     `forge-model-audit-2026-09-07.md` credited the wrong half.
#   FoldInputsAfterStart — reading the packs to unname at the COMMIT while
#     the roll-up's contents were fixed at the PLAN. It ran here as a
#     required-fail on Inv_AckedIsDurable until 2026-09-07, when it was
#     run to completion for the first time and found to be VACUOUS: 37.8M
#     distinct states, 0 left on queue, depth 57, "No error has been
#     found" — on the model AS IT STOOD, so this is not something the
#     retention work did. The runcd coverage fix subsumed it. The commit
#     may only unname an input the roll-up COVERS
#     (`D == {q \in S : holds[q] \subseteq holds[f]}`), and a push named
#     between the plan and the commit is by construction not covered by a
#     roll-up planned before it arrived — so it is never unnamed and
#     nothing is stranded. Reading the inputs late is safe BECAUSE of the
#     coverage rule, which is a stronger statement than this mutation was
#     written to make. Left as a cfg so the claim can be re-checked if
#     that rule ever weakens.
#   SweepDuringFold — the holder's own sweep mid-fold. Cannot lose either:
#     the grace already covers the roll-up (it is inside an in-flight
#     fold), and what the code's guard actually prevents is the
#     claim-time upload abort ending the holder's OWN fold — wasted work
#     and a confusing failure, not a lost invariant.

# ── FlintTierMarker.tla — the eviction-marker visibility protocol ──────
# Two of the chaos campaign's six drill-found bugs were interleaving
# violations of ONE invariant (no reader observes stub/partial bytes as
# content): bug 3 (mid-read evict race; the post-read re-consult) and
# bug 4 (RAM marker inserted after truncate — the root cause of every
# git-under-churn failure).  Both are mutations here and must
# rediscover their counterexamples forever, alongside the C2
# durable-first order and the hydrating-flag disambiguation.  THE
# STRICT RUN'S FIRST EXECUTION FOUND A NEW BUG (campaign bug 8, the
# second found by a model): the bug-3 re-consult is BLIND to a
# COMPLETE evict+hydrate cycle landing inside the read window — the
# finished hydration clears the marker before the re-consult looks,
# and the pread's stub/partial capture is served as content.  The fix
# is the marker CYCLE counter (evict.rs marker_cycle /
# read_window_intact: sampled before the consult, re-verified with the
# marker at serve; READ + COPY-src + CLONE-src wired), modeled as
# CycleCheck; the CycleBlind mutation preserves the pre-fix
# counterexample as the regression test.
#
# WARM-FILL REFINEMENT (2026-08): the cycle counter's evidence is now
# INSERT-ONLY — forget() no longer bumps.  A bulk fill's completion
# storm (hundreds of forgets/sec) made every clear-bump a spurious
# DELAY on unrelated reads and a livelock on COPY windows longer than
# the inter-completion gap.  Sound because of C2's
# marker-before-truncate order: every in-window byte destruction is
# preceded by an in-window INSERT.  The strict run (CycleOnClear=FALSE)
# is the proof clear-bumps were never load-bearing; the InsertBlind
# mutation (CycleOnInsert=FALSE) is the proof insert-bumps are — it
# must resurrect CycleBlind's counterexample forever.
strict_run FlintTierMarker FlintTierMarker.cfg "tier-marker strict (safe order + re-consult + insert-only cycle guard + hydrating flag: no stub/partial ever served, GETATTR truthful, restores converge)"
mutation_run FlintTierMarker FlintTierMarkerMarkLate.cfg "tier-marker order mutation (marklate = chaos BUG 4: marker after truncate — the bare-stub window)" "Inv_(NoStubServed|TruthfulAttrs)"
mutation_run FlintTierMarker FlintTierMarkerNoRecheck.cfg "tier-marker re-consult mutation (no post-read check = chaos BUG 3: the mid-read evict race)" "Inv_NoStubServed"
mutation_run FlintTierMarker FlintTierMarkerRowLate.cfg "tier-marker C2 mutation (rowlate: truncate before the durable row — a crash strands an evidence-free stub)" "Inv_(NoStubServed|TruthfulAttrs)"
mutation_run FlintTierMarker FlintTierMarkerNoFlag.cfg "tier-marker flag mutation (no hydrating flag: a crashed restore's partial rolls back as local-wins and serves)" "Inv_(NoStubServed|TruthfulAttrs)"
mutation_run FlintTierMarker FlintTierMarkerCycleBlind.cfg "tier-marker cycle mutation (CycleCheck=FALSE = the pre-fix shipped code: a complete evict+hydrate cycle inside the read window serves the pread's stale capture — campaign bug 8, kept as the regression test)" "Inv_NoStubServed"
mutation_run FlintTierMarker FlintTierMarkerInsertBlind.cfg "tier-marker insert-bump mutation (CycleOnInsert=FALSE with the check ON: strips the counter's load-bearing half — the warm-fill wave's insert-only posture is the MINIMUM, drop the insert bump and CycleBlind's counterexample returns)" "Inv_NoStubServed"

# ── FlintTierSession.tla — the multi-volume hub's two-level lease ──────
# MODEL BEFORE CODE (the FlintExtents posture): step 0 of
# docs/plans/multi-volume-hub-design.md, written before any multi-volume
# code exists.  One hub serving N volumes cannot heartbeat N epoch cells
# (1k volumes x one PUT/10s ~ $1,300/mo), so liveness moves to ONE
# session cell per hub and each volume cell records {owner, session
# generation} — and the claimant no longer rewrites the cell the loser's
# HEARTBEAT watches.  S3 has no cross-object CAS to close that, so the
# protocol DEPOSES FIRST: CAS the quiet-observed token into a deposed
# flag on the owner's SESSION cell (flaky watcher evidence becomes
# STABLE STORE STATE), and only then claim volume cells naming that
# session; the loser's next beat 412s => fence => exit(70), hub-scoped.
# The NoDepose mutation is the naive two-level lease and must find the
# IMMORTAL MULTI-VOLUME ZOMBIE lasso (the loser's beats keep succeeding
# against its untouched session cell — no fence ever fires); machine-
# checked unsound, which is this tranche's reason to exist.  NoRotate
# rediscovers real-S3 gate bug 1's shape one layer up (a beating
# session deposed); NoFence finds the zombie through the swallowed-412
# door; NoDrain lands a clean-release straggler under the next owner's
# reign (the drain is what makes release's no-wait handoff safe).  The
# ProbeStale run is the required-fail RESIDUAL: plan and land are
# separate store steps, the window is bounded by the fence (liveness)
# and arbitrated by the data plane's epoch stamps — FlintTierEpoch's
# Inv_NoSuccessorOverwrite, whose machinery this module deliberately
# does NOT re-model (one volume's flush-vs-cell pipeline IS that module
# with "epoch cell" read as "volume cell").  Liveness runs at one
# volume (invariants at breadth, liveness at depth).
strict_run FlintTierSession FlintTierSession.cfg "tier-session strict breadth (depose+rotation+fence+drain ON: beating sessions never deposed, clean release is a publish barrier)"
strict_run FlintTierSession FlintTierSessionLive.cfg "tier-session liveness depth (a hub that lost a volume eventually stops believing; a dead session's volumes get claimed)"
liveness_mutation_run FlintTierSession FlintTierSessionNoDepose.cfg "tier-session depose mutation (Depose=FALSE = the naive two-level lease: takeover off the quiet count leaves the loser's session alive — the immortal multi-volume zombie beats forever)"
liveness_mutation_run FlintTierSession FlintTierSessionNoFence.cfg "tier-session fence mutation (FenceOnFail=FALSE: the deposed hub's beat CAS mismatch is swallowed — the zombie through the other door)"
mutation_run FlintTierSession FlintTierSessionNoRotate.cfg "tier-session rotation mutation (SessRotate=FALSE: real-S3 gate bug 1 one layer up — a beating session judged quiet and deposed)" "Inv_NoBeatingSessionDeposed"
mutation_run FlintTierSession FlintTierSessionNoDrain.cfg "tier-session drain mutation (DrainOnRelease=FALSE: the release straggler lands under the next owner's reign — clean release skips the lease wait, so the successor can already be holding)" "Inv_NoStragglerLand"
mutation_run FlintTierSession FlintTierSessionProbeStale.cfg "tier-session stale-land probe (RESIDUAL required-fail: depose+takeover interleaves between plan and land — bounded by the fence, arbitrated by the data plane's stamps)" "Inv_NoStaleLand"

# FlintClientIdentity.tla — the NFSv4.1 client-record lifecycle keyed on an
# identity that is NOT unique (client.rs exchange_id / remove_client_internal,
# session.rs handle_create_session's case-5 cascade).  MODEL AFTER CODE AFTER
# THE DRILL, and written because the many-clusters drill found THREE defects
# in this one machine by hand in an afternoon.  Three in one machine is not
# three bugs; it is a machine nobody had enumerated.  All three are fixed and
# tested, but a test speaks only for the paths it walks: the open question was
# whether the fixes are COMPLETE across interleavings the tests do not reach.
# Nconnect3 answers it.
#
# THE LOAD-BEARING ABSTRACTION is that co_ownerid is a MANY-TO-ONE key.  On
# NFSv4.1+ the Linux client builds it as `Linux NFSv4.<minor> <nodename>` and
# nothing else, so two agent pods in two clusters present the same bytes —
# captured byte-identical on the wire from two kind clusters mounting one hub.
# RFC 8881 18.35.5 then REQUIRES the server to read that as one client
# returning.  The NoCollide run is the machine-checked statement that getting
# this abstraction wrong makes the whole module vacuous: with owners unique
# and ALL THREE defects switched back on, nothing fails.  Nconnect1 is the
# same point from the other side, and explains why pynfs EID5f passes over the
# case-4 defect: with a single connection case 4 never fires at all.
strict_run FlintClientIdentity FlintClientIdentity.cfg     "client-identity strict breadth (colliding co_ownerid, nconnect=2, all three fixes ON)"
strict_run FlintClientIdentity FlintClientIdentityDeep.cfg "client-identity strict breadth, THREE agents on one owner at full mount depth (a third cluster on the same hub)"
strict_run FlintClientIdentity FlintClientIdentityNconnect3.cfg "client-identity nconnect=3 (the fixes must hold past the 2 connections the unit tests walk)"

mutation_run FlintClientIdentity FlintClientIdentityCaseFour.cfg  "case-4 mutation (CarryObligation=FALSE: the nconnect trunking probe drops the case-5 obligation, so the confirming CREATE_SESSION owes no cleanup)" "Inv_OneConfirmedPerOwner"
mutation_run FlintClientIdentity FlintClientIdentityIndexBlind.cfg "owner-index mutation (CondIndexRemove=FALSE: a departing client clears the index entry that names a LIVE peer sharing the co_ownerid)" "Inv_IndexCoversLiveOwners"
mutation_run FlintClientIdentity FlintClientIdentityLockLeak.cfg   "cascade-lock mutation (CascadeLocks=FALSE: the case-5 cascade takes the lease before the locks, so the only reaper — which iterates expired leases — can never reach them)" "Inv_NoOrphanLocks"

# REQUIRED-PASS VACUITY PROBES.  Both must find NOTHING, and a failure here
# means the module has stopped testing what it claims to.
strict_run FlintClientIdentity FlintClientIdentityNoCollide.cfg "client-identity ABSTRACTION PROBE (Collide=FALSE with all three defects ON: unique owners make every theorem here vacuous)"
strict_run FlintClientIdentity FlintClientIdentityNconnect1.cfg "client-identity SINGLE-CONNECTION PROBE (case-4 defect ON at nconnect=1: case 4 never fires, which is why pynfs EID5f misses it)"

# THE LEASE DIMENSION (ModelLease).  Added when the identity fixes raised a
# question the rig could not answer: the 90s lease and its sweep are the
# OTHER half of this machine, and `courtesy_release_expired` runs at the top
# of EVERY COMPOUND and reaps EVERY expired client — not the caller's.  On
# one cluster that is nearly invisible.  With several clusters on one hub it
# means cluster B's traffic is what releases cluster A's locks while A's own
# renewal is in flight on another thread, and `renew_lease` is documented
# LOCK-FREE ("per-client locking only, not global").
#
# The sweep is NOT atomic.  `courtesy_release_expired` reads
# get_expired_clients(), strips those clients' locks, and then calls
# cleanup_expired() — which reads get_expired_clients() A SECOND TIME to
# decide whose sessions, stateids and client record to destroy.  That has
# two distinct consequences and each gets its own run, because run together
# the shorter one masks the longer.
#
# No clock is modelled: a lease lapses by a nondeterministic action, which is
# strictly weaker than assuming any particular 90s/30s relationship and so
# cannot be an artifact of the numbers.  The numbers are exactly what a rig
# cannot control, which is why the L4 kind leg could watch the timer work and
# still say nothing about any of this.
mutation_run FlintClientIdentity FlintClientIdentityLeaseOrphan.cfg "lease-sweep ORPHANED LOCK (the sweep strips locks in phase 1 and retires the record in phase 2; a lock granted in between has no client, no lease, and no reaper — remove_client_locks only ever iterates EXPIRED LEASES)" "Inv_NoOrphanLocks"
mutation_run FlintClientIdentity FlintClientIdentityLeaseSilent.cfg "lease-sweep SILENT LOSS (a SEQUENCE landing between the sweep's two reads renews the lease, so phase 2 skips the client: its locks are already gone, its session survives, and status_flags is hardcoded 0 — it is never told)" "Inv_LockLossIsDetectable"

# FIX A vs FIX B.  A makes the sweep atomic — one reading, locks and record
# together — and closes BOTH consequences at the cost of one fewer call.  B
# leaves the race and reports the revocation in sr_status_flags, which needs
# server state that does not exist today (the sweep keeps no record of WHAT
# it revoked) and closes only the second.  B also carries a hazard of its
# own, and the LeaseNotify pair is the machine-checked form of it.
strict_run FlintClientIdentity FlintClientIdentityLeaseAtomic.cfg "lease-sweep FIX A: one atomic sweep — every invariant must hold"
mutation_run FlintClientIdentity FlintClientIdentityLeaseNotify.cfg "lease-sweep FIX B UNDER A COLLISION: sr_status_flags is addressed to a CLIENTID, and two clusters sharing a co_ownerid share one — so a2's SEQUENCE consumes the flag and a1, which actually lost the range, is never told" "Inv_LockLossIsDetectable"
strict_run FlintClientIdentity FlintClientIdentityLeaseNotifyUnique.cfg "lease-sweep FIX B WITH UNIQUE CLIENT NAMES (the SAME cfg with Collide=FALSE — nfs4_unique_id is a PRECONDITION for a revocation being deliverable to the cluster it concerns)"

# THE ONE PLACE THE TWO DIMENSIONS MEET, and an open question since the
# module was written: a sweep landing mid-handshake, retiring an incumbent
# between a mount's two EXCHANGE_IDs while the case-5 obligation is recorded
# against the clientid it is destroying.
strict_run FlintClientIdentity FlintClientIdentityLeaseHandshake.cfg "lease sweep landing MID-HANDSHAKE (nconnect=2 trunking probe + the lease dimension, everything fixed — the obligation carry must survive a concurrent sweep)"
mutation_run FlintClientIdentity FlintClientIdentityLeaseHandshakeProbe.cfg "MID-HANDSHAKE VACUITY PROBE (same constants: TLC must reach a state where an agent is mid-EXCHANGE_ID while a sweep sits between its two steps — if this goes green the run above is vacuous and the question it answers is open again)" "Probe_SweepLandsMidHandshake"


# ── FlintDelegRecall.tla — NFSv4.1 READ-delegation recall machine ──────────
# The GATING step 0 of docs/plans/nfs-delegations-design.md (section 7):
# model BEFORE code — no delegation implementation exists while this
# tranche is the design's only executable artifact.  One file, one
# holder, one abstract mutator standing for EVERY mutation lane at once
# (that is the hole-1 fix: one RAII guard protocol shared by all lanes).
# The signal to the holder is a RETAINED REVOKED TOMBSTONE fetched by
# the holder's own lease-renewal SEQUENCE — the one RPC delegations do
# not eliminate.  Restart is the SAME-PVC transparent restore
# (EXCHANGE_ID case 1: the client's belief survives, no reboot
# recovery), which is fatal hole 4's door and the reason the evidence
# marker must persist.  The backchannel is killable and STAYS dead.
strict_run FlintDelegRecall FlintDelegRecall.cfg "deleg-recall strict breadth (guard+fence+disown-evidence+rearm+holder-evidence+recheck ON: no admitted writer under a live delegation, stale belief always signalled, every believer leaves durable evidence, no unasked revoke)"
strict_run FlintDelegRecall FlintDelegRecallLive.cfg "deleg-recall liveness depth (the recall barrier always lifts so the DELAYed writer proceeds; a stale believer eventually stops believing — WF on deadline/renewal/install only, never on the client's cooperation)"
mutation_run FlintDelegRecall FlintDelegRecallNoGuard.cfg "deleg-recall guard mutation (MutationGuard=FALSE = fatal hole 1: the grant lands between a lane's clear fence consult and its execution — REMOVE/RENAME/SETATTR/anon-WRITE/file-API/LAYOUTGET register nothing the original design's grant re-check looked at)" "Inv_(NoAdmittedWriterUnderLiveDeleg|NoUnsignalledStaleness)"
mutation_run FlintDelegRecall FlintDelegRecallNoFence.cfg "deleg-recall fence-inventory mutation (FenceComplete=FALSE = the C5-drift lane: a bump site with no consult, the LINK class — the executable completeness check in code is what keeps this world unreachable)" "Inv_NoUnsignalledStaleness"
mutation_run FlintDelegRecall FlintDelegRecallDisownDrop.cfg "deleg-recall disown mutation (DisownEvidence=FALSE = fatal hole 2: CB_RECALL crosses the granting OPEN reply, the client's BAD_STATEID insta-drops the record, and the client then installs an orphaned delegation no conflict will ever recall)" "Inv_(BelieverHasEvidence|NoUnsignalledStaleness)"
mutation_run FlintDelegRecall FlintDelegRecallNoEvidence.cfg "deleg-recall restart mutation (PersistHolderEvidence=FALSE = fatal hole 4: the same-PVC roll wipes records and seq-flags while the client's belief survives — grant, install, RESTART, mutate: stale cache served forever with no signal ever coming)" "Inv_NoUnsignalledStaleness"
mutation_run FlintDelegRecall FlintDelegRecallNoRecheck.cfg "deleg-recall ladder mutation (LadderRecheck=FALSE: the detached recall task outlives its returned record and revokes the successor grant — a revocation the design never asked for)" "Inv_RevokeOnlyFromRecall"
mutation_run FlintDelegRecall FlintDelegRecallRearmWorks.cfg "deleg-recall rearm proof (fixed constants, the Inv_RaidRecoveryUnreachable idiom — violation is the GOOD news: TLC must find a recall DELIVERED after a channel die+rebind, proving rearm-on-rebind re-drives pending recalls)" "Inv_NoDeliveryAfterRebind"
strict_run FlintDelegRecall FlintDelegRecallRearmStale.cfg "deleg-recall HEAD-world documentation (RebindRearm=FALSE = the append-only registry + .first() send: delivery-after-rebind is UNREACHABLE — after one TCP reconnect every conflict converts to revocation; safety still holds because the deadline raises the signal, which is exactly why fatal hole 3 would ship silently)"
mutation_run FlintDelegRecall FlintDelegRecallProbeDisown.cfg "deleg-recall crossing VACUITY PROBE (required-fail: the recall-crosses-grant-reply state must be reachable, or the DisownEvidence coverage is a green light over an empty road)" "Probe_DisownRaceReachable"
mutation_run FlintDelegRecall FlintDelegRecallProbeStale.cfg "deleg-recall antecedent VACUITY PROBE (required-fail: a believing, stale, SIGNALLED holder must be reachable, or the central invariant protects a state space that cannot occur)" "Probe_StaleSignalledReachable"


# ── FlintCsiMount.tla — the CSI volume lifecycle, and the mount test as a ──
# SENSOR THAT CAN LIE.  The drills (s3csi/e2e, s3csi/e2e/multi) found a
# data loss the design review had not: `is_mountpoint` compared st_dev
# with the parent's, which cannot see a bind whose source and target
# share a filesystem — every lean bind.  The republish ladder therefore
# read a live mount as "unfinished publish", and cleanup removed the
# tenant's tree under a running agent; the syncer's next full-snapshot
# publish overwrote the prefix with what was left (measured: a manifest
# citing the last 22 of 200 seeded files).
#
# The lesson this tranche makes permanent is the directory's oldest one —
# THE ABSTRACTION WAS THE BUG.  A model of the state machine verifies
# happily, because the state machine is right; what was wrong is a
# PREDICATE such a model takes as given.  So here the mount test is a
# state variable that can disagree with the kernel, and the two runs
# either side of it are the whole argument: the same blind oracle LOSES
# data on a same-filesystem bind and HOLDS on a foreign-filesystem one,
# which is exactly why months of green passthrough drills sat over a live
# defect.
#
# The multi-cluster axis is in the same module on purpose: agents on
# several clusters against one project prefix is the common case, the
# bucket is the only coupling, and a truncated tree is only fully a
# durability bug once its contents flow to the shared prefix.
strict_run FlintCsiMount FlintCsiMount.cfg "csi-mount strict breadth (two clusters, one prefix, lean binds, mountinfo oracle + cleanup guard + prefix lease + drain-before-release: no acked file leaves the bucket, no published tree is removed under a live pod, one writer at a time, and both liveness properties)"
strict_run FlintCsiMount FlintCsiMountDeep.cfg "csi-mount strict depth (two pod generations per cluster: the handoff runs both ways — seed, drain, take over, drain back, return — the shape the two-cluster drill runs on the wire)"
mutation_run FlintCsiMount FlintCsiMountDevOracle.cfg "THE DEFECT (MountOracle=dev, CleanupGuard=FALSE: the device-number test cannot see a same-filesystem bind, so a republish takes the start-over branch)" "Inv_NoTreeLoss"
mutation_run FlintCsiMount FlintCsiMountDevDurability.cfg "THE DEFECT AT THE BUCKET (same, durability only: TLC must walk the whole path — lie, wipe, agent writes on, next full-snapshot publish overwrites the prefix)" "Inv_NoAckedLoss"
strict_run FlintCsiMount FlintCsiMountDevGuarded.cfg "defence in depth (blind oracle, guard ON: cleanup refuses a published lean volume — either fix alone stops the loss, which is why the guard stays after the oracle is fixed)"
strict_run FlintCsiMount FlintCsiMountPassthrough.cfg "why the bug was lean-only (blind oracle, guard OFF, SameFsBind=FALSE: a foreign-filesystem FUSE source IS visible to the device test — the machine-checked form of the sentence that explains the green passthrough drills)"
mutation_run FlintCsiMount FlintCsiMountNoLease.cfg "multi-cluster mutation (LeaseCheck=FALSE: two clusters serve one workspace at once, each publishing full snapshots of its own tree)" "Inv_SingleWriter"
mutation_run FlintCsiMount FlintCsiMountReleaseFirst.cfg "multi-cluster mutation (DrainBeforeRelease=FALSE: the pod exited CLEANLY, but the lease went before the final publish, the next cluster superseded the prefix in the gap, and the departing syncer's conditional write is refused — the agent's last work is gone and nothing says so, because the pod is Terminated, the volume is unpublished and the bucket is simply older than it should be)" "Inv_NoLostDrain"
strict_run FlintCsiMount FlintCsiMountCrash.cfg "cluster death (a cluster is reclaimed holding the workspace: nothing drains, the lease is stamped with a holder that no longer exists — durability and exclusivity hold, the supersede arm frees the prefix and the surviving cluster is SERVED)"
liveness_mutation_run FlintCsiMount FlintCsiMountCrashStuck.cfg "cluster-death liveness mutation (LeaseExpiry=FALSE: the stamp outlives the cluster, every other cluster waits forever on a holder that cannot return, and nothing in the data plane says why)"
mutation_run FlintCsiMount FlintCsiMountProbeHandoff.cfg "cross-cluster VACUITY PROBE (required-fail: a cluster must be able to SERVE a file another cluster wrote, or the multi-cluster tranche is a green light over an empty road)" "Probe_HandoffReachable"
mutation_run FlintCsiMount FlintCsiMountProbeCleanup.cfg "cleanup-branch VACUITY PROBE (required-fail: the start-over branch must be reachable under the blind oracle, or the mutations that depend on it check nothing)" "Probe_CleanupReachable"

# ── ANTI-VACUITY: did this process actually check anything? ────────────
#
# Without this, a shard whose module list matches nothing runs zero TLC,
# falls straight through, and prints TLA GATE PASSED over an empty road.
# That is the failure mode this directory's own drills keep finding in
# other people's harnesses; it would be embarrassing to ship it here.
#
# TLA_EXPECT_RUNS is computed by scripts/tla-shards.sh from this very
# file, so it cannot drift from the calls below.  Equality, not a floor:
# running MORE than expected means the count and the file disagree, which
# is just as much a broken harness as running fewer.
if [ -n "${TLA_EXPECT_RUNS:-}" ]; then
  if [ "$RAN" -ne "$TLA_EXPECT_RUNS" ]; then
    echo "FAIL: this process ran $RAN TLC runs, expected exactly $TLA_EXPECT_RUNS."
    echo "      TLA_MODULES='${TLA_MODULES:-<all>}'"
    echo "      A module name matching nothing checks nothing.  The names are:"
    echo "        awk '/^(strict_run|mutation_run|liveness_mutation_run)[ ]/ {print \$2}' scripts/check-tla.sh | sort -u"
    exit 1
  fi
fi
if [ -n "${TLA_MODULES:-}" ]; then
  echo "shard checked $RAN runs, skipped $SKIPPED (modules: ${TLA_MODULES})"
else
  echo "whole gate: $RAN runs"
fi
echo "TLA GATE PASSED"
