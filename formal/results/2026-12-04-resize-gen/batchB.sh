#!/bin/sh
# rev 19 on vc0132 (2026-12-05), both fixes: no C compiler here, so checkers build.sh made on
# vc0101 (bin/, run.sh BIN): SymV's two-replica cross-checks (the Fix_*_b1m3 verdicts, fewer
# states), MaxVer 2, three grows
cd "$(dirname "$0")" || exit 1
sh ./sgwatch.sh $$ 12 < /dev/null > /dev/null 2>&1 &
export TLAMC=$HOME/catchup-vc/tla-mc-0.4.1/target/release/tla-mc WORKERS=36 FPMEM=20000 QMEM=8000 BIN=bin
./run.sh cfg/V_SymV_lost_b1m3.cfg cfg/V_SymV_crash_b1m3.cfg cfg/V_SymV_zombie_b1m3.cfg \
    cfg/Fix_lost_b12m4_v2.cfg cfg/Fix_lost_b12m5.cfg cfg/Fix_crash_b12m5.cfg cfg/Fix_zombie_b12m5.cfg
echo "BATCHB DONE $(date -u +%FT%TZ)" >> runs.out
