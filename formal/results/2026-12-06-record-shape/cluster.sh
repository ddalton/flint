#!/usr/bin/env bash
# cluster.sh: run.sh's safety runs as one tla-mc -cluster search over many machines, driven
# from a machine that can ssh to each of them (the vc nodes, from the workstation). The same
# QUEUE (read from cluster.queue here; PR 88's copy reads its run.sh), the same md5
# assertions and the same runs.out lines as run.sh.
#
#   HOSTS="vc0140 vc0106 ..." nohup ./cluster.sh NAME... [-- TLAMC_ARGS] > cluster.stdout 2>&1 &
#   ./cluster.sh status NAME     node 0's last progress line, and each node's memory and disk
#   ./cluster.sh stop NAME       stop every node's checker (the run then ends as ERROR)
#
# Or with no driver at all, so this machine can be off while the runs go on (2026-12-04):
#   HOSTS=... ./cluster.sh adopt NAME        a run this script started and is running now
#   HOSTS=... ./cluster.sh stage NAME[=ROW][:CAP]...   prepare runs (ROW: the QUEUE row, when
#                                the name differs; CAP: seconds) and start each node's queue
#   ./cluster.sh qstatus         each node's queue, node 0's progress and runs.out
#   ./cluster.sh collect NAME... the logs and node 0's RUN and DONE lines, back here
# stage does everything a run does up to the start, on its own port (PORT + 1 + its place in
# the queue), and appends the run to queue.list on every node; queue.sh, one a node, runs
# the list in order (read its header below). A file STOP in REMOTE on a node ends that node's
# queue after its current run.
#
# Node 0 (the first host) generates and builds the compiled checker with its own tla-mc; the
# binary comes here and goes from here to every node. Each node's checker runs detached
# (setsid nohup), so a run outlives this machine's ssh sessions (the 2026-11-10 zombie run did
# not); this script only polls and, at the end, collects the logs into logs/NAME/. A cluster
# run can't checkpoint or recover: one node stopping ends the run. Liveness (live3-*) can't
# run on a cluster at all; those go through run.sh on one node.
#
# Each node also runs a watchdog that stops its checker when the node's available memory
# falls below MINMEM GB or the spill directory's free space below MINDISK GB (the nodes are
# shared with a CDP cluster), and samples both every ten minutes into its watchdog.log.
#
# Environment (all optional but HOSTS):
#   HOSTS       the nodes, node 0 first; a name without a dot gets DOMAIN (.halxg.cloudera.com)
#   NODE_TLAMC  tla-mc on node 0 (default $HOME/catchup-vc/tla-mc-0.4.1/target/release/tla-mc)
#   VERSION     the first line it must print (default "tla-mc 0.4.1")
#   WORKERS     threads a node (40); FPMEM, QMEM: MB a node (20000, 10000)
#   META        spill directory on each node (/tmp/ddalton-catchup); a run's is META/NAME,
#               removed after the run unless KEEP_META=1 (a cluster run can't be recovered)
#   REMOTE      directory under each node's home (catchup-vc/run)
#   PORT        27476; CAP: seconds of wall, 0 = none (a capped run is BOUNDED); POLL (60 s)
#   MINMEM, MINDISK   the watchdog's floors in GB (12, 60)
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
formal=$(cd "$here/../.." && pwd)
cd "$here"
eval "$(sed -n "/^QUEUE='/,/^'\$/p" cluster.queue)"
[ -n "${QUEUE:-}" ] || { echo "cluster: no QUEUE in cluster.queue" >&2; exit 2; }

DOMAIN=${DOMAIN:-.halxg.cloudera.com}
NODE_TLAMC=${NODE_TLAMC:-'$HOME/catchup-vc/tla-mc-0.4.1/target/release/tla-mc'}
VERSION=${VERSION:-tla-mc 0.4.1}
WORKERS=${WORKERS:-40}
FPMEM=${FPMEM:-20000}
QMEM=${QMEM:-10000}
META=${META:-/tmp/ddalton-catchup}
REMOTE=${REMOTE:-catchup-vc/run}
PORT=${PORT:-27476}
CAP=${CAP:-0}
POLL=${POLL:-60}
MINMEM=${MINMEM:-12}
MINDISK=${MINDISK:-60}
at=${CLUSTER_USER:-$USER}@

