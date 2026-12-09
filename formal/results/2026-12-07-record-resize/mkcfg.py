#!/usr/bin/env python3
"""Write the cfgs for the record shape's resize on FlintCatchupSG rev 22 (this directory).

Rev 22 is rev 21 (../2026-12-07-record-r21/) with the resize as the code does it with no stamp
(Stamp = FALSE): a leg's data is its whole lvol, the fan-out grows one leg at a time, each grow
followed by its best-effort high-water write, the belt checked at the request's start, and every
stage (Stage, StageAdmit, the moved pod's immediate stage) runs the leg-size guard over its own
legs, with the floor max(PV capacity, high-water) skipped when the PV read fails (FloorSkips).
NodeExpandVolume's fs grow is a write through the raid (FsGrowIsWrite): resize2fs and xfs_growfs
commit the new size with writes, so the fs has grown only once a write could be acked, which the
barrier holds while an in-sync leg is out of the raid. A write past the device's end fails.
And the unstage capture as the code has it (capture_raid_membership_at_unstage): gated, its record
write best effort (CaptureBestEffort), and no trust confirm (CaptureConfirms FALSE); rev 21's
capture always marked when the gate held and confirmed the drained raid's trust, the design's §5.

  python3 mkcfg.py            # writes cfg/*.cfg next to this script

The record shape: Stamp FALSE, AckAfterMark TRUE, StageDefer FALSE, the code's capture. A block is its position; a leg starts at one cluster, so
b1m3 is blocks {1} and lvols up to 3 clusters (two grows); b13m3 blocks {1, 3}, block 3 written
once the fs has grown over the second grow's region; b12m4 blocks {1, 2} and up to 4 (three
grows).

Arms (two replicas, one failure, MaxEpoch 2, SymV; shapes lost, crash, zombie, both):
  Code_*        Resize FALSE (rev 17), the code's capture: must pass (sizes as rev 21's)
  Rz_*          the record shape with the code's resize (FloorSkips TRUE, which allows every
                behaviour FALSE does): must pass, data and resize invariants
  RzGhost_*     the fs size a ghost (FsGrowIsWrite FALSE, rev 21's FsGrow): fails Inv_FsLegsFit
                (an acked request's NodeExpandVolume, late, grows the fs to a later request's
                array while an in-sync leg out of the raid is short); RzGhostData_ the same with
                the fs-size invariants (Inv_FsLegsFit, Inv_FsFits) off: whether any acked write
                is lost; RzGhostAcked_ the ghost with the fs grown to the acked size (FsToDevice
                FALSE, the stamp shape's fix of 2026-12-04): must pass
  RzCtl_*       no barrier (AckAfterMark FALSE): must fail Inv_NoNewLoss
  RzNoGuard_*   no leg-size guard (SizeGuard FALSE): must fail Inv_ShortNeverServes
  RzFsEarly_*   the fs (or a block consumer) grows with the array, before the request is acked
                (FsAfterCtl FALSE), the floor read: must fail Inv_FsLegsFit or Inv_FsFits;
                RzFsEarlyData_ the same with the fs-size invariants off (and FloorSkips TRUE)
  RzOff_*       Resize FALSE with rev 21's capture: rev 21's Rec_R2f1e2 counts, exactly (identity)
  NoCap_*       Resize FALSE with the capture off (2026-12-06's setting), R3f2e3 lost only: is
                Code_R3f2e3_lost's count against 2026-12-06's the capture's or the revision's
                (2026-12-09)
  Probe_*       FlintCatchupSGRProbe.tla, no symmetry: each must be reached (FAIL)
"""
import os, sys
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), '..', '2026-11-07-resize'))
from mkcfg import FULL, SHAPES as SHAPES3, SAFE, RINV, sizes, val  # noqa: E402  (rev 18's batch)

SHAPES = dict(SHAPES3, both=dict(Crash=True, ZombieMoves=True))
RECORD = dict(Stamp=False, AckAfterMark=True, StageDefer=False, Capture=True, CaptureGated=True,
              CaptureBestEffort=True, CaptureConfirms=False)
REV21CAP = dict(CaptureBestEffort=False, CaptureConfirms=True)
# the code with no stamp: the fs grows to the device after the request is acked; the knobs of
# the stamp's move (Reserve, FinishAtCreate, MoveBeforeAck, AlignMoves, OldTailRead, MoveWait)
# are read nowhere with Stamp FALSE, and keep rev 20's values
RES = dict(Resize=True, SizeGuard=True, Reserve=True, FinishAtCreate=True, FsAfterCtl=True,
           MoveBeforeAck=True, RetryRuns=True, MoveCrash=True,
           FsToDevice=True, AlignMoves=False, OldTailRead=False, MoveWait=False, FloorSkips=True,
           FsGrowIsWrite=True)
INV = SAFE + ['Inv_ReadUnique'] + RINV
DATA = [i for i in INV if i not in ('Inv_FsLegsFit', 'Inv_FsFits')]
REPS = {2: '{r1, r2}', 3: '{r1, r2, r3}'}
SIZES = {f'R{n}f{f}e{e}': dict(sizes(n, f, 1, e, 1, 3), Reps=REPS[n])
         for n in (2, 3) for f in (1, 2) for e in (2, 3) if f < n}
