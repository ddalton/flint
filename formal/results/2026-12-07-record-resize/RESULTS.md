# The record shape with the code's capture and the code's resize (2026-12-07)

This batch covers the last model items for PR 92's record shape:
- the unstage capture as the code has it;
- the volume resize, which 2026-12-06 left out
  (`../2026-12-06-record-shape/RESULTS.md`, gap 1: SG's resize is the stamp shape's).

`FlintCatchupSG.tla` here is **rev 22** (`fc704f84`), rev 21 (`../2026-12-07-record-r21/`,
`6449fd7f`) with the resize rule for the record shape. Every change is gated on `Stamp = FALSE`,
or on a new knob set to rev 21's value, so `Stamp = TRUE` is rev 21 exactly and so is
`Resize = FALSE`.

## Rev 22

What the code does with no stamp, read from PR 92's branch:

- **The capture** (`capture_raid_membership_at_unstage`, driver.rs:4052-4129;
  `unstage_capture`, replica_sync.rs:1483-1515). It marks the in-sync legs that aren't
  configured bases, gated as in rev 21. Its record write is best effort, and it confirms no
  trust. `CaptureBestEffort` lets the write fail and mark nothing. `CaptureConfirms` FALSE drops
  the trust confirm. Rev 21's capture (FALSE, TRUE) always marked when the gate held and
  confirmed the drained raid's trust, which is the design's §5.
- **No stamp, no superblock.** A leg's data is its whole lvol: `Tail = 0`, so there is no
  reserve, no tail cluster and no stamp move. `CopyStamp`, `ZeroOld` and `ClearPrev` need the
  stamp, and Init has no stamp bytes. A leg starts at one cluster.
- **The fan-out** (expand.rs:61-165). The belt (every replica in_sync in the record) is checked
  once, when the request starts. Then each leg's `resize_leg` (main.rs:712-760) grows the lvol
  and writes the high-water annotation `chert.us/leg-size-applied` (`encode_applied`: the max of
  the old value and the request). That write is best effort; a failure is logged and the leg
  still counts as grown. The legs are grown one at a time. Capacity is patched (`ExpandDone`)
  only when every leg's call returned, with no second belt check.
  - In the model: `GrowLeg` needs no belt and no other leg mid-call. A new `HwWrite(r)` raises
    `hw` to the request or leaves it. `ExpandDone` drops the belt.
- **The guard on every stage** (`create_raid_from_replicas`, driver.rs:2270-2360;
  `leg_size_guard::partition_legs`). The largest cohort of the stage's own legs is kept. Below
  the floor, max(PV capacity, high-water) (`merge_floor`), the stage fails. A failed PV read
  leaves no floor (`pv_capacity_bytes` returns None), which is `FloorSkips`.
  - It applies in `Stage`, in `StageAdmit`, and in the moved pod's immediate stage on its new
    node (`ZombieMove` with no defer). That immediate stage is now a raid create, so the array is
    sized there. The excluded legs are marked stale by the assembly's write (`AsmExcl`). The
    admission's align (`align_dst_head_size`) grows a short standby to its source, as rev 19 has
    it.
- **NodeExpandVolume's fs grow is a write** (`FsGrowIsWrite`). resize2fs and xfs_growfs commit
  the new size with writes through the raid. So the fs has grown only once a write could be
  acked, which under the barrier means every record-in_sync leg is a member. A write past the
  device's end fails at the raid (`DevOK`).
  - Rev 21's `FsGrow` grew a ghost fs size with no write. With the barrier that ghost gives the
    failure below, and no data is lost.

Wrappers as rev 21: `FlintCatchupSGSym.tla` `c9b44d33`, `FlintCatchupSGSymV.tla` `564c9c54`.
Probes: `FlintCatchupSGRProbe.tla` (`9ce520c4`).

## The arms

`mkcfg.py`, 72 cfgs. They are the record shape (Stamp FALSE, AckAfterMark TRUE, StageDefer
FALSE) with the code's capture, MaxVer 1, Retain 1, MaxAsm 3. Shapes: lost, crash, zombie, and
`both` (the crash and the zombie move together). A block is its position.
- `b1m3`: blocks {1}, lvols up to 3 clusters (two grows).
- `b13m3`: blocks {1, 3}. Block 3 is written once the fs has grown over the second grow's
  region.