md5of() { if command -v md5sum >/dev/null 2>&1; then md5sum < "$1" | cut -c1-8; else md5 -q "$1" | cut -c1-8; fi; }
row() { echo "$QUEUE" | awk -v n="$1" '$1 == n'; }
die() { echo "cluster: $*" >&2; exit 1; }
r() { ssh -o BatchMode=yes -o ConnectTimeout=20 -o ServerAliveInterval=15 -o ServerAliveCountMax=4 "$at$1" "${@:2}"; }
# copy local directory $1 to $3 (under the home) on host $2 (tar: the nodes need not have rsync)
put() { COPYFILE_DISABLE=1 tar -C "$1" -czf - . | r "$2" "mkdir -p $3 && tar -C $3 --warning=no-unknown-keyword -xzf -"; }
# run $1 on every node at once; one line per node: "K HOST output..."
onall() {
    local k t
    t=$(mktemp -d)
    for k in "${!hosts[@]}"; do r "${hosts[$k]}" "$1" > "$t/$k" 2>&1 & done
    wait
    for k in "${!hosts[@]}"; do printf '%s %s %s\n' "$k" "${hosts[$k]%%.*}" "$(tr '\n' ' ' < "$t/$k")"; done
    rm -rf "$t"
}
sethosts() {
    read -r -a hosts <<< "$1"
    [ ${#hosts[@]} -ge 2 ] || die "HOSTS needs at least two nodes"
    local i
    for i in "${!hosts[@]}"; do case ${hosts[$i]} in *.*) ;; *) hosts[$i]=${hosts[$i]}$DOMAIN;; esac; done
}
stopall() { onall "pkill -f '[.][.]/checker -cluster' || true" > /dev/null; }
health='mkdir -p '"$META"'; a=$(awk "/MemAvailable/{print int(\$2/1048576)}" /proc/meminfo); d=$(df -BG --output=avail '"$META"' 2>/dev/null | tail -1 | tr -dc 0-9); s=$(ps -o rss= -C checker | awk "{s+=\$1} END {print int(s/1048576)}"); echo "avail ${a}G free ${d}G checker ${s}G"'

if [ "${1:-}" = status ] || [ "${1:-}" = stop ]; then
    n=${2:?usage: cluster.sh status|stop NAME}
    [ -f "work/$n/hosts" ] || die "no run $n here (work/$n/hosts)"
    sethosts "$(tr '\n' ' ' < "work/$n/hosts")"
    rd=$REMOTE/$n
    if [ "$1" = stop ]; then stopall; echo "stopped $n on ${#hosts[@]} nodes"; exit 0; fi
    r "${hosts[0]}" "grep -E '^progress:' $rd/node.log | tail -1; tail -n 2 $rd/node.log; cat $rd/rc 2>/dev/null"
    onall "$health; tail -n 1 $rd/watchdog.log 2>/dev/null; cat $rd/rc 2>/dev/null"
    exit 0
fi

if [ "${1:-}" = qstatus ]; then
    [ -f work/queue.hosts ] || die "no queue staged from here (work/queue.hosts)"
    sethosts "$(tr '\n' ' ' < work/queue.hosts)"
    r "${hosts[0]}" "cd $REMOTE && tail -n 4 queue.log; tail -n 3 runs.out 2>/dev/null; n=\$(tail -n 1 queue.log | awk '{print \$2}' | tr -d :); grep -E '^progress:' \$n/node.log 2>/dev/null | tail -1"
    onall "$health; tail -n 1 $REMOTE/queue.log 2>/dev/null"
    exit 0
fi
if [ "${1:-}" = collect ]; then
    shift
    for n in "$@"; do
        [ -f "work/$n/hosts" ] || die "no run $n here (work/$n/hosts)"
        sethosts "$(tr '\n' ' ' < "work/$n/hosts")"
        rd=$REMOTE/$n L=$here/logs/$n
        mkdir -p "$L"
        for k in "${!hosts[@]}"; do
            { r "${hosts[$k]}" "cat $rd/node.log" > "$L/node$k.log" 2>/dev/null
              r "${hosts[$k]}" "cat $rd/watchdog.log" > "$L/watchdog$k.log" 2>/dev/null
              r "${hosts[$k]}" "cat $REMOTE/queue.log" > "$L/queue$k.log" 2>/dev/null
              [ "${KEEP_META:-0}" = 1 ] || r "${hosts[$k]}" "[ -f $rd/done ] && rm -rf $(sed -n 's/^MT=//p' "work/$n/arm.env" 2>/dev/null || echo "$META/$n")"; } &
        done
        wait
        onall "cat $rd/rc 2>/dev/null || echo none; [ -f $rd/done ] && echo done" > "$L/rc.txt"
        r "${hosts[0]}" "grep -E '^(RUN|DONE) $n ' $REMOTE/runs.out" 2>/dev/null | while IFS= read -r line; do
            grep -qxF -- "$line" runs.out || echo "$line" >> runs.out
        done
        grep -E "^DONE $n " runs.out | tail -1 || echo "$n: no DONE line on node 0 yet"
    done
    exit 0
