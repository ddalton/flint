#!/usr/bin/env python3
"""Write the FlintCatchupSG (rev 19) cfgs: the resize generalized (gate item 7, option 3).

Rev 18's batch (../2026-11-07-resize/mkcfg.py) gives the final setting (FULL), the fault
shapes, the invariants and sizes(); this adds rev 19's constants. A block is its position.

  python3 mkcfg.py            # writes cfg/*.cfg next to this script

Arms:
  IdSG_*      Resize = FALSE: must reproduce rev 17's spaces exactly (the IdS_ rows)
  One_*       one grow to size 3, b1 at position 2: rev 18's setting, for comparison
  Gen_*       data in the initial fs (block 1) and in a grown region (block 2), one or two grows
  Probe_*     reachability probes on Gen settings: each must FAIL (the setting is not vacuous)
  Bug_*, Design_*  planted bugs and design alternatives: each must fail its named invariant
"""
import os, sys
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), '..', '2026-11-07-resize'))
from mkcfg import FULL, SHAPES, SAFE, RINV, sizes, val  # noqa: E402  (rev 18's batch)

# the doc and the code: the fs grows to the device; the align is a plain resize (FALSE)
RES_ON = dict(Resize=True, SizeGuard=True, Reserve=True, FinishAtCreate=True,
              FsAfterCtl=True, MoveBeforeAck=True, RetryRuns=True, MoveCrash=True,
              FsToDevice=True, AlignMoves=False)
RES_OFF = dict(RES_ON, Resize=False)
PROBES = ['Probe_DataInMove', 'Probe_LateNode', 'Probe_SecondGrowData', 'Probe_AlignJunk']

ARMS = []
def arm(name, what, expect, shape, sz, inv, res=RES_ON, over=None, maxsz=3, blocks='{1, 2}',
        spec='FlintCatchupSG.tla', tail=()):
    c = dict(FULL); c.update(SHAPES[shape]); c.update(res); c.update(over or {})
    sz = dict(sz, Blocks=blocks)
    lines = [f'\\* {what}', f'\\* expect: {expect}', f'\\* spec: {spec}', 'SPECIFICATION Spec', 'CONSTANTS']
    lines += [f'  {k} = {val(v)}' for k, v in sz.items()]
    lines += [f'  MaxSz = {maxsz}']
    lines += [f'  {k} = {val(v)}' for k, v in sorted(c.items())]
    lines += [f'INVARIANT {" ".join(inv)}', 'CHECK_DEADLOCK FALSE'] + list(tail)
    ARMS.append((name, '\n'.join(lines) + '\n'))

R2 = sizes(2, 1, 1, 2, 1, 3)
for sh in SHAPES:
    for (mv, me, ma) in ((1, 2, 3), (2, 2, 3)):
        arm(f'IdSG_{sh}_v{mv}e{me}a{ma}', f'identity: SG with Resize = FALSE, {sh}, 2 replicas', 'pass (IdS_ counts)',
            sh, sizes(2, 1, mv, me, 1, ma), SAFE, res=RES_OFF, maxsz=2, blocks='{b1}')
    arm(f'One_{sh}_r2f1a3', f'rev 18 setting on SG: one grow to 3, b1 at 2, {sh}, 2 replicas', 'pass',
        sh, R2, SAFE + RINV, blocks='{2}')
    for (blocks, maxsz, tag) in (('{1}', 3, 'b1m3'), ('{1, 2}', 3, 'b12m3'), ('{1}', 4, 'b1m4'), ('{1, 2}', 4, 'b12m4')):
        arm(f'Gen_{sh}_{tag}', f'generalized: blocks {blocks}, MaxSz {maxsz}, {sh}, 2 replicas, 1 failure', 'pass',
            sh, R2, SAFE + RINV, maxsz=maxsz, blocks=blocks)
for p in PROBES:
    arm(f'{p}_lost', f'probe: {p} must be reached (FAIL)', f'VIOL:{p}', 'lost', R2, [p], maxsz=4,
        spec='FlintCatchupSGProbe.tla')

