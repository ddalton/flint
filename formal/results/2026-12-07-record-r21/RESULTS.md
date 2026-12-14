# The record shape with the code's capture, and the crash with the zombie move (2026-12-07)

Two of the three items 2026-12-06's batch (`../2026-12-06-record-shape/`) left open.

1. **The unstage capture as the code gates it.** 2026-12-06 kept the capture off: the model's
   capture marked every in-sync leg the raid lacked, the last one too, and failed at depth 4.
   The shipped capture (`capture_raid_membership_at_unstage`, driver.rs:4052-4129,
   replica_sync.rs:1460-1515) fires only when the VolumeAttachment names this node, the raid is
   online, and every configured base backs a replica in the record's writer set. The writer set
   is set at assembly (driver.rs:3190) and pruned by each stale mark. The model has no hot
   rejoin, and `ZombieMark` is off under `MarkGate`, so in the model the gate is exactly
   `members # {} /\ members \subseteq InSyncR`. It can never mark the last leg.
2. **The crash and the zombie move together.** Every 2026-12-06 arm had one of them; the proof's
   setting has both. The `both` shape is that.

`FlintCatchupSG.tla` here is **rev 21** (`6449fd7f`): rev 20 (`996fb5ae`) with a `CaptureGated`
constant. With it TRUE, `Unstage` marks only when `CaptureGate` holds; FALSE is rev 20.
Wrappers as 2026-12-06: `FlintCatchupSGSym.tla` `c9b44d33`, `FlintCatchupSGSymV.tla` `564c9c54`.

Rev 21's capture is the design's (§5 "Source trust"), not quite the code's. When the gate holds
it always marks, and it also confirms the drained raid's trust (`tr`, `htr`). The code's capture
only marks: it confirms no trust, and its record write is best effort, so a failed write marks
nothing (driver.rs:4052-4129). Rev 22 (`../2026-12-07-record-resize/`) has both as knobs, and its
`Code_` arms are these arms with the code's capture.

