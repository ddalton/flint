#!/usr/bin/env bash
# kind-barrier-drill.sh — the raid1 membership barrier (series patch 0014;
# spdk-csi-driver/docs/incremental-replica-rebuild.md §12, "The record shape,
# as built") on a kind cluster that tests/system/kind-spdk.sh brought up
# (SUITES=barrier, or KEEP=1 and then this script with the KUBECONFIG it
# prints). spdk-tgt must carry 0014: SPDK_BASE set to an image built with it.
#
# Two drills on a two-replica block volume, with a writer that logs every
# 4 KiB O_DIRECT write and when it was acknowledged:
#
# record   The record before the ack. A ValidatingAdmissionPolicy freezes
#          the PV's sync record, and the remote leg's node drops NVMe-oF
#          (iptables, port 4420). The raid fails the leg, and no write is
#          acknowledged while the record cannot say so; the leg still reads
#          in sync. When the freeze lifts, the leg is marked stale and only
#          then do the writes complete. Every acknowledged write reads back.
# fenced   A consumer the volume has left. Kubelet stops on the writer's node
#          (a worker holding one leg), the node gets the out-of-service taint,
#          and the volume moves to the third node while the old writer runs
#          on. Staging there fences the old consumer off the remote leg, and
#          the old raid's held writes fail (WritesFailed) instead of being
#          acknowledged on its own leg alone. When the old node comes back,
#          its unstage goes through (it must not wait on writes already
#          failed). Then every write the old consumer acknowledged reads back
#          through a fresh stage on the new node, and the new node serves.
#          (kind's nodes share one kernel, and a node service that finds a
#          live controller for the volume in the shared /sys may use it, so
#          the readback waits until the old raid is gone: then no read can
#          come through the old consumer's path. A kind node's /sys is
#          read-only, so its kernel controllers go only at ctrl_loss_tmo.)
#
# CONTROL=1 runs the same drills against a driver with the barrier off
# (chart driver.membershipBarrier=disabled; kind-spdk.sh HELM_EXTRA). There
# the raid has no barrier and the drill goes on without it: "record" should
# see degraded writes acknowledged while the leg still reads in sync, and
# "fenced" acknowledged writes that the volume's next consumer never sees.
# A control succeeds when checks fail; one where every check passes would
# mean the drill cannot tell the barrier from its absence.
#
# The flint controller is pinned to the control plane first, so stopping a
# worker's kubelet never leaves a second controller running there.
#
# Env: CLUSTER (required: the kind cluster)  DRILLS ("record fenced")
#      HOLD_SECS (30: how long the frozen record holds the writes)
#      DRILL_IMAGE (python:3.12-alpine)  ART (artifacts dir; default mktemp)
#      CONTROL (0; 1 = the barrier is off, see above)
set -euo pipefail

CLUSTER="${CLUSTER:?set CLUSTER to the kind cluster}"
DRILLS="${DRILLS:-record fenced}"
HOLD_SECS="${HOLD_SECS:-30}"
CONTROL="${CONTROL:-0}"
IMG="${DRILL_IMAGE:-python:3.12-alpine}"
ART="${ART:-$(mktemp -d /tmp/flint-barrier-drill.XXXXXX)}"
NS=flint-barrier-drill
SC=flint-barrier-r2
REC=disk.chert.us/replica-sync-state
LOGDIR=/var/flint-drill   # hostPath on each kind node
CP="${CLUSTER}-control-plane"
mkdir -p "$ART"

step() { printf '\n▶ %s\n' "$*" >&2; }
info() { printf '  %s\n' "$*" >&2; }
fail() { printf '\n✗ %s\n' "$*" >&2; exit 1; }
failed=0
verdict() { # verdict <ok|bad> <text>
  if [ "$1" = ok ]; then printf '  ✓ %s\n' "$2" >&2; else printf '  ✗ %s\n' "$2" >&2; failed=$((failed + 1)); fi
  printf '%s %s\n' "$1" "$2" >> "$ART/verdicts.txt"
}
now() { python3 -c 'import time; print("%.6f" % time.time())'; }
secs_since() { python3 -c "import time; print('%.1f' % (time.time() - $1))"; }
# wait_for <secs> <what> <cmd...>: poll every second until cmd succeeds.
wait_for() {
  local secs=$1 what=$2; shift 2
  local end=$(( $(date +%s) + secs ))
  until "$@" >/dev/null 2>&1; do
    [ "$(date +%s)" -lt "$end" ] || { info "timed out after ${secs}s: $what"; return 1; }
    sleep 1
  done
}

