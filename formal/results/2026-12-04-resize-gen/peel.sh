#!/usr/bin/env bash
# peel.sh CFG...: the S proof's inductive invariant on rev 19, conjunct by conjunct (gate item
# 7, the plan's Phase 3). Each Ind_ cfg lists FlintCatchupSInd's 66 conjuncts (mkcfg.py IND)
# as invariants from Init, on FlintCatchupSGInd; a round that finds one violated keeps its log
# (logs/NAME.pK.log, with the trace) and the next round drops it, until a round passes with
# the rest: the peel of ../2026-10-31-c31-ec2/jobsrc/q5/job.sh. Each round is a run.sh run
# (runs.out has its RUN and DONE lines); peel.out has a PEEL line a dropped conjunct, then a
# KEPT line (or STOP: a round that ended any other way).
#   TLAMC=... [COMPILE=0] ./peel.sh cfg/Ind_lost_b1m3.cfg ...
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
cd "$here"
mkdir -p work/peel
for c in "$@"; do
    base=$(basename "$c" .cfg)
    inv=$(sed -n 's/^INVARIANT //p' "$c")
    k=0
    while :; do
        k=$((k + 1))
        n=$base.p$k
        sed "s/^INVARIANT .*/INVARIANT $inv/" "$c" > "work/peel/$n.cfg"
        ./run.sh "work/peel/$n.cfg"
        log=logs/$n.log
        bad=$(sed -nE 's/.*Invariant ([A-Za-z_0-9]+) is violated.*/\1/p' "$log" | head -1)
        if [ -n "$bad" ]; then
            echo "PEEL $base $bad violated ($(grep -oE 'Depth [0-9]+' "$log" | tail -1), round $k, $log) $(date -u +%FT%TZ)" >> peel.out
            inv=$(echo " $inv " | sed "s/ $bad / /" | xargs)
            [ -n "$inv" ] || { echo "KEPT $base none" >> peel.out; break; }
        elif grep -q "No error has been found" "$log"; then
            echo "KEPT $base $(echo $inv | wc -w) of 66 hold (round $k, $(grep -oE '[0-9]+ distinct states found. Depth [0-9]+' "$log" | tail -1)): $inv" >> peel.out
            break
        else
            echo "STOP $base round $k: $(grep -m1 -E '^Error|error' "$log" | cut -c1-300)" >> peel.out
            break
        fi
    done
done
