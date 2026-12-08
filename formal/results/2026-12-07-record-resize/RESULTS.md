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

Every run so far gave the verdict its arm wanted.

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

**Three replicas (the cluster, so far).**

| Arm | Verdict | Distinct | Depth |
|---|---|---|---|
| `RzCtl_R3_{lost,crash,zombie,both}_b13m3` (no barrier) | VIOL `Inv_NoNewLoss` | 10,625 to 28,092 | 7 |
| `Code_R3f1e2_lost` | HOLD | 2,568,273 | 31 |
| `Code_R3f1e2_crash` | HOLD | 5,354,255 | 34 |
| `Code_R3f1e2_zombie` | HOLD | 12,083,077 | 41 |
| `Code_R3f1e2_both` | HOLD | 43,000,463 | 46 |
| `Rz_R3_lost_b1m3` | HOLD | 3,034,833,618 | 50 |
| `Rz_R3_{crash,zombie,both}_b1m3`, `Rz_R3_*_b13m3` | running (cluster) | | |

At three replicas too, the code's capture reaches as many states as the capture off: lost, crash and zombie are 2026-12-06's capture-off `Rec_R3f1e2_` counts exactly, and both is rev 21's `RecNoCap_R3f1e2_both`. Only the crash's depth is shorter (34, not 35).

## How they ran

- **Workstation** (`runs.out`): `run.sh`, tla-mc 0.4.1 interpreted, 8 workers.
- `early.runs.out` holds the first runs on rev 22's earlier form (`FlintCatchupSG-513c2fa6.tla`,
  before the capture knobs). They are superseded, and kept because the record is append-only.
- **The stamp shape, unchanged.** rev 20's `Wait_R2_lost_b1m3` (`2026-12-05-stage-fix` on PR 88's
  branch: the stamp's resize with both fixes and the stage fix) runs on rev 20 (vc0131) and on
  rev 22 (vc0132), its cfg with the new knobs at rev 21's values: running.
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

## Not done

- Three replicas: the resize arms after `Rz_R3_lost_b1m3`, running on the cluster (above).
  Rev 21's `Rec_R3f2e3_both` lost a node to memory at depth 35, so the `both` rows here may need
  more memory than these nodes have spare.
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