- `b12m4`: blocks {1, 2}, lvols up to 4 (three grows).

Invariants: `Inv_NoNewLoss Inv_MembersHold Inv_RaidHolds Inv_AckStamped Inv_ReadUnique` and the
resize invariants (`Inv_RTypes Inv_ArrayLeBases Inv_FsFits Inv_FsRangeClean Inv_VacatedZero
Inv_ShortNeverServes Inv_MoveFinished Inv_NoWipe Inv_FsLegsFit`), under SYMMETRY and VIEW.

## Results

Every run that finished gave the verdict its arm wanted.

**Identity and the code's capture (Resize FALSE).**

| Arm | Verdict | Distinct | Depth | |
|---|---|---|---|---|
| `RzOff_R2_{lost,crash,zombie,both}` (rev 21's capture) | HOLD | 85,109 / 308,983 / 209,565 / 867,974 | 25 / 29 / 32 / 35 | rev 21's `Rec_R2f1e2_*`, exactly |
| `Code_R2f1e2_{lost,crash,zombie,both}` | HOLD | 126,842 / 243,274 / 241,194 / 587,607 | 26 / 28 / 31 / 35 | the capture-off counts |
| `Code_R2f1e3_{lost,crash,zombie,both}` | HOLD | 2,757,019 / 5,217,417 / 6,669,338 / 16,315,057 | 35 / 38 / 40 / 46 | the capture-off counts |

The code's capture reaches as many states as the capture off, at every arm both ran: 2026-12-06's
`Rec_` counts, and rev 21's `RecNoCap_` both. A mark it writes at an unstage is one the monitor
(`WholeMark`) can write just before the unstage, so the capture only shortens paths (crash: depth
28, not 29). The capture-off results of 2026-12-06 stand for the code's capture where the counts
agree. Rev 21's capture differs both ways: its marks remove states (lost: `RzOff_` 85,109
against `Code_` 126,842) and its trust confirm adds them (both: 867,974 against 587,607).

**The resize.**

| Arm | Verdict | Distinct | Depth |
|---|---|---|---|
| `Rz_R2_lost_b1m3` | HOLD | 40,166,418 | 41 |
| `Rz_R2_crash_b1m3` | HOLD | 76,292,489 | 42 |
| `Rz_R2_zombie_b1m3` | HOLD | 74,264,660 | 44 |
| `Rz_R2_both_b1m3` | HOLD | 175,868,264 | 48 |
| `Rz_R2_lost_b13m3` | HOLD | 44,045,060 | 41 |
| `Rz_R2_crash_b13m3` | HOLD | 83,324,303 | 42 |
| `Rz_R2_zombie_b13m3` | HOLD | 81,721,384 | 45 |
| `Rz_R2_both_b13m3` | HOLD | 193,008,599 | 49 |
| `RzGhostData_R2_{lost,both}_b13m3` (the ghost fs, the fs-size invariants off) | HOLD | 44,122,459 / 194,703,716 | 41 / 49 |
| `RzGhostAcked_R2_{lost,both}_b13m3` (the ghost fs grown to the acked size) | HOLD | 36,669,537 / 158,288,712 | 40 / 49 |
| `RzFsEarlyData_R2_{lost,both}_b13m3` (the fs grown with the array, the fs-size invariants off) | HOLD | 60,622,872 / 274,265,773 | 41 / 49 |
| `Rz_R2_lost_b12m4` (three grows) | HOLD | 226,365,630 | 47 |
| `Rz_R2_crash_b12m4` | HOLD | 422,471,112 | 48 |
| `Rz_R2_zombie_b12m4` | HOLD | 403,994,670 | 51 |
| `Rz_R2_both_b12m4` | HOLD | 938,910,919 | 55 |
| `RzGhost_R2_{lost,crash,zombie,both}_b13m3` (the fs size a ghost) | VIOL `Inv_FsLegsFit` | 149,513 to 415,681 | 12 |
| `RzCtl_R2_{lost,crash,zombie,both}_b13m3` (no barrier) | VIOL `Inv_NoNewLoss` | 1,155 to 2,059 | 6 |
| `RzNoGuard_R2_{lost,both}_b13m3` (no leg-size guard) | VIOL `Inv_ShortNeverServes` | 265, 357 | 4 |
| `RzFsEarly_R2_{lost,both}_b13m3` (the fs grows with the array, before the ack) | VIOL `Inv_FsLegsFit` | 1,791, 3,134 | 6 |
| `Probe_{DataInGrow,GuardSplit,HwLags,RestageInGrow}` | reached | 111 to 206 | 3 |
| `Probe_LateNode_lost`, `Probe_SecondGrowData_lost` | reached | 101,979, 47,654 | 10, 9 |