# Whatever a drill changed outside its own objects is put back on any exit.
CUT_NODE="" STOPPED_NODE=""
restore() {
  thaw
  [ -z "$CUT_NODE" ] || uncut_leg "$CUT_NODE"
  if [ -n "$STOPPED_NODE" ]; then
    kubectl taint node "$STOPPED_NODE" node.kubernetes.io/out-of-service- >/dev/null 2>&1 || true
    docker exec "$STOPPED_NODE" systemctl start kubelet || true
  fi
}
trap restore EXIT

# SPDK on a node through crictl, so it works while that node's kubelet is
# stopped (the fenced drill).
rpc() {
  local n=$1; shift
  local c; c=$(docker exec "$n" crictl ps --name '^spdk-tgt$' -q | head -1)
  docker exec "$n" crictl exec "$c" python3 /usr/local/scripts/rpc.py -s /var/tmp/spdk.sock "$@"
}
raid_of() { rpc "$1" bdev_raid_get_bdevs all | jq -c --arg r "raid_$2" '.[] | select(.name == $r)'; }
barrier_of() { raid_of "$1" "$2" | jq -c '.membership_barrier // empty'; }
record_of() { kubectl get pv "$1" -o json | jq -r --arg k "$REC" '.metadata.annotations[$k] // "{}"'; }
leg_state() { record_of "$1" | jq -r --arg u "$2" '.replicas[]? | select(.lvol_uuid == $u) | .sync_state'; }
leg_reason() { record_of "$1" | jq -r --arg u "$2" '.replicas[]? | select(.lvol_uuid == $u) | .reason // ""'; }
events_of() {
  kubectl -n default get events --field-selector "involvedObject.kind=PersistentVolume,involvedObject.name=$1" \
    -o json | jq -r '.items[] | "\(.lastTimestamp // .eventTime) \(.type) \(.reason): \(.message)"'
}
has_event() { events_of "$1" | grep -q " $2: "; }
writer_log() { docker exec "$1" cat "$LOGDIR/$2.log" 2>/dev/null || true; }
acks() { writer_log "$1" "$2" | awk '$4 == "ok"' | wc -l; }

# Predicates for wait_for.
pvc_bound() { [ "$(kubectl -n "$NS" get pvc "$1" -o jsonpath='{.status.phase}')" = Bound ]; }
pod_running() { [ "$(kubectl -n "$NS" get pod "$1" -o jsonpath='{.status.phase}')" = Running ]; }
pod_gone() { ! kubectl -n "$NS" get pod "$1" >/dev/null 2>&1; }
acked_at_least() { [ "$(acks "$1" "$2")" -ge "$3" ]; }
writer_failed() { writer_log "$1" "$2" | grep -qv ' ok$'; }
loss_counted() {
  if [ "$CONTROL" = 1 ]; then
    [ "$(raid_of "$1" "$2" | jq -r '.num_base_bdevs_operational < .num_base_bdevs')" = true ]
  else
    [ "$(barrier_of "$1" "$2" | jq -r '.pending and (.lost | length > 0)')" = true ]
  fi
}
loss_confirmed() { [ "$(barrier_of "$1" "$2" | jq -r '(.pending | not) and .confirmed_seq == .seq')" = true ]; }
leg_is() { [ "$(leg_state "$1" "$2")" = "$3" ]; }
node_ready() { [ "$(kubectl get node "$1" -o jsonpath='{.status.conditions[?(@.type=="Ready")].status}')" = True ]; }
node_not_ready() { ! node_ready "$1"; }
detached_from() {
  ! kubectl get volumeattachments -o json |
    jq -e --arg pv "$1" --arg n "$2" '.items[] | select(.spec.source.persistentVolumeName == $pv and .spec.nodeName == $n)' >/dev/null
}
# The host's kernel controllers for a volume (kind: one kernel for every node).
kernel_ctrls() { grep -l -s -x ".*:volume:$1" /sys/class/nvme/nvme*/subsysnqn | wc -l; }
no_kernel_ctrl_of() { # <handle> <node>: none of that node's
  local c
  for c in $(grep -l -s -x ".*:volume:$1" /sys/class/nvme/nvme*/subsysnqn); do
    grep -q -x ".*:node:$2" "$(dirname "$c")/hostnqn" && return 1
  done
  return 0
}
volume_released() { # <node> <handle>: kubelet no longer reports the volume in use
  ! kubectl get node "$1" -o jsonpath='{.status.volumesInUse}' | grep -q "\^$2"
}
raid_gone() { local out; out=$(rpc "$1" bdev_raid_get_bdevs all) && ! jq -e --arg r "raid_$2" '.[] | select(.name == $r)' <<<"$out" >/dev/null; }