BUGS = {
    'NoReserve': (dict(Reserve=False), 'Inv_ArrayLeBases', 'raid1_resize does not take the reserve off'),
    'NoFinish': (dict(FinishAtCreate=False), 'Inv_MoveFinished', 'bdev_raid_create does not finish a move with prev set'),
    'ShortAdmitted': (dict(SizeGuard=False), 'Inv_ShortNeverServes', 'no leg-size guard: a short leg is admitted'),
    'FsEarly': (dict(FsAfterCtl=False), 'Inv_FsRangeClean or Inv_FsLegsFit', 'the fs is grown before every leg grew'),
}
for k, (over, inv, what) in BUGS.items():
    arm(f'Bug_{k}', f'planted bug: {what}', inv, 'lost', R2, SAFE + RINV, over=over)
arm('Design_NoRetryRun', 'design: the retry of a crashed grow is a no-op success', 'Inv_VacatedZero or Inv_FsRangeClean',
    'lost', R2, SAFE + RINV, over=dict(RetryRuns=False))
arm('Design_AckAfterGrow', 'design: a leg counts as grown at the lvol resize, before its move', 'Inv_NoWipe or Inv_FsRangeClean',
    'lost', R2, SAFE + RINV, over=dict(MoveBeforeAck=False))
# both fix candidates: the align moves the stamp, and NodeExpandVolume grows the fs to the
# acked request's size
FIXES = dict(AlignMoves=True, FsToDevice=False)
for sh in SHAPES:
    for (blocks, maxsz, tag) in (('{1}', 3, 'b1m3'), ('{1, 2}', 3, 'b12m3'), ('{1}', 4, 'b1m4'), ('{1, 2}', 4, 'b12m4')):
        arm(f'Fix_{sh}_{tag}', f'both fixes: blocks {blocks}, MaxSz {maxsz}, {sh}, 2 replicas, 1 failure', 'pass',
            sh, R2, SAFE + RINV, over=FIXES, maxsz=maxsz, blocks=blocks)
arm('Design_AlignMoves_lost', 'the align zeroes the old tail (a fix candidate), two grows', 'pass',
    'lost', R2, SAFE + RINV, over=dict(AlignMoves=True), maxsz=4)
arm('Design_FsToAcked_lost', 'NodeExpandVolume grows the fs to the acked size (a fix candidate), two grows', 'pass',
    'lost', R2, SAFE + RINV, over=dict(FsToDevice=False), maxsz=4)

# --- with both fixes adopted (the user, 2026-12-04): batch3 ---------------------------------
# the planted bugs, the design alternatives and the probes again, the fixes on: each bug and
# design arm must still fail its invariant, each probe must still be reached (AlignJunk is the
# one that must now hold: the fixed align leaves no stamp bytes below the tail)
for k, (over, inv, what) in BUGS.items():
    arm(f'FixBug_{k}', f'both fixes, planted bug: {what}', inv, 'lost', R2, SAFE + RINV, over=dict(FIXES, **over))
arm('FixDesign_NoRetryRun', 'both fixes; the retry of a crashed grow is a no-op success',
    'Inv_VacatedZero or Inv_FsRangeClean', 'lost', R2, SAFE + RINV, over=dict(FIXES, RetryRuns=False))
arm('FixDesign_AckAfterGrow', 'both fixes; a leg counts as grown at the lvol resize, before its move',
    'Inv_NoWipe or Inv_FsRangeClean', 'lost', R2, SAFE + RINV, over=dict(FIXES, MoveBeforeAck=False))
for p in PROBES:
    exp = 'pass (the fixed align)' if p == 'Probe_AlignJunk' else f'VIOL:{p}'
    arm(f'Fix{p}_lost', f'both fixes, probe: {p}', exp, 'lost', R2, [p], over=FIXES, maxsz=4,
        spec='FlintCatchupSGProbe.tla')
# three requests; two versions of a block
for sh in SHAPES:
    arm(f'Fix_{sh}_b12m5', f'both fixes: blocks {{1, 2}}, MaxSz 5 (three grows), {sh}, 2 replicas', 'pass',
        sh, R2, SAFE + RINV, over=FIXES, maxsz=5)