fi

mode=run
case ${1:-} in stage|adopt) mode=$1; shift;; esac
names=(); extra=()
while [ $# -gt 0 ]; do [ "$1" = -- ] && { shift; extra=("$@"); break; }; names+=("$1"); shift; done
[ ${#names[@]} -gt 0 ] || { echo "usage: HOSTS=... cluster.sh [stage|adopt] NAME... [-- TLAMC_ARGS] (cluster.queue)" >&2; exit 2; }
sethosts "${HOSTS:?set HOSTS to the nodes, node 0 first}"
N=${#hosts[@]}
# NAME[=ROW][:CAP] (stage): the run's name, its QUEUE row, its cap
rowof() { local s=${1%%:*}; echo "${s#*=}"; }
nameof() { local s=${1%%:*}; echo "${s%%=*}"; }
capof() { case $1 in *:*) echo "${1##*:}";; *) echo "$CAP";; esac; }
queue_sh() { cat <<'Q'
#!/bin/sh
# queue.sh K: node K's part of the runs "cluster.sh stage" put here (queue.list, in order),
# with no driver. A run starts once this node's checker of the run before has exited; every
# node does the same, each run on its own port, and they meet within the checker's 180 s
# wait (a node that finds no peers retries, for up to RETRY s). It stops this node's checker
# at the run's cap, or when the checker's CPU time stalls for STALL s (a dead peer leaves
# the rest waiting). Node 0 writes each run's RUN and DONE lines (cluster.sh's) to runs.out
# here. A file STOP here ends the queue after the current run.
# Slots (2026-12-06; stage with SLOT_MARGIN): a run whose arm.env has END ends by
# queue.base + END on the wall clock, the same instant on every node: its checker is
# stopped then, and a node still waiting for peers gives up then instead of after RETRY.
# A node that fell behind (its peers died at the start and it never saw them) so catches
# up with the rest at the next slot instead of retrying the old run for hours.
K=$1
q=$(cd "$(dirname "$0")" && pwd)
base=$(cat "$q/queue.base" 2>/dev/null || echo 0)
say() { echo "$(date -u +%FT%TZ) $*" >> "$q/queue.log"; }
cpu() { ps -o cputimes= -C checker 2>/dev/null | awk '{s += $1} END {print s + 0}'; }
next() { while read -r m; do [ -n "$m" ] && [ ! -f "$q/$m/done" ] && { echo "$m"; return; }; done < "$q/queue.list"; }
# watch PAT: until this node's checker matching PAT exits; stop it at the cap or a stall
watch() {
    lt=$(date +%s) last=$(cpu)
    while pgrep -f "$1" > /dev/null; do
        sleep 60
        now=$(date +%s)
        if [ "$CAP" != 0 ] && [ $((now - t0)) -ge "$CAP" ] && [ ! -f "$rd/capped" ]; then
            say "$n: cap of ${CAP}s: stopping"; touch "$rd/capped"; pkill -f "$1"
        fi
        if [ "$dl" -gt 0 ] && [ "$now" -ge "$dl" ] && [ ! -f "$rd/late" ]; then
            say "$n: its slot ends: stopping"; touch "$rd/late"; pkill -f "$1"
        fi
        # told to stop two minutes ago and still running
        for f in capped stalled late; do
            [ -f "$rd/$f" ] && [ $((now - $(stat -c %Y "$rd/$f"))) -ge 120 ] && pkill -KILL -f "$1"
        done
        if [ $((now - lt)) -ge "$STALL" ]; then
            c=$(cpu)
            if [ $((c - last)) -lt $((STALL / 4)) ] && [ ! -f "$rd/stalled" ]; then
                say "$n: checker CPU $((c - last)) s in $((now - lt)) s: stalled, stopping"; touch "$rd/stalled"; pkill -f "$1"
            fi
            last=$c lt=$now
        fi
    done
}
say "queue: node $K starts ($(tr '\n' ' ' < "$q/queue.list"))"
while n=$(next) && [ -n "$n" ]; do
    [ -f "$q/STOP" ] && { say "STOP file: the queue ends"; break; }
    rd=$q/$n
    ADOPT=0 CAP=0 STALL=3600 RETRY=10800 MT= PAT= EXPECT= END=
    [ -f "$rd/arm.env" ] && . "$rd/arm.env" || { say "$n: no arm.env, skipped"; touch "$rd/done"; continue; }
    dl=0
    [ -n "$END" ] && [ "$base" -gt 0 ] && dl=$((base + END))
    if [ "$dl" -gt 0 ] && [ "$(date +%s)" -ge "$dl" ]; then
        say "$n: its slot ended before it started: skipped"
        [ "$K" = 0 ] && echo "DONE $n MISSED (its slot ended $(date -u -d "@$dl" +%FT%TZ) before it started) | queue.sh" >> "$q/runs.out"
        touch "$rd/done"; continue
    fi
    if [ "$ADOPT" = 1 ]; then
        t0=$(stat -c %Y "$rd/pid" 2>/dev/null || date +%s) tries=adopted
        say "$n: adopted, waiting for its checker"
        watch "$PAT"
    else
        while pgrep -f '[.][.]/checker -cluster' > /dev/null; do sleep 30; done
        sleep 30
        # the slot can end during the waits above (a fake queue on vc0106, 2026-12-06)
        if [ "$dl" -gt 0 ] && [ "$(date +%s)" -ge "$dl" ]; then
            say "$n: its slot ended before it started: skipped"
            [ "$K" = 0 ] && echo "DONE $n MISSED (its slot ended $(date -u -d "@$dl" +%FT%TZ) before it started) | queue.sh" >> "$q/runs.out"
            touch "$rd/done"; continue
        fi
        first=$(date +%s) tries=0
        while :; do
            tries=$((tries + 1))
            rm -rf "$MT" "$rd/rc" "$rd/node.log" "$rd/pid" "$rd/capped" "$rd/stalled" "$rd/late"
            mkdir -p "$MT"
            t0=$(date +%s)
            [ "$K" = 0 ] && [ "$tries" = 1 ] && sed "s/@START@/$(date -u +%FT%TZ)/" "$rd/run.lines" >> "$q/runs.out"
            say "$n: start (attempt $tries)"
            (cd "$rd/spec" && ulimit -n 65536 && exec sh ../start.sh "$K") < /dev/null > /dev/null 2>&1 &
            sleep 10
            watch "$PAT"
            wait
            grep -q "the cluster is connected" "$rd/node.log" 2>/dev/null && break
            if [ "$dl" -gt 0 ]; then
                [ "$(date +%s)" -ge "$dl" ] && { say "$n: no cluster before its slot ended, giving up"; break; }
            else
                [ $(( $(date +%s) - first )) -ge "$RETRY" ] && { say "$n: no cluster in ${RETRY}s, giving up"; break; }
            fi
            sleep 20
        done
    fi
    for _ in 1 2 3 4 5 6; do [ -f "$rd/rc" ] && break; sleep 10; done
    wall=$(( $(date +%s) - t0 ))
    rm -rf "$MT"
    rc=$(cat "$rd/rc" 2>/dev/null || echo none)
    say "$n: ended rc=$rc wall=${wall}s"
    if [ "$K" = 0 ]; then
        log=$rd/node.log
        msg=$(grep -m1 -E "No error has been found|is violated|were violated|^Error" "$log" ||
              grep -m1 -iE "^tla-mc: .*(error|refus|panic)" "$log" || true)
        inv=$(sed -nE 's/.*Invariant ([A-Za-z_0-9]+) is violated.*/\1/p' "$log" | head -1)
        if [ "$rc" = 0 ] && grep -q "No error has been found" "$log"; then v=HOLD
        elif [ -n "$inv" ]; then v="VIOL:$inv"
        elif [ -f "$rd/capped" ] || [ -f "$rd/late" ]; then v=BOUNDED
        else v=ERROR; fi
        size=$(grep -oE "[0-9]+ distinct states found\. Depth [0-9]+" "$log" | tail -1)
        [ -n "$size" ] || size=$(grep -oE "depth [0-9]+, [0-9]+ generated, [0-9]+ distinct" "$log" | tail -1)
        as=MISMATCH
        [ "$v" = "$EXPECT" ] && as=as-expected
        [ "$v" = BOUNDED ] && as="bounded (not a pass)"
        stops=$(grep -h STOP "$rd/watchdog.log" 2>/dev/null | head -1)
        why=$( [ -f "$rd/stalled" ] && echo " | stalled: stopped by queue.sh")$( [ -f "$rd/late" ] && echo " | its slot ended")
        echo "DONE $n $v ($as; expect $EXPECT) rc=$rc wall=${wall}s | $size | $msg${stops:+ | node 0 watchdog: $stops}$why | queue.sh, attempts $tries" >> "$q/runs.out"
    fi
    touch "$rd/done"
done
say "queue: node $K ends"
Q
}

if [ "$mode" = adopt ]; then
    for n in "${names[@]}"; do
        [ -f "work/$n/hosts" ] || die "no run $n here (work/$n/hosts)"
        [ "$(tr '\n' ' ' < "work/$n/hosts")" = "$(printf '%s ' "${hosts[@]}")" ] || die "$n ran on other HOSTS"
        rw=$(row "$n"); set -- $rw
        cat > "work/$n/arm.env" <<EOF
ADOPT=1
MT=$META/$n
PAT='[.][.]/checker -cluster [^ ]*:$PORT'
EXPECT=$4
EOF
        for k in "${!hosts[@]}"; do r "${hosts[$k]}" "cat > $REMOTE/$n/arm.env && { grep -qx $n $REMOTE/queue.list 2>/dev/null || echo $n >> $REMOTE/queue.list; }" < "work/$n/arm.env" & done
        wait
        echo "cluster: $n adopted on $N nodes"
    done
    printf '%s\n' "${hosts[@]}" > work/queue.hosts
    exit 0
fi

for spec_ in "${names[@]}"; do
    n=$(nameof "$spec_")
    rw=$(row "$(rowof "$spec_")")
    [ -n "$rw" ] || die "no run named $(rowof "$spec_") (cluster.queue)"
    set -- $rw
    ! grep -qE '^[[:space:]]*PROPERT' "$formal/$2" || die "$n checks a temporal property; tla-mc refuses liveness on a cluster (run.sh on one node)"
done
h0=${hosts[0]}
nver=$(r "$h0" "$NODE_TLAMC -version 2>&1" | head -1)
case "$nver" in "$VERSION"*) ;; *) die "$NODE_TLAMC on ${h0%%.*} prints '$nver', want $VERSION";; esac
mkdir -p logs work

