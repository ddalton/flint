#!/usr/bin/env python3
"""Write the record shape's cfgs on FlintCatchupSG rev 21 (this directory): the 2026-12-06
batch (../2026-12-06-record-shape/mkcfg.py) with the unstage capture on, gated as the code
gates it (CaptureGated), and a fourth shape, the crash and the zombie move together (the
proof's setting). Resize = FALSE, which is rev 17 exactly.

  python3 mkcfg.py            # writes cfg/*.cfg next to this script

The record shape: Stamp FALSE, AckAfterMark TRUE, StageDefer FALSE, as on 2026-12-06; now
Capture TRUE with CaptureGated TRUE, the shipped capture (ef3a6f48): it marks only when the raid
is online and every configured base is a record writer.

Arms (sizes as on 2026-12-06: R2f1e2 two replicas, one failure, MaxEpoch 2; R3f2e3 three, two,
three; shapes lost, crash, zombie, and both = crash and zombie move on together):
  Rec_*        the record shape with the gated capture: each must pass
  RecNoCap_*   the capture off: the 2026-12-06 setting (lost, crash, zombie R2f1e2: the same
               counts as there, an identity check), and the both shape new
  RecCtl_*     no barrier (AckAfterMark FALSE), the gated capture on: each must fail
  RecUngated_* the capture ungated (CaptureGated FALSE, rev 20's): the depth-4 trace of
               2026-12-06's RecCap_ (the capture marks the last in-sync leg)
"""
import os, sys
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), '..', '2026-11-07-resize'))
from mkcfg import FULL, SHAPES as SHAPES3, SAFE, sizes, val  # noqa: E402  (rev 18's batch)

SHAPES = dict(SHAPES3, both=dict(Crash=True, ZombieMoves=True))
RECORD = dict(Stamp=False, AckAfterMark=True, StageDefer=False, Capture=True, CaptureGated=True)
# Resize = FALSE: rev 17 exactly (the other resize knobs are then read nowhere)
RES = dict(Resize=False, SizeGuard=True, Reserve=True, FinishAtCreate=True, FsAfterCtl=True,
           MoveBeforeAck=True, RetryRuns=True, MoveCrash=True,
           FsToDevice=True, AlignMoves=False, OldTailRead=False, MoveWait=False)
INV = SAFE + ['Inv_ReadUnique']
REPS = {2: '{r1, r2}', 3: '{r1, r2, r3}'}
SIZES = {f'R{n}f{f}e{e}': dict(sizes(n, f, 1, e, 1, 3), Reps=REPS[n])
         for n in (2, 3) for f in (1, 2) for e in (2, 3) if f < n}
KINDS = {
    'Rec': ({}, 'pass'),
    'RecNoCap': (dict(Capture=False), 'pass'),
    'RecCtl': (dict(AckAfterMark=False), 'VIOL:Inv_NoNewLoss (no barrier)'),
    'RecUngated': (dict(CaptureGated=False), 'VIOL:Inv_NoNewLoss (the ungated capture marks the last in-sync leg, depth 4)'),
}

ARMS = []
def arm(kind, size, shape):
    over, expect = KINDS[kind]
    c = dict(FULL); c.update(SHAPES[shape]); c.update(RES); c.update(RECORD); c.update(over)
    name = f'{kind}_{size}_{shape}'
    lines = [f'\\* PR 92 record shape, rev 21 with Resize FALSE (rev 17), {kind}: {size}, {shape}, SymV',
             f'\\* expect: {expect}', '\\* spec: FlintCatchupSGSymV.tla', 'SPECIFICATION Spec', 'CONSTANTS']
    lines += [f'  {k} = {val(v)}' for k, v in SIZES[size].items()] + ['  MaxSz = 2']
    lines += [f'  {k} = {val(v)}' for k, v in sorted(c.items())]
    lines += [f'INVARIANT {" ".join(INV)}', 'CHECK_DEADLOCK FALSE', 'SYMMETRY Perms', 'VIEW ViewVars']
    ARMS.append((name, '\n'.join(lines) + '\n'))

for shape in SHAPES:
    for size in ('R2f1e2', 'R2f1e3', 'R3f1e2', 'R3f2e2', 'R3f2e3'):
        arm('Rec', size, shape)
    for size in ('R2f1e2', 'R3f2e2'):
        arm('RecCtl', size, shape)
    arm('RecNoCap', 'R2f1e2', shape)
for size in ('R2f1e3', 'R3f1e2', 'R3f2e2', 'R3f2e3'):
    arm('RecNoCap', size, 'both')
arm('RecUngated', 'R2f1e2', 'lost')

if __name__ == '__main__':
    out = os.path.join(os.path.dirname(os.path.abspath(__file__)), 'cfg')
    os.makedirs(out, exist_ok=True)
    for name, text in ARMS:
        open(os.path.join(out, name + '.cfg'), 'w').write(text)
    print(len(ARMS), 'cfgs in', out)