# The writer: sequential 4 KiB O_DIRECT|O_DSYNC writes, block N holding
# "seq=N", one log line per attempt (seq, issued, completed, ok or errno). A
# failed write is retried at the same seq, so the log shows whether acks ever
# resume. `verify FIRST LAST` reads the blocks back.
apply_drill_objects() {
  kubectl create namespace "$NS" --dry-run=client -o yaml | kubectl apply -f - >/dev/null
  kubectl apply -f - >/dev/null <<EOF
apiVersion: storage.k8s.io/v1
kind: StorageClass
metadata:
  name: $SC
provisioner: disk.csi.chert.us
reclaimPolicy: Delete
volumeBindingMode: Immediate
parameters:
  numReplicas: "2"
  thinProvision: "true"
  autoRebuild: "false"
  nfsEmptyDir: "false"
---
apiVersion: v1
kind: ConfigMap
metadata:
  name: barrier-writer
  namespace: $NS
data:
  w.py: |
    import errno, mmap, os, sys, time
    BS = 4096
    mode, dev = sys.argv[1], sys.argv[2]
    buf = mmap.mmap(-1, BS)
    if mode == "write":
        log_path, seq = sys.argv[3], int(sys.argv[4])
        count = int(sys.argv[5]) if len(sys.argv) > 5 else -1
        fd = os.open(dev, os.O_RDWR | os.O_DIRECT | os.O_DSYNC)
        nblk = os.lseek(fd, 0, os.SEEK_END) // BS
        log, done = open(log_path, "a", buffering=1), 0
        while seq < nblk and done != count and not os.path.exists(log_path + ".stop"):
            buf.seek(0)
            buf.write(("seq=%d\n" % seq).encode().ljust(BS, b"."))
            t0 = time.time()
            try:
                os.pwrite(fd, buf, seq * BS)
                res = "ok"
            except OSError as e:
                res = errno.errorcode.get(e.errno, str(e.errno))
            log.write("%d %.6f %.6f %s\n" % (seq, t0, time.time(), res))
            if res == "ok":
                seq, done = seq + 1, done + 1
            elif count >= 0:
                sys.exit(1)
            else:
                time.sleep(0.2)
            time.sleep(0.01)
    elif mode == "verify":
        first, last = int(sys.argv[3]), int(sys.argv[4])
        fd, bad = os.open(dev, os.O_RDONLY | os.O_DIRECT), 0
        for seq in range(first, last + 1):
            os.preadv(fd, [buf], seq * BS)
            got = bytes(buf[:24]).split(b"\n")[0]
            if got != b"seq=%d" % seq:
                bad += 1
                if bad <= 5:
                    print("block %d holds %r" % (seq, got))
        print("verified %d..%d bad=%d" % (first, last, bad))
EOF
}

make_pvc() {
  kubectl apply -f - >/dev/null <<EOF
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: $1
  namespace: $NS
spec:
  storageClassName: $SC
  accessModes: [ReadWriteOnce]
  volumeMode: Block
  resources:
    requests:
      storage: 1Gi
EOF
  wait_for 180 "pvc $1 bound" pvc_bound "$1" || fail "pvc $1 did not bind"
}
pv_of() { kubectl -n "$NS" get pvc "$1" -o jsonpath='{.spec.volumeName}'; }
handle_of() { kubectl get pv "$1" -o jsonpath='{.spec.csi.volumeHandle}'; }
# "<node> <lvol uuid>" per leg, in replica order.
legs_of() {
  kubectl get pv "$1" -o json |
    jq -r '.spec.csi.volumeAttributes["disk.chert.us/replicas"] | fromjson | .[] | "\(.node_name) \(.lvol_uuid)"'
}