`RzGhost_` is rev 19's late-node finding (F2) in the record shape. The trace at depth 12:
1. Request 2 grows r1. r1's path goes out and the raid drops it, but the record still calls r1 in
   sync.
2. Request 2 grows r2 and is acked; its NodeExpandVolume is still pending.
3. Request 3 starts (the belt passes on the record), grows r2 only, and the raid {r2} grows to 3.
4. The pending NodeExpandVolume grows the fs to the device, 3, past r1's 2.

With the fs grow a write (`FsGrowIsWrite`, the code), step 4 waits behind the barrier until r1 is
marked stale.

Even with the fs size a ghost, no acked write is lost:
- `RzGhostData_` holds the data invariants.
- `RzFsEarlyData_` holds them even with the fs, or a block consumer's device, growing as soon as
  the array does. The barrier acks no write while an in-sync leg is out of the raid.
- `RzGhostAcked_` grows the fs to the acked request's size only, the stamp shape's fix of
  2026-12-04. It holds every invariant, `Inv_FsLegsFit` included.

So the record shape needs no NodeExpandVolume change.

**Three replicas (the cluster).**

| Arm | Verdict | Distinct | Depth |
|---|---|---|---|
| `RzCtl_R3_{lost,crash,zombie,both}_b13m3` (no barrier) | VIOL `Inv_NoNewLoss` | 10,625 to 28,092 | 7 |
| `Code_R3f1e2_lost` | HOLD | 2,568,273 | 31 |
| `Code_R3f1e2_crash` | HOLD | 5,354,255 | 34 |
| `Code_R3f1e2_zombie` | HOLD | 12,083,077 | 41 |
| `Code_R3f1e2_both` | HOLD | 43,000,463 | 46 |
| `Code_R3f2e2_lost` | HOLD | 24,114,062 | 38 |
| `Code_R3f2e2_crash` | HOLD | 48,916,397 | 41 |
| `Code_R3f2e2_zombie` | HOLD | 86,153,537 | 47 |
| `Code_R3f2e2_both` | HOLD | 253,577,668 | 51 |
| `Code_R3f2e3_lost` | HOLD | 1,773,792,966 | 49 |
| `Code_R3f2e3_crash` | HOLD | 3,779,744,171 | 53 |
| `Code_R3f2e3_zombie` | HOLD | 8,803,835,150 | 58 |
| `Code_R3f2e3_both` | HOLD | 29,432,085,351 | 63 |
| `Rz_R3_lost_b1m3` | HOLD | 3,034,833,618 | 50 |
| `Rz_R3_crash_b1m3` | HOLD | 6,189,814,410 | 52 |
| `Rz_R3_zombie_b1m3` | HOLD | 13,160,532,410 | 58 |
| `Rz_R3_both_b1m3` | HOLD | 45,790,695,350 | 63 |
| `Rz_R3_lost_b13m3` | HOLD | 3,260,599,160 | 50 |
| `Rz_R3_crash_b13m3` | HOLD | 6,638,201,664 | 52 |
| `Rz_R3_zombie_b13m3` | HOLD | 14,250,426,725 | 58 |
| `Rz_R3_both_b13m3` | HOLD | 49,491,508,898 | 64 |

The two `Rz_R3_both` arms are the second queue's reruns. Their first runs, on the first queue, lost a node in depth 37, with no violation through depth 36 (18,453,257,294 and 18,862,848,468 distinct; below).

