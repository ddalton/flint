# Rev 19: the resize generalized (gate item 7, option 3) — first results, three design gaps

`formal/FlintCatchupSG.tla` (rev 19, `fafc96dc`) is rev 18 (`FlintCatchupSR.tla`, `a202f0f8`) with
the resize generalized, because rev 18's resize never meets data (`../2026-12-04-resize-gap/`):

- **Any number of expand requests, each to any larger size.** `ExpandStart(t)` for `tgt < t <= MaxSz`
  (MaxSz bounds model checking only); one ControllerExpandVolume at a time (the previous one
  returned success); per-request `mv`; the old tail recorded per leg at its grow (`otl`), and
  `CopyStamp` sets `prev` to it (rev 18 assumed `lv - 1`).
- **Data before, during and after every grow.** A block is its position (`Blocks \subseteq Nat`),
  writable once the fs spans it (`FsOK(x) == fsz >= x`): block 1 is live from Init, block 2 once the
  fs has grown over the first old tail. A data write over a position replaces the stamp bytes there.
- **NodeExpandVolume as the code does it** (`spdk-csi-driver/src/main.rs` `node_expand_volume`):
  pending once a request is acked (`nx`), it checks the device has reached that request's size, then
  grows the fs to the whole device (`resize2fs` / `xfs_growfs` with no size: `FsToDevice`); it may run
  late, during a later request's fan-out.
- **The admission's align** (`align_dst_head_size`, `catchup.rs:1555`, called before the copy at
  2410 and before the final cut at 2866) as the code does it: a plain `resize_lvol`, then the copy of
  "all allocated clusters, holes skipped", so a short standby's old tail keeps its stamp bytes where
  the source has a hole. `AlignMoves` (FALSE = the code) makes the align zero the old tail as a move does.
- `RaidResize` fires on any member grown since the array last sized (`asz`), as `raid1_resize` runs
  on every base's resize.

cfgs from `mkcfg.py`, which imports rev 18's batch (`../2026-11-07-resize/mkcfg.py`) for the final
setting, the shapes and the invariants. tla-mc 0.4.1 on vc0101 (36 workers; `run.sh`, `batch1.sh`,
`batch2.sh`; `runs.out` has every input md5). Two replicas, one failure, MaxVer 1, MaxEpoch 2, MaxAsm 3.

## What holds

| Arms | Result |
|---|---|
| `IdSG_*` (Resize = FALSE, six) | **rev 17 exactly**: 4,218,568 / 31, 40,625,350 / 35 (lost); 5,916,705 / 32, 73,835,786 / 36 (crash); 26,146,988 / 35, 261,440,370 / 39 (zombie), generated counts too |
| `Bug_*` (four planted bugs) | each fails its invariant at rev 18's depth: NoReserve `Inv_ArrayLeBases` 3, ShortAdmitted `Inv_ShortNeverServes` 4, NoFinish `Inv_MoveFinished` 5, FsEarly `Inv_FsRangeClean` 5 |
| `Design_NoRetryRun`, `Design_AckAfterGrow` | as rev 18: `Inv_VacatedZero` 4, `Inv_FsRangeClean` 6 |
| `Probe_DataInMove` | reached at depth 3: a write lands while a leg is mid-move (rev 18 never) |
| `Probe_LateNode` | reached at depth 14: an acked request's node expand pending while a later fan-out has grown the array past it |

## Finding 1: an aligned standby's old tail is never cleaned