# start_pod <name> <node> <pvc> <command...>
start_pod() {
  local name=$1 node=$2 pvc=$3; shift 3
  # (Not jq --args: jq takes a later "-c" as its own option.)
  local cmd; cmd=$(python3 -c 'import json, sys; print(json.dumps(sys.argv[1:]))' "$@")
  kubectl apply -f - >/dev/null <<EOF
apiVersion: v1
kind: Pod
metadata:
  name: $name
  namespace: $NS
  labels: {app: flint-barrier-drill}
spec:
  nodeName: $node
  restartPolicy: Never
  terminationGracePeriodSeconds: 5
  containers:
  - name: w
    image: $IMG
    imagePullPolicy: IfNotPresent
    command: $cmd
    volumeDevices: [{name: data, devicePath: /dev/xvda}]
    volumeMounts:
    - {name: drill, mountPath: /drill}
    - {name: log, mountPath: /log}
  volumes:
  - {name: data, persistentVolumeClaim: {claimName: $pvc}}
  - {name: drill, configMap: {name: barrier-writer}}
  - {name: log, hostPath: {path: $LOGDIR, type: DirectoryOrCreate}}
EOF
  wait_for 420 "pod $name running" pod_running "$name" ||
    { kubectl -n "$NS" describe pod "$name" > "$ART/$name.describe.txt" 2>&1 || true; fail "pod $name did not start (describe in $ART)"; }
}
start_writer() { # start_writer <name> <node> <pvc>: write until the stop file, then idle for verify
  # The log is a hostPath file, opened for append: a run before this one on
  # the same node left its lines there.
  docker exec "$2" rm -f "$LOGDIR/$1.log" "$LOGDIR/$1.log.stop"
  start_pod "$1" "$2" "$3" sh -c "python3 -u /drill/w.py write /dev/xvda /log/$1.log 0; sleep infinity"
  wait_for 90 "200 acked writes" acked_at_least "$2" "$1" 200 || fail "the writer $1 is not writing"
}

# The log oracle: writes issued after the cut (plus a second for writes the
# cut caught in flight) that completed before the record could be written.
analyse() { # analyse <log> <t_cut> <t_lift>
  python3 - "$1" "$2" "$3" <<'PY'
import sys
path, t_cut, t_lift = sys.argv[1], float(sys.argv[2]), float(sys.argv[3])
rows = [l.split() for l in open(path) if l.strip()]
rows = [(int(s), float(a), float(b), r) for s, a, b, r in rows]
ok = [r for r in rows if r[3] == "ok"]
errs = [r for r in rows if r[3] != "ok"]
after = [r for r in ok if r[1] > t_cut + 1.0]
early = [r for r in after if r[2] < t_lift]
before = [r for r in ok if r[2] <= t_cut]
resume = min((r[2] for r in after), default=None)
print("acked=%d" % len(ok))
print("errors=%d" % len(errs))
print("last_ok=%d" % (ok[-1][0] if ok else -1))
print("early=%d" % len(early))
print("resume=%s" % ("none" if resume is None else "%.3f" % (resume - t_lift)))
print("stall=%s" % ("none" if resume is None or not before else "%.3f" % (resume - before[-1][2])))
PY
}
field() { sed -n "s/^$1=//p" <<<"$2"; }

dump_state() { # dump_state <tag> <pv> <handle> <nodes...>
  local tag=$1 pv=$2 handle=$3; shift 3
  record_of "$pv" | jq . > "$ART/$tag.record.json" 2>/dev/null || true
  events_of "$pv" > "$ART/$tag.events.txt" 2>/dev/null || true
  for n in "$@"; do raid_of "$n" "$handle" > "$ART/$tag.raid.$n.json" 2>/dev/null || true; done
}
agent_logs() { # agent_logs <tag> <nodes...>: the flint-csi-driver container (node agent and node service)
  local tag=$1; shift
  for n in "$@"; do
    local c; c=$(docker exec "$n" crictl ps -a --name '^flint-csi-driver$' -q | head -1)
    [ -z "$c" ] || docker exec "$n" crictl logs "$c" > "$ART/$tag.agent.$n.log" 2>&1 || true
  done
}

