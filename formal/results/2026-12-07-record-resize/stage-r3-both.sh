#!/usr/bin/env bash
# stage-r3-both.sh (2026-12-08): the second three-replica queue, on 33 vc nodes. Rev 22's
# r22-rz-r3-both-{b1m3,b13m3} and rev 21's r21-r3f2e3-both each lost a node once the cluster
# held about 20.1 B states: at -fpmem 16000 a shard's table stops at 2^20 slots and spills
# (RESULTS.md). These rerun at -fpmem 32768, where it can reach 2^22, with the code's capture at
# R3f2 (Code_R3f2e2_*, Code_R3f2e3_*) first. The cluster is the 25 nodes of rev 21 and 22, the
# seven dropped on 2026-12-06 (vc0106-08, 0111, 0113-15) and vc0132.
#
# Every node's finished queue.list is renamed first (the seven have PR 88's sf-* queue, never
# run, and a STOP file), so queue.sh starts only these rows. It runs detached, kept awake:
#   nohup caffeinate -is ./stage-r3-both.sh >> stage-r3-both.log 2>&1 &
#   ./stage-r3-both.sh check     each node's queue.sh, checker, STOP and queue.list; nothing changes
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
HOSTS="vc0140 vc0106 vc0107 vc0108 vc0109 vc0111 vc0112 vc0113 vc0114 vc0115 vc0116 vc0117 vc0118
vc0119 vc0120 vc0121 vc0122 vc0123 vc0124 vc0125 vc0126 vc0127 vc0128 vc0129 vc0130 vc0132 vc0133
vc0134 vc0135 vc0136 vc0137 vc0138 vc0139"
HOSTS=$(echo $HOSTS)
say() { echo "$(date -u +%FT%TZ) $*"; }
q() { ssh -o BatchMode=yes -o ConnectTimeout=20 -o ServerAliveInterval=15 "${CLUSTER_USER:-$USER}@$1.halxg.cloudera.com" "${@:2}" < /dev/null; }
# every node at once, one line each: HOST output
each() { local t h; t=$(mktemp -d); for h in $HOSTS; do q "$h" "$1" > "$t/$h" 2>/dev/null & done; wait
         for h in $HOSTS; do echo "$h $(tr '\n' ' ' < "$t/$h")"; done; rm -rf "$t"; }
state='cd catchup-vc/run 2>/dev/null; echo q=$(pgrep -fc "sh [.]/queue[.]sh") c=$(pgrep -fc "[.][.]/checker -cluster") stop=$([ -f STOP ] && echo yes || echo no) list=$([ -f queue.list ] && wc -l < queue.list || echo none)'

if [ "${1:-}" = check ]; then each "$state"; exit 0; fi

say "checking $(echo $HOSTS | wc -w | tr -d ' ') nodes"
s=$(each "$state")
echo "$s"
busy=$(echo "$s" | grep -v ' q=0 c=0 ' | awk '{print $1}' | tr '\n' ' ')
[ -z "$busy" ] || { say "FAILED: a queue or checker runs (or no answer) on: $busy; nothing staged"; exit 1; }

say "renaming each node's queue.list and removing STOP"
s=$(each 'mkdir -p catchup-vc/run && cd catchup-vc/run && if [ -f queue.list ]; then if grep -qx r22-rz-r3-both-b13m3 queue.list; then t=r22-20261208; else t=pr88-sf-20261206; fi; [ ! -e queue.list.$t ] && mv queue.list queue.list.$t; fi; rm -f STOP; [ ! -f STOP ] && [ ! -f queue.list ] && echo ok')
bad=$(echo "$s" | awk '$2 != "ok"' | tr '\n' ' ')
[ -z "$bad" ] || { say "FAILED: $bad; nothing staged"; exit 1; }

say "staging (stage-r3-both.stage.log)"
cd "$here" || exit 1
HOSTS="$HOSTS" NODE_TLAMC='$HOME/catchup-vc/tla-mc-0.4.2/target/release/tla-mc' VERSION="tla-mc 0.4.2" \
FPMEM=32768 QMEM=6000 PORT=27780 SLOT_MARGIN=1800 ./cluster.sh stage \
    r22-code-r3f2e2-lost:1800 r22-code-r3f2e2-crash:1800 r22-code-r3f2e2-zombie:1800 r22-code-r3f2e2-both:3600 \
    r22-code-r3f2e3-lost:3600 r22-code-r3f2e3-crash:7200 r22-code-r3f2e3-zombie:14400 r22-code-r3f2e3-both:57600 \
    r22-rz-r3-both-b1m3-2=r22-rz-r3-both-b1m3:72000 r22-rz-r3-both-b13m3-2=r22-rz-r3-both-b13m3:72000 \
    r21-r3f2e3-both-2=r21-r3f2e3-both:86400 \
    2>&1 | tee -a stage-r3-both.stage.log
rc=${PIPESTATUS[0]}
say "STAGED rc=$rc"
exit $rc