`One_{lost,crash,zombie}_r2f1a3` (rev 18's setting: one grow to 3, b1 at 2) fail `Inv_VacatedZero` at
depth 20, 20, 18 (lost: 5,840,317 distinct). The lost trace:

1. Leg 1 fails (2-4). The expand to 3 begins and leg 2 grows (window 1, 5-6). The volume restages on
   leg 2 alone; leg 1 is marked stale (7-8).
2. Catch-up brings leg 1 back as a standby (9-15); the admission aligns it from 2 to 3 and writes the
   assembly's stamp at its new tail (17): `cells[1] = {2, 3}`. The old tail (2) keeps its bytes:
   the align is a plain grow, and the source has no data at 2 for the copy to bring.
3. The expand's fan-out reaches leg 1 (18-21): it is already at the target, so its move has no old
   tail to zero (`otl = 0`) and ends with stamp bytes below its tail.

Rev 18 passed only because its move always zeroed `lv - 1`, which with one-cluster grows is the
aligned leg's old tail. The design does not say what an align does with the old tail, and no later
step has the old tail to clean. Fix candidate: the align moves the stamp as a grow does (`AlignMoves`).

## Finding 2: a late NodeExpandVolume grows the fs over an unmoved old tail

`Design_AlignMoves_lost` (Finding 1's fix on, MaxSz 4, blocks 1 and 2) fails `Inv_FsRangeClean` at depth 15:

1. Request 1 (to 3) grows and moves both legs (2-10) and is acked (11); its NodeExpandVolume is pending.
2. Request 2 (to 4) begins (12). After an unstage, leg 1 grows to 4 (window 1: its stamp still at 3, 13-14).
3. The volume restages (15): the size guard keeps the larger leg 1 though its tail is unreadable and
   marks leg 2 stale; the array is sized from leg 1 (`rsz = 3`), so position 3 is inside it.
4. Request 1's NodeExpandVolume runs (16): the device (3) is at least its size (2), and the fs grows
   to the whole device, `fsz = 3`, over leg 1's old tail, which still holds stamp bytes. Request 2's
   move would later zero that position inside the fs.

The code grows the fs to the device (`main.rs:6185-6196`). Fix candidate: grow the fs to the request's
size (`resize2fs DEV SIZE`, `xfs_growfs -D`): `FsToDevice = FALSE`.

`Design_FsToAcked_lost` (Finding 2's fix alone) still fails Finding 1 (`Inv_VacatedZero`, depth 20).

`Gen_*` (the code's behaviour, blocks {1} and {1, 2}, MaxSz 3 and 4, three shapes) fail the same
way: the MaxSz 3 arms `Inv_VacatedZero` at depth 18-20 (Finding 1), the MaxSz 4 arms
`Inv_FsRangeClean` at depth 15 (Finding 2).

**Both fixes adopted (the user, 2026-12-04):** the align of a short standby moves its stamp (zeroes
the old tail), and NodeExpandVolume grows the fs only to the request's size. From here every
arm has `AlignMoves = TRUE, FsToDevice = FALSE` (`FIXES` in `mkcfg.py`).

## Finding 3: at three replicas the stage falls back to a record that has the lost leg in sync

The cluster ran the six `R3_SymV_*` arms (three replicas, one failure, both fixes; the open-runs
QUEUE's `item7g-*`) on 2026-12-05. Every one fails within 70 s:

| Arm | Invariant | Distinct | Depth |
|---|---|---:|---:|
| lost b1m3, crash b1m3 | `Inv_MembersHold` | 9,823,609; 13,387,605 | 14 |
| lost b1m4, crash b1m4 | `Inv_MembersHold` | 19,633,804; 22,264,086 | 14 |
| zombie b1m3, zombie b1m4 | `Inv_NoNewLoss` | 8,576,198; 14,303,691 | 13 |

The lost trace (vc0140 `~/catchup-vc/run/item7g-lost-m3/node.log`):

1. Leg r1's path fails with write 1 pending; the raid drops r1 and holds (2-4).
2. The new membership's stamp lands on r2 and r3 (5) and the hold releases (6). At three replicas
   a majority of stamps is enough, so the record is not written: it still has r1 in sync. Write 1
   lands on r2 and r3 and is acked (7-9).
3. The volume unstages (10). An expand to 3 grows every leg (11-14): window 1, each leg's stamp
   still at its old tail (2), none at its new tail (3).
4. The volume stages with r1's path back (15). No leg's stamp is readable at its tail, so the stage
   falls back to the record (§12, *The resize's two windows and the short leg*: "the stage falls
   back to the record for that assembly"), which has all three in sync, and admits r1, which
   missed write 1.

The zombie trace is the same to the release; then the expand grows only r1, a second loss drops
r2 (the record marks r2 stale and still has r1 in sync), and the stage admits r1 alone on the
record's word: the acked write is lost.

Rev 18 passed at three replicas only because its grows never met data (`../2026-12-04-resize-gap/`).
Two candidate fixes are rev 20, checked in `../2026-12-05-stage-fix/`. `rev19/FlintCatchupSG.tla`
is rev 19 (`fafc96dc`) as these batches ran it; `run.sh` and `build.sh` use it when it is there.

## Running, unattended from 2026-12-05

Each node has its own `runs.out` (and `peel.out`, `sgwatch.log`) in this directory; `sgwatch.sh`
stops a run's checker, not its batch, when the node falls under its memory floor.

| Node | Batch | What |
|---|---|---|
| vc0101 | `batch2.sh` | `Fix_*` (both fixes, blocks {1} / {1, 2}, MaxSz 3 / 4, three shapes, two replicas), then the probes AlignJunk and SecondGrowData |
| vc0101 | `batch3.sh` (after batch2) | `FixBug_*`, `FixDesign_*` (each must still fail), `FixProbe_*` (reached; AlignJunk must hold), then `peel.sh` on `Ind_{crash,zombie}_{b1m3,b12m4}` |
| vc0132 | `batchB.sh` | checkers built on vc0101 (no cc here): `V_SymV_*_b1m3` (SymV at two replicas: the `Fix_*_b1m3` verdicts, fewer states), `Fix_lost_b12m4_v2` (MaxVer 2), `Fix_*_b12m5` (three grows) |
| vc0131 | `batchC.sh` | `peel.sh` interpreted on `Ind_lost_{b1m3,b12m4}` |
| 32 cluster nodes | `cluster.sh stage` queue | after the rev 18 zombie rerun and nodrain-ctl: `R3_SymV_{lost,crash}_{b1m3,b1m4}` then `R3_SymV_zombie_*` (three replicas, SYMMETRY and VIEW via `FlintCatchupSGSymV.tla`, both fixes, 30 h cap each), as the open-runs QUEUE's `item7g-*` rows. Ran 2026-12-05 07:18Z: Finding 3 |

The peel (`peel.sh`): the S proof's 66 conjuncts (`IndInv /\ IndNew`, every one defined in
`FlintCatchupSInd.tla`) as invariants from Init on rev 19 (`FlintCatchupSGInd.tla`), dropping each
one a round violates (its trace kept in that round's log), until the rest pass. What it drops
is what the rev 19 proof cannot carry over from the S proof unchanged.
