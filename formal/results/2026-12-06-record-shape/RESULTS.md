# The record shape on the final rules (2026-12-06)

This PR builds §12's **record shape** (series patch 0014 and the driver): every leg loss is
recorded before the writes that missed it are acknowledged, and there is no stamp. It is the
catch-up's approach; PR 88's stamp shape is set aside (the user, 2026-12-06). §5 checked this
shape, arm (b), on rev 13 only. This batch checks it on the final rules, rev 17's Full setting,
with `FlintCatchupSG.tla` rev 20 (`996fb5ae`, copied here from PR 88's branch,
`formal/catchup-model-files` `23c98e84`) and `Resize = FALSE`, which is rev 17 exactly.

The shape is a setting of the model (`mkcfg.py`):
- `Stamp = FALSE`: SG is then FlintCatchupT exactly, with the stamp variables frozen.
- `AckAfterMark = TRUE`: `Complete` acks a landed write only once every record-in_sync leg is
  a member of the raid, so every leg the raid lost is marked stale first. This is 0014's hold
  and the node agent's record-then-confirm.
- `StageDefer = FALSE`: F36c's defer dropped (`freshness_gate::defer_dropped_by_barrier`). A
  zombie move stages at once.
- `Capture = FALSE`: see the second gap below.

Invariants: `Inv_NoNewLoss Inv_MembersHold Inv_RaidHolds Inv_AckStamped Inv_ReadUnique`, with
SYMMETRY and VIEW through `FlintCatchupSGSymV.tla` (`564c9c54`, on `FlintCatchupSGSym.tla`
`c9b44d33`; the view drops only three write-only ghosts). Sizes: `R2f1e2` is two replicas, one
failure, MaxEpoch 2; `R3f2e3` three replicas, two failures, MaxEpoch 3; and so on. `R3f2` is
§6's survivor divergence: a write lands on one leg, the raid fails the other two before either
mark lands, the write is acked, the consumer leaves. MaxVer 1, Retain 1, MaxAsm 3 throughout.
Each control (`RecCtl_`) differs from its arm in `AckAfterMark` alone.

## Two gaps found while setting it up

