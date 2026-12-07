# FlintCatchupR: the TLAPS proof of the record shape (PR 92)

The record shape (`spdk-csi-driver/docs/incremental-replica-rebuild.md` §12, "The record shape, as
built") is the catch-up's approach; PR 88's stamp shape is set aside. The stamp proof
(`FlintCatchupSProof.tla`) fixes the stamp on and so covers nothing here. This is the plan for the
record shape's own proof.

**Status (2026-12-07).** Proved: the record run `rec1` checked all 13,394 obligations of
`FlintCatchupRProof.tla` (`880f20ad`) on a fresh cache, with none failed. Each of the three
controls fails exactly one obligation, the step that reads its premise. See `rproof/RESULTS.md`.

## Claim

THEOREM Safety == Spec => [](Inv_NoNewLoss /\ Inv_MembersHold /\ Inv_RaidHolds)

on `FlintCatchupSG` rev 22 (`formal/results/2026-12-07-record-resize/`, `fc704f84`) under a new
`ASSUME Record`:
- `Resize` FALSE, which is rev 17's rules. The resize stays model-checked only, as for the stamp.
- `Stamp` FALSE, `AckAfterMark` TRUE, `StageDefer` FALSE.
- The code's capture: `Capture`, `CaptureGated` and `CaptureBestEffort` TRUE, `CaptureConfirms` FALSE.
- The rest is rev 17's `Full`: `Crash` and `ZombieMoves` TRUE, Policy "trust", `MarkGate`,
  `LocalLegGuard`, `AssemblyMark`, `RaidFailsAtDrop`, `WriteQuorum = AssemblyQuorum = 1`,
  `LastFails`, `WholeMark`, `OperatorMark`, `InWriteGuard`, `MonitorGuard`, `CutStampsAll` FALSE,
  `BaseInclusive`, `PinRetention`, `CoverageWalk`, `StageOracle` FALSE, ZombieWhere "colocated".

It holds for any number of replicas, blocks, writes, epochs and failures. `Inv_AckStamped`
(`~badAck`) holds trivially with no stamp, since `badAck` never changes.

## Why neither proof carries over

- **T** (`FlintCatchupTProof.tla`, `ASSUME Clean`) has the capture ungated, no crash and no
  zombie. Its `I_Hold` (every record-in_sync leg holds every acked write once the raid is gone)
  rests on that capture. Here the crash and the zombie are on, and `I_Hold` rests on
  record-before-ack instead: `Complete` acks only while every record-in_sync leg is a member, and
  every member landed the write.
- **S** rests on the stamp layer (`IndJ` and the `J_` parts of `IndNew`) and on `StageDefer` TRUE:
  the zombie move only detaches. Here the moved pod stages at once on its new node. S never proved
  that branch, because it is unreachable with the stamp.

## The invariant (peeled 2026-12-07, `formal/results/2026-12-07-record-peel/`)

The candidates are T's `IndInv`, S's restatements and `IndNew`, and the record's own (`R_`, in
`FlintCatchupSGRInd.tla`). They are peeled from Init with the crash and the zombie move both on.
Of 52 first candidates, the 9 S also restated fail at R2f1e2: `I_Ranges`, `I_Members`, `I_Legal`,
`I_AckedEver`, `I_WHi`, `I_HeadHi`, `I_HeadLo`, `I_LegalS2`, and `R_JunkZx`.

The 43 that hold, with `I_ValidLegal`, hold on rev 22 with the code's capture at R2f1e2
(587,607 states), R2f1e3 (16,315,057), R3f1e2 (43,000,463) and R3f2e2 (253,577,668: three
replicas, two failures).

