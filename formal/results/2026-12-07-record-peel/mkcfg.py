#!/usr/bin/env python3
"""Write the peel's cfgs (peel.sh): the record shape's candidate invariant (FlintCatchupSGRInd), each
conjunct checked as an invariant from Init on rev 22 with Resize FALSE (rev 17), the record shape
(Stamp FALSE, AckAfterMark TRUE, StageDefer FALSE), the crash and the zombie move on: the proof's
setting. A round that finds a conjunct violated drops it (peel.out), until a round passes.

  python3 mkcfg.py            # writes cfg/*.cfg next to this script

Arms: Peel_<size>_<capture>, capture "gated" (Capture TRUE with CaptureGated: rev 21's capture,
which always marks and confirms trust) or "off" (Capture FALSE); sizes as
../2026-12-06-record-shape/. These ran on rev 22's earlier form (FlintCatchupSG-513c2fa6.tla,
before the capture knobs).

Peel2_<size>: on rev 22 (fc704f84) with the code's capture (CaptureBestEffort TRUE, CaptureConfirms
FALSE), from what the Peel_ arms kept plus S's I_ValidLegal (with no stamp every stamp reads valid:
every record-in_sync leg holds only acked or in-flight values).
"""
import os, sys
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), '..', '2026-11-07-resize'))
from mkcfg import FULL, sizes, val  # noqa: E402  (rev 18's batch)

RECORD = dict(Stamp=False, AckAfterMark=True, StageDefer=False, Crash=True, ZombieMoves=True)
CAPTURE = {'gated': dict(Capture=True, CaptureGated=True), 'off': dict(Capture=False, CaptureGated=True)}
RES = dict(Resize=False, SizeGuard=True, Reserve=True, FinishAtCreate=True, FsAfterCtl=True,
           MoveBeforeAck=True, RetryRuns=True, MoveCrash=True, FsToDevice=True, AlignMoves=False,
           OldTailRead=False, MoveWait=False, FloorSkips=True, FsGrowIsWrite=True)
CAND = ('TypeOK I_Ranges I_RangesS I_Lineage I_Chain I_Pend I_Members I_MembersS I_Hold I_HoldAtt '
        'I_Legal I_LegalS I_LegalS2 I_PendSeen I_AckedEver I_AckedEverS I_Vers I_WHi I_WHiS I_WHiC '
        'I_AckMono I_HeadHi I_HeadHiC I_HeadLo I_HeadLoS I_HeadLoC I_HeadLoA I_Reverted I_HeadPend '
        'I_Session Inv_TrustComplete I_Fresh I_FreshS2 I_NoBadLoss I_SnapPend I_SnapLegal '
        'I_StandbyLegal I_PendTop I_PendNext I_CutLegal I_InSyncLegal J_ZxSb J_ZCut J_ZxOut '
        'Inv_AckedHeld Inv_MembersHold Inv_RaidHolds R_HoldIn R_InSyncNE R_ZxStale R_ZxOut R_JunkZx').split()
assert len(CAND) == len(set(CAND)) == 52, len(CAND)
# what the R2f1e2 peel kept (peel.out, 2026-12-07): the larger sizes start from it (a conjunct
# that fails at two replicas and two epochs is no candidate)
KEPT = ('TypeOK I_RangesS I_Lineage I_Chain I_Pend I_MembersS I_Hold I_HoldAtt I_LegalS '
        'I_PendSeen I_AckedEverS I_Vers I_WHiS I_WHiC I_AckMono I_HeadHiC I_HeadLoS I_HeadLoC '
        'I_HeadLoA I_Reverted I_HeadPend I_Session Inv_TrustComplete I_Fresh I_FreshS2 '
        'I_NoBadLoss I_SnapPend I_SnapLegal I_StandbyLegal I_PendTop I_PendNext I_CutLegal '
        'I_InSyncLegal J_ZxSb J_ZCut J_ZxOut Inv_AckedHeld Inv_MembersHold Inv_RaidHolds '
        'R_HoldIn R_InSyncNE R_ZxStale R_ZxOut').split()
assert len(KEPT) == 43 and set(KEPT) <= set(CAND)
REPS = {2: '{r1, r2}', 3: '{r1, r2, r3}'}
SIZES = {'R2f1e2': (2, 1, 2), 'R2f1e3': (2, 1, 3), 'R3f1e2': (3, 1, 2), 'R3f2e2': (3, 2, 2)}

CODECAP = dict(Capture=True, CaptureGated=True, CaptureBestEffort=True, CaptureConfirms=False)
CAND2 = KEPT + ['I_ValidLegal']

