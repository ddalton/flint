#!/usr/bin/env bash
# drill-upgrade.sh <out-dir> -- drill U: a real `helm upgrade` from an earlier release to the
# release candidate, under the Postgres ledger, on the RWO r3 harness (it must be up, its
# baseline captured, RESULTS/ARTIFACTS/BASELINE_DIR exported). restart-gate.sh runs it first
# (stage 0), while the cluster still runs the earlier release.
#
#   UPGRADE_CHART=<chart .tgz> UPGRADE_FROM=<installed version> UPGRADE_TO=<candidate version> \
#   [UPGRADE_ARGS="--set ..."] ./drills/drill-upgrade.sh <out-dir>
#
# WHAT AN UPGRADE IS IN FLINT. The csi-node DaemonSet is updateStrategy OnDelete, so `helm
# upgrade` by itself restarts only the controller. The controller's maintenance roller
# (spdk-csi-driver/src/maint_roll.rs) then replaces the csi-node pods one node at a time: drain
# the node's serving legs, delete the pod (its spdk-tgt with it), wait until every replica is
# in_sync again, go on. It REFUSES a node whose spdk-tgt holds a consumer's raid (F62,
# MaintenanceNodeRefused) and leaves that pod on the earlier release until the consumer moves.
# Moving it is the documented operator step, and this drill takes it: cordon the refused node,
# delete pg-0, uncordon once pg-0 is Ready elsewhere. The roller then rolls that node by itself.
#
# WHY IT IS A GATE DRILL. No gate drill ran a chart upgrade. Drill 3.14 (phase3.sh, 2026-07-29)
# bumped only the driver image tag, on an r2 NFS volume, and is not in the gate. A user's first
# maintenance step is `helm upgrade`, and it is the one step in which two releases run side by
# side: the candidate's controller drives the earlier release's node agents, and a refused node
# keeps the earlier spdk-tgt until its consumer moves.
#
# VALUES. The earlier release's USER-SUPPLIED values (helm get values) over the candidate chart's
# defaults, then UPGRADE_ARGS. That is what --reset-then-reuse-values does on helm >= 3.14 (the
# gate's runner has 3.9). --reuse-values would keep the earlier chart's defaults for every key
# both charts have, so a changed default would never reach the cluster.
#
# Criteria, fixed before any run:
#   VALID       UPGRADE_FROM is earlier than UPGRADE_TO and is the installed chart version; the
#               harness is healthy; the fleet is on one revision, Ready; the roller is on
#               (FLINT_MAINT_DRAIN) and the DS is OnDelete. Otherwise INVALID (a failed check).
#   PASS        all of:
#     upgrade     helm upgrade succeeds; the release then reads UPGRADE_TO; the roller is still
#                 on and the DS still OnDelete; the csi-node template changed (a new revision)
#     campaign    every csi-node pod not on pg-0's node reaches the new revision, Ready, within
#                 ROLL_BUDGET. A pod left on the earlier revision must be on pg-0's node, and
#                 the refusal must be announced by BOTH the event and the roller's log line.
#     relocation  (refused only) pg-0 Ready on another node within MOVE_BUDGET; then the whole
#                 fleet on the new revision, Ready, within CONVERGE_BUDGET: no skew left
#     as deployed every csi-node and controller pod runs the images its template names, and the
#                 fleet runs one imageID per container
#     redundancy  never fewer than 2 legs in_sync (the barrier: one node at a time, r3); no
#                 UNFENCED degrade (the raid short a base while the record says all 3 in_sync
#                 and no drain mark explains it); all 3 in_sync within INSYNC_MAX of convergence;
#                 3 configured raid bases on pg-0's node at the end
#     workload    postgres never restarted (the relocation replaces the pod once: that is the
#                 move, not a restart), no PANIC, no I/O error in its log; verify-drill.sh PASS
#                 (acked commits all present, pg_amcheck, attachments, NVMe, mounts, driver logs)
#   At least 10 samples, or the redundancy checks would be vacuous (INVALID).
#
# THE CONTROL. UPGRADE_CONTROL=roller-off upgrades with maintenance.drainRoll.enabled=false: the
# DS becomes RollingUpdate and Kubernetes rolls every node on pod readiness, the consumer's too,
# without the drain or the barrier (the landmine maint_roll.rs exists for). Everything else runs
# as above, and the drill must FAIL on its redundancy or workload checks. A control that passes
# means those checks cannot see what the roller prevents. The gate never sets it.
# Exit 0 PASS, 1 FAIL or INVALID. Last line: "DRILL-UPGRADE PASS|FAIL|INVALID <numbers>".
set -u
OUT=${1:?usage: drill-upgrade.sh <out-dir>}; mkdir -p "$OUT"
: "${UPGRADE_CHART:?UPGRADE_CHART=<chart .tgz>}" "${UPGRADE_FROM:?UPGRADE_FROM=<version>}" "${UPGRADE_TO:?UPGRADE_TO=<version>}"
UPGRADE_ARGS=${UPGRADE_ARGS:-}
CONTROL=${UPGRADE_CONTROL:-}
case "$CONTROL" in
  "") ;;
  roller-off) UPGRADE_ARGS="$UPGRADE_ARGS --set maintenance.drainRoll.enabled=false" ;;
  *) echo "UPGRADE_CONTROL=$CONTROL: only roller-off is known" >&2; exit 1 ;;