freeze() {
  kubectl apply -f - >/dev/null <<EOF
apiVersion: admissionregistration.k8s.io/v1
kind: ValidatingAdmissionPolicy
metadata:
  name: flint-barrier-drill-freeze
spec:
  failurePolicy: Fail
  matchConstraints:
    resourceRules:
    - apiGroups: [""]
      apiVersions: [v1]
      operations: [UPDATE]
      resources: [persistentvolumes]
      resourceNames: [$1]
  validations:
  - expression: >-
      (has(object.metadata.annotations) && '$REC' in object.metadata.annotations
        ? object.metadata.annotations['$REC'] : '') ==
      (has(oldObject.metadata.annotations) && '$REC' in oldObject.metadata.annotations
        ? oldObject.metadata.annotations['$REC'] : '')
    message: flint barrier drill - the replica sync record is frozen
---
apiVersion: admissionregistration.k8s.io/v1
kind: ValidatingAdmissionPolicyBinding
metadata:
  name: flint-barrier-drill-freeze
spec:
  policyName: flint-barrier-drill-freeze
  validationActions: [Deny]
EOF
  # The policy takes effect once the API server has compiled it: probe with
  # a server-side dry run of a record change until it is refused.
  wait_for 60 "the freeze is enforced" record_frozen "$1" || fail "the sync-record freeze never took effect"
}
record_frozen() {
  local probe; probe=$(jq -cn --arg k "$REC" '{metadata: {annotations: {($k): "{\"drill\":\"probe\"}"}}}')
  ! kubectl patch pv "$1" --dry-run=server --type merge -p "$probe" >/dev/null 2>&1
}
thaw() {
  kubectl delete validatingadmissionpolicybinding flint-barrier-drill-freeze --ignore-not-found >/dev/null 2>&1 || true
  kubectl delete validatingadmissionpolicy flint-barrier-drill-freeze --ignore-not-found >/dev/null 2>&1 || true
}
# (Not cut/uncut: a function named cut shadows cut(1).)
cut_leg() { docker exec "$1" iptables -I INPUT -p tcp --dport 4420 -j DROP; CUT_NODE=$1; }
uncut_leg() { docker exec "$1" iptables -D INPUT -p tcp --dport 4420 -j DROP 2>/dev/null || true; CUT_NODE=""; }

delete_pod_pvc() { # delete_pod_pvc <pvc or ""> <pods...>
  local pvc=$1; shift
  for p in "$@"; do kubectl -n "$NS" delete pod "$p" --ignore-not-found --wait=true --timeout=180s >/dev/null || true; done
  [ -z "$pvc" ] || kubectl -n "$NS" delete pvc "$pvc" --ignore-not-found --wait=true --timeout=180s >/dev/null || true
}

