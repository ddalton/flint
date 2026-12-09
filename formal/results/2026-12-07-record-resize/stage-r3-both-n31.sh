#!/usr/bin/env bash
# stage-r3-both-n31.sh (2026-12-08): stage-r3-both-n32.sh's queue again without vc0111, on the other 31 nodes.
# vc0111 (node 5) fell behind its peers in r22-code-r3f2e3-both-n32 from depth 31: 2.2, 10.5, 8.5 and 15.9 GB of
# the states they sent went through its inbox file in levels 31-34, its checker waited on its disk (39-57% iowait,
# 42-54 MB/s read), and the other 31 sat idle at the barrier: level 34 took 804 s against 439 s before, and level
# 35 was past 20 min with only vc0111 busy. It had not spilled its inbox in any run before; no other node spilled
# in this one. The user's call: drop vc0111, first after the current run, then (21:58Z) at once.
#
# STOP files on the 32 nodes (21:47Z) end the queue after r22-code-r3f2e3-both-n32, and its checkers are stopped
# (it reached depth 34, 7,601,624,564 states, no violation). This waits for node 0's DONE line for it and for
# every queue.sh to exit, collects the run, renames each node's queue.list to queue.list.r3both-n32-20261208,
# removes STOP on the 31 (it stays on vc0111 and vc0132), and stages that run again as
# r22-code-r3f2e3-both-n31, then r22-rz-r3-both-b1m3-2, r22-rz-r3-both-b13m3-2 and r21-r3f2e3-both-2 (none of
# those had started). Run detached, kept awake (with this machine down the queue just ends and the 31 wait):
#   nohup caffeinate -is ./stage-r3-both-n31.sh >> stage-r3-both-n31.log 2>&1 &
#   ./stage-r3-both-n31.sh check     # what it waits on, now; nothing changes
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
RUN=r22-code-r3f2e3-both-n32
HOSTS="vc0140 vc0106 vc0107 vc0108 vc0109 vc0112 vc0113 vc0114 vc0115 vc0116 vc0117 vc0118 vc0119
vc0120 vc0121 vc0122 vc0123 vc0124 vc0125 vc0126 vc0127 vc0128 vc0129 vc0130 vc0133 vc0134 vc0135
vc0136 vc0137 vc0138 vc0139"
HOSTS=$(echo $HOSTS); ALL="$HOSTS vc0111"
say() { echo "$(date -u +%FT%TZ) $*"; }
q() { ssh -o BatchMode=yes -o ConnectTimeout=20 -o ServerAliveInterval=15 "${CLUSTER_USER:-$USER}@$1.halxg.cloudera.com" "${@:2}" < /dev/null; }
each() { local t h; t=$(mktemp -d); for h in $1; do q "$h" "$2" > "$t/$h" 2>/dev/null & done; wait
         for h in $1; do echo "$h $(tr '\n' ' ' < "$t/$h")"; done; rm -rf "$t"; }
done_line() { q vc0140 "grep '^DONE $RUN ' catchup-vc/run/runs.out"; }

if [ "${1:-}" = check ]; then
    say "node 0's DONE line: $(done_line | cut -c1-220 || true)"
    [ -n "$(done_line)" ] || say "none yet"
    each "$ALL" "echo q=\$(pgrep -fc 'sh [.]/queue[.]sh') stop=\$([ -f catchup-vc/run/STOP ] && echo yes || echo no)"
    exit 0
fi

s=$(each "$ALL" '[ -f catchup-vc/run/STOP ] && echo ok')
bad=$(echo "$s" | awk '$2 != "ok"' | tr '\n' ' ')
[ -z "$bad" ] || { say "FAILED: no STOP file on: $bad; the queue would go on there; nothing staged"; exit 1; }

say "waiting for $RUN and the queue to end on $(echo $ALL | wc -w | tr -d ' ') nodes"
done_at=
while :; do
    l=$(done_line)
    if [ -n "$l" ]; then
        [ -n "$done_at" ] || { done_at=$(date +%s); say "node 0: $(echo "$l" | cut -c1-240)"; }
        s=$(each "$ALL" "pgrep -fc 'sh [.]/queue[.]sh'; true")
        busy=$(echo "$s" | awk '$2 != "0"' | awk '{print $1}' | tr '\n' ' ')
        [ -z "$busy" ] && break
        say "still running queue.sh (or no answer): $busy"
        [ $(( $(date +%s) - done_at )) -ge 7200 ] && { say "FAILED: the queue still not ended 2 h after the DONE line; nothing staged"; exit 1; }
    fi
    sleep 120
done

say "the queue ended on every node; collecting $RUN"
cd "$here" || exit 1
./cluster.sh collect "$RUN" || { say "FAILED: collect; nothing staged"; exit 1; }

say "renaming queue.list on all 32; STOP stays on vc0111, goes on the 31"
s=$(each "$ALL" 'cd catchup-vc/run && t=queue.list.r3both-n32-20261208 && { [ ! -f queue.list ] || { [ ! -e $t ] && mv queue.list $t; }; } && [ ! -f queue.list ] && echo ok')
bad=$(echo "$s" | awk '$2 != "ok"' | tr '\n' ' ')
[ -z "$bad" ] || { say "FAILED: $bad; nothing staged"; exit 1; }
s=$(each "$HOSTS" 'cd catchup-vc/run && rm -f STOP && [ ! -f STOP ] && echo ok')
bad=$(echo "$s" | awk '$2 != "ok"' | tr '\n' ' ')
[ -z "$bad" ] || { say "FAILED: $bad; nothing staged"; exit 1; }

say "staging (stage-r3-both-n31.stage.log)"
HOSTS="$HOSTS" NODE_TLAMC='$HOME/catchup-vc/tla-mc-0.4.2/target/release/tla-mc' VERSION="tla-mc 0.4.2" \
FPMEM=32768 QMEM=6000 PORT=27820 SLOT_MARGIN=1800 ./cluster.sh stage \
    r22-code-r3f2e3-both-n31=r22-code-r3f2e3-both:57600 \
    r22-rz-r3-both-b1m3-2=r22-rz-r3-both-b1m3:72000 r22-rz-r3-both-b13m3-2=r22-rz-r3-both-b13m3:72000 \
    r21-r3f2e3-both-2=r21-r3f2e3-both:86400 \
    2>&1 | tee -a stage-r3-both-n31.stage.log
rc=${PIPESTATUS[0]}
say "STAGED rc=$rc"
exit $rc