esac
ROLL_BUDGET=${ROLL_BUDGET:-2400} MOVE_BUDGET=${MOVE_BUDGET:-600} CONVERGE_BUDGET=${CONVERGE_BUDGET:-1500} INSYNC_MAX=${INSYNC_MAX:-900}
export RESULTS=${RESULTS:-$OUT/results.csv} ARTIFACTS=${ARTIFACTS:-$OUT/artifacts} BASELINE_DIR=${BASELINE_DIR:-$OUT/baseline}
HERE=$(cd "$(dirname "$0")/.." && pwd)
cd "$HERE" || exit 1
. ./lib.sh
PHASE_LABEL=${PHASE_LABEL:-0}; DRILL=U
RELEASE=${RELEASE:-flint-csi}

say() { echo "U $(date -u +%H:%M:%SZ) $*" | tee -a "$OUT/log"; }
BAD=""; bad() { say "CHECK FAILED: $*"; BAD="$BAD|$*"; }
SAMP_PID=""; CORDONED=""
cleanup() {
  [ -n "$SAMP_PID" ] && kill "$SAMP_PID" 2>/dev/null
  [ -n "$CORDONED" ] && kubectl uncordon "$CORDONED" >/dev/null 2>&1
}
trap cleanup EXIT
invalid() { say "INVALID: $*"; echo "DRILL-UPGRADE INVALID $*" | tee -a "$OUT/log"; exit 1; }