ARMS = []
for size, (n, f, e) in SIZES.items():
    c = dict(FULL); c.update(RES); c.update(RECORD); c.update(CODECAP)
    lines = [f'\\* peel 2: the record shape\'s candidate invariant on rev 22, {size}, the code\'s capture, crash and zombie on, SymV',
             '\\* expect: peel (Peel_ kept and I_ValidLegal)', '\\* spec: FlintCatchupSGRInd.tla', 'SPECIFICATION Spec', 'CONSTANTS']
    lines += [f'  {k} = {val(v)}' for k, v in dict(sizes(n, f, 1, e, 1, 3), Reps=REPS[n]).items()]
    lines += ['  MaxSz = 2'] + [f'  {k} = {val(v)}' for k, v in sorted(c.items())]
    lines += [f'INVARIANT {" ".join(CAND2)}', 'CHECK_DEADLOCK FALSE', 'SYMMETRY Perms', 'VIEW ViewVars']
    ARMS.append((f'Peel2_{size}', '\n'.join(lines) + '\n'))
# the proof's controls (FlintCatchupRProof-PLAN.md): one premise flipped, the 44 from Init at R2f1e2; each must
# break the conjunct its proof step needs
CTL = {'AckAfterMark': (dict(AckAfterMark=False), 'R_HoldIn (Complete)'),
       'CaptureGated': (dict(CaptureGated=False), 'R_InSyncNE (Unstage)'),
       'MonitorGuard': (dict(MonitorGuard=False), 'R_InSyncNE (MarkStale)')}
for k, (over, want) in CTL.items():
    n, f, e = SIZES['R2f1e2']
    c = dict(FULL); c.update(RES); c.update(RECORD); c.update(CODECAP); c.update(over)
    lines = [f'\\* the proof\'s control: {k} flipped, the 44 from Init, R2f1e2, the code\'s capture, SymV',
             f'\\* expect: VIOL:{want}', '\\* spec: FlintCatchupSGRInd.tla', 'SPECIFICATION Spec', 'CONSTANTS']
    lines += [f'  {kk} = {val(v)}' for kk, v in dict(sizes(n, f, 1, e, 1, 3), Reps=REPS[n]).items()]
    lines += ['  MaxSz = 2'] + [f'  {kk} = {val(v)}' for kk, v in sorted(c.items())]
    lines += [f'INVARIANT {" ".join(CAND2)}', 'CHECK_DEADLOCK FALSE', 'SYMMETRY Perms', 'VIEW ViewVars']
    ARMS.append((f'Ctl_{k}', '\n'.join(lines) + '\n'))
for size, (n, f, e) in SIZES.items():
    for cap in (('gated', 'off') if size == 'R2f1e2' else ('gated',)):
        c = dict(FULL); c.update(RES); c.update(RECORD); c.update(CAPTURE[cap])
        inv, note = (CAND, '') if size == 'R2f1e2' else (KEPT, ' (from the 43 Peel_R2f1e2 kept)')
        lines = [f'\\* peel: the record shape\'s candidate invariant, {size}, capture {cap}, crash and zombie on, SymV',
                 f'\\* expect: peel{note}', '\\* spec: FlintCatchupSGRInd.tla', 'SPECIFICATION Spec', 'CONSTANTS']
        lines += [f'  {k} = {val(v)}' for k, v in dict(sizes(n, f, 1, e, 1, 3), Reps=REPS[n]).items()]
        lines += ['  MaxSz = 2'] + [f'  {k} = {val(v)}' for k, v in sorted(c.items())]
        lines += [f'INVARIANT {" ".join(inv)}', 'CHECK_DEADLOCK FALSE', 'SYMMETRY Perms', 'VIEW ViewVars']
        ARMS.append((f'Peel_{size}_{cap}', '\n'.join(lines) + '\n'))

# RFrozen (FlintCatchupSGRFrozen.tla): the stamp's variables keep their Init values, for the proof
for size in ('R2f1e2', 'R3f1e2'):
    n, f, e = SIZES[size]
    c = dict(FULL); c.update(RES); c.update(RECORD); c.update(CODECAP)
    lines = [f'\\* the stamp frozen (RFrozen), {size}, the code\'s capture, crash and zombie on, SymV',
             '\\* expect: pass', '\\* spec: FlintCatchupSGRFrozen.tla', 'SPECIFICATION Spec', 'CONSTANTS']
    lines += [f'  {kk} = {val(v)}' for kk, v in dict(sizes(n, f, 1, e, 1, 3), Reps=REPS[n]).items()]
    lines += ['  MaxSz = 2'] + [f'  {kk} = {val(v)}' for kk, v in sorted(c.items())]
    lines += ['INVARIANT RFrozen', 'CHECK_DEADLOCK FALSE', 'SYMMETRY Perms', 'VIEW ViewVars']
    ARMS.append((f'Frozen_{size}', '\n'.join(lines) + '\n'))

if __name__ == '__main__':
    out = os.path.join(os.path.dirname(os.path.abspath(__file__)), 'cfg')
    os.makedirs(out, exist_ok=True)
    for name, text in ARMS:
        open(os.path.join(out, name + '.cfg'), 'w').write(text)
    print(len(ARMS), 'cfgs in', out)
