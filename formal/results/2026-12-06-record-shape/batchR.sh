#!/bin/sh
# PR 92's record shape on one node (2026-12-06): a backup of the cluster queue's three-replica
# arms (cluster.sh, cluster.queue), detached. FlintCatchupSG.tla here is rev 20 (996fb5ae).
# COMPILE=0 on a node with no C compiler.
#   COMPILE=... nohup setsid sh ./batchR.sh cfg/NAME.cfg ... < /dev/null > /dev/null 2>&1 &
cd "$(dirname "$0")" || exit 1
sh ./sgwatch.sh $$ 12 < /dev/null > /dev/null 2>&1 &
export SG=$PWD/FlintCatchupSG.tla TLAMC=$HOME/catchup-vc/tla-mc-0.4.1/target/release/tla-mc
export PATH=$HOME/.cargo/bin:$PATH WORKERS=36 FPMEM=12000 QMEM=6000
./run.sh "$@"
echo "BATCHR DONE $(date -u +%FT%TZ)" >> runs.out