for spec_ in "${names[@]}"; do
    n=$(nameof "$spec_") capn=$(capof "$spec_")
    set -- $(row "$(rowof "$spec_")")
    cfg=$2 cfgmd5=$3 expect=$4
    shift 4
    mods=("$@")
    spec=$(basename "${mods[0]%%:*}")
    w=$here/work/$n
    L=$here/logs/$n
    rm -rf "$w" "$L"
    mkdir -p "$w/spec" "$L"
    printf '%s\n' "${hosts[@]}" > "$w/hosts"
    # the inputs, each asserted
    got=$(md5of "$formal/$cfg")
    [ "$got" = "$cfgmd5" ] || die "$n: $cfg is $got, want $cfgmd5"
    cp "$formal/$cfg" "$w/spec/$n.cfg"
    inputs="cfg $got"
    for m in "${mods[@]}"; do
        p=${m%%:*} want=${m##*:}
        got=$(md5of "$formal/$p")
        [ "$got" = "$want" ] || die "$n: $p is $got, want $want"
        cp "$formal/$p" "$w/spec/"
        inputs="$inputs $(basename "$p") $got"
    done
    rd=$REMOTE/$n
    mt=$META/$n
    args="-workers $WORKERS -fpmem $FPMEM -queue-mem $QMEM -metadir $mt ${extra[*]:-} -config $n.cfg $spec"

    # a staged run's port: PORT + 1 + its place in the queue
    aport=$PORT
    if [ "$mode" = stage ]; then
        c=$(r "$h0" "cat $REMOTE/queue.list 2>/dev/null | wc -l" | tr -dc 0-9)
        aport=$((PORT + 1 + ${c:-0}))
    fi

    # every node: no checker of ours running, the port free, room for this run (a staged run
    # starts later: only that every node answers)
    need=$(( (FPMEM + 2 * QMEM) / 1024 + MINMEM ))
    onall "pgrep -f '[.][.]/checker -cluster' >/dev/null && echo BUSY; ss -ltn | grep -q ':$PORT ' && echo PORTUSED; echo cores \$(nproc) ram \$(awk '/MemTotal/{print int(\$2/1048576)}' /proc/meminfo)G; $health" > "$L/precheck.log"
    bad=$(awk -v need="$need" -v disk=$((MINDISK * 4)) '
        / BUSY| PORTUSED/ {print $2 ": busy or port in use"; next}
        { a = $0; sub(/.*avail /, "", a); a += 0; d = $0; sub(/.*free /, "", d); d += 0
          if ($0 !~ /avail /) print $2 ": no answer"; else if (a < need) print $2 ": " a "G available"; else if (d < disk) print $2 ": " d "G free" }' "$L/precheck.log")
    [ "$mode" = stage ] && bad=$(grep -v ' avail ' "$L/precheck.log" | awk '{print $2 ": no answer"}')
    [ -z "$bad" ] || die "$n: not starting, need ${need}G available and $((MINDISK * 4))G free on every node: $(echo $bad)"
    shape=$(awk '{print $3, $4, $5, $6}' "$L/precheck.log" | sort | uniq -c | awk '{printf "%s%d x %s %s %s %s", (NR > 1 ? ", " : ""), $1, $2, $3, $4, $5}')

    # node 0 generates and builds the checker
    echo "cluster: $n: building on ${h0%%.*}" >&2
    r "$h0" "rm -rf $rd && mkdir -p $rd/spec" || die "$n: ${h0%%.*} unreachable"
    put "$w/spec" "$h0" "$rd/spec" || die "$n: copying the spec to ${h0%%.*} failed"
    r "$h0" "cd $rd/spec && $NODE_TLAMC -codegen ../gen $args >&2 && cd ../gen && PATH=\$HOME/.cargo/bin:\$PATH cargo build --release --quiet && cp \$(find target/release -maxdepth 1 -type f -perm -u+x -name 'tlcgen-*') ../checker" > "$L/build.log" 2>&1 ||
        die "$n: the build on ${h0%%.*} failed ($L/build.log)"
    r "$h0" "cat $rd/checker" > "$w/checker"
    size=$(r "$h0" "wc -c < $rd/checker" | tr -d ' ')
    [ "$(wc -c < "$w/checker" | tr -d ' ')" = "$size" ] || die "$n: the checker from ${h0%%.*} came short"
    chk=$(md5of "$w/checker")

    # the watchdog, one a node
    cat > "$w/watchdog.sh" <<'WD'
#!/bin/sh
# watchdog.sh PID META MINMEM MINDISK: stop this node's checker when the node's available
# memory or the spill directory's free space falls below its floor (GB); sample both
pid=$1 meta=$2 minmem=$3 mindisk=$4 i=0 peak=0 lowa=999999 lowd=999999
log=$(dirname "$0")/watchdog.log
while kill -0 "$pid" 2>/dev/null; do
    a=$(awk '/MemAvailable/{print int($2/1048576)}' /proc/meminfo)
    d=$(df -BG --output=avail "$meta" | tail -1 | tr -dc 0-9)
    s=$(ps -o rss= -C checker | awk '{s+=$1} END {print int(s/1048576)}')
    [ "$s" -gt "$peak" ] && peak=$s
    [ "$a" -lt "$lowa" ] && lowa=$a
    [ "$d" -lt "$lowd" ] && lowd=$d
    if [ $((i % 60)) = 0 ]; then
        echo "$(date -u +%FT%TZ) avail ${a}G free ${d}G checker ${s}G spill $(du -s "$meta" 2>/dev/null | awk '{print int($1/1048576)}')G" >> "$log"
    fi
    if [ "$a" -lt "$minmem" ] || [ "$d" -lt "$mindisk" ]; then
        echo "$(date -u +%FT%TZ) STOP: avail ${a}G (floor ${minmem}G), $meta free ${d}G (floor ${mindisk}G), checker ${s}G" >> "$log"
        pkill -f '[.][.]/checker -cluster'
        break
    fi
    i=$((i + 1))
    sleep 10
done
echo "$(date -u +%FT%TZ) end: checker peak ${peak}G, lowest avail ${lowa}G, lowest free ${lowd}G" >> "$log"
WD
    # node K's start: its watchdog, then the checker; the exit status goes to rc. (Its own
    # command line, "sh ../start.sh K", is not one the stop pattern matches.)
    addrs=$(printf "%s:$aport," "${hosts[@]}")
    addrs=${addrs%,}
    cat > "$w/start.sh" <<EOF
#!/bin/sh
# start.sh K: node K of $n (cluster.sh)
sh ../watchdog.sh \$\$ $mt $MINMEM $MINDISK < /dev/null > /dev/null 2>&1 &
echo \$\$ > ../pid
nice -n 5 ../checker -cluster $addrs -node "\$1" $args > ../node.log 2>&1
echo \$? > ../rc
EOF

    # every node: a fresh spec, the checker, the scripts, an empty spill directory
    echo "cluster: $n: copying the checker ($chk) and the spec to $N nodes" >&2
    t=$(mktemp -d)
    for k in "${!hosts[@]}"; do
        h=${hosts[$k]}
        { r "$h" "mkdir -p $rd && rm -rf $rd/spec $rd/node.log $rd/rc $rd/pid $rd/watchdog.log $mt && mkdir -p $rd/spec $mt" &&
          put "$w/spec" "$h" "$rd/spec" &&
          r "$h" "cat > $rd/checker.tmp && [ \$(wc -c < $rd/checker.tmp) = $size ] && chmod +x $rd/checker.tmp && mv $rd/checker.tmp $rd/checker" < "$w/checker" &&
          r "$h" "cat > $rd/watchdog.sh" < "$w/watchdog.sh" &&
          r "$h" "cat > $rd/start.sh" < "$w/start.sh" || touch "$t/$k"; } &
    done
    wait
    failed=$(ls "$t"); rm -rf "$t"
    [ -z "$failed" ] || die "$n: copying to node(s) $(echo $failed) failed"

    if [ "$mode" = stage ]; then
        # node 0's queue.sh writes these at the start, @START@ its time
        {
            echo "RUN $n @START@ cluster of $N nodes (staged $(date -u +%FT%TZ): $shape): $(for h in "${hosts[@]}"; do printf '%s ' "${h%%.*}"; done)"
            echo "RUN $n $nver | inputs: $inputs"
            echo "RUN $n checker ($nver -codegen on ${h0%%.*}, md5 $chk) -cluster <$N nodes>:$aport -node K $args | expect $expect | cap ${capn}s | queue.sh"
        } > "$w/run.lines"
        cat > "$w/arm.env" <<EOF
MT=$mt
PAT='[.][.]/checker -cluster [^ ]*:$aport'
EXPECT=$expect
CAP=$capn
EOF
        # SLOT_MARGIN (s): this run's slot ends its cap plus the margin after the one before
        if [ -n "${SLOT_MARGIN:-}" ]; then
            [ "$capn" != 0 ] || die "$n: a slot needs a cap"
            slot_end=$(( ${slot_end:-0} + capn + SLOT_MARGIN ))
            echo "END=$slot_end" >> "$w/arm.env"
        fi
        t=$(mktemp -d)
        for k in "${!hosts[@]}"; do
            { r "${hosts[$k]}" "cat > $rd/arm.env" < "$w/arm.env" &&
              r "${hosts[$k]}" "cat > $rd/run.lines" < "$w/run.lines" &&
              r "${hosts[$k]}" "rm -f $rd/done; grep -qx $n $REMOTE/queue.list 2>/dev/null || echo $n >> $REMOTE/queue.list" < /dev/null || touch "$t/$k"; } &
        done
        wait
        failed=$(ls "$t"); rm -rf "$t"
        [ -z "$failed" ] || die "$n: staging on node(s) $(echo $failed) failed"
        echo "cluster: $n: staged on $N nodes, port $aport, cap ${capn}s, checker $chk" | tee "$L/driver.log" >&2
        continue
    fi
    {
        echo "RUN $n $(date -u +%FT%TZ) cluster of $N nodes ($shape): $(for h in "${hosts[@]}"; do printf '%s ' "${h%%.*}"; done)"
        echo "RUN $n $nver | inputs: $inputs"
        echo "RUN $n checker ($nver -codegen on ${h0%%.*}, md5 $chk) -cluster <$N nodes>:$PORT -node K $args | expect $expect | cap ${CAP}s"
    } | tee -a runs.out > "$L/driver.log"

    # start every node, detached; each waits 180 s for its peers
    t0=$(date +%s)
    for k in "${!hosts[@]}"; do
        r "${hosts[$k]}" "cd $rd/spec && ulimit -n 65536 || exit 1; nohup setsid sh ../start.sh $k < /dev/null > /dev/null 2>&1 &" &
    done
    wait
    echo "cluster: $n: started on $N nodes at $(date -u +%FT%TZ)" | tee -a "$L/driver.log" >&2

    # poll: node 0 every POLL seconds, every node every fifth time
    capped=0 i=0 last="" gone=""
    while :; do
        sleep "$POLL"
        i=$((i + 1))
        out=$(r "$h0" "grep -E '^progress:' $rd/node.log | tail -1; echo RC=\$(cat $rd/rc 2>/dev/null)" 2>/dev/null) || { echo "$(date -u +%FT%TZ) node 0 unreachable" >> "$L/driver.log"; continue; }
        p=$(echo "$out" | grep '^progress:' || true)
        [ -n "$p" ] && [ "$p" != "$last" ] && { echo "$(date -u +%FT%TZ) $p" >> "$L/progress.log"; last=$p; }
        rc0=$(echo "$out" | sed -n 's/^RC=//p')
        [ -n "$rc0" ] && break
        if [ $((i % 5)) = 0 ]; then
            onall "$health; cat $rd/rc 2>/dev/null || { kill -0 \$(cat $rd/pid 2>/dev/null) 2>/dev/null && echo running || echo GONE; }" > "$L/health.now"
            { date -u +%FT%TZ; cat "$L/health.now"; } >> "$L/health.log"
            dead=$(awk '$NF != "running" {print $2 "(" $NF ")"}' "$L/health.now")
            if [ -n "$dead" ]; then
                # node 0 should end the run on its own; give it a few minutes
                if [ -n "$gone" ] && [ $(( $(date +%s) - gone )) -ge 300 ]; then
                    echo "$(date -u +%FT%TZ) stopping all: node(s) ended before node 0: $dead" | tee -a "$L/driver.log" >&2
                    stopall
                    sleep 30
                    break
                fi
                [ -n "$gone" ] || { gone=$(date +%s); echo "$(date -u +%FT%TZ) node(s) ended before node 0: $dead" >> "$L/driver.log"; }
            fi
        fi
        if [ "$CAP" != 0 ] && [ $(( $(date +%s) - t0 )) -ge "$CAP" ]; then
            capped=1
            echo "$(date -u +%FT%TZ) cap of ${CAP}s reached: stopping all" >> "$L/driver.log"
            stopall
            sleep 30
            break
        fi
    done
    wall=$(( $(date +%s) - t0 ))

    # the peers end once node 0 does; then collect every node's log and free the spill
    for _ in 1 2 3 4; do
        onall "cat $rd/rc 2>/dev/null || echo running" > "$L/rc.now"
        grep -q ' running' "$L/rc.now" || break
        sleep 30
    done
    grep -q ' running' "$L/rc.now" && { echo "$(date -u +%FT%TZ) stopping stragglers: $(awk '/ running/ {print $2}' "$L/rc.now" | tr '\n' ' ')" >> "$L/driver.log"; stopall; sleep 10; }
    for k in "${!hosts[@]}"; do
        { r "${hosts[$k]}" "cat $rd/node.log" > "$L/node$k.log" 2>/dev/null
          r "${hosts[$k]}" "cat $rd/watchdog.log" > "$L/watchdog$k.log" 2>/dev/null
          [ "${KEEP_META:-0}" = 1 ] || r "${hosts[$k]}" "rm -rf $mt"; } &
    done
    wait
    onall "cat $rd/rc 2>/dev/null || echo none" > "$L/rc.txt"
    rc=$(awk '$1 == 0 {print $3}' "$L/rc.txt")
    log=$L/node0.log
    msg=$(grep -m1 -E "No error has been found|is violated|were violated|^Error" "$log" ||
          grep -m1 -iE "^tla-mc: .*(error|refus|panic)" "$log" || true)
    inv=$(sed -nE 's/.*Invariant ([A-Za-z_0-9]+) is violated.*/\1/p' "$log" | head -1)
    if [ "$rc" = 0 ] && grep -q "No error has been found" "$log"; then v=HOLD
    elif [ -n "$inv" ]; then v="VIOL:$inv"
    elif [ "$capped" = 1 ]; then v=BOUNDED
    else v=ERROR; fi
    size=$(grep -oE "[0-9]+ distinct states found\. Depth [0-9]+" "$log" | tail -1 || true)
    [ -n "$size" ] || size=$(grep -oE "depth [0-9]+, [0-9]+ generated, [0-9]+ distinct" "$log" | tail -1 || true)
    as=MISMATCH
    [ "$v" = "$expect" ] && as=as-expected
    [ "$v" = BOUNDED ] && as="bounded (not a pass)"
    stops=$(grep -h STOP "$L"/watchdog*.log 2>/dev/null | head -3 | tr '\n' ' ')
    echo "DONE $n $v ($as; expect $expect) rc=$rc wall=${wall}s | $size | $msg${stops:+ | watchdog: $stops}" | tee -a runs.out "$L/driver.log"
done

if [ "$mode" = stage ]; then
    # every node: the queue runner, started unless one runs already (it rereads queue.list)
    queue_sh > work/queue.sh
    printf '%s\n' "${hosts[@]}" > work/queue.hosts
    # the slots' common start, the same on every node
    if [ -n "${SLOT_MARGIN:-}" ]; then
        qbase=$(( $(date +%s) + 120 ))
        echo "cluster: slots from $(date -u -r "$qbase" +%FT%TZ 2>/dev/null || date -u -d "@$qbase" +%FT%TZ), the last ending $(date -u -r $((qbase + slot_end)) +%FT%TZ 2>/dev/null || date -u -d "@$((qbase + slot_end))" +%FT%TZ)" >&2
        onall "echo $qbase > $REMOTE/queue.base" > /dev/null
    fi
    for k in "${!hosts[@]}"; do
        { r "${hosts[$k]}" "cat > $REMOTE/queue.sh" < work/queue.sh &&
          r "${hosts[$k]}" "cd $REMOTE && q=queue && { pgrep -f 'sh [.]/queue[.]sh' > /dev/null && echo running || { nohup setsid sh ./\$q.sh $k < /dev/null > /dev/null 2>&1 & echo started; }; }" < /dev/null; } > "work/queue.start.$k" 2>&1 &
    done
    wait
    echo "cluster: queue on $N nodes: $(cat work/queue.start.* | sort | uniq -c | tr '\n' ' ')" >&2
    rm -f work/queue.start.*
fi
