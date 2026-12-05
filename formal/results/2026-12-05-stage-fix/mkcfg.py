#!/usr/bin/env python3
"""Write the rev 20 cfgs (FlintCatchupSG 996fb5ae): the two candidate fixes for the stage's
fallback to the record when no attached leg's stamp is readable (the item7g counterexamples
of 2026-12-05: Inv_MembersHold at depth 14, Inv_NoNewLoss at depth 13, three replicas).

Every arm has both resize fixes adopted on 2026-12-04 (AlignMoves, FsToDevice FALSE), and
SYMMETRY and VIEW through ../2026-12-04-resize-gen/FlintCatchupSGSymV.tla.

  python3 mkcfg.py            # writes cfg/*.cfg next to this script

Arms:
  Ctl_R3_lost_b1m3      both stage knobs off: rev 19's item7g-lost-m3 exactly (VIOL, 9,823,609 / 14)
  Old_*                 OldTailRead: no stamp at the tail, the reader also reads the PV capacity's tail
  Wait_*                MoveWait: no stage while an attachable leg is mid-move
  *_R3_*  three replicas, one failure (the cluster); *_R2_* two replicas
"""
import os, sys
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), '..', '2026-11-07-resize'))
from mkcfg import FULL, SHAPES, SAFE, RINV, sizes, val  # noqa: E402  (rev 18's batch)

RES = dict(Resize=True, SizeGuard=True, Reserve=True, FinishAtCreate=True, FsAfterCtl=True,
           MoveBeforeAck=True, RetryRuns=True, MoveCrash=True,
           FsToDevice=False, AlignMoves=True,          # adopted 2026-12-04
           OldTailRead=False, MoveWait=False)          # rev 20's knobs, FALSE = the doc
FIX = {'Old': dict(OldTailRead=True), 'Wait': dict(MoveWait=True), 'Ctl': {}}
INV = SAFE + RINV + ['Inv_ReadUnique']
SIZES = {'R3': dict(sizes(3, 1, 1, 2, 1, 3), Reps='{r1, r2, r3}'),
         'R2': dict(sizes(2, 1, 1, 2, 1, 3), Reps='{r1, r2}')}
SETTINGS = {'b1m3': ('{1}', 3), 'b1m4': ('{1}', 4)}

ARMS = []
def arm(fix, reps, shape, tag):
    blocks, maxsz = SETTINGS[tag]
    c = dict(FULL); c.update(SHAPES[shape]); c.update(RES); c.update(FIX[fix])
    sz = dict(SIZES[reps], Blocks=blocks)
    name = f'{fix}_{reps}_{shape}_{tag}'
    expect = 'VIOL:Inv_MembersHold (rev 19 item7g-lost-m3)' if fix == 'Ctl' else 'pass'
    lines = [f'\\* rev 20, {fix}: blocks {blocks}, MaxSz {maxsz}, {shape}, {reps[1]} replicas, 1 failure, both resize fixes, SymV',
             f'\\* expect: {expect}', '\\* spec: FlintCatchupSGSymV.tla', 'SPECIFICATION Spec', 'CONSTANTS']
    lines += [f'  {k} = {val(v)}' for k, v in sz.items()] + [f'  MaxSz = {maxsz}']
    lines += [f'  {k} = {val(v)}' for k, v in sorted(c.items())]
    lines += [f'INVARIANT {" ".join(INV)}', 'CHECK_DEADLOCK FALSE', 'SYMMETRY Perms', 'VIEW ViewVars']
    ARMS.append((name, '\n'.join(lines) + '\n'))

arm('Ctl', 'R3', 'lost', 'b1m3')
for fix in ('Old', 'Wait'):
    for reps in ('R3', 'R2'):
        for tag in SETTINGS:
            for shape in SHAPES:
                arm(fix, reps, shape, tag)

if __name__ == '__main__':
    out = os.path.join(os.path.dirname(os.path.abspath(__file__)), 'cfg')
    os.makedirs(out, exist_ok=True)
    for name, text in ARMS:
        open(os.path.join(out, name + '.cfg'), 'w').write(text)
    print(len(ARMS), 'cfgs in', out)
