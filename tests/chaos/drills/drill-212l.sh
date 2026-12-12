#!/usr/bin/env bash
# drill-212l.sh <out-dir> -- the 1.67.0-rc1 restart-gate failure, on purpose, on the RWO r3
# harness (it must be up, its baseline captured, RESULTS/ARTIFACTS/BASELINE_DIR exported).
#
# Drill 2.12 runs (a raid-host restart, then a remote leg black-holed until the raid drops
# it). The moment its hot rejoin COMMITS (a HotRejoinSucceeded event on the PV after the
# start), spdk_tgt is SIGKILLed on the node exporting the rejoin's E_f (the localization
# source, found by its nvmf subsystem "...:hotrejoin:<pv>"). Then it times the leg's
# demotion (HotRejoinDemoted) and all three legs back in_sync.
#
# WHY IT IS A GATE DRILL. gate167 (2026-12-11) failed 1.67.0-rc1 on "legs not in_sync 5 min
# after 2.13": a hot rejoin whose copy source died after the leg had joined waited out the
# 300 s F50 grace before anything demoted it. Whether the gate saw it was PLACEMENT LUCK
# (1.66.0, the same code, passed on other placement). This drill makes the sequence on
# purpose. Same sequence by hand, 2026-12-11/12: rc1 demoted 296 s after the kill; rc2 (#124,
# the hand-off to the reconciler at its next tick) 53 s, in_sync 182 s.
#
# Criteria, fixed before any run:
#   EXERCISED     the E_f source is not the consumer (raid host), the kill landed, and the
#                 controller logged the owner's "Localization deferred" AFTER the kill.
#                 Otherwise INCONCLUSIVE (the drill missed the window or placement made the
#                 case impossible); the gate retries once (restart-gate.sh).
#   PASS          EXERCISED, HotRejoinDemoted within DEMOTE_MAX (150 s; rc1: 296 s) of the
#                 kill, all legs in_sync within INSYNC_MAX (900 s), and drill 2.12 exited 0.
#   The gate's own in_sync standard (300 s after a drill) is reported, not required here:
#   the kill lands on a second node mid-recovery, so the volume legitimately rebuilds twice.
# Exit 0 PASS, 1 FAIL, 2 INCONCLUSIVE. Last line: "DRILL-212L PASS|FAIL|INCONCLUSIVE <numbers>".
#
# DRAFT (2026-12-12): ported from bench/results/2026-12-11-ec2-gate167/chaos/drill-212L.sh
# (which ran from a fixed checkout path and BSD date); NOT yet run from this location.
# Before it gates a release: run it once against 1.66.0 or 1.67.0-rc1 (must FAIL or be
# INCONCLUSIVE, never PASS) and once against 1.67.0 (must PASS), per
# feedback "an oracle must be re-run on a known-bad release".
set -u
OUT=${1:?usage: drill-212l.sh <out-dir>}; mkdir -p "$OUT"
DEMOTE_MAX=${DEMOTE_MAX:-150} INSYNC_MAX=${INSYNC_MAX:-900}
export RESULTS=${RESULTS:-$OUT/results.csv} ARTIFACTS=${ARTIFACTS:-$OUT/artifacts} BASELINE_DIR=${BASELINE_DIR:-$OUT/baseline}
HERE=$(cd "$(dirname "$0")/.." && pwd)
cd "$HERE" || exit 1
. ./lib.sh
say() { echo "212L $(date -u +%H:%M:%SZ) $*" | tee -a "$OUT/log"; }
ts() {  # RFC 3339 (second precision, Z) -> epoch seconds, on BSD and GNU alike
  python3 -c 'import sys,datetime as d; print(int(d.datetime.strptime(sys.argv[1],"%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=d.timezone.utc).timestamp()))' "$1" 2>/dev/null
}
ev_times() {  # <reason>: epoch seconds of every event of that reason on the PV, sorted
  kubectl get events -n default -o json --field-selector "involvedObject.name=$PV,reason=$1" 2>/dev/null \
    | jq -r '.items[] | (.lastTimestamp // .eventTime // .firstTimestamp) | sub("\\.[0-9]+Z$"; "Z")' \
    | while read -r t; do ts "$t"; done | sort -n
}
sync_states() {
  kubectl get pv "$PV" -o jsonpath='{.metadata.annotations.disk\.chert\.us/replica-sync-state}' 2>/dev/null \
    | jq -c '[.replicas[].sync_state]' 2>/dev/null
}
PV=$(pg_pv); CONSUMER=$(pg_node)
[ -n "$PV" ] && [ -n "$CONSUMER" ] || { say "no harness volume"; echo "DRILL-212L INCONCLUSIVE no harness"; exit 2; }
say "pv $PV consumer $CONSUMER; states $(sync_states)"
T_START=$(epoch)

./drills/phase2.sh 2.12 > "$OUT/drill-2.12.log" 2>&1 & DPID=$!
say "drill 2.12 started (pid $DPID)"