# ── record: no write is acknowledged before its leg's loss is recorded ──
drill_record() {
  local pvc=barrier-record pod=writer-record
  step "record: a two-replica block volume, the writer on one leg's node"
  make_pvc "$pvc"
  local pv handle legs A uA B uB
  pv=$(pv_of "$pvc"); handle=$(handle_of "$pv"); legs=$(legs_of "$pv")
  read -r A uA <<<"$(sed -n 1p <<<"$legs")"
  read -r B uB <<<"$(sed -n 2p <<<"$legs")"
  info "pv $pv: legs $A ($uA) and $B ($uB); the writer on $A, the cut on $B"
  start_writer "$pod" "$A" "$pvc"

  local m; m=$(barrier_of "$A" "$handle")
  info "raid barrier at start: $m"
  if [ "$CONTROL" = 1 ]; then
    if [ -z "$m" ]; then verdict ok "record: control: the raid on $A has no barrier"
    else verdict bad "record: control: the raid on $A has a barrier ($m)"; return; fi
  elif [ -n "$m" ] && [ "$(jq -r .hold_ms <<<"$m")" = 0 ]; then
    verdict ok "record: the raid on $A was created with the barrier, hold_ms 0"
  else
    verdict bad "record: the raid on $A has no barrier ($m)"; dump_state record "$pv" "$handle" "$A"; return
  fi

  step "record: freeze the sync record, then cut $B's NVMe-oF"
  freeze "$pv"
  local t_cut; t_cut=$(now); cut_leg "$B"
  if ! wait_for 150 "the raid counts the loss" loss_counted "$A" "$handle"; then
    verdict bad "record: the raid never counted the loss of $B's leg"
    dump_state record "$pv" "$handle" "$A"; agent_logs record "$A" "$B"; thaw; uncut_leg "$B"; return
  fi
  local t_fail; t_fail=$(now)
  info "loss counted $(secs_since "$t_cut") s after the cut: $(raid_of "$A" "$handle" | jq -c '{num_base_bdevs_operational, membership_barrier}')"

  local end=$(( $(date +%s) + HOLD_SECS )) states=""
  while [ "$(date +%s)" -lt "$end" ]; do states="$states $(leg_state "$pv" "$uB")"; sleep 2; done
  dump_state record-held "$pv" "$handle" "$A"
  info "leg $uB while frozen:$states; writer acks so far $(acks "$A" "$pod")"
  if [ -z "$(tr ' ' '\n' <<<"$states" | sed '/^$/d' | grep -vx in_sync)" ]; then
    verdict ok "record: $B's leg read in_sync for the ${HOLD_SECS}s the record was frozen after the loss"
  else
    verdict bad "record: the leg's state changed while the record was frozen:$states"
  fi
  if has_event "$pv" WritesHeld; then verdict ok "record: WritesHeld event"; else verdict bad "record: no WritesHeld event"; fi

  step "record: thaw the record"
  local t_lift; t_lift=$(now); thaw
  wait_for 60 "the leg marked stale" leg_is "$pv" "$uB" stale || true
  wait_for 30 "the barrier confirmed" loss_confirmed "$A" "$handle" ||
    verdict bad "record: the barrier never confirmed: $(barrier_of "$A" "$handle")"
  sleep 5
  docker exec "$A" touch "$LOGDIR/$pod.log.stop"
  sleep 1
  writer_log "$A" "$pod" > "$ART/$pod.log"
  dump_state record-after "$pv" "$handle" "$A"
  agent_logs record "$A" "$B"

  local reason; reason=$(leg_reason "$pv" "$uB")
  info "leg $uB: $(leg_state "$pv" "$uB"), reason: $reason"
  # The controller's catch-up tick (every 60 s) can rewrite the reason before
  # it is read here, to "catch-up: head reverted to empty" when it starts the
  # leg's full build; `since` keeps the barrier's time. The barrier's
  # ReplicaStale event is not rewritten, so either one shows the barrier
  # marked the leg. With the barrier off (CONTROL=1) neither exists.
  if leg_is "$pv" "$uB" stale && { grep -q "membership barrier" <<<"$reason" ||
       events_of "$pv" | grep -F "ReplicaStale: Replica $uB " | grep -q "membership barrier"; }; then
    verdict ok "record: the leg was marked stale by the barrier step, after the thaw"
  else
    verdict bad "record: the leg's record after the thaw: $(leg_state "$pv" "$uB") ($reason)"
  fi
  if has_event "$pv" WritesReleased; then verdict ok "record: WritesReleased event"; else verdict bad "record: no WritesReleased event"; fi

  local a; a=$(analyse "$ART/$pod.log" "$t_cut" "$t_lift"); info "$(tr '\n' ' ' <<<"$a")"
  local early resume errors last
  early=$(field early "$a"); resume=$(field resume "$a"); errors=$(field errors "$a"); last=$(field last_ok "$a")
  if [ "$early" = 0 ]; then verdict ok "record: no write acknowledged between the cut and the thaw"
  else verdict bad "record: $early writes acknowledged before the record could be written"; fi
  if [ "$resume" != none ] && python3 -c "import sys; sys.exit(0 if float('$resume') >= 0 else 1)"; then
    verdict ok "record: the held writes completed ${resume}s after the thaw (stall $(field stall "$a")s)"
  else verdict bad "record: the writes did not resume after the thaw ($resume)"; fi
  if [ "$errors" = 0 ]; then verdict ok "record: no write failed"; else verdict bad "record: $errors writes failed"; fi
  local v; v=$(kubectl -n "$NS" exec "$pod" -- python3 /drill/w.py verify /dev/xvda 0 "$last" 2>&1 | tail -1)
  info "$v"
  if grep -q "bad=0$" <<<"$v"; then verdict ok "record: all $((last + 1)) acknowledged writes read back"
  else verdict bad "record: readback: $v"; fi

  uncut_leg "$B"
  delete_pod_pvc "$pvc" "$pod"
}

