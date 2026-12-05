#!/bin/sh
# rev 19 on vc0131 (2026-12-05), both fixes: no C compiler here and the peel rebuilds each
# round, so tla-mc interpreted (COMPILE=0): the peel on the lost shape (vc0101 peels the rest)
cd "$(dirname "$0")" || exit 1
sh ./sgwatch.sh $$ 10 < /dev/null > /dev/null 2>&1 &
export TLAMC=$HOME/catchup-vc/tla-mc-0.4.1/target/release/tla-mc WORKERS=32 FPMEM=8000 QMEM=4000 COMPILE=0
./peel.sh cfg/Ind_lost_b1m3.cfg cfg/Ind_lost_b12m4.cfg
echo "BATCHC DONE $(date -u +%FT%TZ)" >> runs.out