vlt() {  # <a> <b>: a is an earlier version than b (1.67.0-rc1 < 1.67.0 < 1.67.1)
  python3 - "$1" "$2" <<'PY'
import sys
def key(v):
    base, _, pre = v.partition("-")
    return tuple(int(x) for x in base.split(".")), (0, pre) if pre else (1, "")
try:
    sys.exit(0 if key(sys.argv[1]) < key(sys.argv[2]) else 1)
except ValueError:
    sys.exit(2)
PY
}
installed() {  # the release's chart version
  helm list -n "$DRIVER_NS" -o json 2>/dev/null \
    | jq -r --arg r "$RELEASE" '.[] | select(.name == $r) | .chart' | sed 's/^flint-csi-driver-chart-//'
}
roller_env() {
  kubectl -n "$DRIVER_NS" get deploy flint-csi-controller -o json 2>/dev/null \
    | jq -r '[.spec.template.spec.containers[] | select(.name == "flint-csi-controller") | .env[]?
             | select(.name == "FLINT_MAINT_DRAIN") | .value] | first // "unset"'
}
strategy() { kubectl -n "$DRIVER_NS" get ds flint-csi-node -o jsonpath='{.spec.updateStrategy.type}' 2>/dev/null; }
roller_on() {  # the maint_drain() rule: on unless disabled/false/0; inert unless the DS is OnDelete
  case "$(roller_env | tr 'A-Z' 'a-z')" in disabled|false|0) return 1 ;; esac
  [ "$(strategy)" = OnDelete ]
}
cur_hash() {  # the DS's current revision: its newest ControllerRevision's hash label
  kubectl -n "$DRIVER_NS" get controllerrevisions -o json 2>/dev/null \
    | jq -r '[.items[] | select(any(.metadata.ownerReferences[]?; .kind == "DaemonSet" and .name == "flint-csi-node"))]
             | max_by(.revision) | .metadata.labels["controller-revision-hash"] // empty'
}
fleet() {  # node, revision hash, ready (1|0), pod: one line per csi-node pod
  kubectl -n "$DRIVER_NS" get pods -l app=flint-csi-node -o json 2>/dev/null \
    | jq -r '.items[] | [.spec.nodeName, (.metadata.labels["controller-revision-hash"] // "?"),
             (if .metadata.deletionTimestamp == null
                 and any(.status.conditions[]?; .type == "Ready" and .status == "True") then 1 else 0 end),
             .metadata.name] | @tsv'
}
images() {  # kind, node, container, image, imageID: every csi-node and controller container
  kubectl -n "$DRIVER_NS" get pods -l app=flint-csi-node -o json 2>/dev/null \
    | jq -r '.items[] | .spec.nodeName as $n | (.status.initContainerStatuses // []) + (.status.containerStatuses // [])
             | .[] | ["node", $n, .name, .image, .imageID] | @tsv'
  kubectl -n "$DRIVER_NS" get pods -l app=flint-csi-controller -o json 2>/dev/null \
    | jq -r '.items[] | select(.metadata.deletionTimestamp == null) | .spec.nodeName as $n
             | (.status.containerStatuses // []) | .[] | ["controller", $n, .name, .image, .imageID] | @tsv'
}
template_images() {  # <ds|deploy> <name>: container=image as the template names them (jq-sorted, one line)
  kubectl -n "$DRIVER_NS" get "$1" "$2" -o json 2>/dev/null \
    | jq -r '[(.spec.template.spec.initContainers // []) + .spec.template.spec.containers | .[] | "\(.name)=\(.image)"] | sort | join(" ")'
}
pod_images() {  # <label>: per pod, container=image as the pod spec names them (one block per pod)
  kubectl -n "$DRIVER_NS" get pods -l "$1" -o json 2>/dev/null \
    | jq -r '.items[] | select(.metadata.deletionTimestamp == null)
             | [((.spec.initContainers // []) + .spec.containers | .[] | "\(.name)=\(.image)")] | sort | join(" ")'
}
sync_states() {
  kubectl get pv "$PV" -o jsonpath='{.metadata.annotations.disk\.chert\.us/replica-sync-state}' 2>/dev/null \
    | jq -c '[.replicas[].sync_state]' 2>/dev/null
}
raid_base() {  # <node>: "base=<configured>/<members>" of the first raid in the node's spdk-tgt, or "none"
  local pod b; pod=$(csi_node_pod "$1")
  [ -n "$pod" ] || { echo none; return; }
  b=$(kubectl exec -n "$DRIVER_NS" "$pod" -c spdk-tgt -- sh -c \
        'rpc.py bdev_raid_get_bdevs all 2>/dev/null || /usr/local/scripts/rpc.py bdev_raid_get_bdevs all 2>/dev/null || python3 /usr/local/scripts/rpc.py bdev_raid_get_bdevs all 2>/dev/null' \
        < /dev/null 2>/dev/null \
      | jq -r '[.[] | "base=" + ((.base_bdevs_list // []) | map(select(.is_configured)) | length | tostring)
               + "/" + (.num_base_bdevs | tostring)] | first // "none"' 2>/dev/null)
  echo "${b:-none}"
}
refusals_since() {  # <t0>: MaintenanceNodeRefused events newer than t0 (k8s keeps an hour of them)
  kubectl get events -A --field-selector reason=MaintenanceNodeRefused -o json 2>/dev/null \
    | jq --arg t "$(rfc3339 "$1")" '[.items[] | select((.lastTimestamp // .eventTime // "") >= $t)] | length' 2>/dev/null
}
ctrl_log_since() {  # <t0>: every controller container's log since t0, colour codes stripped
  kubectl logs -n "$DRIVER_NS" -l app=flint-csi-controller --all-containers --since-time="$(rfc3339 "$1")" \
    --tail=-1 --timestamps 2>/dev/null | perl -pe 's/\e\[[0-9;]*m//g'
}
ack_age() {
  local last; last=$(timeout 15 kubectl exec -n "$NS" "$(load_pod)" -- sh -c 'tail -1 /acked/acked.log 2>/dev/null' \
    < /dev/null 2>/dev/null | awk '{print $2}')
  [ -n "$last" ] && echo $(( $(epoch) - last )) || echo -1
}

# ---- preconditions
PV=$(pg_pv); CONSUMER=$(pg_node)
[ -n "$PV" ] && [ -n "$CONSUMER" ] || invalid "no harness volume (pg_pv=${PV:-none} pg_node=${CONSUMER:-none})"
( need_env && harness_healthy ) > "$OUT/precondition.log" 2>&1 || invalid "harness not healthy: $(tail -1 "$OUT/precondition.log")"
vlt "$UPGRADE_FROM" "$UPGRADE_TO" || invalid "UPGRADE_FROM=$UPGRADE_FROM is not earlier than UPGRADE_TO=$UPGRADE_TO"
INST=$(installed)
[ "$INST" = "$UPGRADE_FROM" ] || invalid "release $RELEASE runs chart ${INST:-none}, not UPGRADE_FROM=$UPGRADE_FROM"
CV=$(helm show chart "$UPGRADE_CHART" 2>/dev/null | awk '/^version:/{print $2; exit}')
[ "$CV" = "$UPGRADE_TO" ] || invalid "UPGRADE_CHART is chart version ${CV:-unreadable}, not UPGRADE_TO=$UPGRADE_TO"
roller_on || invalid "the roller is off before the upgrade (FLINT_MAINT_DRAIN=$(roller_env), DS strategy $(strategy)): a roll would run on raw DaemonSet semantics"
PRE_HASH=$(cur_hash)
fleet > "$OUT/fleet-before.tsv"
[ -n "$PRE_HASH" ] && [ -z "$(awk -v h="$PRE_HASH" '$2 != h || $3 != 1' "$OUT/fleet-before.tsv")" ] \
  || invalid "the fleet is not on one revision, Ready, before the upgrade (current ${PRE_HASH:-none}; fleet-before.tsv)"
N_NODES=$(grep -c . "$OUT/fleet-before.tsv")
images > "$OUT/images-before.tsv"
DS_IMG_BEFORE=$(template_images ds flint-csi-node)
helm get values "$RELEASE" -n "$DRIVER_NS" -o yaml > "$OUT/values-from.yaml" 2>/dev/null
VALUES_F=""; grep -q -v -E '^(null)?$' "$OUT/values-from.yaml" && VALUES_F="-f $OUT/values-from.yaml"
PRE_NODE=$CONSUMER; PRE_UID=$(pg_uid); PRE_RESTARTS=$(pg_restarts)
say "pv $PV consumer $CONSUMER ($N_NODES csi-node pods on $PRE_HASH); states $(sync_states); upgrading $INST -> $UPGRADE_TO"
say "csi-node template before: $DS_IMG_BEFORE"

# ---- samples for the whole campaign, every 3 s
T0=$(epoch); export T0 PRE_NODE PRE_UID PRE_RESTARTS
SAMP=$OUT/samples.tsv
printf 't\tconsumer\tbase\tmarks\tin_sync\tpg_restarts\tack_age\n' > "$SAMP"
( while :; do
    c=$(pg_node)
    j=$(kubectl get pv "$PV" -o json 2>/dev/null | jq -r '.metadata.annotations["disk.chert.us/replica-sync-state"] // "{}"')
    m=$(printf '%s' "$j" | jq -r '[.replicas[]? | select(.maint_drain != null)] | length' 2>/dev/null)
    s=$(printf '%s' "$j" | jq -r '[.replicas[]? | select(.sync_state == "in_sync")] | length' 2>/dev/null)
    printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$(( $(epoch) - T0 ))" "${c:-none}" "$( [ -n "$c" ] && raid_base "$c" || echo none)" \
      "${m:-?}" "${s:-?}" "$(pg_restarts)" "$(ack_age)" >> "$SAMP"
    sleep 3
  done ) &
SAMP_PID=$!

# ---- the upgrade
say "helm upgrade $RELEASE $(basename "$UPGRADE_CHART") --reset-values ${VALUES_F:+-f values-from.yaml} $UPGRADE_ARGS"
# shellcheck disable=SC2086  # VALUES_F and UPGRADE_ARGS are word lists on purpose
if helm upgrade "$RELEASE" "$UPGRADE_CHART" -n "$DRIVER_NS" --reset-values $VALUES_F $UPGRADE_ARGS \
     --wait --timeout 10m > "$OUT/helm-upgrade.log" 2>&1; then
  T_UP=$(( $(epoch) - T0 )); say "helm upgrade done at +${T_UP}s"
else
  T_UP=-1; bad "helm upgrade failed: $(grep -v WARNING "$OUT/helm-upgrade.log" | tail -1 | cut -c1-200)"
fi
helm history "$RELEASE" -n "$DRIVER_NS" > "$OUT/helm-history.txt" 2>&1
INST2=$(installed)
[ "$INST2" = "$UPGRADE_TO" ] || bad "after the upgrade the release runs chart ${INST2:-none}, not $UPGRADE_TO"
NEW_HASH=$(cur_hash)
DS_IMG_AFTER=$(template_images ds flint-csi-node)
say "csi-node template after: $DS_IMG_AFTER (revision ${NEW_HASH:-none})"
ROLL=yes
if [ "$CONTROL" = roller-off ]; then
  say "CONTROL roller-off: FLINT_MAINT_DRAIN=$(roller_env), DS strategy $(strategy): Kubernetes rolls the fleet; this run must FAIL"
elif ! roller_on; then
  bad "the candidate turned the roller off (FLINT_MAINT_DRAIN=$(roller_env), DS strategy $(strategy))"; ROLL=no
fi
if [ -z "$NEW_HASH" ] || [ "$NEW_HASH" = "$PRE_HASH" ]; then
  bad "the csi-node template did not change (revision ${NEW_HASH:-none}): this upgrade exercised no roll"; ROLL=no
fi

# ---- the campaign: every pod but pg-0's node's on the new revision, Ready
END=""; T_CAMPAIGN=-1; REFUSED_NODE=""
if [ $ROLL = yes ] && [ $T_UP -ge 0 ]; then
  for i in $(seq 1 $(( ROLL_BUDGET / 10 ))); do
    fleet > "$OUT/fleet-now.tsv"; c=$(pg_node)
    old=$(awk -v h="$NEW_HASH" '$2 != h' "$OUT/fleet-now.tsv")
    old_other=$(printf '%s\n' "$old" | awk -v c="$c" 'NF && $1 != c')
    unready=$(awk '$3 != 1' "$OUT/fleet-now.tsv")
    if [ -z "$old" ] && [ -z "$unready" ]; then END=full; break; fi
    if [ -n "$old" ] && [ -z "$old_other" ] && [ -z "$unready" ] && [ "$(refusals_since "$T0")" -gt 0 ] 2>/dev/null; then
      END=refused; REFUSED_NODE=$c; break
    fi
    [ $(( i % 30 )) = 0 ] && say "campaign +$(( $(epoch) - T0 ))s: on the earlier revision: $(printf '%s\n' "$old" | awk 'NF{print $1}' | tr '\n' ' ')"
    sleep 10
  done
  T_CAMPAIGN=$(( $(epoch) - T0 ))
  cp "$OUT/fleet-now.tsv" "$OUT/fleet-campaign-end.tsv"
  case $END in
    full)    say "campaign converged at +${T_CAMPAIGN}s: every csi-node pod on $NEW_HASH, no refusal" ;;
    refused) say "campaign at +${T_CAMPAIGN}s: every pod but $REFUSED_NODE's on $NEW_HASH; the roller refused $REFUSED_NODE" ;;
    *)       bad "campaign: not converged after ${ROLL_BUDGET}s (on the earlier revision: $(printf '%s\n' "$old" | awk 'NF{print $1}' | tr '\n' ' '); not Ready: $(printf '%s\n' "$unready" | awk 'NF{print $1}' | tr '\n' ' '))" ;;
  esac
fi

# ---- a refusal must be announced; then the operator step it asks for
T_MOVE=-1; T_FULL=-1; MOVED_TO=""
if [ "$END" = refused ]; then
  ctrl_log_since "$T0" > "$OUT/controller.log"
  grep -c "roll refuses $REFUSED_NODE" "$OUT/controller.log" > /dev/null \
    && say "the roller logged its refusal of $REFUSED_NODE" \
    || bad "the roller refused $REFUSED_NODE without its log line ('roll refuses $REFUSED_NODE'): an operator would not know why the upgrade stopped"
  kubectl logs -n "$NS" "$PG" -c postgres --since-time="$(rfc3339 "$T0")" > "$OUT/postgres-before-move.log" 2>&1
  TM=$(epoch)
  kubectl cordon "$REFUSED_NODE" > /dev/null && CORDONED=$REFUSED_NODE
  kubectl delete pod -n "$NS" "$PG" --wait=false > /dev/null
  say "relocation: cordoned $REFUSED_NODE, deleted $PG"
  for i in $(seq 1 $(( MOVE_BUDGET / 5 ))); do
    u=$(pg_uid); n=$(pg_node)
    if [ -n "$u" ] && [ "$u" != "$PRE_UID" ] && [ -n "$n" ] && [ "$n" != "$REFUSED_NODE" ] \
       && kubectl wait --for=condition=Ready "pod/$PG" -n "$NS" --timeout=5s > /dev/null 2>&1; then
      T_MOVE=$(( $(epoch) - TM )); MOVED_TO=$n; break
    fi
    sleep 5
  done
  kubectl uncordon "$REFUSED_NODE" > /dev/null 2>&1; CORDONED=""
  if [ $T_MOVE -ge 0 ]; then
    say "relocation: $PG Ready on $MOVED_TO ${T_MOVE}s after the delete; $REFUSED_NODE uncordoned"
    for i in $(seq 1 $(( CONVERGE_BUDGET / 10 ))); do
      fleet > "$OUT/fleet-now.tsv"
      if [ -z "$(awk -v h="$NEW_HASH" '$2 != h || $3 != 1' "$OUT/fleet-now.tsv")" ]; then T_FULL=$(( $(epoch) - T0 )); break; fi
      sleep 10
    done
    [ $T_FULL -ge 0 ] && say "fleet converged at +${T_FULL}s: every csi-node pod on $NEW_HASH, no skew left" \
      || bad "after the relocation the fleet did not converge within ${CONVERGE_BUDGET}s: $(awk -v h="$NEW_HASH" '$2 != h || $3 != 1 {print $1 "=" $2 "/ready" $3}' "$OUT/fleet-now.tsv" | tr '\n' ' ')"
  else
    bad "relocation: $PG not Ready on another node within ${MOVE_BUDGET}s (node ${n:-none})"
  fi
elif [ "$END" = full ]; then
  T_FULL=$T_CAMPAIGN
fi

# ---- redundancy after convergence
T_INSYNC=-1
if [ $T_FULL -ge 0 ]; then
  for i in $(seq 1 $(( INSYNC_MAX / 5 ))); do
    [ "$(sync_states)" = '["in_sync","in_sync","in_sync"]' ] && { T_INSYNC=$(( $(epoch) - T0 - T_FULL )); break; }
    sleep 5
  done
  [ $T_INSYNC -ge 0 ] && say "all 3 legs in_sync ${T_INSYNC}s after convergence" \
    || bad "legs not all in_sync ${INSYNC_MAX}s after convergence: $(sync_states)"
fi
kill "$SAMP_PID" 2>/dev/null; wait "$SAMP_PID" 2>/dev/null; SAMP_PID=""
CONS_END=$(pg_node); BASE_END=$(raid_base "$CONS_END")
[ "$BASE_END" = base=3/3 ] && say "composition on $CONS_END: $BASE_END" \
  || bad "composition on ${CONS_END:-none} at the end: $BASE_END, not base=3/3"

# ---- as deployed
images > "$OUT/images-after.tsv"
DSI=$(template_images ds flint-csi-node)
CTI=$(template_images deploy flint-csi-controller)
pod_images app=flint-csi-node | while read -r l; do [ "$l" = "$DSI" ] || echo "csi-node pod: $l"; done > "$OUT/image-mismatch.txt"
pod_images app=flint-csi-controller | while read -r l; do [ "$l" = "$CTI" ] || echo "controller pod: $l"; done >> "$OUT/image-mismatch.txt"
[ -s "$OUT/image-mismatch.txt" ] && bad "a pod does not run its template's images: $(head -2 "$OUT/image-mismatch.txt" | tr '\n' ' ')"
MULTI=$(awk -F'\t' '$1 == "node" {print $3 "\t" $5}' "$OUT/images-after.tsv" | sort -u | awk -F'\t' '{n[$1]++} END {for (c in n) if (n[c] > 1) print c}')
[ -z "$MULTI" ] && say "as deployed: every csi-node pod runs one imageID per container; templates: $DSI | $CTI" \
  || bad "the fleet runs more than one imageID for: $(echo $MULTI) (images-after.tsv)"

# ---- the samples
NSAMP=$(awk 'NR > 1' "$SAMP" | wc -l | tr -d ' ')
[ "${NSAMP:-0}" -ge 10 ] || invalid "only ${NSAMP:-0} samples: the redundancy checks would be vacuous"
MIN_SYNC=$(awk -F'\t' 'NR > 1 && $5 ~ /^[0-9]+$/ {if (n == 0 || $5 < m) m = $5; n++} END {print (n ? m : -1)}' "$SAMP")
UNFENCED=$(awk -F'\t' 'NR > 1 && $3 ~ /^base=/ && $3 != "base=3/3" && $4 == "0" && $5 == "3"' "$SAMP" | wc -l | tr -d ' ')
MAX_MARKS=$(awk -F'\t' 'NR > 1 && $4 ~ /^[0-9]+$/ && $4 > m {m = $4} END {print m + 0}' "$SAMP")
[ "$MIN_SYNC" -ge 2 ] && say "redundancy: never fewer than $MIN_SYNC legs in_sync ($NSAMP samples, up to $MAX_MARKS drain marks at once)" \
  || bad "redundancy: $MIN_SYNC legs in_sync at the worst sample (the barrier allows one node down at a time: 2 of 3)"
[ "$UNFENCED" = 0 ] || bad "redundancy: $UNFENCED UNFENCED sample(s): the raid short a base while the record says all 3 in_sync and no drain mark explains it (samples.tsv)"

# ---- the workload
kubectl logs -n "$NS" "$PG" -c postgres --since-time="$(rfc3339 "$T0")" > "$OUT/postgres-after.log" 2>&1
PANIC=$(cat "$OUT"/postgres-*.log 2>/dev/null | grep -c PANIC)
EIO=$(cat "$OUT"/postgres-*.log 2>/dev/null | grep -c -i 'input/output error')
[ "$PANIC" = 0 ] && [ "$EIO" = 0 ] || bad "postgres log: $PANIC PANIC, $EIO I/O error line(s)"
PGR=$(pg_restarts)
if [ "$END" = refused ]; then ER=cross; [ "${PGR:-0}" = 0 ] || bad "postgres restarted ${PGR} time(s) in its new pod"
else ER=none; [ "${PGR:-0}" = "${PRE_RESTARTS:-0}" ] || bad "postgres restarted: ${PRE_RESTARTS:-0} -> ${PGR:-?}"; fi
STALL=$(max_stall_since "$T0")
ctrl_log_since "$T0" > "$OUT/controller.log"
grep -E '\[MAINT\]' "$OUT/controller.log" > "$OUT/controller-maint.log"
kubectl get events -A -o json 2>/dev/null | jq -r --arg t "$(rfc3339 "$T0")" \
  '.items[] | select((.lastTimestamp // .eventTime // "") >= $t) | select(.reason | test("^Maintenance|HotRejoin|Catchup|Replica"))
   | [(.lastTimestamp // .eventTime), .reason, .involvedObject.name, (.message | .[0:160])] | @tsv' | sort > "$OUT/events.tsv"
DRAINS=$(grep -c 'Leg drained from serving raid' "$OUT/controller-maint.log")
ROLLED=$(grep -c 'deleting csi-node pod' "$OUT/controller-maint.log")

NUM="${CONTROL:+control=$CONTROL }from=$UPGRADE_FROM to=$UPGRADE_TO end=${END:-none} refused=${REFUSED_NODE:-none} moved_to=${MOVED_TO:-none} helm=+${T_UP}s campaign=+${T_CAMPAIGN}s move=${T_MOVE}s converged=+${T_FULL}s in_sync=+${T_INSYNC}s drains=$DRAINS rolled=$ROLLED min_in_sync=$MIN_SYNC unfenced=$UNFENCED samples=$NSAMP stall=${STALL}s"
say "$NUM"
EXPECT_RESCHEDULE=$ER READY_TIMEOUT=300 NOTES="upgrade $UPGRADE_FROM->$UPGRADE_TO end=${END:-none} converged=+${T_FULL}s stall=${STALL}s min_in_sync=$MIN_SYNC" \
  ./verify-drill.sh "$PHASE_LABEL" "$DRILL" "$T0" > "$OUT/verify.log" 2>&1
V=$(python3 -c 'import csv,sys; r=list(csv.reader(open(sys.argv[1]))); print(r[-1][13] if len(r) > 1 and len(r[-1]) > 13 else "NONE")' "$RESULTS" 2>/dev/null)
[ "$V" = PASS ] || bad "verify-drill.sh: ${V:-NONE} ($(grep -E '^✗|FAIL' "$OUT/verify.log" | tail -1 | cut -c1-160))"

if [ -z "$BAD" ]; then echo "DRILL-UPGRADE PASS $NUM verify=$V" | tee -a "$OUT/log"; exit 0; fi
echo "DRILL-UPGRADE FAIL $NUM verify=${V:-NONE} failed:${BAD}" | tee -a "$OUT/log"; exit 1
