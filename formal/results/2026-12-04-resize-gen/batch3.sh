#!/bin/sh
# rev 19, third batch (vc0101, 2026-12-05), after batch 2: both fixes adopted, so the planted
# bugs, the design arms and the probes again (each must still fail; FixProbe_AlignJunk must
# hold), then the peel (peel.sh) on the crash and zombie shapes (vc0131 peels lost)
cd "$(dirname "$0")" || exit 1
while pgrep -f "sh batch2[.]sh" > /dev/null; do sleep 60; done
sh ./sgwatch.sh $$ 12 < /dev/null > /dev/null 2>&1 &
export PATH=$HOME/.cargo/bin:$PATH TLAMC=$HOME/catchup-vc/tla-mc-0.4.1/target/release/tla-mc WORKERS=36
./run.sh cfg/FixBug_*.cfg cfg/FixDesign_*.cfg cfg/FixProbe_*.cfg
echo "BATCH3 bugs DONE $(date -u +%FT%TZ)" >> runs.out
./peel.sh cfg/Ind_crash_b1m3.cfg cfg/Ind_zombie_b1m3.cfg cfg/Ind_crash_b12m4.cfg cfg/Ind_zombie_b12m4.cfg
echo "BATCH3 DONE $(date -u +%FT%TZ)" >> runs.out
