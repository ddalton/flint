# The record shape's proof, invariant layer: brief for the parallel agents (2026-12-07)

**Goal.** A TLAPS proof of `THEOREM Safety == Spec => []Goal` for `FlintCatchupSG` rev 22 under
`ASSUME Record` (`formal/FlintCatchupRProof-PLAN.md`), by the inductive invariant `IndAll`.

**Your job.** For the Next disjuncts assigned to you, replace the `OMITTED` of each stub
`LEMMA I_<X>R == ASSUME IndAll, <disjunct> PROVE IndAll'` in your part file with a proof. Keep each
statement exactly as the stub has it: `61-next` cites them by name and shape. Another session
(`main`) owns everything else.

All paths below are under `~/github/flint-spdk-barrier/formal/`.

## Files (read-only unless named yours)

- **Model:** `FlintCatchupSG.tla`, rev 22 (md5 `fc704f84`). `NextOld` is near line 1680. Under
  `Record`:
  - Stamp FALSE: every stamp action is disabled, and each live step leaves the stamp alone
    (`NoStamp`; `RFrozen` says the stamp's variables stay at Init).
  - Resize FALSE: `RFollow` changes only the resize variables, which `IndAll` doesn't read.
  - AckAfterMark TRUE: `Complete` acks only while `InSyncR \subseteq members`.
  - StageDefer FALSE: `ZombieMove` stages at once on the new node.
  - The code's capture (`Unstage`): gated by `CaptureGate == members # {} /\ members \subseteq InSyncR`.
    When the gate holds it marks `{q \in InSyncR : q \notin members}`, or marks nothing (best
    effort). `conf'` is all TRUE, `tr' = tr`, `htr'` is all FALSE.
  - Crash and ZombieMoves TRUE; Policy "trust"; MarkGate; LastFails, WholeMark, MonitorGuard,
    InWriteGuard, OperatorMark; AssemblyMark; WriteQuorum = AssemblyQuorum = 1.
- **The conjuncts:** `FlintCatchupRInd.tla` (md5 `ed7a367f`): S's candidate definitions, with the
  record's `R_` conjuncts at the end. Do not edit.
- **The invariant:** `rproof/40-ind.tla-part`. Read it first. It has
  `IndAll == TypeOK /\ IndT /\ IndS /\ IndN /\ IndR`, the groups' definitions, a frame `F_<X>` for
  every conjunct, `SessionOther`, `SessionOtherG`, `RevOther`, `I_Init` and `I_Goal`. It is
  checked (job sk1).
- **The generator:** `gen-FlintCatchupRProof.py`. Do not edit. It emits:
  - the head (`ASSUME Const`, `ASSUME Record`, `TypeOKT`, `TyStampS`);
  - a prelude (`AsmSetR`: `AsmSet = Attachable /\ AsmMarks(AsmSet) = AsmExcl(Attachable)`;
    `AsmSetSub`; `TyStA`, `TyGh`, `C_NoStamp`);
  - T's type layer (`T_*`, the chain lemmas `AncBound` .. `CopyRead`, `StageAdmitFacts`);
  - then `rproof/*.tla-part` in name order: `10/20/30` the type layer per disjunct (`S_Ty*`:
    `ASSUME TypeOK, <disjunct> PROVE TypeOK'`, which you cite for `TypeOK'`), `40-ind`, `51..58`
    (yours), `59-disabled`, `60-stutter`, `61-next`.
- **YOURS:** `rproof/<NN>-<tag>.tla-part`, named in your assignment. Plain TLA+ text, no MODULE
  header or footer. Helper lemmas of your own go in your part, under your prefix.

## The reference proofs

- **`FlintCatchupSProof.tla`** (the stamp proof, every obligation proved; its parts in
  `sproof/*.tla-part`). The same actions with the crash and the zombie on, under a different
  invariant (`IndInv /\ IndNew`, with the stamp layer `IndJ`). Its per-action lemmas (`I_<X>`,
  `I_<X>All`) are your template.
  - The catch-up, cut, copy and session reasoning carries over.
  - Replace whatever used a `J_` fact by the record's:
    - `R_HoldIn`: every record-in_sync leg holds every acked write, no exemption for a write in
      flight.
    - `R_InSyncNE`: an in-sync leg is left.
    - `R_ZxStale`: `zx # 0 => dState[zx] = "stale"` (strengthened 2026-12-07 from `# "insync"`,
      the zombie and admit agents' NEEDS-INV: it excludes a standby zombie leg too).
    - `I_MembersS` and `I_Hold`.
  - With the stamp frozen, S's `J_RelHoldS` is literally `R_HoldIn`, its `J_RelInSync` is
    `R_InSyncNE`, and its `I_FreshS2` is `I_Fresh`'s detached half. S's `rmemA` is `R`.
- **`FlintCatchupTProof.tla`** (T's proof: no crash, no zombie, the ungated capture). For `I_Hold`
  and `I_Fresh` in both halves, which S dropped, and T's `Stage`, `StageAdmit` and `Unstage`.

## Where the record shape differs from S (S's proof won't carry over here)

- **`Complete`.** Record-before-ack: the ack needs `InSyncR \subseteq members`, and every member
  landed the write (`I_Pend`), so `R_HoldIn'` and `I_Hold'` hold for the acked block. There is no
  `hold`.
- **`Drop`, `FaultOut`, `Drain`.** `LossS` is `NoStamp`: no barrier variable.
- **`Unstage`.** The gated, best-effort capture (above). With the gate, the members are in sync
  and not empty, so a mark keeps an in-sync leg (`R_InSyncNE'`). `CrashUnstage` is S's.
- **`Stage`, `StageAdmit`.** `AsmSet = Attachable` (`AsmSetR`), marks `AsmExcl(Attachable)`. No
  stamp is read, as in T.
- **`ZombieMove`.** The immediate stage, which S never proved:
  - `A == {r \in InSyncR : Reachable(r) /\ r # z}`, `members' = FitOf(A) = A` (no resize), and
    `attached` stays TRUE.
  - `StaleMarks((IF FenceMark THEN {z} ELSE {}) \cup AsmExcl(F))` marks `z` (`R_ZxStale'`), and
    every in-sync leg outside `A`.
  - `zx' = z`; `MoveS` is `NoStamp`.
- **`Zombie`.** Its write never joins `ackedEver` (that needs the stamp); its version joins `zjv`.
  It writes `zx`, which is stale, not standby (`R_ZxStale`).
- **`ZombieHygiene`.** `zfreed' = zx`, `zx' = 0`.

`IndAll`'s 44 conjuncts were model-checked from Init, up to three replicas and two failures
(`results/2026-12-07-record-peel/`). A conjunct you can't preserve is a proof gap or a missing
strengthening: see below.

## Generate and check

- Generate:
  `RPROOF_PARTS=10-ty,20-ty,30-ty,40-ind,<NN> python3 gen-FlintCatchupRProof.py /tmp/rproof-<tag>/rp.tla`
  (your own scratch directory). Find your lemma's line range in the output.
- Check: `rproof/rcheck.sh /tmp/rproof-<tag>/rp.tla <tag><N> 4 <bl> <el>`.
  - Job names are your tag plus 1, 2, 3 ...; never reuse one. Use **4 threads**.
  - It prints `RESULT ...`, then every obligation not proved, with its text.
  - At most five tlapm runs go at once on the host, so your run may wait for a slot.
  - Check your own lemma's range only, never the whole file.
- **Split proofs finely:** one obligation per conjunct, `<2>` steps per case, and `DEF` only what
  the step needs. z3 times out on a goal over a whole group. `IndSplit`/`IndSplitP` and the group
  definitions let you take `IndAll'` apart.
  - SG's context is larger than S's (89 variables), and a step S proved in one shot may time out
    here. Split it.
  - A timeout can also mean a FALSE goal: check the step against the definitions first.

## When the invariant is not enough

- **A conjunct not preserved.** Find the concrete situation: a state satisfying `IndAll` where
  your step breaks it. If it is real, `SendMessage` to `main` AT ONCE (do not wait for your
  report) with the state and the argument. Then carry on, with the gap as an extra `ASSUME`
  hypothesis on your lemma marked `\* NEEDS-INV: <fact>`.
- **A fact that holds in reachable states but is not in `IndAll`.** Propose the smallest
  strengthening the same way. `main` model-checks it (the peel) and adds it to `IndAll` for
  everyone.

## Never

- No git, no commits, no push.
- No ssh, scp or any command on another machine except through `rproof/rcheck.sh`.
- Do not edit the generator, the model, `FlintCatchupRInd.tla`, `40-ind`, `59`, `61`, or another
  agent's part.

## Report

When every lemma of yours checks, or after about 4 hours. At most 40 lines:
- each lemma and its status;
- your final job's name and its `RESULT` line;
- every `NEEDS-INV`, with why;
- surprises.