At one failure (`f1e2`), the code's capture reaches as many states as the capture off. Lost, crash and zombie are 2026-12-06's capture-off `Rec_R3f1e2_` counts exactly, and both is rev 21's `RecNoCap_R3f1e2_both`. Only the crash's depth is shorter (34, not 35).

At two failures and MaxEpoch 2 (`f2e2`) the counts are again exact: 2026-12-06's `Rec_R3f2e2_`, and rev 21's `RecNoCap_R3f2e2_both`.

At MaxEpoch 3 (`f2e3`) they are close but not equal, at the same depths:

| Shape | `Code_` | 2026-12-06's `Rec_` (capture off) | Difference |
|---|---|---|---|
| lost | 1,773,792,966 | 1,773,792,965 | +1 |
| crash | 3,779,744,171 | 3,779,744,180 | −9 |
| zombie | 8,803,835,150 | 8,803,835,162 | −12 |

The cluster's counts don't depend on the node count. `Code_R3f2e3_both`'s stopped runs on 33 and 32 nodes (below) match its full pass, to the state, at the depths they reached. Rev 21's `Rec_R3f2e3_both` also matched itself on 25 and 31 nodes through depth 34. So the difference is in the models, not in the checker.

It may not come from the capture. The two sides also differ by model revision: rev 22 with `Resize` FALSE against 2026-12-06's model. Rev 21's capture-off arms matched 2026-12-06's counts wherever both ran (`R2f1e2` lost, crash and zombie), but neither rev 21 nor rev 22 has a capture-off run at `f2e3`. If the capture is the cause, then the argument above, that a capture mark is one the monitor could write just before the unstage, is not exact at `f2e3`. `NoCap_R3f2e3_lost`, a capture-off run of rev 22, is queued to tell which,
was not run (Not done). Safety does not rest on it: `FlintCatchupRProof.tla` proves the code's
capture directly, for any number of replicas.

`Code_R3f2e3_both` has no capture-off count, because rev 21's `RecNoCap_R3f2e3_both` was skipped. It is the first full pass of a `both` shape at `f2e3`.

**Why the first both runs did not finish.** Each lost a node to its watchdog's 12 GB floor (vc0120,
node 7, at 06:35Z; vc0112, node 2, at 13:31Z), and node 0 then hung until `queue.sh`'s stall
check stopped it. Node 0's DONE lines say "ERROR (MISMATCH)", as for any run that did not end;
no invariant was violated. Rev 21's `Rec_R3f2e3_both` was lost the same way. The cause is
`-fpmem 16000`, not the nodes' memory:
- tla-mc's seen set is 1024 shards, each a table of 8-byte slots that doubles at 3/4 full, up to
  `-fpmem` / 1024 / 8 slots (`store.rs`, `FpSet::new` and `Table::full`). 16000 MB allows 2,048,000
  slots: just short of 2^21, so each table stops at 2^20 slots (8 GB a node) and spills to a
  sorted file at 786,432 fingerprints. That is 805,306,368 a node, or 20,132,659,200 on 25 nodes.
- Every run that was lost crossed that count in the level it was lost in: these two in depth 37
  (18.45 B and 18.86 B through 36), rev 21's in depth 35 (15.38 B through 34). Every full pass
  on the 25 nodes stayed below it (the largest, `Rz_R3_zombie_b13m3`, 14.25 B).
- On all 25 nodes the checker grew within the same ten-minute sample (05:46Z, 12:49Z): from 43 GB
  (46 GB for b13m3) by 22 to 50 GB, then on to 75 to 104 GB. Rev 21's grew on 18 of them, at
  22:58Z, by 16 to 36 GB. The tables cannot grow there, so
  this is the spill's cost. A key that the Bloom filter can't rule out is read from disk, and most keys are
  states seen already, so each node's network thread, which claims its peers' keys, slows down.
  Each asking worker then holds every successor it asked about and has no answer for yet (a full
  state each). Only the asks' bytes are bounded (`OUT_LIMIT`, `cluster.rs`).