1. **The resize model is the stamp shape's.** With `Resize = TRUE` and `Stamp = FALSE`, every
   arm, the record shape and its control alike, fails `Inv_ShortNeverServes` at depth 4: the
   stage attaches a short leg. The leg-size guard (`Fit`, `GuardOK`, `leg_size_guard.rs`) is
   applied on the stamped stages only (`AsmSet == IF Stamp THEN Fit(BaseSet) ELSE Attachable`;
   `Stage`, `StageAdmit` and the zombie move's immediate stage have none). More basically, a
   leg's grow in revs 19 and 20 ends with a move of the stamp to the new tail (`mv`, `cells`,
   `otl`), and these raids have no stamp and no superblock. So the record shape's resize is
   not a setting of SG: it needs its own arm (the gate's item 7, for this shape).
2. **The model's capture is wider than the code's.** `Unstage` with `Capture` marks every
   in-sync leg the raid lacks, the last one too. With the drain (`OperatorMark`) and
   `LastFails` on, that marks the last in-sync leg stale at depth 4 (`RecCap_R2f1e2_lost`: a
   drain takes r1, r2 fails, the unstage marks r2, and no in-sync leg is left). The shipped
   capture (`ef3a6f48`) fires only when every configured base is in the writer set, so it
   would not fire there. Rev 13's arm (b) had capture on with no drain and no `LastFails`. The
   arms here have it off, as every stamp arm and §5's lost-mark arm (b) did. Under
   record-before-ack its marks are redundant: a leg the raid dropped is marked before the next
   ack.

## Results

Every run gave the verdict its arm wanted.

| Arm | Verdict | Distinct | Depth | Where |
|---|---|---|---|---|
| `Rec_R2f1e2_lost` | HOLD | 126,842 | 26 | workstation |
| `Rec_R2f1e2_crash` | HOLD | 243,274 | 29 | workstation |
| `Rec_R2f1e2_zombie` | HOLD | 241,194 | 31 | workstation |
| `Rec_R2f1e3_lost` | HOLD | 2,757,019 | 35 | workstation |
| `Rec_R2f1e3_crash` | HOLD | 5,217,417 | 38 | workstation |
| `Rec_R2f1e3_zombie` | HOLD | 6,669,338 | 40 | workstation |
| `Rec_R3f1e2_lost` | HOLD | 2,568,273 | 31 | cluster; vc0101 the same |
| `Rec_R3f1e2_crash` | HOLD | 5,354,255 | 35 | cluster; vc0101 the same |
| `Rec_R3f1e2_zombie` | HOLD | 12,083,077 | 41 | cluster; vc0101 the same |
| `Rec_R3f2e2_lost` | HOLD | 24,114,062 | 38 | cluster; vc0101 the same |
| `Rec_R3f2e2_crash` | HOLD | 48,916,397 | 41 | cluster; vc0131 the same |
| `Rec_R3f2e2_zombie` | HOLD | 86,153,537 | 47 | cluster; vc0132 the same |
| `Rec_R3f2e3_lost` | HOLD | 1,773,792,965 | 49 | cluster, 491 s |
| `Rec_R3f2e3_crash` | HOLD | 3,779,744,180 | 53 | cluster, 1,091 s |
| `Rec_R3f2e3_zombie` | HOLD | 8,803,835,162 | 58 | cluster, 2,472 s |
| `RecCtl_R2f1e2_{lost,crash,zombie}` (no barrier) | VIOL `Inv_NoNewLoss` | 319 to 456 | 6 | workstation |
| `RecCtl_R3f2e2_lost` (no barrier) | VIOL `Inv_NoNewLoss` | 3,101 | 7 | workstation |
| `RecCtl_R3f2e2_{lost,crash,zombie}` (no barrier) | VIOL `Inv_NoNewLoss` | 4,011 to 6,259 | 7 | cluster |
| `RecCap_R2f1e2_lost` (the model's capture) | VIOL `Inv_NoNewLoss` | 142 | 4 | workstation |

So the record shape holds `Inv_NoNewLoss`, `Inv_MembersHold`, `Inv_RaidHolds` and the rest over
the full space at two and three replicas, one and two failures, two and three epochs, on the
lost mark, the consumer crash and the zombie move, and the same arms without the barrier fail
`Inv_NoNewLoss` at depth 6 or 7. A violation's count depends on where the workers were when it
was found; a pass's does not, and every pass found the same count wherever it ran. The control
cfgs' `\* expect:` comment names `Inv_MembersHold`, from §5's rev 13 rows; `Inv_NoNewLoss` is
found first here, and the cluster queue expected it. The cfgs are kept as they ran, so their
md5s match the records.

## How they ran

Each record line names every input's md5: `FlintCatchupSG.tla` `996fb5ae`, the two wrappers
and the cfg.
- **Workstation** (`workstation.runs.out`): `run.sh`, tla-mc 0.4.1 interpreted, 8 workers.
- **The vc cluster** (`cluster.runs.out`, node 0's lines): 25 nodes, 40 workers each,
  `-fpmem 16000 -queue-mem 6000`, the twelve `cluster.queue` rows, staged from the workstation
  with no driver on 2026-12-06 and done by 04:29Z, 80 minutes after the start, every run well
  inside its cap. No watchdog stopped anything; the largest run's checker peaked at 49 GB on a
  node with at least 66 GB available.

      HOSTS="vc0140 vc0109 vc0112 vc0116 ... vc0130 vc0133 ... vc0139" \
      NODE_TLAMC='$HOME/catchup-vc/tla-mc-0.4.2/target/release/tla-mc' VERSION="tla-mc 0.4.2" \
      FPMEM=16000 QMEM=6000 PORT=27600 SLOT_MARGIN=1800 ./cluster.sh stage \
        rec-ctl-r3f2-lost:1800 ... rec-r3f1e2-lost:14400 ... rec-r3f2e2-lost:28800 ... rec-r3f2e3-zombie:57600

  The cluster ran tla-mc 0.4.2, the build of tla-mc PR #16 (a node's received frames past
  `-inbox-mem` go to a file; before it, cluster runs grew past their memory and were lost).
  0.4.2 is not released and has not been through `formal/tla-mc-gate`. It changes only the
  cluster's inbox, and the single-node runs on 0.4.1 found the same counts on the six arms
  both ran; the three `R3f2e3` passes rest on 0.4.2 alone.
- **Single nodes, a backup** (`backup.runs.out`): `batchR.sh`, tla-mc 0.4.1, vc0101 compiled,
  vc0131 and vc0132 interpreted.

`cluster.sh` is PR 88's open-runs driver with one change, fixed wall-clock slots
(`SLOT_MARGIN`): every run ends by the same instant on every node, so a run that dies cannot
leave the nodes on different runs, as happened on 2026-12-05. It reads its QUEUE from
`cluster.queue` here. The slots were tested first with a fake four-run queue on a node outside
the cluster: a checker that ignores SIGTERM is stopped at its slot's end and killed two
minutes later (BOUNDED), a run that never connects gives up at its slot's end, a normal run
holds. A run whose slot ended during the 30 s pause before its start still started; the copy
here skips it.

## Not done

- The record shape's resize (gap 1): its own arm, to build.
- The model's capture narrowed to the code's gate (gap 2), and the arms rerun with it on.
- A proof of the record shape. None exists; the stamp proof is rev 17 with the stamp.
