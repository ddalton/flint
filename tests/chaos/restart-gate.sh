#!/usr/bin/env bash
# ---------------------------------------------------------------------------
# restart-gate.sh -- the RESTART GATE: run before releasing a flint-csi-driver
# chart, on a real cluster with the release candidate installed.
#
#   KUBECONFIG=~/.kube/<cluster>.yaml AWS_REGION=<region> tests/chaos/restart-gate.sh <version>
#
# WHY THIS EXISTS. On 2026-08-02 the consumer's kernel NVMe initiator got a
# 20 s fail-fast bound (560c1d1e). Every unit test passed, and so did every
# gate we had, because none of them restarts a real spdk-tgt under a mounted
# volume. These drills had last run on 2026-07-21. When they ran again on
# 2026-10-22 (bench5), a raid-host target kill (1.9) and a kill under an RWX
# NFS server (3.3a) both ended in a read-only filesystem: a restart takes
# 20-125 s, so the bound turned it into EIO. The regression shipped in every
# release for almost three months. This gate is how a change to the restart
# path meets real restarts before it ships.
#
# RUN IT when a release touches: the node agent, nvme_recovery / kernel
# connect policy, NodeStage/NodeUnstage/NodePublish, the raid or export
# recovery paths, the spdk-tgt image, or chart values for the csi-node DS.
# A release that touches none of these may be waived (see scripts/release.sh).
#
# Needs: a 3-node cluster (EC2 spot: 3 x i4i.2xlarge, all three storage nodes,
# control-plane taint removed, AWS_PROFILE able to send SSM commands; a fourth
# node for NODE_LOSS=1, below), Flint INSTALLED AT AN EARLIER RELEASE (the
# newest gated one, normally: stage 0 upgrades it to the candidate), as release
# "flint-csi" with its disks initialized, and the chaos SCs (storageclasses in
# bench/results/*/chaos/storageclasses.yaml: flint, flint-r3). About 105 min
# (45 before 2.12-again, 2.13-again and 212L were added, 2026-12-12; stage 0
# adds about 30).
#
# THE CANDIDATE stage 0 upgrades to: GATE_UPGRADE_CHART, a chart .tgz, a chart
# directory or an oci:// reference (pulled at <version>); unset, the chart in
# this checkout (flint-csi-driver-chart/), packaged. Its chart version must be
# <version>. GATE_UPGRADE_ARGS is added to the helm upgrade (a release
# candidate's image tags, e.g. "--set images.flintCsiDriver.tag=1.68.0-rc1").
# GATE_UPGRADE_MODE=converge runs drill U in its converge mode (the roller rolls
# the consumer's node itself; drills/drill-upgrade.sh, MODES): it sets
# maintenance.drainRoll.rollConsumerNodes and maintenance.bootRepair.enabled for
# the upgrade, so every later stage runs with both on. Drill U applies the
# converge criteria whenever the candidate renders the setting, so a --set in
# GATE_UPGRADE_ARGS does the same. GATE_UPGRADE_PAUSE_MAX sets its pause bound (60 s, either mode).
# GATE_UPGRADE=skip waives stage 0, and the gate record says so.
#
# Does, in order (each drill's own verdict decides; no stage is skipped):
#   0. UPGRADE (drills/drill-upgrade.sh) on the RWO r3 harness, under load: a
#      real helm upgrade from the installed release to the candidate, driven
#      through the maintenance roller's node-by-node campaign, the consumer
#      moved off the node the roller refuses (the documented operator step),
#      until every pod runs the candidate. If the cluster is not wholly on the
#      candidate after it, the gate stops there: every later drill would test
#      the wrong release.
#   1. kernel-deadline-test.sh on one node: same-node controller waits out a
#      target outage, the ctrl_loss_tmo backstop fails it, delete_controller
#      releases a blocked umount
#   2. RWO r3: the consumer controller carries the same-node policy; 2.2a,
#      1.9, 1.9 again (kubelet restart backoff), 2.7, 2.11 (every csi-node pod),
#      2.12 and 2.12 again (a leg black-holed after a raid-host restart), 2.13
#      and 2.13 again (a BLOCK volume through a raid-host restart), 212L
#      (drills/drill-212l.sh: 2.12 with the hot rejoin's copy source killed
#      the moment the rejoin commits -- the 1.67.0-rc1 failure, made on
#      purpose; INCONCLUSIVE is retried once), 2.14 (the consumer partitioned
#      off the network; its leg must come back only through a rebuild).
#      The race-prone drills run twice because a PASS is a sample of one:
#      1.67.0-rc1 failed 2.13 on a placement 1.66.0's run never drew.
#   PLACEMENT. The RWO consumer (pg-0, so the raid host) is steered to a node
#      chosen by the version ((minor + patch) mod the number of sorted storage
#      nodes), so successive releases put the raid host on different nodes;
#      GATE_PG_NODE=<node> overrides it, GATE_PG_NODE=any leaves it to the
#      scheduler. The steer is a PREFERRED node affinity, not a nodeSelector:
#      2.14 taints pg's node and 3.1/3.3a cordon it, and pg must still move.
#      It applies to stages 0 and 2. Before every RWO drill the consumer and
#      each leg's node and state go to placement.tsv and into the gate record.
#   3. RWX r1: 3.1, 3.2, 3.3a, 3.8, 3.3a again
#   4. NODE_LOSS=1 only: 2.8, a remote-leg node terminated and deleted; the
#      leg is re-placed and rebuilt. It consumes a node, so it runs last and
#      needs a fourth (spare) storage node. Placement takes the first nodes
#      with an initialized disk, so a spare kept out of stages 1-3 (tainted,
#      its disk not initialized) is brought in by NODE_LOSS_PREP, a command
#      run before 2.8 (it must leave the spare schedulable, with its disk
#      initialized).
# Writes $OUT (default ./restart-gate-<version>) and, on PASS, the gate record
# tests/chaos/gate-records/flint-csi-driver-chart-<version>.txt that
# scripts/release.sh requires before it pushes that chart.
# Prints "RESTART-GATE PASS|FAIL".
# ---------------------------------------------------------------------------
set -u
VERSION=${1:?usage: restart-gate.sh <chart version>}
HERE=$(cd "$(dirname "$0")" && pwd)
NS=flint-system
OUT=${OUT:-$PWD/restart-gate-$VERSION}; mkdir -p "$OUT"
export RESULTS=$OUT/results.csv ARTIFACTS=$OUT/artifacts BASELINE_DIR=$OUT/baseline
mkdir -p "$ARTIFACTS" "$BASELINE_DIR"
log() { echo "$(date -u +%Y-%m-%dT%H:%M:%SZ) $*" | tee -a "$OUT/gate.log"; }
fails=0; fail() { log "CHECK FAILED: $*"; fails=$((fails+1)); }