arm('Fix_lost_b12m4_v2', 'both fixes: blocks {1, 2}, MaxSz 4, MaxVer 2, lost, 2 replicas', 'pass',
    'lost', sizes(2, 1, 2, 2, 1, 3), SAFE + RINV, over=FIXES, maxsz=4)
# SYMMETRY and VIEW (FlintCatchupSGSymV) at two replicas, replicas as model values (as
# ../2026-11-09-resize-sym/): the verdicts of the Fix_ rows, fewer states, Inv_ReadUnique holding
for sh in SHAPES:
    arm(f'V_SymV_{sh}_b1m3', f'both fixes, SymV: blocks {{1}}, MaxSz 3, {sh}, 2 replicas', 'pass',
        sh, dict(R2, Reps='{r1, r2}'), SAFE + RINV + ['Inv_ReadUnique'], over=FIXES, maxsz=3, blocks='{1}',
        spec='FlintCatchupSGSymV.tla', tail=['SYMMETRY Perms', 'VIEW ViewVars'])
# three replicas, SymV, for the vc cluster (cluster.sh, the open-runs QUEUE's item7g-* rows)
R3 = dict(sizes(3, 1, 1, 2, 1, 3), Reps='{r1, r2, r3}')   # model values: SYMMETRY permutes them
for (blocks, maxsz, tag) in (('{1}', 3, 'b1m3'), ('{1}', 4, 'b1m4')):
    for sh in SHAPES:
        arm(f'R3_SymV_{sh}_{tag}', f'both fixes, SymV: blocks {blocks}, MaxSz {maxsz}, {sh}, 3 replicas, 1 failure',
            'pass', sh, R3, SAFE + RINV + ['Inv_ReadUnique'], over=FIXES, maxsz=maxsz, blocks=blocks,
            spec='FlintCatchupSGSymV.tla', tail=['SYMMETRY Perms', 'VIEW ViewVars'])

# --- the peel (peel.sh): the S proof's invariant, conjunct by conjunct, on rev 19 -----------
# IndAll == IndInv /\ IndNew (sproof/40-ind-base, 41-ind-new); every conjunct is defined in
# FlintCatchupSInd, which FlintCatchupSGInd is on SG
IND = ('TypeOK J_DueHold J_HoldAtt J_Rel J_Cur J_ZxOut J_Aseq J_SeqSync J_MemRel J_RelHold J_NoAckBad '
       'J_M0 J_RelValid J_MinorRel J_RelInSync J_ViewIn J_ViewOut J_SoleSeq J_GenBound J_ZGen '
       'I_RangesS I_Lineage I_Chain I_Pend I_MembersS I_HoldAtt I_PendSeen I_Vers I_Reverted I_HeadPend '
       'I_Session Inv_TrustComplete I_NoBadLoss Inv_AckedHeld '
       'I_AckedEverS I_LegalS I_WHiS I_AckMono I_HeadLoS I_FreshS '
       'J_RelHoldS I_FreshS2 I_LegalS2 I_SnapPend J_ZxIdle J_SeqLe J_SoleRel J_GenTop J_ZLive J_RelLe '
       'I_WHiC I_HeadLoC I_HeadLoA I_StandbyLegal I_HeadHiC I_SnapLegal I_PendTop I_PendNext J_ZRel '
       'I_CutLegal I_InSyncLegal I_ValidLegal J_ZNoValid J_ZM0 J_SoleGen J_ZCut').split()
assert len(IND) == 66, len(IND)
for sh in SHAPES:
    for (blocks, maxsz, tag) in (('{1}', 3, 'b1m3'), ('{1, 2}', 4, 'b12m4')):
        arm(f'Ind_{sh}_{tag}', f'peel: the S invariant\'s 66 conjuncts on SG, both fixes, blocks {blocks}, MaxSz {maxsz}, {sh}, 2 replicas',
            'peel', sh, R2, IND, over=FIXES, maxsz=maxsz, blocks=blocks, spec='FlintCatchupSGInd.tla')

if __name__ == '__main__':
    out = os.path.join(os.path.dirname(os.path.abspath(__file__)), 'cfg')
    os.makedirs(out, exist_ok=True)
    for name, text in ARMS:
        open(os.path.join(out, name + '.cfg'), 'w').write(text)
    print(len(ARMS), 'cfgs in', out)