# ---- the commit, then the kill
T_COMMIT=""
for i in $(seq 1 1200); do
  for t in $(ev_times HotRejoinSucceeded); do [ "$t" -ge "$T_START" ] && T_COMMIT=$t; done
  [ -n "$T_COMMIT" ] && break
  kill -0 $DPID 2>/dev/null || break
  sleep 1
done
[ -n "$T_COMMIT" ] || { wait $DPID; say "no hot rejoin committed (2.12 rc=$?)"; echo "DRILL-212L INCONCLUSIVE no hot rejoin"; exit 2; }
SRC=""
for p in $(kubectl -n "$DRIVER_NS" get pods -l app=flint-csi-node -o name); do
  n=$(kubectl -n "$DRIVER_NS" get "$p" -o jsonpath='{.spec.nodeName}')
  kubectl -n "$DRIVER_NS" exec "$p" -c spdk-tgt -- python3 /usr/local/scripts/rpc.py -s /var/tmp/spdk.sock nvmf_get_subsystems < /dev/null 2>/dev/null \
    | grep -q "hotrejoin:$PV" && SRC=$n
done
say "hot rejoin committed at $(rfc3339 "$T_COMMIT"); E_f source: ${SRC:-NONE}"
echo "placement 212L consumer=$CONSUMER ef_source=${SRC:-none}" >> "$OUT/log"
if [ -z "$SRC" ] || [ "$SRC" = "$CONSUMER" ]; then
  wait $DPID; say "source ${SRC:-none} is not a remote survivor: the case cannot happen on this placement"
  echo "DRILL-212L INCONCLUSIVE source=${SRC:-none} consumer=$CONSUMER"; exit 2
fi
IID=$(instance_id_for_node "$SRC")
ssm_run "$IID" "pkill -9 -f /usr/local/bin/spdk_tgt" > /dev/null; T_KILL=$(epoch)
say "spdk_tgt SIGKILL on $SRC ($IID), $(( T_KILL - T_COMMIT )) s after the commit"

wait $DPID; DRC=$?
say "drill 2.12 exited $DRC: $(grep -E '^✗|DRILL|verdict' "$OUT/drill-2.12.log" | tail -2 | tr '\n' ' ')"

# ---- recovery
T_INSYNC=""
for i in $(seq 1 $(( INSYNC_MAX / 5 ))); do
  [ "$(sync_states)" = '["in_sync","in_sync","in_sync"]' ] && { T_INSYNC=$(epoch); break; }
  sleep 5
done
T_DEMOTE=""; for t in $(ev_times HotRejoinDemoted); do [ "$t" -ge "$T_KILL" ] && [ -z "$T_DEMOTE" ] && T_DEMOTE=$t; done
kubectl -n "$DRIVER_NS" logs deploy/flint-csi-controller --timestamps --since-time="$(rfc3339 "$T_START")" 2>/dev/null \
  | sed -E 's/\x1b\[[0-9;]*m//g' | grep -E "HOT_REJOIN|CATCHUP|$PV.*CLAIMS" > "$OUT/controller-hotrejoin.log"
T_DEFER=""
for d in $(grep 'Localization deferred' "$OUT/controller-hotrejoin.log" | awk '{print $1}' | sed -E 's/\.[0-9]+Z$/Z/'); do
  t=$(ts "$d"); [ -n "$t" ] && [ "$t" -ge "$T_KILL" ] && { T_DEFER=$t; break; }
done
grep -q 'handed to the reconciler' "$OUT/controller-hotrejoin.log" && say "the owner handed off (#124's log line present)"
kubectl get events -n default -o json --field-selector "involvedObject.name=$PV" \
  | jq -r '.items[] | [(.lastTimestamp // .eventTime), .reason, (.message|.[0:150])] | @tsv' | sort > "$OUT/events.tsv"
say "final states $(sync_states)"

EX=no; [ -n "$T_DEFER" ] && [ "$T_DEFER" -ge "$T_KILL" ] && EX=yes
D=$( [ -n "$T_DEMOTE" ] && echo $(( T_DEMOTE - T_KILL )) || echo NONE )
S=$( [ -n "$T_INSYNC" ] && echo $(( T_INSYNC - T_KILL )) || echo NONE )
G=no; [ "$S" != NONE ] && [ "$S" -le 300 ] && G=yes
NUM="consumer=$CONSUMER source=$SRC kill=+$(( T_KILL - T_COMMIT ))s-after-commit deferred-after-kill=$EX demoted=${D}s in_sync=${S}s gate-300s=$G drill212rc=$DRC"
if [ $EX != yes ]; then echo "DRILL-212L INCONCLUSIVE $NUM" | tee -a "$OUT/log"; exit 2; fi
if [ "$D" != NONE ] && [ "$D" -le "$DEMOTE_MAX" ] && [ "$S" != NONE ] && [ $DRC = 0 ]; then
  echo "DRILL-212L PASS $NUM" | tee -a "$OUT/log"; exit 0
fi
echo "DRILL-212L FAIL $NUM" | tee -a "$OUT/log"; exit 1