R2, R3 = SIZES['R2f1e2'], SIZES['R3f1e2']
TAGS = {'b1m3': ('{1}', 3), 'b13m3': ('{1, 3}', 3), 'b12m4': ('{1, 2}', 4)}
SYMV = ('FlintCatchupSGSymV.tla', ['SYMMETRY Perms', 'VIEW ViewVars'])

ARMS = []
def arm(name, what, expect, shape, sz, tag, over=None, inv=INV, spec=SYMV):
    c = dict(FULL); c.update(SHAPES[shape]); c.update(RES); c.update(RECORD); c.update(over or {})
    blocks, maxsz = TAGS[tag] if tag else ('{b1}', 2)
    lines = [f'\\* rev 22, record shape, {what}: {shape}, {tag or "Resize FALSE"}',
             f'\\* expect: {expect}', f'\\* spec: {spec[0]}', 'SPECIFICATION Spec', 'CONSTANTS']
    lines += [f'  {k} = {val(v)}' for k, v in dict(sz, Blocks=blocks).items()] + [f'  MaxSz = {maxsz}']
    lines += [f'  {k} = {val(v)}' for k, v in sorted(c.items())]
    lines += [f'INVARIANT {" ".join(inv)}', 'CHECK_DEADLOCK FALSE'] + spec[1]
    ARMS.append((name, '\n'.join(lines) + '\n'))

for sh in SHAPES:
    for tag in TAGS:
        arm(f'Rz_R2_{sh}_{tag}', 'the code\'s resize', 'pass', sh, R2, tag)
    arm(f'RzGhost_R2_{sh}_b13m3', 'the fs size a ghost', 'VIOL:Inv_FsLegsFit', sh, R2, 'b13m3',
        dict(FsGrowIsWrite=False))
    arm(f'RzCtl_R2_{sh}_b13m3', 'no barrier', 'VIOL:Inv_NoNewLoss', sh, R2, 'b13m3', dict(AckAfterMark=False))
    arm(f'RzOff_R2_{sh}', 'identity, Resize FALSE, rev 21\'s capture', 'pass (rev 21 Rec_R2f1e2 counts)', sh, R2,
        None, dict(Resize=False, **REV21CAP), SAFE + ['Inv_ReadUnique'])
    for size in ('R2f1e2', 'R2f1e3', 'R3f1e2', 'R3f2e2', 'R3f2e3'):
        arm(f'Code_{size}_{sh}', 'Resize FALSE, the code\'s capture', 'pass', sh, SIZES[size], None,
            dict(Resize=False), SAFE + ['Inv_ReadUnique'])
arm('NoCap_R3f2e3_lost', 'Resize FALSE, the capture off', 'pass', 'lost', SIZES['R3f2e3'], None,
    dict(Resize=False, Capture=False), SAFE + ['Inv_ReadUnique'])
for sh in ('lost', 'both'):
    arm(f'RzGhostData_R2_{sh}_b13m3', 'the fs size a ghost, the fs-size invariants off', 'pass', sh, R2,
        'b13m3', dict(FsGrowIsWrite=False), DATA)
    arm(f'RzGhostAcked_R2_{sh}_b13m3', 'the fs size a ghost, grown to the acked size', 'pass', sh, R2,
        'b13m3', dict(FsGrowIsWrite=False, FsToDevice=False))
    arm(f'RzNoGuard_R2_{sh}_b13m3', 'no leg-size guard', 'VIOL:Inv_ShortNeverServes', sh, R2, 'b13m3',
        dict(SizeGuard=False))
    arm(f'RzFsEarly_R2_{sh}_b13m3', 'fs grown with the array, the floor read',
        'VIOL:Inv_FsLegsFit or Inv_FsFits', sh, R2, 'b13m3', dict(FsAfterCtl=False, FloorSkips=False))
    arm(f'RzFsEarlyData_R2_{sh}_b13m3', 'fs grown with the array, the fs-size invariants off', 'pass', sh,
        R2, 'b13m3', dict(FsAfterCtl=False), DATA)
PROBES = {'Probe_DataInGrow': 'lost', 'Probe_LateNode': 'lost', 'Probe_SecondGrowData': 'lost',
          'Probe_GuardSplit': 'lost', 'Probe_HwLags': 'lost', 'Probe_RestageInGrow': 'zombie'}
for p, sh in PROBES.items():
    arm(f'{p}_{sh}', f'probe {p}', f'VIOL:{p}', sh, sizes(2, 1, 1, 2, 1, 3), 'b13m3', inv=[p],
        spec=('FlintCatchupSGRProbe.tla', []))
# three replicas for the cluster
for sh in SHAPES:
    for tag in ('b1m3', 'b13m3'):
        arm(f'Rz_R3_{sh}_{tag}', 'the code\'s resize, three replicas', 'pass', sh, R3, tag)
    arm(f'RzCtl_R3_{sh}_b13m3', 'no barrier, three replicas', 'VIOL:Inv_NoNewLoss', sh, R3, 'b13m3',
        dict(AckAfterMark=False))

if __name__ == '__main__':
    out = os.path.join(os.path.dirname(os.path.abspath(__file__)), 'cfg')
    os.makedirs(out, exist_ok=True)
    for name, text in ARMS:
        open(os.path.join(out, name + '.cfg'), 'w').write(text)
    print(len(ARMS), 'cfgs in', out)
