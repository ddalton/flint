#!/usr/bin/env python3
"""Write the record shape's cfgs (PR 92, series patch 0014 and the driver) on FlintCatchupSG
rev 20 (996fb5ae) with Resize = FALSE, which is rev 17 exactly: §12's "record shape, as
built", §5's arm (b), on the final rules (§5 ran arm (b) on rev 13 only).

Not resize (2026-12-06): rev 19/20's resize is the stamp shape's. A leg's grow ends with a move
of the stamp to the new tail (mv, cells, otl), and the leg-size guard (Fit, GuardOK) is on
the stamped stages only: with Stamp = FALSE every stage attaches a short leg
(Inv_ShortNeverServes at depth 4, Rec_ and RecCtl_ alike). PR 92's raids have no stamp and no
superblock, so their resize (lvol resize, raid1_resize) needs its own arm: the gate's item 7
for the record shape, to build.

The record shape is a setting of the model, not new model code:
  Stamp = FALSE         no membership stamp (SG is then FlintCatchupT exactly, the stamp
                        variables frozen)
  AckAfterMark = TRUE   record-before-ack: a write that landed completes only once every
                        record-in_sync leg is a member of the raid (Complete), i.e. every leg
                        the raid lost is marked stale first: 0014's hold, the node agent's
                        record then confirm
  StageDefer = FALSE    F36c's last-writer defer dropped when an in-sync leg attaches
                        (freshness_gate::defer_dropped_by_barrier); a zombie move stages at once
  Capture = FALSE       as in every stamp arm and §5's lost-mark arm (b). The model's capture
                        (Unstage) marks every in-sync leg the raid lacks, the last one too; the
                        shipped capture (ef3a6f48) fires only when every configured base is in
                        the writer set, so the model's is wider than the code's: with the drain
                        (OperatorMark) and LastFails on, it marks the last in-sync leg stale at
                        depth 4 (RecCap_*). Under record-before-ack its marks are redundant: a
                        leg the raid dropped is marked before the next ack
The rest is the proof's final setting (rev 17's Full, ../2026-11-07-resize/mkcfg.py FULL).
SYMMETRY and VIEW through FlintCatchupSGSymV (the view drops only three write-only ghosts).

  python3 mkcfg.py            # writes cfg/*.cfg next to this script

Arms (R2: two replicas, one failure; R3f1, R3f2: three replicas, one or two failures; R3f2 is
§6's survivor divergence: a write lands on one leg, the raid fails the other two before either
mark lands, the write is acked, the consumer leaves; e2: MaxEpoch 2, e3: MaxEpoch 3):
  Rec_*      the record shape: each must pass
  RecCtl_*   the control: the same with AckAfterMark FALSE (no barrier): each must fail
  RecCap_*   the record shape with the model's capture on: informational
"""
import os, sys
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), '..', '2026-11-07-resize'))
from mkcfg import FULL, SHAPES, SAFE, RINV, sizes, val  # noqa: E402  (rev 18's batch)

RECORD = dict(Stamp=False, AckAfterMark=True, StageDefer=False, Capture=False)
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
    'RecCtl': (dict(AckAfterMark=False), 'VIOL:Inv_MembersHold (no barrier: §5 "today", d7-d8 on rev 13)'),
    'RecCap': (dict(Capture=True), 'VIOL:Inv_NoNewLoss (informational: the model\'s capture marks the last in-sync leg, depth 4)'),
}

ARMS = []
def arm(kind, size, shape):
    over, expect = KINDS[kind]
    c = dict(FULL); c.update(SHAPES[shape]); c.update(RES); c.update(RECORD); c.update(over)
    sz = dict(SIZES[size])
    name = f'{kind}_{size}_{shape}'
    lines = [f'\\* PR 92 record shape, rev 20 with Resize FALSE (rev 17), {kind}: {size}, {shape}, SymV',
             f'\\* expect: {expect}', '\\* spec: FlintCatchupSGSymV.tla', 'SPECIFICATION Spec', 'CONSTANTS']
    lines += [f'  {k} = {val(v)}' for k, v in sz.items()] + ['  MaxSz = 2']
    lines += [f'  {k} = {val(v)}' for k, v in sorted(c.items())]
    lines += [f'INVARIANT {" ".join(INV)}', 'CHECK_DEADLOCK FALSE', 'SYMMETRY Perms', 'VIEW ViewVars']
    ARMS.append((name, '\n'.join(lines) + '\n'))

for shape in SHAPES:
    for size in ('R2f1e2', 'R2f1e3', 'R3f1e2', 'R3f2e2', 'R3f2e3'):
        arm('Rec', size, shape)
    for size in ('R2f1e2', 'R3f2e2'):
        arm('RecCtl', size, shape)
arm('RecCap', 'R2f1e2', 'lost')

if __name__ == '__main__':
    out = os.path.join(os.path.dirname(os.path.abspath(__file__)), 'cfg')
    os.makedirs(out, exist_ok=True)
    for name, text in ARMS:
        open(os.path.join(out, name + '.cfg'), 'w').write(text)
    print(len(ARMS), 'cfgs in', out)