verdict_of_last_row() {
  python3 -c 'import csv,sys; r=list(csv.reader(open(sys.argv[1]))); print(r[-1][13] if len(r) > 1 and len(r[-1]) > 13 else "NONE")' "$RESULTS" 2>/dev/null || echo NONE
}
drill() {  # <label> <command...>
  local label=$1 before after v rc; shift
  log "drill $label"
  before=$(wc -l < "$RESULTS" 2>/dev/null || echo 0)
  ( cd "$HERE" && "$@" ) >> "$OUT/drills.log" 2>&1; rc=$?
  after=$(wc -l < "$RESULTS" 2>/dev/null || echo 0)
  if [ "$after" -gt "$before" ]; then v=$(verdict_of_last_row); else v=NO-ROW; fi
  # A drill writes its row in verify and may still fail a check after it
  # (2.12's rejoin, 2.14's rebuild): its exit status decides as well.
  [ "$rc" = 0 ] || [ "$v" != PASS ] || v="EXIT-$rc"
  log "done $label -> $v | $(tail -1 "$RESULTS" | cut -c1-180)"
  [ "$v" = PASS ] || fail "drill $label verdict $v"
}
placement() {  # <label>: where the RWO volume's pieces sit as a drill starts -> placement.tsv (+ the record)
  local pv c legs
  pv=$(kubectl -n flint-chaos get pvc data-pg-0 -o jsonpath='{.spec.volumeName}' 2>/dev/null)
  c=$(kubectl -n flint-chaos get pod pg-0 -o jsonpath='{.spec.nodeName}' 2>/dev/null)
  legs=$(kubectl get pv "$pv" -o jsonpath='{.metadata.annotations.disk\.chert\.us/replica-sync-state}' 2>/dev/null \
    | jq -r '[.replicas[] | "\(.node_name)=\(.sync_state)"] | join(",")' 2>/dev/null)
  printf '%s\t%s\t%s\t%s\n' "$1" "${c:-?}" "${legs:-?}" "${pv:-?}" >> "$OUT/placement.tsv"
  log "placement $1: consumer=${c:-?} legs=${legs:-?}"
}
lost_writes_in_last_drill() {  # the newest drill's db check found acked writes still absent on a by-value re-query
  local art; art=$(ls -td "$ARTIFACTS"/*/ 2>/dev/null | head -1)
  grep -q 'LOST ACKED WRITES' "${art}db-verdict.txt" 2>/dev/null
}
rwo_drill() {  # <label> <command...>: a drill on the RWO harness. A lost acked write keeps its
  # evidence: the legs are compared before anything else touches the volume, and the drills
  # after it get a fresh harness (the compare stops the workload).
  placement "$1"
  drill "$@"
  keep_lost_write_evidence "$1"
}
keep_lost_write_evidence() {  # <label>: after an RWO drill (212L too, which runs 2.12 itself)
  lost_writes_in_last_drill || return 0
  local pv; pv=$(kubectl -n flint-chaos get pvc data-pg-0 -o jsonpath='{.spec.volumeName}')
  log "lost acked writes in $1: comparing the legs of $pv before anything else touches it"
  ( cd "$HERE" && ./leg-compare.sh "$pv" "$OUT/leg-compare-$1" ) >> "$OUT/drills.log" 2>&1
  log "leg compare $1: $(tail -1 "$OUT/leg-compare-$1/diff.txt" 2>/dev/null) ($OUT/leg-compare-$1)"
  log "RWO: a fresh harness for the drills after $1"
  ( cd "$HERE" && SC=flint-r3 MODE=RWO ./deploy-harness.sh down && SC=flint-r3 MODE=RWO ./deploy-harness.sh up \
      && ./baseline.sh capture ) >> "$OUT/drills.log" 2>&1 || fail "RWO harness redeploy after $1"
}
controllers() {  # node ctrl traddr fio cl rd, for every flint kernel controller
  for p in $(kubectl -n $NS get pods -l app=flint-csi-node -o name); do
    n=$(kubectl -n $NS get "$p" -o jsonpath='{.spec.nodeName}')
    kubectl -n $NS exec "$p" -c flint-csi-driver -- sh -c 'for c in /sys/class/nvme/nvme*; do [ -f $c/subsysnqn ] && grep -q com.flint $c/subsysnqn && echo "$(basename $c) $(sed -n "s/.*traddr=\([^,]*\).*/\1/p" $c/address) fio=$(cat $c/fast_io_fail_tmo) cl=$(cat $c/ctrl_loss_tmo) rd=$(cat $c/reconnect_delay)"; done' 2>/dev/null < /dev/null | sed "s/^/$n /"
  done
}
in_sync_or_fail() {  # <after-label>: the r3 harness volume's legs all in_sync (5 min), or a failed check
  # (a hot-rejoined leg reads standby until it has localized its chain: in_sync = fully redundant)
  local pv s i
  pv=$(kubectl -n flint-chaos get pvc data-pg-0 -o jsonpath='{.spec.volumeName}')
  for i in $(seq 1 30); do
    s=$(kubectl get pv "$pv" -o jsonpath='{.metadata.annotations.disk\.chert\.us/replica-sync-state}' | jq -c '[.replicas[].sync_state]' 2>/dev/null)
    [ "$s" = '["in_sync","in_sync","in_sync"]' ] && return 0; sleep 10
  done
  fail "legs not in_sync 5 min after $1: $s"; return 1
}
drill_212l() {  # the targeted 2.12 (drills/drill-212l.sh). INCONCLUSIVE (the window missed, or a
  # placement on which the case cannot happen) is retried once; twice is a failed check unless
  # GATE_212L_INCONCLUSIVE_OK=1, and the record then says it was waived.
  local try rc line
  for try in 1 2; do
    placement "212L-try$try"
    log "drill 212L (try $try)"
    ( cd "$HERE" && ./drills/drill-212l.sh "$OUT/212L-try$try" ) >> "$OUT/drills.log" 2>&1; rc=$?
    keep_lost_write_evidence "212L-try$try"
    line=$(grep -E '^DRILL-212L ' "$OUT/212L-try$try/log" 2>/dev/null | tail -1)
    log "done 212L -> $(echo "${line:-NONE NONE}" | awk '{print $2}') | ${line:-no verdict line (rc=$rc)}"
    case $rc in
      0) return 0 ;;
      2) [ $try = 1 ] && { in_sync_or_fail 212L-try1 || return 1; continue; } ;;
      *) fail "drill 212L verdict $(echo "${line:-NONE NONE}" | awk '{print $2}') (rc=$rc; $OUT/212L-try$try/log)"; return 1 ;;
    esac
  done
  if [ "${GATE_212L_INCONCLUSIVE_OK:-0}" = 1 ]; then
    log "212L INCONCLUSIVE twice: WAIVED by GATE_212L_INCONCLUSIVE_OK=1"; echo waived > "$OUT/212L-waived"
  else
    fail "drill 212L INCONCLUSIVE twice: the case was not exercised (GATE_212L_INCONCLUSIVE_OK=1 waives it, on the record)"
  fi
}
policy_ok() {  # same-node: fast_io_fail off, ctrl_loss 300, reconnect 2; remote: fast_io_fail 60
  local out; out=$(controllers); echo "$out" > "$OUT/policy-$1.txt"
  log "kernel controllers ($1): $(echo "$out" | tr '\n' ';')"
  [ -n "$out" ] || { fail "policy $1: no flint kernel controllers"; return; }
  echo "$out" | awk '$3=="127.0.0.1" && !(($4=="fio=off" || $4=="fio=-1") && $5=="cl=300" && $6=="rd=2") {bad=1} $3!="127.0.0.1" && $4!="fio=60" {bad=1} END {exit bad}' \
    || fail "policy $1: a controller does not carry its policy (policy-$1.txt)"
}

