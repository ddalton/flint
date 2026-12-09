#!/usr/bin/env bash
# stage-r3-both-n32.sh (2026-12-08): stage-r3-both.sh's queue again without vc0132, on the other 32 nodes. vc0132
# (node 25) fell behind its peers in r22-code-r3f2e3-both: its CDP services kept a load of ~43 on its 40 threads,
# 8.0 GB and then 11.8 GB of the states its peers sent went through its inbox file in a level, and the other 32 sat
# idle at the barrier while it read them back (level 31 took over 20 min against 7 to 11 before). That run was
# stopped at depth 31 (3,117,725,063 states, no violation) and starts again here as r22-code-r3f2e3-both-n32, then
# the three both rows that had not run.
#
# The queues ended on STOP files (stopped 20:51Z). Each node's queue.list is renamed queue.list.r3both-n33-20261208;
# the STOP file stays on vc0132 and goes on the others. Run detached, kept awake:
#   nohup caffeinate -is ./stage-r3-both-n32.sh >> stage-r3-both-n32.log 2>&1 &
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
HOSTS="vc0140 vc0106 vc0107 vc0108 vc0109 vc0111 vc0112 vc0113 vc0114 vc0115 vc0116 vc0117 vc0118
vc0119 vc0120 vc0121 vc0122 vc0123 vc0124 vc0125 vc0126 vc0127 vc0128 vc0129 vc0130 vc0133 vc0134
vc0135 vc0136 vc0137 vc0138 vc0139"
HOSTS=$(echo $HOSTS)
say() { echo "$(date -u +%FT%TZ) $*"; }
q() { ssh -o BatchMode=yes -o ConnectTimeout=20 -o ServerAliveInterval=15 "${CLUSTER_USER:-$USER}@$1.halxg.cloudera.com" "${@:2}" < /dev/null; }
each() { local t h; t=$(mktemp -d); for h in $1; do q "$h" "$2" > "$t/$h" 2>/dev/null & done; wait
         for h in $1; do echo "$h $(tr '\n' ' ' < "$t/$h")"; done; rm -rf "$t"; }
state='cd catchup-vc/run 2>/dev/null; echo q=$(pgrep -fc "sh [.]/queue[.]sh") c=$(pgrep -fc "[.][.]/checker -cluster") stop=$([ -f STOP ] && echo yes || echo no) list=$([ -f queue.list ] && wc -l < queue.list || echo none)'

say "checking the 32 nodes and vc0132"
s=$(each "$HOSTS vc0132" "$state")
echo "$s"
busy=$(echo "$s" | grep -v ' q=0 c=0 ' | awk '{print $1}' | tr '\n' ' ')
[ -z "$busy" ] || { say "FAILED: a queue or checker runs (or no answer) on: $busy; nothing staged"; exit 1; }

say "renaming queue.list on all 33; STOP stays on vc0132, goes on the 32"
s=$(each "$HOSTS vc0132" 'cd catchup-vc/run && t=queue.list.r3both-n33-20261208 && { [ ! -f queue.list ] || { [ ! -e $t ] && mv queue.list $t; }; } && [ ! -f queue.list ] && echo ok')
bad=$(echo "$s" | awk '$2 != "ok"' | tr '\n' ' ')
[ -z "$bad" ] || { say "FAILED: $bad; nothing staged"; exit 1; }
s=$(each "$HOSTS" 'cd catchup-vc/run && rm -f STOP && [ ! -f STOP ] && echo ok')
bad=$(echo "$s" | awk '$2 != "ok"' | tr '\n' ' ')
[ -z "$bad" ] || { say "FAILED: $bad; nothing staged"; exit 1; }

say "staging (stage-r3-both-n32.stage.log)"
cd "$here" || exit 1
HOSTS="$HOSTS" NODE_TLAMC='$HOME/catchup-vc/tla-mc-0.4.2/target/release/tla-mc' VERSION="tla-mc 0.4.2" \
FPMEM=32768 QMEM=6000 PORT=27800 SLOT_MARGIN=1800 ./cluster.sh stage \
    r22-code-r3f2e3-both-n32=r22-code-r3f2e3-both:57600 \
    r22-rz-r3-both-b1m3-2=r22-rz-r3-both-b1m3:72000 r22-rz-r3-both-b13m3-2=r22-rz-r3-both-b13m3:72000 \
    r21-r3f2e3-both-2=r21-r3f2e3-both:86400 \
    2>&1 | tee -a stage-r3-both-n32.stage.log
rc=${PIPESTATUS[0]}
say "STAGED rc=$rc"
exit $rc
