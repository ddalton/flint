# mkctl.py OUT: the record proof's controls (RESULTS.md here).  FlintCatchupRProof.tla with one premise of ASSUME
# Record flipped, written to OUT/ctlA.tla (AckAfterMark), OUT/ctlC.tla (CaptureGated) and OUT/ctlM.tla (MonitorGuard).
# Each must fail where the proof uses its premise.  Only one line's text changes, so the record's ranges apply:
#   python3 formal/gen-FlintCatchupRProof.py && python3 formal/rproof/mkctl.py /tmp/rp
#   MEMMAX=24G THREADS=4 formal/rproof/record.sh /tmp/rp/ctlA.tla ctlA 2 RANGE...
import os, sys, hashlib
D = os.path.dirname(os.path.abspath(__file__))
out = sys.argv[1] if len(sys.argv) > 1 else '.'
src = open(f'{D}/../FlintCatchupRProof.tla').read()
a = src.index('ASSUME Record =='); b = src.index('\n\n', a)
for tag, knob in [('ctlA', 'AckAfterMark'), ('ctlC', 'CaptureGated'), ('ctlM', 'MonitorGuard')]:
    old, new = f'{knob} = TRUE', f'{knob} = FALSE'
    assert src.count(old) == 1 and a < src.index(old) < b, knob
    txt = src.replace(old, new)
    open(f'{out}/{tag}.tla', 'w').write(txt)
    print(tag, knob, hashlib.md5(txt.encode()).hexdigest()[:8])
