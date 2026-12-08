#!/usr/bin/env bash
# stage-after-r21.sh (2026-12-07): stage rev 22's cluster queue once rev 21's has ended. The user skipped
# RecNoCap_R3f2e3_both. A STOP file on every node ends rev 21's queue after r21-r3f2e3-both, and staging into a
# running queue would give its new rows the wrong slot base (queue.sh reads queue.base once). So this waits until
# node 0 has that run's DONE line and no node runs queue.sh. Then it collects the run, renames each node's
# queue.list, removes STOP, and stages this directory's cluster.queue (20 rows) with slots, as rev 21 was staged.
# It runs detached from this machine's session, kept awake:
#   nohup caffeinate -is ./stage-after-r21.sh >> stage-after-r21.log 2>&1 &
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd); r21=$here/../2026-12-07-record-r21
HOSTS=$(tr '\n' ' ' < "$r21/work/r21-r3f2e3-both/hosts"); h0=${HOSTS%% *}
say() { echo "$(date -u +%FT%TZ) $*"; }
q() { ssh -o BatchMode=yes -o ConnectTimeout=20 -o ServerAliveInterval=15 "${CLUSTER_USER:-$USER}@$1" "${@:2}" < /dev/null; }
# every node at once, one line each: HOST output
each() { local t h; t=$(mktemp -d); for h in $HOSTS; do q "$h" "$1" > "$t/$h" 2>/dev/null & done; wait
         for h in $HOSTS; do echo "${h%%.*} $(tr '\n' ' ' < "$t/$h")"; done; rm -rf "$t"; }

# check: what it waits on, now; nothing changes
if [ "${1:-}" = check ]; then
    say "node 0's DONE line: $(q "$h0" "grep '^DONE r21-r3f2e3-both ' catchup-vc/run/runs.out" || echo none yet)"
    each "echo q=\$(pgrep -fc 'sh [.]/queue[.]sh') stop=\$([ -f catchup-vc/run/STOP ] && echo yes || echo no)"
    exit 0
fi

say "waiting for r21-r3f2e3-both and rev 21's queue to end on $(echo $HOSTS | wc -w | tr -d ' ') nodes"
done_at=
while :; do
    if q "$h0" "grep -q '^DONE r21-r3f2e3-both ' catchup-vc/run/runs.out"; then
        [ -n "$done_at" ] || { done_at=$(date +%s); say "node 0: $(q "$h0" "grep '^DONE r21-r3f2e3-both ' catchup-vc/run/runs.out" | cut -c1-220)"; }
        s=$(each "pgrep -fc 'sh [.]/queue[.]sh'; true")
        busy=$(echo "$s" | awk '$2 != "0"' | wc -l | tr -d ' ')
        [ "$busy" = 0 ] && break
        say "$busy nodes still run queue.sh (or did not answer): $(echo "$s" | awk '$2 != "0" {print $1}' | tr '\n' ' ')"
        [ $(( $(date +%s) - done_at )) -ge 7200 ] && { say "FAILED: rev 21's queue still not ended 2 h after the DONE line; nothing staged"; exit 1; }
    fi
    sleep 300
done

say "rev 21's queue ended on every node; collecting r21-r3f2e3-both"
(cd "$r21" && ./cluster.sh collect r21-r3f2e3-both) || { say "FAILED: collect; nothing staged"; exit 1; }

say "renaming queue.list to queue.list.r21-20261207 and removing STOP on every node"
s=$(each "cd catchup-vc/run && { [ ! -f queue.list ] || mv queue.list queue.list.r21-20261207; } && rm -f STOP && [ ! -f STOP ] && [ ! -f queue.list ] && echo ok")
bad=$(echo "$s" | awk '$2 != "ok"' | wc -l | tr -d ' ')
[ "$bad" = 0 ] || { say "FAILED on $bad nodes: $(echo "$s" | awk '$2 != "ok"' | tr '\n' ' '); nothing staged"; exit 1; }

say "staging rev 22 (stage.log)"
cd "$here" || exit 1
HOSTS="$HOSTS" NODE_TLAMC='$HOME/catchup-vc/tla-mc-0.4.2/target/release/tla-mc' VERSION="tla-mc 0.4.2" \
FPMEM=16000 QMEM=6000 PORT=27740 SLOT_MARGIN=1800 ./cluster.sh stage \
    r22-ctl-r3-lost:1800 r22-ctl-r3-crash:1800 r22-ctl-r3-zombie:1800 r22-ctl-r3-both:1800 \
    r22-rz-r2-lost-b12m4:14400 r22-rz-r2-crash-b12m4:14400 r22-rz-r2-zombie-b12m4:14400 r22-rz-r2-both-b12m4:28800 \
    r22-code-r3f1e2-lost:7200 r22-code-r3f1e2-crash:7200 r22-code-r3f1e2-zombie:7200 r22-code-r3f1e2-both:7200 \
    r22-rz-r3-lost-b1m3:28800 r22-rz-r3-crash-b1m3:28800 r22-rz-r3-zombie-b1m3:28800 r22-rz-r3-both-b1m3:57600 \
    r22-rz-r3-lost-b13m3:28800 r22-rz-r3-crash-b13m3:28800 r22-rz-r3-zombie-b13m3:28800 r22-rz-r3-both-b13m3:57600 \
    2>&1 | tee -a stage.log
rc=${PIPESTATUS[0]}
say "STAGED rc=$rc"
exit $rc