So the earlier reading ("the fingerprint tables doubled", `../2026-12-07-record-r21/`) was
wrong: they could not double. At `-fpmem 32768` a table can reach 2^22 slots, 32 GB a node only
if it holds more than 1,610,612,736 fingerprints. The second queue below reran the three arms so,
on 31 nodes, and all three are full passes. Each reached more than the 20,132,659,200 that the 25
nodes held before they spilled. No node's tables grew to 2^22 slots: the largest arm,
`Rz_R3_both_b13m3`, came to 1,596,500,287 fingerprints a node. At 32768 the spill point is
3,221,225,472 a node, or 99,857,989,632 on 31 nodes.

## How they ran

- **Workstation** (`runs.out`): `run.sh`, tla-mc 0.4.1 interpreted, 8 workers.
- `early.runs.out` holds the first runs on rev 22's earlier form (`FlintCatchupSG-513c2fa6.tla`,
  before the capture knobs). They are superseded, and kept because the record is append-only.
- **The stamp shape, unchanged.** rev 20's `Wait_R2_lost_b1m3` (`2026-12-05-stage-fix` on PR 88's
  branch: the stamp's resize with both fixes and the stage fix) ran on rev 20 (vc0131) and on
  rev 22 (vc0132), its cfg with the new knobs at rev 21's values. Both are full passes with the
  same count, 499,823,824 distinct at depth 44 (`stampid.runs.out`; tla-mc 0.4.1 interpreted, 36
  workers, ended 2026-12-07). The rev 22 there is its earlier form, `513c2fa6`, before the capture
  knobs.
- **The vc cluster** (`cluster.queue`, 20 rows): the same 25 nodes as rev 21, tla-mc 0.4.2, 40 workers
  each, `-fpmem 16000 -queue-mem 6000`, PORT 27740, slots with `SLOT_MARGIN=1800`. Staged
  2026-12-08 00:32Z by `stage-after-r21.sh`, once rev 21's queue had ended (the nodes' old
  `queue.list` kept as `queue.list.r21-20261207`). Caps:

  | Rows | Cap per run |
  |---|---|
  | `r22-ctl-r3-*` | 30 min |
  | `r22-rz-r2-*-b12m4` | 4 h; `both` 8 h |
  | `r22-code-r3f1e2-*` | 2 h |
  | `r22-rz-r3-*-{b1m3,b13m3}` | 8 h; `both` 16 h |

  The queue ended 2026-12-08 14:20Z.
