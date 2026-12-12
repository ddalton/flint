------------------------------ MODULE FlintClaims ------------------------------
(***************************************************************************)
(* The multi-process claims/window layer — the F50/F53 axis, which the     *)
(* replica-lifecycle module deliberately assumes away (its single `claim`  *)
(* variable IS the single-process assumption).                             *)
(*                                                                         *)
(* The facts this module encodes, all confirmed live:                      *)
(*                                                                         *)
(*   - volume_claims.rs is IN-PROCESS.  Two controller-shaped processes    *)
(*     (a helm rolling-upgrade overlap, the vestigial operator pod — F50;  *)
(*     the dashboard backend — F53) each have their own registry; each     *)
(*     believes its claims serialize everything; neither can see the       *)
(*     other's in-flight work.                                             *)
(*   - The destructive collision (F50): process A's hot-rejoin window      *)
(*     writes intent (standby -> stale + marker) and prestages E_f;        *)
(*     process B's catch-up marked-dispatch decodes stale+marker-with-     *)
(*     no-head — which is EXACTLY what a live pre-flip window looks like   *)
(*     — and scrubs the E_f artifacts out from under the in-flight         *)
(*     window.  "Mutual exclusion between claim holders is not mutual      *)
(*     exclusion between the operations that touch E_f."                   *)
(*   - The fix stack is LAYERED: the marker grace (hot_rejoin_at; a young  *)
(*     marker is left completely alone), the P1 kube-Lease (gates          *)
(*     STARTING ops at tick granularity — an in-flight op of a deposed     *)
(*     leader is never interrupted), strategy: Recreate, and the F53 role  *)
(*     grant.  Until now the stack was prose-argued; the F50 doc itself    *)
(*     retracts its own completeness claim ("They closed every window I    *)
(*     had looked for").  This module machine-checks the two layers that   *)
(*     are PROTOCOL (grace, lease) and states precisely which failure      *)
(*     each one carries.                                                   *)
(*                                                                         *)
(* THE MODEL: one volume, one rejoining leg (survivors and content are     *)
(* abstracted to a single warmth bit — FlintReplication owns the content   *)
(* machine), two processes with private claim registries.  The window is  *)
(* decomposed into open/commit precisely because an atomic Admit cannot    *)
(* be raced: the F50 loss lives BETWEEN intent and flip.  The record CAS   *)
(* is the TLA action atomicity itself; the marker carries NO owner field   *)
(* (faithful: a young stale+marker is indistinguishable from a live        *)
(* window by record state alone), and only the owner's own in-memory task  *)
(* state (winOwner) lets it continue its window.                           *)
(*                                                                         *)
(* THE GRACE AS AN ORDERING AXIOM: TLA cannot say "300s"; the grace's      *)
(* quantitative content is the assumption that a marker outlives the       *)
(* grace only if its window is no longer live (real windows span ~250ms;   *)
(* the grace is 300s).  MarkerAge therefore fires only when winOwner is    *)
(* none — the window committed, died, or was abandoned.  Dropping          *)
(* MarkerGrace lets Scrub ignore youth entirely: the pre-F50 world, and    *)
(* the mutation run must rediscover the loss.                              *)
(*                                                                         *)
(* THE LEASE AS TICK-GRANULARITY: LeaderGate guards ACQUIRE/OPEN only;     *)
(* CatchUp, Scrub and Commit run ungated under an already-held claim (an   *)
(* in-flight op is never interrupted).  Leadership moves freely off a      *)
(* dead holder (the TTL — weakly fair, unbudgeted) and can also move       *)
(* SPURIOUSLY off a live one (a renewal hiccup — budgeted): the deposed    *)
(* leader's in-flight dispatch keeps running.  That overlap is exactly     *)
(* what the grace exists to survive, which is why the NoGrace mutation     *)
(* finds its loss WITH the lease on: the layers are complementary, not     *)
(* redundant (the F48 gate-and-fence shape, one layer up).                 *)
(*                                                                         *)
(* THE POST-FLIP PHASE (2026-12-12, v1.67.0's hand-off).  The flip         *)
(* (mark_hot_rejoined) does NOT end the window: the leg joins the live     *)
(* raid as an esnap head whose parent E_f is exported from a survivor      *)
(* (esnap = "remote"), the record becomes STANDBY + marker, the marker's   *)
(* clock is REFRESHED (young), and the owner keeps its claim and its       *)
(* in-memory task (ownerLocalizing) while it localizes inline: re-root     *)
(* onto a local E_f (OwnerReroot, esnap = "local"), then mark_in_sync      *)
(* (OwnerLocalized: in_sync, marker cleared).  When inline localization    *)
(* fails the owner returns: OwnerDefer leaves the clock young (the pre-    *)
(* fix world, and the shipped one when the hand-off write itself fails);   *)
(* OwnerHandOff (HandOff # "off") drops the clock in the same step the     *)
(* owner stops (hand_off_hot_rejoin: only a STANDBY with a clocked         *)
(* marker), which the reconciler reads as old.  LegLoss is the gate167     *)
(* environment: the esnap leg dies post-flip (budgeted with the deaths).   *)
(* The reconciler's standby arm (resume_standby) runs under the catch-up   *)
(* claim and is gated by the grace exactly like ScrubMarked: leg live ->   *)
(* localize (ReconcileLocalize); leg gone + not localized -> demote to     *)
(* stale, deleting the head (ReconcileDemote); leg gone + localized ->     *)
(* clear the marker, a plain standby (ReconcilePromote).  The danger the   *)
(* hand-off could introduce is named by the ghost `collided`: a            *)
(* reconciler acting on a marker while an owner's in-memory window is      *)
(* live.  Two mutations must find it (HandOff = "atIntent": the clock is   *)
(* dropped at the intent write, pre-flip -> the F50 cold admission;        *)
(* HandOff = "whileLocalizing": the clock is dropped while the owner       *)
(* still localizes -> Inv_NoReconcileUnderLiveOwner).  The model checks    *)
(* that the hand-off is SAFE and still CONVERGES; what it buys is a time   *)
(* bound (the next tick, not 300 s after the flip), which TLA does not     *)
(* express: the HandOff = "off" world is safe and convergent too.          *)
(*                                                                         *)
(* Out of scope: window unwind on RPC failure and adopt-vs-scrub          *)
(* discrimination (the crash-sweep sim harness's job); the F53 role        *)
(* grant itself (configuration, not protocol — CSI_MODE conflation is     *)
(* killed by orchestrator_role.rs, not by a model); content/lineage        *)
(* (FlintReplication).  Post-flip: marker IDENTITY (one marker, no E_f     *)
(* name, so hand_off_hot_rejoin's "exactly this window's marker" check     *)
(* is not load-bearing here); asynchronous SPDK copies an owner leaves     *)
(* running when it returns; HotFix tie/HotRefuse (Localized::Refused);     *)
(* the inline-admitted leg (7b-4, no esnap head); a leg loss AFTER         *)
(* in_sync (FlintReplication's failure machinery).                         *)
(*                                                                         *)
(* 2026-07-29 audit census: the leader-gated actors number SIX             *)
(* (hot_rejoin, catchup, epoch_scheduler, cutover, maint_roll, rwx_nfs)   *)
(* — this module's two processes model the claims/window layer only.  The *)
(* epoch scheduler's cut-deferral consults the process-LOCAL registry     *)
(* (volume_claims OP_HOT_REJOIN visibility), so a foreign process's       *)
(* scheduler can drop a cut inside a live window — churn-only (the EEXIST *)
(* unwind is the safe direction), fenced by the Lease alone.  For the     *)
(* maintenance ROLLER the Lease is SAFETY-load-bearing (read-then-act on  *)
(* shared record state): the NoLeader run's "operability, not safety"     *)
(* verdict is scoped to the actions modeled HERE, not to those actors.    *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets

CONSTANTS
  Procs,       \* controller-shaped processes, e.g. {p1, p2}
  MaxCrashes,  \* budget for process deaths + spurious leadership moves
  LeaderGate,  \* TRUE = the P1 kube-Lease gates acquiring/opening (tick granularity)
  MarkerGrace, \* TRUE = the F50 marker grace (scrub only OLD markers)
  HandOff      \* "on"  = v1.67.0: an owner whose inline localization failed drops
               \*         its committed marker's clock as it stops (hand_off_hot_rejoin)
               \* "off" = the pre-fix world: the deferred marker ages out the grace
               \* "atIntent"        MUTATION: the intent write's marker has no clock
               \* "whileLocalizing" MUTATION: the owner drops the clock and keeps going

ASSUME HandOff \in {"on", "off", "atIntent", "whileLocalizing"}

VARIABLES
  alive,       \* [Procs -> BOOLEAN]
  claim,       \* [Procs -> {"none","catchup","admission"}] — PRIVATE registries
  leader,      \* Procs — the Lease holder
  legState,    \* {"stale","standby","insync"} — the rejoining leg's record state
  legWarm,     \* the leg's payload is caught up / usable (scrub wipes it)
  serving,     \* the leg was admitted into the serving raid
  window,      \* {"none","young","old"} — the marker + its age; NO owner field
  winOwner,    \* Procs \cup {"none"} — the owner's IN-MEMORY task state only
  crashes,
  esnap,       \* {"none","remote","local"} — the marked leg's esnap head after the
               \* flip: "remote" = its parent is E_f exported from a survivor (not
               \* localized); "local" = re-rooted onto a local E_f, in_sync unwritten
  ownerLocalizing, \* the owner's in-memory task is PAST its flip, localizing inline
  collided     \* ghost: a reconciler acted on the marker while winOwner # "none"

vars == <<alive, claim, leader, legState, legWarm, serving, window, winOwner, crashes,
          esnap, ownerLocalizing, collided>>

postVars == <<esnap, ownerLocalizing, collided>>

NoneOr(S) == S \cup {"none"}

TypeOK ==
  /\ alive \in [Procs -> BOOLEAN]
  /\ claim \in [Procs -> {"none", "catchup", "admission"}]
  /\ leader \in Procs
  /\ legState \in {"stale", "standby", "insync"}
  /\ legWarm \in BOOLEAN
  /\ serving \in BOOLEAN
  /\ window \in {"none", "young", "old"}
  /\ winOwner \in NoneOr(Procs)
  /\ crashes \in 0..MaxCrashes
  /\ esnap \in {"none", "remote", "local"}
  /\ ownerLocalizing \in BOOLEAN
  /\ collided \in BOOLEAN

AllDead == \A p \in Procs : ~alive[p]

Init ==
  /\ alive = [p \in Procs |-> TRUE]
  /\ claim = [p \in Procs |-> "none"]
  /\ leader \in Procs
  /\ legState = "stale"
  /\ legWarm = FALSE
  /\ serving = FALSE
  /\ window = "none"
  /\ winOwner = "none"
  /\ crashes = 0
  /\ esnap = "none"
  /\ ownerLocalizing = FALSE
  /\ collided = FALSE

(***************************************************************************)
(* Claims — per-process, mutually invisible.  Only ACQUISITION is leader-  *)
(* gated (tick granularity).                                               *)
(***************************************************************************)

\* A marker the reconciler may act on: every marker, or (with the F50
\* grace) only one past the grace.  The ONE gate for every reconciler arm
\* — the pre-flip scrub and the post-flip standby arm alike — as
\* reconcile_marked applies the grace before it dispatches on sync_state.
ReconcileReady == window # "none" /\ (MarkerGrace => window = "old")

\* Work the catch-up dispatch would perform this tick: a cold stale leg
\* to warm, or a reconcilable marker.  The tick claims only when it has
\* work and the RAII guard drops only when the work is done — modeled
\* explicitly, because without it TLC finds the honest WF trap: a
\* claim acquire/release ping-pong keeps WindowOpen (which needs
\* claim = "none") only intermittently enabled, and weak fairness never
\* obligates an intermittently-enabled action.
CatchupWork ==
  \/ (~legWarm /\ legState = "stale" /\ window = "none")
  \/ ReconcileReady

AcquireCatchup(p) ==
  /\ alive[p]
  /\ (LeaderGate => p = leader)
  /\ claim[p] = "none"
  /\ CatchupWork
  /\ claim' = [claim EXCEPT ![p] = "catchup"]
  /\ UNCHANGED <<alive, leader, legState, legWarm, serving, window, winOwner, crashes>>
  /\ UNCHANGED postVars

\* Never releases the admission claim while its window is in flight (the
\* claim guard is RAII around the window task), and never drops a
\* catch-up claim with its dispatch's work still pending.
ReleaseClaim(p) ==
  /\ alive[p]
  /\ claim[p] # "none"
  /\ winOwner # p
  /\ (claim[p] = "catchup" => ~CatchupWork)
  /\ claim' = [claim EXCEPT ![p] = "none"]
  /\ UNCHANGED <<alive, leader, legState, legWarm, serving, window, winOwner, crashes>>
  /\ UNCHANGED postVars

(***************************************************************************)
(* The work.  CatchUp warms the leg (Tier-1 chase).  WindowOpen is the     *)
(* intent write: acquire the admission claim, stamp the marker (young),    *)
(* demote standby -> stale (the F48 intent semantics) — one CAS.           *)
(* WindowCommit is the flip: the owner trusts its in-memory state and      *)
(* does NOT re-verify warmth or the marker (that verification happened at  *)
(* open; the flip re-checking it is not the shipped code) — which is       *)
(* exactly why a scrub landing in between is a silent loss.                *)
(***************************************************************************)

CatchUp(p) ==
  /\ alive[p]
  /\ claim[p] = "catchup"                  \* in-flight: ungated
  /\ ~legWarm
  /\ legState = "stale"
  /\ window = "none"
  /\ legWarm' = TRUE
  /\ legState' = "standby"
  /\ UNCHANGED <<alive, claim, leader, serving, window, winOwner, crashes>>
  /\ UNCHANGED postVars

WindowOpen(p) ==
  /\ alive[p]
  /\ (LeaderGate => p = leader)
  /\ claim[p] = "none"
  /\ legWarm
  /\ legState = "standby"
  \* The record's one-window rule (CAS).  NOTE: at this module's tick
  \* granularity the guard is REDUNDANT, machine-checked (deleting it
  \* leaves all three gate verdicts identical): an open requires
  \* legState = "standby" and the first open demotes to "stale", so a
  \* second open is structurally impossible whatever this conjunct
  \* says.  The CAS's unique contribution appears only under
  \* read/write decomposition of the open (two processes both reading
  \* "standby" before either writes) — deliberately out of scope here
  \* (every action is one CAS round by construction).  Kept because the
  \* code performs the check; there is no OneWindowCAS mutation run
  \* because a mutation that cannot lose proves nothing — see
  \* formal/README.md (the dropped run 5q).  (2026-12-12: a post-flip
  \* standby still carries its marker, so this guard also keeps a new
  \* window off a leg whose esnap head is still localizing or lost.)
  /\ window = "none"
  /\ claim' = [claim EXCEPT ![p] = "admission"]
  \* mark_hot_rejoin_intent stamps hot_rejoin_at = now.  MUTATION
  \* HandOff = "atIntent": the intent's marker carries no clock, which
  \* reconcile_marked reads as past the grace (a hand-off allowed on a
  \* stale+marker, i.e. without hand_off_hot_rejoin's STANDBY check).
  /\ window' = (IF HandOff = "atIntent" THEN "old" ELSE "young")
  /\ winOwner' = p
  /\ ownerLocalizing' = FALSE
  /\ legState' = "stale"
  /\ UNCHANGED <<alive, leader, legWarm, serving, crashes, esnap, collided>>

\* The flip (mark_hot_rejoined): the leg joins the live raid as an esnap
\* head whose parent E_f is exported from a survivor; the record becomes
\* STANDBY + marker and the marker's clock is REFRESHED (localization
\* starts now) — mark_hot_rejoined always changes the record, so it
\* always stamps.  The owner KEEPS its admission claim and its in-memory
\* task: it localizes inline next.
WindowCommit(p) ==
  /\ alive[p]
  /\ winOwner = p                          \* in-memory continuation: ungated
  /\ ~ownerLocalizing
  /\ serving' = TRUE
  /\ legState' = "standby"
  /\ window' = "young"
  /\ esnap' = "remote"
  /\ ownerLocalizing' = TRUE
  /\ UNCHANGED <<alive, claim, leader, legWarm, winOwner, crashes, collided>>

(***************************************************************************)
(* The owner after the flip — inline localization, in-flight and ungated   *)
(* (the Lease never interrupts it).  OwnerReroot copies E_f locally and    *)
(* set_parents the head onto it; OwnerLocalized is localize's last step,   *)
(* record_in_sync behind the HotFix tie (the leg must still be a live      *)
(* raid member) — mark_in_sync clears the marker in the same CAS.  A       *)
(* failure anywhere returns: OwnerDefer keeps the clock (HandOff = "off",  *)
(* or the hand-off write itself failed — "the grace path still recovers    *)
(* it"); OwnerHandOff drops it as the owner stops.                         *)
(***************************************************************************)

OwnerReroot(p) ==
  /\ alive[p]
  /\ winOwner = p
  /\ ownerLocalizing
  /\ esnap = "remote"
  /\ esnap' = "local"
  /\ UNCHANGED <<alive, claim, leader, legState, legWarm, serving, window, winOwner, crashes>>
  /\ UNCHANGED <<ownerLocalizing, collided>>

OwnerLocalized(p) ==
  /\ alive[p]
  /\ winOwner = p
  /\ ownerLocalizing
  /\ esnap = "local"
  /\ serving
  /\ legState' = "insync"
  /\ window' = "none"
  /\ esnap' = "none"
  /\ winOwner' = "none"
  /\ ownerLocalizing' = FALSE
  /\ claim' = [claim EXCEPT ![p] = "none"]
  /\ UNCHANGED <<alive, leader, legWarm, serving, crashes, collided>>

OwnerDefer(p) ==
  /\ alive[p]
  /\ winOwner = p
  /\ ownerLocalizing
  /\ winOwner' = "none"
  /\ ownerLocalizing' = FALSE
  /\ claim' = [claim EXCEPT ![p] = "none"]
  /\ UNCHANGED <<alive, leader, legState, legWarm, serving, window, crashes>>
  /\ UNCHANGED <<esnap, collided>>

\* THE FIX: hand_off_hot_rejoin as the owner stops — only a STANDBY whose
\* marker still carries a clock qualifies (a stale+marker, what a live
\* pre-flip window looks like, keeps its clock).  A marker without a
\* clock reconciles at once: modelled as "old".
OwnerHandOff(p) ==
  /\ HandOff # "off"
  /\ alive[p]
  /\ winOwner = p
  /\ ownerLocalizing
  /\ winOwner' = "none"
  /\ ownerLocalizing' = FALSE
  /\ claim' = [claim EXCEPT ![p] = "none"]
  /\ window' = (IF legState = "standby" /\ window = "young" THEN "old" ELSE window)
  /\ UNCHANGED <<alive, leader, legState, legWarm, serving, crashes>>
  /\ UNCHANGED <<esnap, collided>>

\* MUTATION HandOff = "whileLocalizing": the clock is dropped while the
\* owner is still localizing — it does not stop.
OwnerEarlyHandOff(p) ==
  /\ HandOff = "whileLocalizing"
  /\ alive[p]
  /\ winOwner = p
  /\ ownerLocalizing
  /\ legState = "standby"
  /\ window = "young"
  /\ window' = "old"
  /\ UNCHANGED <<alive, claim, leader, legState, legWarm, serving, winOwner, crashes>>
  /\ UNCHANGED postVars

(***************************************************************************)
(* The reconciler — hot-rejoin maintenance performed UNDER THE CATCH-UP    *)
(* CLAIM, gated by the grace (ReconcileReady), dispatched on sync_state.   *)
(* The reconciler cannot see winOwner — that is the whole point; the       *)
(* ghost `collided` records each time one of its arms acts while an        *)
(* owner's in-memory window is live.                                       *)
(*                                                                         *)
(* stale + marker (pre-flip): the scrub (the F50 mechanism verbatim) —     *)
(* stale+marker looks like a dead window, the scrub wipes the prestaged    *)
(* artifacts (legWarm) and clears the marker.  With MarkerGrace, a YOUNG   *)
(* marker is left completely alone.                                        *)
(*                                                                         *)
(* standby + marker (post-flip, resume_standby): leg live -> localize,     *)
(* in_sync; leg gone + not localized -> demote to stale, deleting the      *)
(* esnap head (ordinary catch-up rebuilds it); leg gone + localized ->     *)
(* clear the marker, an ordinary standby at E_f.                           *)
(***************************************************************************)

ScrubMarked(p) ==
  /\ alive[p]
  /\ claim[p] = "catchup"                  \* in-flight: ungated
  /\ ReconcileReady
  /\ legState = "stale"
  /\ legWarm' = FALSE
  /\ legState' = "stale"
  /\ window' = "none"
  /\ collided' = (collided \/ winOwner # "none")
  /\ UNCHANGED <<alive, claim, leader, serving, winOwner, crashes, esnap, ownerLocalizing>>

ReconcileLocalize(p) ==
  /\ alive[p]
  /\ claim[p] = "catchup"
  /\ ReconcileReady
  /\ legState = "standby"
  /\ esnap # "none"
  /\ serving                               \* live_head_leg: configured in the raid
  /\ legState' = "insync"
  /\ window' = "none"
  /\ esnap' = "none"
  /\ collided' = (collided \/ winOwner # "none")
  /\ UNCHANGED <<alive, claim, leader, legWarm, serving, winOwner, crashes, ownerLocalizing>>

ReconcileDemote(p) ==
  /\ alive[p]
  /\ claim[p] = "catchup"
  /\ ReconcileReady
  /\ legState = "standby"
  /\ esnap = "remote"
  /\ ~serving
  /\ legWarm' = FALSE                      \* bdev_lvol_delete of the esnap head
  /\ legState' = "stale"
  /\ window' = "none"
  /\ esnap' = "none"
  /\ collided' = (collided \/ winOwner # "none")
  /\ UNCHANGED <<alive, claim, leader, serving, winOwner, crashes, ownerLocalizing>>

ReconcilePromote(p) ==
  /\ alive[p]
  /\ claim[p] = "catchup"
  /\ ReconcileReady
  /\ legState = "standby"
  /\ esnap = "local"
  /\ ~serving
  /\ window' = "none"
  /\ esnap' = "none"
  /\ collided' = (collided \/ winOwner # "none")
  /\ UNCHANGED <<alive, claim, leader, legState, legWarm, serving, winOwner, crashes>>
  /\ UNCHANGED ownerLocalizing

\* The grace's quantitative content as an ordering axiom: a marker ages
\* past the grace only once no live window owns it (windows span ~250ms,
\* the grace 300s).  Weakly fair — time passes.  (Post-flip the clock was
\* refreshed at the flip and inline localization is the owner's to
\* finish: the axiom now also says a marker does not age while its owner
\* is localizing — the premise the hand-off's safety argument names.)
MarkerAge ==
  /\ window = "young"
  /\ winOwner = "none"
  /\ window' = "old"
  /\ UNCHANGED <<alive, claim, leader, legState, legWarm, serving, winOwner, crashes>>
  /\ UNCHANGED postVars

(***************************************************************************)
(* The environment: process death (in-memory registry and task state       *)
(* vanish — the marker does NOT), and leadership movement.  TakeOver is    *)
(* the Lease TTL doing its job (off a dead holder; unbudgeted, fair).      *)
(* SpuriousChange is a renewal hiccup deposing a LIVE holder (budgeted):   *)
(* the deposed leader's in-flight dispatch keeps running — the overlap     *)
(* the tick-granularity Lease cannot close and the grace must survive.     *)
(* LegLoss is the gate167 event: the esnap leg dies after the flip (its    *)
(* parent's source spdk_tgt killed, or the leg excluded) — budgeted with   *)
(* the deaths so the leg is not lost forever.                              *)
(***************************************************************************)

ProcDie(p) ==
  /\ alive[p]
  /\ crashes < MaxCrashes
  /\ alive' = [alive EXCEPT ![p] = FALSE]
  /\ claim' = [claim EXCEPT ![p] = "none"]
  /\ winOwner' = (IF winOwner = p THEN "none" ELSE winOwner)
  /\ ownerLocalizing' = (IF winOwner = p THEN FALSE ELSE ownerLocalizing)
  /\ crashes' = crashes + 1
  /\ UNCHANGED <<leader, legState, legWarm, serving, window, esnap, collided>>

TakeOver(q) ==
  /\ ~alive[leader]
  /\ alive[q]
  /\ leader' = q
  /\ UNCHANGED <<alive, claim, legState, legWarm, serving, window, winOwner, crashes>>
  /\ UNCHANGED postVars

SpuriousChange(q) ==
  /\ alive[leader]
  /\ alive[q]
  /\ q # leader
  /\ crashes < MaxCrashes
  /\ leader' = q
  /\ crashes' = crashes + 1
  /\ UNCHANGED <<alive, claim, legState, legWarm, serving, window, winOwner>>
  /\ UNCHANGED postVars

LegLoss ==
  /\ esnap # "none"
  /\ serving
  /\ crashes < MaxCrashes
  /\ serving' = FALSE
  /\ crashes' = crashes + 1
  /\ UNCHANGED <<alive, claim, leader, legState, legWarm, window, winOwner>>
  /\ UNCHANGED postVars

Next ==
  \/ MarkerAge
  \/ LegLoss
  \/ \E p \in Procs :
       \/ AcquireCatchup(p)
       \/ ReleaseClaim(p)
       \/ CatchUp(p)
       \/ WindowOpen(p)
       \/ WindowCommit(p)
       \/ OwnerReroot(p)
       \/ OwnerLocalized(p)
       \/ OwnerDefer(p)
       \/ OwnerHandOff(p)
       \/ OwnerEarlyHandOff(p)
       \/ ScrubMarked(p)
       \/ ReconcileLocalize(p)
       \/ ReconcileDemote(p)
       \/ ReconcilePromote(p)
       \/ ProcDie(p)
       \/ TakeOver(p)
       \/ SpuriousChange(p)

\* Recovery and progress machinery is weakly fair; deaths, spurious
\* leadership moves, leg losses and the mutation's early hand-off are
\* the environment.
Fairness ==
  /\ \A p \in Procs :
       /\ WF_vars(AcquireCatchup(p))
       /\ WF_vars(ReleaseClaim(p))
       /\ WF_vars(CatchUp(p))
       /\ WF_vars(WindowOpen(p))
       /\ WF_vars(WindowCommit(p))
       /\ WF_vars(OwnerReroot(p))
       /\ WF_vars(OwnerLocalized(p))
       /\ WF_vars(OwnerDefer(p))
       /\ WF_vars(OwnerHandOff(p))
       /\ WF_vars(ScrubMarked(p))
       /\ WF_vars(ReconcileLocalize(p))
       /\ WF_vars(ReconcileDemote(p))
       /\ WF_vars(ReconcilePromote(p))
       /\ WF_vars(TakeOver(p))
  /\ WF_vars(MarkerAge)

Spec == Init /\ [][Next]_vars /\ Fairness

(***************************************************************************)
(* THE THEOREM (the F50 loss, named): a leg is never serving cold — the    *)
(* flip only ever lands the payload its open verified.  The NoGrace        *)
(* mutation must violate this: a spuriously-deposed leader's in-flight     *)
(* catch-up dispatch scrubs the new leader's young window (wiping the      *)
(* prestaged payload), and the blind flip commits a cold leg into the      *)
(* serving raid.  So must HandOff = "atIntent": a clockless intent marker  *)
(* is the same live window with the grace switched off for it.             *)
(***************************************************************************)
Inv_NoColdAdmission == serving => legWarm

(***************************************************************************)
(* THE HAND-OFF'S THEOREM (2026-12-12): no reconciler arm — scrub,         *)
(* localize, demote, promote — ever acts on a marker while an owner's      *)
(* in-memory window is live.  The hand-off may drop the grace's evidence   *)
(* only because its owner has stopped; HandOff = "whileLocalizing" (the    *)
(* clock dropped, the owner still localizing) must violate it.             *)
(***************************************************************************)
Inv_NoReconcileUnderLiveOwner == ~collided

\* Shape lemmas, checked so they are theorems rather than comments: a
\* live owner's marker is never resolved under it (so the single-valued
\* winOwner never has two owners to hold); a marker is either pre-flip
\* (stale, no esnap head) or post-flip (standby, an esnap head); an esnap
\* head is never left without its marker (the marker is the only record
\* that the head still depends on a survivor's export); and the owner
\* localizes only as a window's owner.
Inv_Shape ==
  /\ (winOwner # "none" => window # "none")
  /\ (window # "none" =>
        \/ (legState = "stale" /\ esnap = "none")
        \/ (legState = "standby" /\ esnap # "none"))
  /\ (esnap # "none" => window # "none")
  /\ (ownerLocalizing => winOwner # "none")

Inv == TypeOK /\ Inv_NoColdAdmission /\ Inv_NoReconcileUnderLiveOwner /\ Inv_Shape

(***************************************************************************)
(* Liveness.  Every marker resolves (commit, or age-then-scrub after the   *)
(* owner died) unless every process is dead; and the leg eventually        *)
(* serves once the failure budget settles — including the full crash-      *)
(* recovery story: owner dies mid-window, marker ages, the survivor        *)
(* takes the lease, scrubs, re-warms, re-opens, commits.                   *)
(* LostLegResolves (2026-12-12): an esnap leg lost after the flip leaves   *)
(* the record's standby+marker — demoted to stale, or (localized) cleared  *)
(* to a plain standby — never in_sync.  EVENTUALLY only: "by the next      *)
(* tick" (the hand-off) vs "300 s after the flip" (without it) is a time   *)
(* bound TLA does not express; the HandOff = "off" world satisfies it too. *)
(***************************************************************************)
WindowResolves ==
  [](window # "none" => <>(window = "none" \/ AllDead))

EventuallyServes ==
  <>[](crashes < MaxCrashes \/ serving \/ AllDead)

LostLegResolves ==
  [](esnap # "none" /\ ~serving =>
       <>(AllDead \/ (window = "none" /\ legState \in {"stale", "standby"})))

================================================================================