# ── fenced: a consumer the volume has left acknowledges nothing ──
drill_fenced() {
  local pvc=barrier-fenced old=writer-zombie new=writer-successor vfy=reader-successor
  step "fenced: a two-replica block volume, the writer on a worker holding a leg"
  make_pvc "$pvc"
  local pv handle legs A uA B uB C
  pv=$(pv_of "$pvc"); handle=$(handle_of "$pv"); legs=$(legs_of "$pv")
  # The zombie must be a worker: the control plane's kubelet runs the API server.
  if [ "$(sed -n 1p <<<"$legs" | cut -d' ' -f1)" = "$CP" ]; then
    legs=$(printf '%s\n%s\n' "$(sed -n 2p <<<"$legs")" "$(sed -n 1p <<<"$legs")")
  fi
  read -r A uA <<<"$(sed -n 1p <<<"$legs")"
  read -r B uB <<<"$(sed -n 2p <<<"$legs")"
  C=$(kind get nodes --name "$CLUSTER" | grep -vx "$A" | grep -vx "$B" | head -1)
  info "pv $pv: legs $A ($uA) and $B ($uB); the old writer on $A, the new one on $C"
  start_writer "$old" "$A" "$pvc"
  if [ "$CONTROL" = 1 ]; then
    if [ -z "$(barrier_of "$A" "$handle")" ]; then verdict ok "fenced: control: the raid on $A has no barrier"
    else verdict bad "fenced: control: the raid on $A has a barrier"; return; fi
  elif [ -n "$(barrier_of "$A" "$handle")" ]; then verdict ok "fenced: the raid on $A was created with the barrier"
  else verdict bad "fenced: the raid on $A has no barrier"; return; fi

  step "fenced: stop kubelet on $A, taint it out of service"
  STOPPED_NODE=$A
  docker exec "$A" systemctl stop kubelet
  wait_for 180 "$A NotReady" node_not_ready "$A" || fail "$A never went NotReady"
  kubectl taint node "$A" node.kubernetes.io/out-of-service=nodeshutdown:NoExecute --overwrite >/dev/null
  wait_for 180 "the old pod deleted" pod_gone "$old" || fail "the old pod was never deleted"
  wait_for 300 "the attachment to $A gone" detached_from "$pv" "$A" || fail "the volume never detached from $A"
  info "the old writer runs on: $(acks "$A" "$old") acked so far"

  step "fenced: the volume moves to $C"
  local t_move; t_move=$(now)
  start_pod "$new" "$C" "$pvc" sleep infinity
  info "staged on $C $(secs_since "$t_move") s after the move"
  wait_for 150 "the old writer's writes fail" writer_failed "$A" "$old" ||
    verdict bad "fenced: the old writer never saw a failed write"
  sleep 10
  writer_log "$A" "$old" > "$ART/$old.log"
  dump_state fenced "$pv" "$handle" "$A"
  agent_logs fenced "$A" "$B" "$C"

  local first_err last_ok ok_after
  first_err=$(awk '$4 != "ok" {print NR; exit}' "$ART/$old.log")
  last_ok=$(awk '$4 == "ok" {s = $1} END {print s + 0}' "$ART/$old.log")
  ok_after=$(awk -v e="${first_err:-0}" 'e && NR > e && $4 == "ok"' "$ART/$old.log" | wc -l)
  info "old writer: $(acks "$A" "$old") acked, last seq $last_ok; first failure: $( [ -n "$first_err" ] && sed -n "${first_err}p" "$ART/$old.log")"
  if [ -n "$first_err" ] && [ "$ok_after" = 0 ]; then
    verdict ok "fenced: the old writer's writes failed after the move, and none was acknowledged after"
  elif [ -z "$first_err" ]; then verdict bad "fenced: the old writer's writes never failed ($(acks "$A" "$old") acknowledged in all)"
  else verdict bad "fenced: the old writer acknowledged $ok_after writes after its first failure"; fi
  if has_event "$pv" WritesFailed; then verdict ok "fenced: WritesFailed event"; else verdict bad "fenced: no WritesFailed event"; fi
  info "leg $uA on $A: $(leg_state "$pv" "$uA") ($(leg_reason "$pv" "$uA"))"
  if leg_is "$pv" "$uA" stale; then verdict ok "fenced: the old node's leg is recorded stale"
  else verdict bad "fenced: the old node's leg reads $(leg_state "$pv" "$uA")"; fi

  # The old node comes back: kubelet kills the old writer and unstages the
  # volume, which must not wait on writes that were already failed.
  step "fenced: restore $A, and its unstage"
  kubectl taint node "$A" node.kubernetes.io/out-of-service- >/dev/null 2>&1 || true
  docker exec "$A" systemctl start kubelet
  STOPPED_NODE=""
  wait_for 180 "$A Ready" node_ready "$A" || info "$A did not come back Ready"
  if wait_for 300 "the old raid gone from $A" raid_gone "$A" "$handle" &&
     wait_for 120 "$A's kubelet done with the volume" volume_released "$A" "$handle"; then
    verdict ok "fenced: $A unstaged the volume: its raid is gone and kubelet holds the volume no more"
  else
    verdict bad "fenced: $A did not unstage the volume (raid: $(raid_of "$A" "$handle" | jq -c '{state, membership_barrier}'))"
  fi
  # A kind node mounts /sys read-only, so no node service there can delete a
  # kernel controller; the kernel drops it after ctrl_loss_tmo.
  if docker exec "$A" grep -q ' /sys sysfs ro' /proc/mounts; then
    info "kind's /sys is read-only: the old consumer's kernel controllers ($(kernel_ctrls "$handle")) go at ctrl_loss_tmo"
  elif wait_for 60 "the old consumer's kernel controller gone" no_kernel_ctrl_of "$handle" "$A"; then
    verdict ok "fenced: $A's kernel controller for the volume is gone"
  else verdict bad "fenced: $A's kernel controller for the volume is still there"; fi
  dump_state fenced-restored "$pv" "$handle" "$A" "$C"
  agent_logs fenced-restored "$A"

  # Read back through a pod staged after the old consumer is gone. kind's
  # nodes share one kernel, and a node service that finds a live kernel
  # controller for the volume's NQN in the shared /sys uses it: the pod that
  # moved the volume read through the old raid's own leg, which proves
  # nothing. Separate hosts have no such sharing.
  step "fenced: read back on $C through a fresh stage"
  delete_pod_pvc "" "$new"
  start_pod "$vfy" "$C" "$pvc" sleep infinity
  local v; v=$(kubectl -n "$NS" exec "$vfy" -- python3 /drill/w.py verify /dev/xvda 0 "$last_ok" 2>&1 | tail -1)
  info "on $C: $v"
  if grep -q "bad=0$" <<<"$v"; then verdict ok "fenced: all $((last_ok + 1)) writes the old consumer acknowledged read back on $C"
  else verdict bad "fenced: readback on $C: $v"; fi
  v=$(kubectl -n "$NS" exec "$vfy" -- sh -c \
    "python3 /drill/w.py write /dev/xvda /tmp/n.log 200000 100 && python3 /drill/w.py verify /dev/xvda 200000 200099" 2>&1 | tail -1)
  if grep -q "bad=0$" <<<"$v"; then verdict ok "fenced: the new consumer on $C writes and reads back"
  else verdict bad "fenced: the new consumer on $C: $v"; fi
  delete_pod_pvc "$pvc" "$vfy"
}