capture_images() {  # <file>: node, driver imageID, spdk-tgt imageID, for every csi-node pod
  kubectl -n $NS get pods -l app=flint-csi-node -o jsonpath='{range .items[*]}{.spec.nodeName}{" "}{.status.containerStatuses[?(@.name=="flint-csi-driver")].imageID}{" "}{.status.initContainerStatuses[?(@.name=="spdk-tgt")].imageID}{"\n"}{end}' > "$1"
}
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
installed_chart() {  # the flint-csi release's chart version
  helm list -n $NS -o json 2>/dev/null | jq -r '.[] | select(.name == "flint-csi") | .chart' | sed 's/^flint-csi-driver-chart-//'
}
prev_gated() {  # the newest version with a gate record that is earlier than $VERSION
  local v best=""
  for v in $(ls "$HERE/gate-records" 2>/dev/null | sed -n 's/^flint-csi-driver-chart-\(.*\)\.txt$/\1/p'); do
    vlt "$v" "$VERSION" || continue
    { [ -z "$best" ] || vlt "$best" "$v"; } && best=$v
  done
  echo "$best"
}
upgrade_chart() {  # the candidate chart as a .tgz under $OUT/upgrade-chart (see THE CANDIDATE above)
  local c=${GATE_UPGRADE_CHART:-$HERE/../../flint-csi-driver-chart} d=$OUT/upgrade-chart
  rm -rf "$d"; mkdir -p "$d"
  case "$c" in
    oci://*) helm pull "$c" --version "$VERSION" -d "$d" > "$d/pull.log" 2>&1 || return 1 ;;
    *.tgz)   cp "$c" "$d/" || return 1 ;;
    *)       helm package "$c" -d "$d" > "$d/package.log" 2>&1 || return 1 ;;
  esac
  ls "$d"/*.tgz 2>/dev/null | head -1
}
on_candidate() {  # the release reads $VERSION and every csi-node pod runs the DS's current revision, Ready
  local h
  [ "$(installed_chart)" = "$VERSION" ] || return 1
  h=$(kubectl -n $NS get controllerrevisions -o json 2>/dev/null \
    | jq -r '[.items[] | select(any(.metadata.ownerReferences[]?; .kind == "DaemonSet" and .name == "flint-csi-node"))]
             | max_by(.revision) | .metadata.labels["controller-revision-hash"] // empty')
  [ -n "$h" ] || return 1
  kubectl -n $NS get pods -l app=flint-csi-node -o json 2>/dev/null | jq -e --arg h "$h" \
    '.items | length > 0 and all(.metadata.labels["controller-revision-hash"] == $h
       and any(.status.conditions[]?; .type == "Ready" and .status == "True"))' > /dev/null
}

log "restart gate for flint-csi-driver-chart $VERSION on $(kubectl config current-context 2>/dev/null)"
capture_images "$OUT/images.txt"
cat "$OUT/images.txt" | tee -a "$OUT/gate.log"
[ "$(wc -l < "$OUT/images.txt" | tr -d ' ')" -ge 3 ] || fail "fewer than 3 csi-node pods"
( cd "$HERE" && bash -c '. ./lib.sh; for n in $(worker_nodes); do echo "$n $(instance_id_for_node $n)"; done' ) > "$OUT/nodes-instances.txt" 2>&1
[ "$(grep -c ' i-' "$OUT/nodes-instances.txt")" -ge 3 ] || fail "node->instance map incomplete (kill drills need SSM): nodes-instances.txt"

# The consumer's node, rotated by version (see PLACEMENT above). deploy-harness.sh reads PG_NODE.
NODES_SORTED=$(cd "$HERE" && bash -c '. ./lib.sh; worker_nodes' | sort)
if [ "${GATE_PG_NODE:-}" = any ]; then PG_NODE=""
elif [ -n "${GATE_PG_NODE:-}" ]; then PG_NODE=$GATE_PG_NODE
else
  # (minor + patch) mod the node count: consecutive releases step to the next node.
  nn=$(echo "$NODES_SORTED" | grep -c .)
  mp=$(echo "$VERSION" | awk -F'[.-]' '{print ($2 + $3) + 0}')
  PG_NODE=$(echo "$NODES_SORTED" | sed -n "$(( mp % nn + 1 ))p")
fi
export PG_NODE   # stages 0 and 2 only: unset after stage 2's teardown
log "RWO consumer node: ${PG_NODE:-any (scheduler)} (GATE_PG_NODE=${GATE_PG_NODE:-unset: rotated by version over $(echo $NODES_SORTED)})"

# ---- 0
FROM=$(installed_chart); PREV=$(prev_gated)
log "UPGRADE: installed chart ${FROM:-none}; the newest gated release before $VERSION: ${PREV:-none}"
if [ "${GATE_UPGRADE:-}" = skip ]; then
  log "UPGRADE: WAIVED by GATE_UPGRADE=skip"; echo "waived (installed: ${FROM:-none})" > "$OUT/upgrade-waived"
elif [ -z "$FROM" ] || ! vlt "$FROM" "$VERSION"; then
  fail "UPGRADE: the cluster runs chart ${FROM:-none}, not an earlier release: install ${PREV:-the previous release} first so the gate can upgrade it to $VERSION (GATE_UPGRADE=skip waives stage 0, on the record)"
elif ! PKG=$(upgrade_chart) || [ -z "$PKG" ]; then
  fail "UPGRADE: could not get the candidate chart from ${GATE_UPGRADE_CHART:-the checkout} ($OUT/upgrade-chart)"
elif [ "$(helm show chart "$PKG" 2>/dev/null | awk '/^version:/{print $2; exit}')" != "$VERSION" ]; then
  fail "UPGRADE: the candidate chart $(basename "$PKG") is not chart version $VERSION"
else
  [ "$FROM" = "$PREV" ] || log "UPGRADE: note: from $FROM, not from the newest gated release ${PREV:-none}"
  log "UPGRADE: RWO harness up (flint-r3) on $FROM; candidate $(basename "$PKG") ${GATE_UPGRADE_ARGS:-}; drill U mode ${GATE_UPGRADE_MODE:-relocate}"
  if ( cd "$HERE" && SC=flint-r3 MODE=RWO ./deploy-harness.sh up && ./baseline.sh capture ) >> "$OUT/drills.log" 2>&1; then
    rwo_drill U env UPGRADE_CHART="$PKG" UPGRADE_FROM="$FROM" UPGRADE_TO="$VERSION" UPGRADE_ARGS="${GATE_UPGRADE_ARGS:-}" \
      UPGRADE_MODE="${GATE_UPGRADE_MODE:-relocate}" PAUSE_MAX="${GATE_UPGRADE_PAUSE_MAX:-60}" \
      ./drills/drill-upgrade.sh "$OUT/U"
    echo "from $FROM: $(tail -1 "$OUT/U/log" 2>/dev/null | cut -d' ' -f2-)" > "$OUT/upgrade-line"
    in_sync_or_fail U
  else
    fail "UPGRADE: RWO harness up (drills.log)"
  fi
  ( cd "$HERE" && SC=flint-r3 MODE=RWO ./deploy-harness.sh down ) >> "$OUT/drills.log" 2>&1
  if ! on_candidate; then
    fail "UPGRADE: the cluster is not wholly on $VERSION after stage 0 (chart $(installed_chart); csi-node revisions: $(kubectl -n $NS get pods -l app=flint-csi-node -o jsonpath='{range .items[*]}{.spec.nodeName}={.metadata.labels.controller-revision-hash} {end}'))"
    log "RESTART-GATE FAIL ($fails failing checks): stopped after stage 0, since every later drill would test the wrong release"
    exit 1
  fi
  capture_images "$OUT/images.txt"
  log "UPGRADE: the cluster runs $VERSION:"; cat "$OUT/images.txt" | tee -a "$OUT/gate.log"
fi

# ---- 1
# A node with a csi-node pod: a spare kept out of stages 1-3 has none.
KN=$(cd "$HERE" && bash -c '. ./lib.sh; worker_nodes' | head -1)
"$HERE/kernel-deadline-test.sh" "$KN" > "$OUT/kernel-deadline-test.txt" 2>&1
grep -E '^(SDL-KERNEL|connected)' "$OUT/kernel-deadline-test.txt" | while read -r l; do log "$l"; done
grep -q '^SDL-KERNEL PASS' "$OUT/kernel-deadline-test.txt" || fail "kernel deadline test"

# ---- 2
log "RWO: harness up (flint-r3)"
if ( cd "$HERE" && SC=flint-r3 MODE=RWO ./deploy-harness.sh up ) >> "$OUT/drills.log" 2>&1; then
  PG_AT=$(kubectl -n flint-chaos get pod pg-0 -o jsonpath='{.spec.nodeName}' 2>/dev/null)
  [ -z "$PG_NODE" ] || [ "$PG_AT" = "$PG_NODE" ] \
    || log "RWO consumer landed on ${PG_AT:-?}, not $PG_NODE (the affinity is preferred): placement.tsv says where each drill ran"
  ( cd "$HERE" && ./baseline.sh capture ) >> "$OUT/drills.log" 2>&1
  policy_ok rwo
  rwo_drill 2.2a         ./drills/phase2.sh 2.2a
  rwo_drill 1.9          env PHASE_LABEL=1r3 ./drills/phase1.sh 1.9
  rwo_drill 1.9-again    env PHASE_LABEL=1r3 ./drills/phase1.sh 1.9
  rwo_drill 2.7          ./drills/phase2.sh 2.7
  in_sync_or_fail 2.7  && rwo_drill 2.11 ./drills/phase2.sh 2.11
  in_sync_or_fail 2.11 && rwo_drill 2.12 ./drills/phase2.sh 2.12
  in_sync_or_fail 2.12 && rwo_drill 2.12-again ./drills/phase2.sh 2.12
  # 2.13 runs its own BLOCK volume (not pg-0); its placement is in its own drill log. It still
  # waits for pg-0 in sync: its spdk-tgt kill also takes the pg-0 leg on that node, and a
  # 2.12-again leg still localizing (standby + hot_rejoin until then) loses its remote parent,
  # is demoted and redone: ~5.5 min, past the 300 s check after 2.13 (gate127, 2026-12-12).
  in_sync_or_fail 2.12-again && drill 2.13 ./drills/phase2.sh 2.13
  in_sync_or_fail 2.13 && drill 2.13-again ./drills/phase2.sh 2.13
  in_sync_or_fail 2.13-again && drill_212l
  in_sync_or_fail 212L && rwo_drill 2.14 ./drills/phase2.sh 2.14
else
  fail "RWO harness up (drills.log)"
fi
( cd "$HERE" && SC=flint-r3 MODE=RWO ./deploy-harness.sh down ) >> "$OUT/drills.log" 2>&1
unset PG_NODE   # the RWX harness and NODE_LOSS's RWO harness are left to the scheduler

# ---- 3
log "RWX: harness up (flint, WITNESS=1, SCALE=100)"
if ( cd "$HERE" && SCALE=100 SC=flint MODE=RWX WITNESS=1 ./deploy-harness.sh up ) >> "$OUT/drills.log" 2>&1; then
  policy_ok rwx
  drill 3.1        ./drills/phase3.sh 3.1
  drill 3.2        ./drills/phase3.sh 3.2
  drill 3.3a       ./drills/phase3.sh 3.3a
  drill 3.8        ./drills/phase3.sh 3.8
  drill 3.3a-again ./drills/phase3.sh 3.3a
else
  fail "RWX harness up (drills.log)"
fi
( cd "$HERE" && SC=flint MODE=RWX ./deploy-harness.sh down ) >> "$OUT/drills.log" 2>&1

# ---- 4
if [ "${NODE_LOSS:-0}" = 1 ]; then
  if [ -n "${NODE_LOSS_PREP:-}" ]; then
    log "NODE LOSS: prep: $NODE_LOSS_PREP"
    bash -c "$NODE_LOSS_PREP" >> "$OUT/drills.log" 2>&1 || fail "NODE_LOSS_PREP (drills.log)"
  fi
  log "NODE LOSS: RWO harness up (flint-r3)"
  if ( cd "$HERE" && SC=flint-r3 MODE=RWO ./deploy-harness.sh up && ./baseline.sh capture ) >> "$OUT/drills.log" 2>&1; then
    drill 2.8 ./drills/phase2.sh 2.8
  else
    fail "NODE LOSS: RWO harness up (drills.log)"
  fi
  ( cd "$HERE" && SC=flint-r3 MODE=RWO ./deploy-harness.sh down ) >> "$OUT/drills.log" 2>&1
fi

if [ $fails = 0 ]; then
  log "RESTART-GATE PASS"
  mkdir -p "$HERE/gate-records"
  { echo "RESTART-GATE PASS flint-csi-driver-chart $VERSION $(date -u +%Y-%m-%dT%H:%M:%SZ)"
    echo "cluster: $(kubectl config current-context 2>/dev/null); nodes: $(kubectl get nodes --no-headers 2>/dev/null | awk '{print $1}' | tr '\n' ' ')"
    echo "images (node driver tgt):"; sed 's/^/  /' "$OUT/images.txt"
    [ -f "$OUT/upgrade-line" ] && echo "upgrade (drill U): $(cat "$OUT/upgrade-line")"
    [ -f "$OUT/upgrade-waived" ] && echo "WAIVER: the upgrade drill (stage 0) was skipped by GATE_UPGRADE=skip: $(cat "$OUT/upgrade-waived")"
    echo "results:"; grep -E 'SDL-KERNEL|Z done |kernel controllers' "$OUT/gate.log" | sed 's/^/  /'
    echo "placement: $(grep -m1 'RWO consumer node:' "$OUT/gate.log" | cut -d' ' -f2-)"
    echo "  (drill, consumer, legs node=state, pv) as each RWO drill started:"; sed 's/^/  /' "$OUT/placement.tsv" 2>/dev/null
    [ -f "$OUT/212L-waived" ] && echo "WAIVER: 212L was INCONCLUSIVE twice and waived by GATE_212L_INCONCLUSIVE_OK=1"
  } > "$HERE/gate-records/flint-csi-driver-chart-$VERSION.txt"
  echo "gate record: $HERE/gate-records/flint-csi-driver-chart-$VERSION.txt (commit it with the release)"
else
  log "RESTART-GATE FAIL ($fails failing checks)"
fi