- **The second three-replica queue** (2026-12-08, `stage-r3-both.sh`): 33 nodes, the 25 and
  vc0106-08, vc0111, vc0113-15 (dropped 2026-12-06) and vc0132. The other seven of the 40 are left
  out: vc0101 (Impala busy), vc0102 (29 GB available), vc0131 (65 GB), and vc0103-05 and vc0110
  (Ozone SCM). tla-mc 0.4.2, `-fpmem 32768 -queue-mem 6000`, PORT 27780, `SLOT_MARGIN=1800`. Each
  node's old `queue.list` was kept as `queue.list.r22-20261208`, or `queue.list.pr88-sf-20261206` on
  the seven (PR 88's sf-* rows, never run). In order:

  | Rows | Cap per run |
  |---|---|
  | `r22-code-r3f2e2-{lost,crash,zombie}`, `both` | 30 min; `both` 1 h |
  | `r22-code-r3f2e3-{lost,crash,zombie}`, `both` | 1 h, 2 h, 4 h; `both` 16 h |
  | `r22-rz-r3-both-b1m3-2`, `r22-rz-r3-both-b13m3-2` (the rows above, again) | 20 h each |
  | `r21-r3f2e3-both-2` (rev 21's row, `../2026-12-07-record-r21/`) | 24 h |

  `Code_R3f2e*` checks the code's capture at two failures, which 2026-12-06's capture-off `Rec_`
  arms stood for. `Code_R3f2e3_both` is the `Code_` arm that rev 21's `RecNoCap_R3f2e3_both`,
  skipped 2026-12-07, was left to.

  The seven `Code_R3f2e2_*` and `Code_R3f2e3_{lost,crash,zombie}` runs ran on the 33 nodes, in 70
  to 71 s each at `f2e2`, and 430 s, 851 s and 3,493 s at `f2e3`. Then two nodes fell behind in
  turn, and the queue was staged again without each:
  - **33 nodes.** `Code_R3f2e3_both` started at 20:08:56Z. vc0132, under the CDP cluster's load
    (a load average of about 43), fell behind. 8 to 12 GB of its peers' frames went through its
    inbox file each level, while the other nodes waited at the level barrier. The run was stopped
    at 20:52Z, at depth 31, with no violation (3,117,725,063 distinct).
  - **32 nodes, without vc0132** (`stage-r3-both-n32.sh`, PORT 27800; each node's list kept as
    `queue.list.r3both-n33-20261208`). The run started again at 20:58:39Z as
    `r22-code-r3f2e3-both-n32`. vc0111 then fell behind the same way, on its disk: up to 15.9 GB a
    level through its inbox file, at 39% iowait. The run was stopped at 21:58Z, at depth 34, with
    no violation (7,601,624,564 distinct).
  - **31 nodes, without vc0111 either** (`stage-r3-both-n31.sh`, PORT 27820; lists kept as
    `queue.list.r3both-n32-20261208`), staged at 22:04Z. The slots ran from 22:06:19Z, the last
    ending 2026-12-12 08:06Z, with these rows:
    - `r22-code-r3f2e3-both-n31`, 16 h: full pass in 17,959 s.
    - `r22-rz-r3-both-b1m3-2`, 20 h: 23,484 s.
    - `r22-rz-r3-both-b13m3-2`, 20 h: 32,006 s.
    - `r21-r3f2e3-both-2`, 24 h.
    - `r22-nocap-r3f2e3-lost` (`NoCap_R3f2e3_lost`: `Code_R3f2e3_lost` with `Capture` FALSE), 1 h.
      It was appended to the running queue on 2026-12-09 (port 27825). It has no slot, because
      `queue.sh` keeps the `queue.base` it read when it started. The nodes' `queue.sh` was checked
      to be byte for byte the one stage writes.

  The stopped runs' DONE lines say "ERROR (MISMATCH)" with rc 143, as for any run that did not
  end.

  On 31 nodes, other nodes fell behind too, but the runs finished.
  - In `-n31` it was vc0112. Up to 50 GB a level went through its inbox file, and its checker
    waited on disk (66% iowait) while the other 30 nodes waited for it.
  - In `r21-r3f2e3-both-2` it was vc0113 and vc0106, at up to 61 GB a level.

  The six nodes checked, vc0112, vc0113 and vc0106 among them, have the same disks (four Toshiba
  MG04ACA200NY HDDs). Once a node falls behind, the
  frames its peers send it go to its inbox file (tla-mc 0.4.2's `-inbox-mem`, 1024 MB in
  memory), and it reads them back at disk speed, so it stays behind. That costs time, not memory.

## Not done

Both rows below were queued on a cluster that is now out of reach, and were not collected.
- Rev 21's `Rec_R3f2e3_both`, queued again as `r21-r3f2e3-both-2` (the last row above), started
  2026-12-09 18:30:30Z under a 24 h cap. Through depth 34 its counts were the lost run's, to the
  state: 64,277,160,627 generated, 15,380,009,882 distinct. Nothing rests on it: see rev 21's
  record, `../2026-12-07-record-r21/RESULTS.md`.
- `NoCap_R3f2e3_lost`, queued after it, would say where the `f2e3` count differences come from.
  If it gave 2026-12-06's 1,773,792,965, the capture would make the difference; if `Code_`'s
  1,773,792,966, the revision would. It would take about an hour on the cluster (1.8 billion
  states). Only the argument that the capture adds no states rests on it, not safety.
- The liveness observation below is not modelled.

## A liveness observation (SPDK, not modelled)

`raid1_resize` sizes the array from every slot whose desc is open (raid1.c:634-641, v26.09 with
the series). A lost base under 0014's hold keeps its desc open until the confirm
(bdev_raid.c:2806-2820; the desc is closed at :768). So a grow during a hold sizes the array with
the lost base's old size. Nothing re-runs the resize when the base is finally removed
(bdev_raid.c:2527-2546; 0014's release paths don't touch the size). The array stays at the old
size until a resize to a different size, or a new raid create (no superblock: sized from the
bases), and NodeExpandVolume's device check fails until then. Safety is unaffected, since the
model's array may only be smaller than its members. Stock SPDK has the same gap after any base
removal; 0014 widens the window from a quiesce to the record write.