- T's: `TypeOK I_Lineage I_Chain I_Pend I_PendSeen I_Vers I_Reverted I_HeadPend I_Session
  Inv_TrustComplete`, and **`I_Hold` and `I_Fresh` in both halves**, which S had to drop.
- S's restatements: `I_RangesS I_MembersS I_HoldAtt I_LegalS I_AckedEverS I_WHiS I_AckMono
  I_HeadLoS I_FreshS2 I_NoBadLoss Inv_AckedHeld`.
- S's `IndNew` without the stamp: `I_SnapPend I_WHiC I_HeadLoC I_HeadLoA I_StandbyLegal I_HeadHiC
  I_SnapLegal I_PendTop I_PendNext I_CutLegal I_InSyncLegal I_ValidLegal J_ZxSb J_ZCut J_ZxOut`.
- The record's:
  - `R_HoldIn`: every record-in_sync leg holds every acked write, with no exemption for a write in
    flight.
  - `R_InSyncNE`: an in-sync leg is left.
  - `R_ZxStale`: the moved pod's stage marks the zombie's leg, so the zombie writes a stale leg.
  - `R_ZxOut`.
- The goals `Inv_MembersHold` and `Inv_RaidHolds`, which follow from `I_MembersS` and `R_HoldIn`.

The proof's `IndInv` drops what follows from the rest. With the stamp frozen, some conjuncts
coincide: S's `J_RelHoldS` is `R_HoldIn`, its `J_RelInSync` is `R_InSyncNE`, and `I_FreshS2` is
`I_Fresh`'s detached half.

There is no model-checked inductiveness check: a TypeOK-bounded one is out of reach at 89
variables. As for S, the agents' counterexamples to induction feed the invariant (`NEEDS-INV`), each
peeled from Init before it is used.

## Structure

- **The generator.** `formal/gen-FlintCatchupRProof.py`, from `gen-FlintCatchupSProof.py`: T's
  preamble and type layer (TypeOK -> TypeOKT, Clean -> Record), then `formal/rproof/*.tla-part`.
  Never hand-edit the output.
- **The steps.** One case per `Next` disjunct, as S's `I_Next`. `Next` is
  `(NextOld /\ RFollow) \/ ResizeActs`; with Resize FALSE, `RFollow` leaves the resize variables
  unchanged and `ResizeActs` never steps.
- **One `Disabled` lemma** for what never steps under Record: the stamp's actions (`StampLand`,
  `Release`, `RecordConfirm`, `HeldFail`, `ZombieStamp`, `StageDecree`), `StageRisk`, `StageRec`,
  `ZombieAck` (`ZombieReleases` needs the stamp), `ZombieMark` (MarkGate), `AdmitRefuse` (the tie
  only), and `ResizeActs`.
- **The stamp's variables.** Each live step leaves them unchanged (`NoStamp`, `EndRaidS`, and
  `MoveS` = `NoStamp`), except `zjv` (the zombie's writes) and `zfreed` (hygiene).
- **The parts**, against S's classification:

  | Part | From | What changes |
  |---|---|---|
  | type layer | T's, and S's 10/20 | the zombie's immediate stage; no stamp types to prove (frozen) |
  | 40 ind | new | `RInd`, a frame per conjunct, `I_Init`, `I_Goal` |
  | 51 data | S's | `Complete` under `AckAfterMark` gives `R_HoldIn'`; `Drop`'s `LossS` is `NoStamp` |
  | 52 path | S's | `R_InSyncNE` through `MonitorGuard`, `InWriteGuard`, `LastFails` |
  | 53 cut, 54 session, 55 copy | S's | the `J_` facts they used, replaced |
  | 56 stage | T's and S's | `Stage` takes `Attachable` (T's); `Unstage`'s gated best-effort capture; `CrashUnstage` (S's) |
  | 57 admit | T's | `StageAdmit` takes `Attachable` |
  | 58 zombie | S's, and new | the immediate stage: members `A`, the zombie's leg marked (`AsmExcl`) |
  | 59 | new | `Disabled` |
  | 60 stutter, 61 next | S's | |

## How it runs

- **Agents.** About six at once, one part group each, with `sproof/AGENTS.md` as the base of
  their brief. Split proofs finely: a z3 timeout can mean a false goal.
- **tlapm** bfa9468 on troveval (`/root/catchup/tlapm`; see the memory note on that host). Every run
  goes in a `systemd-run --scope -p MemoryMax=... -p CPUWeight=20`, because the host carries the
  user's kind clusters. The vc nodes have no tlapm: vc0103/04/05/10 run Ozone SCM, and vc0101 is
  shared.
- **The record.** Fresh-cache range runs, cut at lemma boundaries, with the input md5s asserted
  (`sproof/tlapm-tally.py`), as c31 did. Then the controls, one premise flipped at a time:
  - `AckAfterMark` FALSE must fail at `Complete` (`R_HoldIn`);
  - `CaptureGated` FALSE must fail at `Unstage` (`R_InSyncNE`: the last in-sync leg marked);
  - `MonitorGuard` FALSE must fail at `MarkStale` (`R_InSyncNE`).

  Each was checked as a model first (`Ctl_*` in the peel directory, the 44 from Init at R2f1e2):
  - `AckAfterMark` breaks `R_HoldIn` at depth 5.
  - The other two end at depth 4 with every leg stale, which is `R_InSyncNE`'s case. The
    checker names `I_Hold` and `Inv_AckedHeld`, which also need an in-sync leg and come first in
    the list.