The arms (`mkcfg.py`, 37 cfgs) are 2026-12-06's record shape (Stamp FALSE, AckAfterMark TRUE,
StageDefer FALSE, Resize FALSE, which is rev 17) with:
- `Rec_`: the capture on and gated (rev 21's: it always marks, and confirms trust). Each must
  pass.
- `RecNoCap_`: the capture off, 2026-12-06's setting. At lost, crash and zombie R2f1e2 these
  must reproduce 2026-12-06's counts, an identity check of rev 21.
- `RecCtl_`: no barrier (AckAfterMark FALSE), the gated capture on. Each must fail.
- `RecUngated_`: the capture ungated (CaptureGated FALSE), rev 20's. It must reproduce 2026-12-06's
  `RecCap_` trace at depth 4.

Invariants and sizes as 2026-12-06: `Inv_NoNewLoss Inv_MembersHold Inv_RaidHolds Inv_AckStamped
Inv_ReadUnique` under SYMMETRY and VIEW. `R2f1e2` is two replicas, one failure, MaxEpoch 2.

## Results

Every run so far gave the verdict its arm wanted.

| Arm | Verdict | Distinct | Depth | Where |
|---|---|---|---|---|
| `Rec_R2f1e2_lost` | HOLD | 85,109 | 25 | workstation |
| `Rec_R2f1e2_crash` | HOLD | 308,983 | 29 | workstation |
| `Rec_R2f1e2_zombie` | HOLD | 209,565 | 32 | workstation |
| `Rec_R2f1e2_both` | HOLD | 867,974 | 35 | workstation |
| `Rec_R2f1e3_lost` | HOLD | 1,645,144 | 34 | workstation |
| `Rec_R2f1e3_crash` | HOLD | 6,640,337 | 38 | workstation |
| `Rec_R2f1e3_zombie` | HOLD | 6,675,147 | 42 | workstation |
| `Rec_R2f1e3_both` | HOLD | 32,679,615 | 45 | workstation |
| `RecNoCap_R2f1e2_lost` | HOLD | 126,842 | 26 | workstation; 2026-12-06's count |
| `RecNoCap_R2f1e2_crash` | HOLD | 243,274 | 29 | workstation; 2026-12-06's count |
| `RecNoCap_R2f1e2_zombie` | HOLD | 241,194 | 31 | workstation; 2026-12-06's count |
| `RecNoCap_R2f1e2_both` | HOLD | 587,607 | 35 | workstation |
| `RecNoCap_R2f1e3_both` | HOLD | 16,315,057 | 46 | workstation |
| `RecCtl_R2f1e2_{lost,crash,zombie,both}` (no barrier) | VIOL `Inv_NoNewLoss` | 367 to 676 | 6 | workstation |
| `RecUngated_R2f1e2_lost` (rev 20's capture) | VIOL `Inv_NoNewLoss` | 96 | 4 | workstation |
| `RecCtl_R3f2e2_{lost,crash,zombie,both}` (no barrier) | VIOL `Inv_NoNewLoss` | 4,054 to 8,988 | 7 | cluster |
| `Rec_R3f1e2_lost` | HOLD | 1,631,808 | 31 | cluster |
| `Rec_R3f1e2_crash` | HOLD | 6,953,944 | 35 | cluster |
| `Rec_R3f1e2_zombie` | HOLD | 13,912,063 | 41 | cluster |
| `Rec_R3f1e2_both` | HOLD | 80,086,642 | 49 | cluster |
| `RecNoCap_R3f1e2_both` | HOLD | 43,000,463 | 46 | cluster |
| `Rec_R3f2e2_lost` | HOLD | 15,987,554 | 37 | cluster |
| `Rec_R3f2e2_crash` | HOLD | 64,381,627 | 41 | cluster |
| `Rec_R3f2e2_zombie` | HOLD | 84,457,008 | 47 | cluster |
| `Rec_R3f2e2_both` | HOLD | 441,531,712 | 51 | cluster |
| `RecNoCap_R3f2e2_both` | HOLD | 253,577,668 | 51 | cluster |
| `Rec_R3f2e3_lost` | HOLD | 988,875,927 | 48 | cluster, 311 s |
| `Rec_R3f2e3_crash` | HOLD | 5,188,144,801 | 53 | cluster, 1,451 s |
| `Rec_R3f2e3_zombie` | HOLD | 11,864,114,213 | 59 | cluster, 3,733 s |
| `Rec_R3f2e3_both` | no violation to depth 34; lost at 35 | 15,380,009,882 (depth 34 complete) | 34 | cluster, 19,820 s: a node's watchdog stopped it (below) |
| `RecNoCap_R3f2e3_both` | not run | | | skipped (2026-12-07): it only compares rev 21's capture with none, and rev 22's `Code_` arms cover the code's capture |

`Rec_R3f2e3_both` did not finish. At depth 35, on 17 of the 25 nodes, the checker grew by about 30 GB, to as much as 106 GB. (Corrected 2026-12-08: the fingerprint tables did not double. At `-fpmem 16000` they cannot, and they spill to disk instead once the cluster holds 20,132,659,200 states; see `../2026-12-07-record-resize/RESULTS.md`, "Why the both arms did not finish". The run is queued again there at `-fpmem 32768`.) vc0120's watchdog then stopped its checker at its 12 GB floor (23:55:40Z), and the run cannot go on without a node. Node 0's DONE line says "ERROR (MISMATCH)", which is how `cluster.sh` reports any run that did not end; no invariant was violated. Every level through depth 34 was checked in full: 15,380,009,882 distinct states. The other R3f2e3 shapes are full passes, the largest the zombie at 11,864,114,213. A full pass of `both` needs a larger `-fpmem`, so that the tables can grow in memory.

While the 16 nodes worked through depth 35, the other 9 sat idle waiting for them. `queue.sh`'s stall check stops a checker that used under 900 s of CPU in an hour, so `keepalive.sh` ran a niced CPU process named `checker` on each node from 23:31Z (the user's call). `keepalive-guard.sh` removed every keepalive once a node was lost (23:57Z), and the 15 nodes still running were stopped by hand, the run being lost.

So the gated capture holds where the ungated one lost the last in-sync leg, and the record shape
holds with the crash and the zombie move on together. The capture changes the space both ways.
Its marks remove the unstages that leave a lost leg unmarked (lost R2f1e2: 85,109 states against
126,842 with it off). Its trust confirm adds trusted epochs (crash: 308,983 against 243,274;
both: 867,974 against 587,607).

## How they ran

Each record line names every input's md5.
- **Workstation** (`workstation.runs.out`): `run.sh`, tla-mc 0.4.1 interpreted, 8 workers.
- **The vc cluster** (`runs.out`: node 0's lines, collected as each run ends): 25 nodes, 40 workers each,
  `-fpmem 16000 -queue-mem 6000`, the 19 `cluster.queue` rows (three replicas: the controls,
  R3f1e2, R3f2e2 and R3f2e3, each shape, and `RecNoCap_` both at each), staged from the
  workstation with `cluster.sh stage` and slots as on 2026-12-06:

      HOSTS="vc0140 vc0109 vc0112 vc0116 ... vc0130 vc0133 ... vc0139" \
      NODE_TLAMC='$HOME/catchup-vc/tla-mc-0.4.2/target/release/tla-mc' VERSION="tla-mc 0.4.2" \
      FPMEM=16000 QMEM=6000 PORT=27700 SLOT_MARGIN=1800 ./cluster.sh stage \
        r21-ctl-r3f2-lost:1800 ... r21-r3f1e2-lost:7200 ... r21-r3f2e2-lost:14400 ... r21-nocap-r3f2e3-both:57600

  The nodes' finished 2026-12-06 queue (`queue.list`) was renamed `queue.list.rec-20261206`
  first. tla-mc 0.4.2 is the build of tla-mc PR #16, as on 2026-12-06: not released, not through
  `formal/tla-mc-gate`.

## Not done

- `Rec_R3f2e3_both`'s second run (`r21-r3f2e3-both-2`, from 2026-12-09 18:30Z under a 24 h cap)
  was not collected: its cluster is out of reach. Nothing rests on it. This arm is the design's
  capture, and rev 22's `Code_R3f2e3_both`, the code's capture in the same shape, is a full pass
  (29,432,085,351 states, `../2026-12-07-record-resize/`). `FlintCatchupRProof.tla` proves rev 22
  with the code's capture, the crash and the zombie move, for any number of replicas
  (`../../rproof/RESULTS.md`).

Done since: the code's capture and the record shape's resize (`../2026-12-07-record-resize/`,
rev 22), and the proof.
