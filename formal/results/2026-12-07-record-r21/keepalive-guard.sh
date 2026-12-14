#!/usr/bin/env bash
# keepalive-guard.sh (2026-12-07): undoes keepalive.sh on every node once r21-r3f2e3-both is lost on any node.
# The keepalive hides an idle node from queue.sh's stall check. If a node's checker dies (its watchdog's memory
# floor), its peers can hang waiting for it (2026-12-05), and the stall check is what stops them. So once any node
# that answers has no checker for the run, this kills every node's keepalive and exits. It also exits at the run's
# DONE line on node 0. It logs every node below 18 GB available, once each. Detached:
#   nohup caffeinate -is ./keepalive-guard.sh >> keepalive-guard.log 2>&1 &
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
HOSTS=$(tr '\n' ' ' < "$here/work/r21-r3f2e3-both/hosts"); h0=${HOSTS%% *}
say() { echo "$(date -u +%FT%TZ) $*"; }
q() { ssh -o BatchMode=yes -o ConnectTimeout=20 -o ServerAliveInterval=15 "${CLUSTER_USER:-$USER}@$1" "${@:2}" < /dev/null; }
each() { local t h; t=$(mktemp -d); for h in $HOSTS; do q "$h" "$1" > "$t/$h" 2>/dev/null & done; wait
         for h in $HOSTS; do echo "${h%%.*} $(tr '\n' ' ' < "$t/$h")"; done; rm -rf "$t"; }
warned=" "
say "guarding the keepalive of r21-r3f2e3-both on $(echo $HOSTS | wc -w | tr -d ' ') nodes"
while :; do
    if q "$h0" "grep -q '^DONE r21-r3f2e3-both ' catchup-vc/run/runs.out"; then
        say "node 0 has the run's DONE line: exiting (each keepalive ends with its checker)"; exit 0
    fi
    s=$(each "echo \$(pgrep -fc '[.][.]/checker -cluster [^ ]*:27718') \$(awk '/MemAvailable/{print int(\$2/1048576)}' /proc/meminfo)")
    gone=$(echo "$s" | awk '$2 == "0" {print $1}' | tr '\n' ' ')
    for n in $(echo "$s" | awk '$3 != "" && $3 < 18 {print $1 ":" $3 "G"}'); do
        case $warned in *" ${n%%:*} "*) ;; *) say "low memory: $n available"; warned="$warned${n%%:*} ";; esac
    done
    if [ -n "${gone// /}" ]; then
        say "the run's checker is gone on: $gone; killing every keepalive"
        each "pkill -f 'sh keepalive[.]sh'; pkill -f 'catchup-vc/keepalive/[c]hecker'; echo \$(pgrep -fc 'catchup-vc/keepalive/[c]hecker') left" | sed 's/^/  /'
        exit 0
    fi
    sleep 60
done