step "drill setup (artifacts in $ART)"
# kind load imports every platform of a multi-arch image, and a docker store
# that pulled only this host's fails it; the nodes then pull the image.
docker image inspect "$IMG" >/dev/null 2>&1 || docker pull -q "$IMG" >/dev/null
kind load docker-image --name "$CLUSTER" "$IMG" >/dev/null 2>&1 || info "kind load failed: the nodes pull $IMG"
ctrl=$(kubectl -n flint-system get deploy -o json |
  jq -r '.items[] | select(.spec.selector.matchLabels.app == "flint-csi-controller") | "deployment/\(.metadata.name)"' | head -1)
[ -n "$ctrl" ] || fail "no flint-csi-controller deployment"
kubectl -n flint-system patch "$ctrl" --type merge -p "$(jq -cn --arg n "$CP" '{spec: {template: {spec: {
  nodeSelector: {"kubernetes.io/hostname": $n},
  tolerations: [{key: "node-role.kubernetes.io/control-plane", operator: "Exists", effect: "NoSchedule"}]}}}}')" >/dev/null
kubectl -n flint-system rollout status "$ctrl" --timeout=300s >/dev/null || fail "the controller did not move to $CP"
apply_drill_objects
for d in $DRILLS; do
  case "$d" in
    record) drill_record ;;
    fenced) drill_fenced ;;
    *) fail "unknown drill $d" ;;
  esac
done
if [ "$CONTROL" = 1 ]; then
  # A control passes when the checks that matter caught the missing barrier:
  # writes acknowledged before the record could be written (record), and
  # acknowledged writes the next consumer lacks (fenced).
  want=0 caught=0
  for d in $DRILLS; do
    want=$((want + 1))
    case "$d" in
      record) grep -qE '^bad record: [0-9]+ writes acknowledged before the record could be written' "$ART/verdicts.txt" ;;
      fenced) grep -qE '^bad fenced: readback on .* bad=[1-9]' "$ART/verdicts.txt" ;;
    esac && caught=$((caught + 1))
  done
  printf '\n%s\n' "$( [ "$caught" = "$want" ] && echo "BARRIER CONTROL PASS: the drill caught the missing barrier in $caught of $want drills ($failed checks failed)" ||
    echo "BARRIER CONTROL FAIL: caught in $caught of $want drills ($failed checks failed)")" | tee -a "$ART/verdicts.txt" >&2
  [ "$caught" = "$want" ]
else
  printf '\n%s\n' "$( [ "$failed" = 0 ] && echo "BARRIER DRILL PASS" || echo "BARRIER DRILL FAIL ($failed)")" | tee -a "$ART/verdicts.txt" >&2
  [ "$failed" = 0 ]
fi
