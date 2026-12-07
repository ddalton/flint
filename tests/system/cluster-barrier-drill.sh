#!/usr/bin/env bash
# cluster-barrier-drill.sh — the raid1 membership barrier (series patch 0014;
# spdk-csi-driver/docs/incremental-replica-rebuild.md §12) on a real
# multi-node cluster: separate hosts, separate kernels, and NVMe-oF over the
# network between them. kind-barrier-drill.sh's two drills (record, fenced),
# at two or three replicas, plus edge cases kind cannot reach. Written for an
# EC2 cluster (trove); runs from a workstation with kubectl and the AWS CLI.
# bash 3.2 is enough.
#
# Drills (DRILLS, in order):
#   record        kind's record drill: freeze the PV's sync record, cut one
#                 remote leg's NVMe-oF; no write is acknowledged until the loss
#                 is recorded, the leg reads in_sync while frozen, stale after.
#   record2       the same with TWO remote legs cut at once (REPLICAS=3): two
#                 failures, writes acknowledged on the writer's own leg alone.
#   fenced        kind's fenced drill: kubelet stops on the writer's node, the
#                 volume moves while the old writer runs on; the old consumer
#                 acknowledges nothing after the move and the new node holds
#                 every write it did acknowledge.
#   rejoin        record, but the cut leg's network comes back while the loss
#                 is still unconfirmed (the record frozen): the writes must stay
#                 held and the leg must not be re-admitted in sync.
#   agentrestart  record, but the node agent (the flint-csi-driver container's
#                 process) is SIGKILLed while the writes are held: the new agent
#                 must find the held raid and record and confirm the loss.
#   unstage       a filesystem volume: buffered writes go out after the cut, so
#                 writeback is held; the pod is deleted. NodeUnstage must not
#                 tear the raid down while the loss is unrecorded, must finish
#                 after the thaw, and a fresh stage elsewhere reads the fsynced
#                 files and the flushed file back. Its first run (2026-12-07)
#                 found that restage serving the stale leg beside the in-sync
#                 one (the forced-stale fill, since fixed): fsck emptied /data.
#   resize        a filesystem volume grows 1Gi -> 2Gi online with the barrier
#                 on (the fs grows, the data stays). Then a grow while writes
#                 are held, recorded as a timeline (the PR's known liveness gap:
#                 raid1_resize counts the held lost base); not a pass/fail.
#
# What differs from kind, and why:
# * A node is reached through a privileged pod in the host's namespaces
#   (DaemonSet flint-drill-nodeshell, nsenter -t 1), not `docker exec`.
# * The fenced drill stops kubelet on the writer's node, and `kubectl exec`
#   goes through kubelet: that node is reached through AWS SSM until kubelet
#   is back (instance found by the node's InternalIP). SSM returns at most
#   24 KB of output, so the writer's log is summarised on the node while
#   kubelet is stopped, and fetched whole after.
# * SPDK is reached through its socket in the csi-node pod's emptyDir with
#   the host's python3 (AL2023 has no crictl, and kubelet may be stopped).
# * Timestamps: the writer logs its node's clock, the cut is stamped on the
#   cut node's clock (both EC2, chrony), and the thaw on this workstation's
#   clock shifted by the measured offset to the writer's node.
#
# Env: DRILLS ("record fenced")  REPLICAS (2)  HOLD_SECS (30)
#      CONTROL (0; 1 = the barrier is off, chart driver.membershipBarrier=
#      disabled: passes when record/record2/fenced catch the missing barrier)
#      DRILL_IMAGE (python:3.12-alpine)  NODESHELL_IMAGE (alpine:3.20)
#      ART (artifacts dir; default mktemp)  AWS_REGION (us-west-1)
#      AWS_PROFILE (for SSM and ec2:DescribeInstances)
set -euo pipefail

DRILLS="${DRILLS:-record fenced}"
REPLICAS="${REPLICAS:-2}"
HOLD_SECS="${HOLD_SECS:-30}"
CONTROL="${CONTROL:-0}"
IMG="${DRILL_IMAGE:-python:3.12-alpine}"
NSH_IMG="${NODESHELL_IMAGE:-alpine:3.20}"
ART="${ART:-$(mktemp -d /tmp/flint-barrier-drill.XXXXXX)}"
REGION="${AWS_REGION:-us-west-1}"
NS=flint-barrier-drill
SC=flint-barrier-r$REPLICAS
REC=disk.chert.us/replica-sync-state
LOGDIR=/var/flint-drill   # hostPath on each node
NSH=flint-drill-nodeshell
mkdir -p "$ART"

step() { printf '\n▶ %s  [%s]\n' "$*" "$(date -u +%H:%M:%SZ)" >&2; }
info() { printf '  %s\n' "$*" >&2; }
fail() { printf '\n✗ %s\n' "$*" >&2; exit 1; }
failed=0
verdict() { # verdict <ok|bad> <text>
  if [ "$1" = ok ]; then printf '  ✓ %s\n' "$2" >&2; else printf '  ✗ %s\n' "$2" >&2; failed=$((failed + 1)); fi
  printf '%s %s\n' "$1" "$2" >> "$ART/verdicts.txt"
}
note() { printf '  • %s\n' "$*" >&2; printf 'note %s\n' "$*" >> "$ART/verdicts.txt"; }
now() { python3 -c 'import time; print("%.6f" % time.time())'; }
secs_since() { python3 -c "import time; print('%.1f' % (time.time() - $1))"; }
fadd() { python3 -c "print('%.6f' % ($1 + $2))"; }
wait_for() { # wait_for <secs> <what> <cmd...>
  local secs=$1 what=$2; shift 2
  local end=$(( $(date +%s) + secs ))
  until "$@" >/dev/null 2>&1; do
    [ "$(date +%s)" -lt "$end" ] || { info "timed out after ${secs}s: $what"; return 1; }
    sleep 1
  done
}

CP=$(kubectl get nodes -l node-role.kubernetes.io/control-plane -o jsonpath='{.items[0].metadata.name}')
[ -n "$CP" ] || fail "no control-plane node"

# ── node access ──
STOPPED_NODE=""
nsh_pod() {
  local f="$ART/.nsh.$1"
  [ -s "$f" ] || kubectl -n "$NS" get pod -l app=$NSH --field-selector "spec.nodeName=$1" \
    -o jsonpath='{.items[0].metadata.name}' > "$f"
  cat "$f"
}
iid_of() {
  local f="$ART/.iid.$1" ip
  if [ ! -s "$f" ]; then
    ip=$(kubectl get node "$1" -o jsonpath='{.status.addresses[?(@.type=="InternalIP")].address}')
    aws ec2 describe-instances --region "$REGION" --filters "Name=private-ip-address,Values=$ip" \
      "Name=instance-state-name,Values=running" --query 'Reservations[0].Instances[0].InstanceId' --output text > "$f"
  fi
  cat "$f"
}
ssm() { # ssm <node> <argv...>: argv as root on the node through SSM; stdout, at most 24 KB
  local n=$1; shift
  local iid cmd cid out st i
  iid=$(iid_of "$n")
  cmd=$(printf '%q ' "$@")
  cid=$(aws ssm send-command --region "$REGION" --instance-ids "$iid" --document-name AWS-RunShellScript \
    --parameters "$(jq -cn --arg c "$cmd" '{commands: [$c]}')" --query Command.CommandId --output text) || return 1
  for i in $(seq 1 120); do
    sleep 1
    out=$(aws ssm get-command-invocation --region "$REGION" --command-id "$cid" --instance-id "$iid" --output json 2>/dev/null) || continue
    st=$(jq -r .Status <<<"$out")
    case "$st" in Pending|InProgress|Delayed) continue ;; esac
    jq -r .StandardOutputContent <<<"$out"
    [ "$st" = Success ]; return
  done
  return 1
}
nx() { # nx <node> <argv...>: argv in the host's namespaces (host binaries)
  local n=$1; shift
  if [ -n "$STOPPED_NODE" ] && [ "$n" = "$STOPPED_NODE" ]; then ssm "$n" "$@"; return; fi
  kubectl -n "$NS" exec "$(nsh_pod "$n")" -- nsenter -t 1 -m -u -i -n -p -- "$@"
}
nnet() { # nnet <node> <argv...>: the nodeshell's own binaries in the host's network namespace
  local n=$1; shift
  kubectl -n "$NS" exec "$(nsh_pod "$n")" -- nsenter -t 1 -n -- "$@"
}

CUT_NODES=""
CUT_OUT="" # "<node> <ip,ip,...>": an OUTPUT cut on a writer's node (cut_from)
restore() {
  thaw
  local n
  for n in $CUT_NODES; do uncut_leg "$n"; done
  [ -z "$CUT_OUT" ] || uncut_out
  if [ -n "$STOPPED_NODE" ]; then
    kubectl taint node "$STOPPED_NODE" node.kubernetes.io/out-of-service- >/dev/null 2>&1 || true
    ssm "$STOPPED_NODE" systemctl start kubelet >/dev/null || true
  fi
}
trap restore EXIT

# SPDK's JSON-RPC on a node, straight to the socket in the csi-node pod's
# emptyDir with the host's python3: no crictl on AL2023, and no kubelet
# needed (the fenced drill stops it). rpc <node> <method> [json params]
PYRPC='
import glob, json, os, socket, sys
req = {"jsonrpc": "2.0", "method": sys.argv[1], "id": 1}
if len(sys.argv) > 2:
    req["params"] = json.loads(sys.argv[2])
for path in glob.glob("/var/lib/kubelet/pods/*/volumes/kubernetes.io~empty-dir/spdk-socket/spdk.sock"):
    s = socket.socket(socket.AF_UNIX)
    s.settimeout(30)
    try:
        os.chdir(os.path.dirname(path))  # the full path is over the AF_UNIX limit of 108 bytes
        s.connect("spdk.sock")
    except OSError:
        continue
    s.sendall(json.dumps(req).encode())
    buf = b""
    while True:
        chunk = s.recv(1 << 16)
        if not chunk:
            break
        buf += chunk
        try:
            r = json.loads(buf)
            break
        except ValueError:
            continue
    if "error" in r:
        sys.stderr.write(json.dumps(r["error"]) + "\n")
        sys.exit(1)
    print(json.dumps(r["result"]))
    sys.exit(0)
sys.stderr.write("no live spdk.sock\n")
sys.exit(2)
'
rpc() { local n=$1; shift; nx "$n" python3 -c "$PYRPC" "$@"; }
raid_of() { rpc "$1" bdev_raid_get_bdevs '{"category":"all"}' | jq -c --arg r "raid_$2" '.[] | select(.name == $r)'; }
barrier_of() { raid_of "$1" "$2" | jq -c '.membership_barrier // empty'; }
raid_bytes() { rpc "$1" bdev_get_bdevs "{\"name\":\"raid_$2\"}" | jq -r '.[0] | .num_blocks * .block_size'; }
record_of() { kubectl get pv "$1" -o json | jq -r --arg k "$REC" '.metadata.annotations[$k] // "{}"'; }
leg_state() { record_of "$1" | jq -r --arg u "$2" '.replicas[]? | select(.lvol_uuid == $u) | .sync_state'; }
leg_reason() { record_of "$1" | jq -r --arg u "$2" '.replicas[]? | select(.lvol_uuid == $u) | .reason // ""'; }
events_of() {
  kubectl -n default get events --field-selector "involvedObject.kind=PersistentVolume,involvedObject.name=$1" \
    -o json | jq -r '.items[] | "\(.lastTimestamp // .eventTime) \(.type) \(.reason): \(.message)"'
}
has_event() { events_of "$1" | grep -q " $2: "; }
writer_log() { nx "$1" cat "$LOGDIR/$2.log" 2>/dev/null || true; }
acks() { nx "$1" awk '$4 == "ok" {n++} END {print n + 0}' "$LOGDIR/$2.log" 2>/dev/null || echo 0; }
# first-failure-line-number last-ok-seq acks-after-first-failure acks, then the first failure's line
log_summary() {
  awk '{n++} $4 != "ok" && !fe {fe = n; fl = $0} $4 == "ok" {s = $1; ok++; if (fe) after++}
       END {printf "%d %d %d %d\n%s\n", fe, s, after, ok, fl}' "$@"
}

# Predicates for wait_for.
pvc_bound() { [ "$(kubectl -n "$NS" get pvc "$1" -o jsonpath='{.status.phase}')" = Bound ]; }
pod_running() { [ "$(kubectl -n "$NS" get pod "$1" -o jsonpath='{.status.phase}')" = Running ]; }
pod_gone() { ! kubectl -n "$NS" get pod "$1" >/dev/null 2>&1; }
acked_at_least() { [ "$(acks "$1" "$2")" -ge "$3" ]; }
writer_failed() { nx "$1" awk '$4 != "ok" {f = 1} END {exit !f}' "$LOGDIR/$2.log"; }
loss_counted() { # <node> <handle> [k]: the raid counted at least k losses
  local k=${3:-1}
  if [ "$CONTROL" = 1 ]; then
    [ "$(raid_of "$1" "$2" | jq -r --argjson k "$k" '.num_base_bdevs_operational <= .num_base_bdevs - $k')" = true ]
  else
    [ "$(barrier_of "$1" "$2" | jq -r --argjson k "$k" '.pending and (.lost | length >= $k)')" = true ]
  fi
}
loss_confirmed() { [ "$(barrier_of "$1" "$2" | jq -r '(.pending | not) and .confirmed_seq == .seq')" = true ]; }
leg_is() { [ "$(leg_state "$1" "$2")" = "$3" ]; }
node_ready() { [ "$(kubectl get node "$1" -o jsonpath='{.status.conditions[?(@.type=="Ready")].status}')" = True ]; }
node_not_ready() { ! node_ready "$1"; }
attached_to() {
  kubectl get volumeattachments -o json |
    jq -e --arg pv "$1" --arg n "$2" '.items[] | select(.spec.source.persistentVolumeName == $pv and .spec.nodeName == $n)' >/dev/null
}
detached_from() { ! attached_to "$1" "$2"; }
no_kernel_ctrl_of() { # <handle> <node>: none of that node's kernel controllers is for the volume
  nx "$2" sh -c "for c in \$(grep -l -s -x '.*:volume:$1' /sys/class/nvme/nvme*/subsysnqn); do grep -q -x '.*:node:$2' \"\$(dirname \"\$c\")/hostnqn\" && exit 1; done; exit 0"
}
kernel_ctrls_of() { nx "$2" sh -c "grep -l -s -x '.*:volume:$1' /sys/class/nvme/nvme*/subsysnqn | wc -l"; }
volume_released() { ! kubectl get node "$1" -o jsonpath='{.status.volumesInUse}' | grep -q "\^$2"; }
raid_gone() { local out; out=$(rpc "$1" bdev_raid_get_bdevs '{"category":"all"}') && ! jq -e --arg r "raid_$2" '.[] | select(.name == $r)' <<<"$out" >/dev/null; }
clock_offset() { # seconds to add to this workstation's clock to get <node>'s; and the uncertainty
  local t0 tn t1
  t0=$(now); tn=$(nx "$1" date +%s.%N); t1=$(now)
  python3 -c "print('%.6f %.3f' % ($tn - ($t0 + $t1) / 2, ($t1 - $t0) / 2))"
}

apply_drill_objects() {
  kubectl create namespace "$NS" --dry-run=client -o yaml | kubectl apply -f - >/dev/null
  kubectl apply -f - >/dev/null <<EOF
apiVersion: apps/v1
kind: DaemonSet
metadata:
  name: $NSH
  namespace: $NS
spec:
  selector: {matchLabels: {app: $NSH}}
  template:
    metadata: {labels: {app: $NSH}}
    spec:
      hostPID: true
      hostNetwork: true
      terminationGracePeriodSeconds: 1
      tolerations: [{operator: Exists}]
      containers:
      - name: sh
        image: $NSH_IMG
        command: [sh, -c, "apk add --no-cache iptables >/dev/null 2>&1; touch /ready; exec sleep infinity"]
        securityContext: {privileged: true}
        readinessProbe: {exec: {command: [test, -f, /ready]}, periodSeconds: 2}
---
apiVersion: storage.k8s.io/v1
kind: StorageClass
metadata:
  name: $SC
provisioner: disk.csi.chert.us
reclaimPolicy: Delete
volumeBindingMode: Immediate
allowVolumeExpansion: true
parameters:
  numReplicas: "$REPLICAS"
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
  fs.py: |
    # files <dir> <n>: n fsynced 4 KiB files; verify <dir> <n>;
    # fill <path> <MiB>: buffered, no fsync, prints the sha256; sha <path>
    import hashlib, os, sys
    mode = sys.argv[1]
    def blk(i):
        return ("file=%d\n" % i).encode().ljust(4096, b"#")
    if mode == "files":
        d, n = sys.argv[2], int(sys.argv[3])
        for i in range(n):
            fd = os.open("%s/f.%d" % (d, i), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
            os.write(fd, blk(i)); os.fsync(fd); os.close(fd)
        dfd = os.open(d, os.O_RDONLY); os.fsync(dfd); os.close(dfd)
        print("wrote %d" % n)
    elif mode == "verify":
        d, n, bad = sys.argv[2], int(sys.argv[3]), 0
        for i in range(n):
            try:
                ok = open("%s/f.%d" % (d, i), "rb").read() == blk(i)
            except OSError:
                ok = False
            bad += not ok
        print("verified %d files bad=%d" % (n, bad))
    elif mode == "fill":
        p, mib, h = sys.argv[2], int(sys.argv[3]), hashlib.sha256()
        with open(p, "wb") as f:
            for i in range(mib * 256):
                b = ("blk=%d\n" % i).encode().ljust(4096, b"*")
                f.write(b); h.update(b)
        print(h.hexdigest())
    elif mode == "sha":
        h = hashlib.sha256()
        with open(sys.argv[2], "rb") as f:
            for c in iter(lambda: f.read(1 << 20), b""):
                h.update(c)
        print(h.hexdigest())
EOF
  kubectl -n "$NS" rollout status ds/$NSH --timeout=300s >/dev/null || fail "the nodeshell DaemonSet did not come up"
  rm -f "$ART"/.nsh.*
}

make_pvc() { # make_pvc <name> [Block|Filesystem] [size]
  kubectl apply -f - >/dev/null <<EOF
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: $1
  namespace: $NS
spec:
  storageClassName: $SC
  accessModes: [ReadWriteOnce]
  volumeMode: ${2:-Block}
  resources:
    requests:
      storage: ${3:-1Gi}
EOF
  wait_for 180 "pvc $1 bound" pvc_bound "$1" || fail "pvc $1 did not bind"
}
pv_of() { kubectl -n "$NS" get pvc "$1" -o jsonpath='{.spec.volumeName}'; }
handle_of() { kubectl get pv "$1" -o jsonpath='{.spec.csi.volumeHandle}'; }
legs_of() { # "<node> <lvol uuid>" per leg, in replica order
  kubectl get pv "$1" -o json |
    jq -r '.spec.csi.volumeAttributes["disk.chert.us/replicas"] | fromjson | .[] | "\(.node_name) \(.lvol_uuid)"'
}
storage_nodes() {
  kubectl -n flint-system get pods -l app=flint-csi-node -o jsonpath='{range .items[*]}{.spec.nodeName}{"\n"}{end}' | sort
}

start_pod() { # start_pod <name> <node> <pvc> <Block|Filesystem> <command...>
  local name=$1 node=$2 pvc=$3 mode=$4; shift 4
  local cmd; cmd=$(python3 -c 'import json, sys; print(json.dumps(sys.argv[1:]))' "$@")
  local dev="volumeDevices: [{name: data, devicePath: /dev/xvda}]" mnt=""
  if [ "$mode" = Filesystem ]; then dev=""; mnt="- {name: data, mountPath: /data}"; fi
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
    $dev
    volumeMounts:
    - {name: drill, mountPath: /drill}
    - {name: log, mountPath: /log}
    $mnt
  volumes:
  - {name: data, persistentVolumeClaim: {claimName: $pvc}}
  - {name: drill, configMap: {name: barrier-writer}}
  - {name: log, hostPath: {path: $LOGDIR, type: DirectoryOrCreate}}
EOF
  wait_for 420 "pod $name running" pod_running "$name" ||
    { kubectl -n "$NS" describe pod "$name" > "$ART/$name.describe.txt" 2>&1 || true; fail "pod $name did not start (describe in $ART)"; }
}
start_writer() { # start_writer <name> <node> <pvc>
  nx "$2" rm -f "$LOGDIR/$1.log" "$LOGDIR/$1.log.stop"
  start_pod "$1" "$2" "$3" Block sh -c "python3 -u /drill/w.py write /dev/xvda /log/$1.log 0; sleep infinity"
  wait_for 90 "200 acked writes" acked_at_least "$2" "$1" 200 || fail "the writer $1 is not writing"
}

analyse() { # analyse <log> <t_cut> <t_lift>   (times on the writer's node clock)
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
csi_pod_on() {
  kubectl -n flint-system get pods -l app=flint-csi-node --field-selector "spec.nodeName=$1" \
    -o jsonpath='{.items[0].metadata.name}' 2>/dev/null
}
# agent_logs <tag> <nodes...>: every container of the node's flint-csi-node pod.
# A stopped node's logs are written on the node and fetched by fetch_parked.
PARKED=""
agent_logs() {
  local tag=$1; shift
  for n in "$@"; do
    if [ -n "$STOPPED_NODE" ] && [ "$n" = "$STOPPED_NODE" ]; then
      nx "$n" sh -c "mkdir -p $LOGDIR/park; for d in /var/log/pods/flint-system_flint-csi-node-*/*/; do
          cat \$d*.log > $LOGDIR/park/$tag.agent.$n.\$(basename \$(dirname \$d)).\$(basename \$d).log 2>&1; done" >/dev/null || true
      PARKED="$PARKED $n:$tag"
    else
      local p; p=$(csi_pod_on "$n")
      [ -z "$p" ] || kubectl -n flint-system logs "$p" --all-containers --prefix --timestamps > "$ART/$tag.agent.$n.log" 2>&1 || true
    fi
  done
}
fetch_parked() {
  local e n tag f
  for e in $PARKED; do
    n=${e%%:*}; tag=${e#*:}
    for f in $(nx "$n" sh -c "ls $LOGDIR/park/ | grep '^$tag\\.agent\\.'" 2>/dev/null); do
      nx "$n" cat "$LOGDIR/park/$f" > "$ART/$f" 2>/dev/null || true
    done
  done
  PARKED=""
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
# cut_leg <node>: drop NVMe-oF (tcp/4420) into <node>; prints the cut's time on
# that node's clock. Runs in $( ): the caller adds the node to CUT_NODES first.
cut_leg() {
  nnet "$1" iptables -I INPUT -p tcp --dport 4420 -j DROP >/dev/null || { echo "iptables failed on $1" >&2; return 1; }
  nnet "$1" iptables -C INPUT -p tcp --dport 4420 -j DROP >/dev/null || { echo "the DROP rule is not in place on $1" >&2; return 1; }
  nx "$1" date +%s.%N
}
uncut_leg() {
  while nnet "$1" iptables -D INPUT -p tcp --dport 4420 -j DROP >/dev/null 2>&1; do :; done
  CUT_NODES=$(printf '%s\n' $CUT_NODES | grep -vx "$1" | tr '\n' ' ' || true)
}
# cut_from <node> <ip,ip,...>: drop <node>'s NVMe-oF to every ip in ONE iptables
# call; prints the cut's time on <node>'s clock. Runs in $( ): the caller sets
# CUT_OUT first. Two legs cut one node at a time are NOT lost together: the
# write in flight between the cuts completes on the second leg, the writer then
# waits on that held write, so no I/O reaches the second leg and the raid never
# learns of it (it learns of a lost leg only from a failed I/O; the controllers
# have ctrlr_loss_timeout_sec -1, so the bdev is never hot-removed).
cut_from() {
  nnet "$1" iptables -I OUTPUT -p tcp -d "$2" --dport 4420 -j DROP >/dev/null || { echo "iptables failed on $1" >&2; return 1; }
  nnet "$1" iptables -C OUTPUT -p tcp -d "$2" --dport 4420 -j DROP >/dev/null || { echo "the DROP rules are not in place on $1" >&2; return 1; }
  nx "$1" date +%s.%N
}
uncut_out() {
  local n=${CUT_OUT%% *} ips=${CUT_OUT#* }
  while nnet "$n" iptables -D OUTPUT -p tcp -d "$ips" --dport 4420 -j DROP >/dev/null 2>&1; do :; done
  CUT_OUT=""
}
uncut_all() { # uncut_all <nodes...>: lift the INPUT cuts on the nodes, and the OUTPUT cut
  local n
  for n in "$@"; do uncut_leg "$n"; done
  [ -z "$CUT_OUT" ] || uncut_out
}
node_ip() { kubectl get node "$1" -o jsonpath='{.status.addresses[?(@.type=="InternalIP")].address}'; }

delete_pod_pvc() { # delete_pod_pvc <pvc or ""> <pods...>
  local pvc=$1; shift
  for p in "$@"; do kubectl -n "$NS" delete pod "$p" --ignore-not-found --wait=true --timeout=180s >/dev/null || true; done
  [ -z "$pvc" ] || kubectl -n "$NS" delete pvc "$pvc" --ignore-not-found --wait=true --timeout=180s >/dev/null || true
}

# kill_agent <node>: SIGKILL the node agent (the flint-csi-driver container of
# the node's flint-csi-node pod) and wait for kubelet to restart it.
agent_restarts() {
  kubectl -n flint-system get pod "$(csi_pod_on "$1")" \
    -o jsonpath='{.status.containerStatuses[?(@.name=="flint-csi-driver")].restartCount}'
}
agent_ready() {
  [ "$(kubectl -n flint-system get pod "$(csi_pod_on "$1")" \
    -o jsonpath='{.status.containerStatuses[?(@.name=="flint-csi-driver")].ready}')" = true ]
}
restarted_since() { [ "$(agent_restarts "$1")" -gt "$2" ]; }
kill_agent() { # SIGKILL the flint-csi-driver container's task through containerd
  local n=$1 cid before
  cid=$(kubectl -n flint-system get pod "$(csi_pod_on "$n")" \
    -o jsonpath='{.status.containerStatuses[?(@.name=="flint-csi-driver")].containerID}')
  cid=${cid#containerd://}
  [ -n "$cid" ] || return 1
  before=$(agent_restarts "$n")
  nx "$n" ctr -n k8s.io task kill -s SIGKILL "$cid" || return 1
  wait_for 120 "the agent container restarted" restarted_since "$n" "$before" || return 1
  wait_for 180 "the agent container ready" agent_ready "$n"
}

# ── record / record2 / rejoin / agentrestart ──
# drill_record <tag> <cuts> <variant: plain|rejoin|agentrestart>
drill_record() {
  local tag=$1 cuts=$2 variant=$3
  local pvc=barrier-$tag pod=writer-$tag
  [ "$cuts" -lt "$REPLICAS" ] || fail "$tag: $cuts cut legs need more than $REPLICAS replicas"
  step "$tag: a $REPLICAS-replica block volume, the writer on one leg's node; $cuts remote leg(s) cut ($variant)"
  make_pvc "$pvc"
  local pv handle legs A uA n u i=0 cutn="" cutu="" keepu=""
  pv=$(pv_of "$pvc"); handle=$(handle_of "$pv"); legs=$(legs_of "$pv")
  read -r A uA <<<"$(sed -n 1p <<<"$legs")"
  while read -r n u; do
    i=$((i + 1)); [ "$i" = 1 ] && continue
    if [ "$i" -le $((cuts + 1)) ]; then cutn="$cutn $n"; cutu="$cutu $u"; else keepu="$keepu $u"; fi
  done <<<"$legs"
  info "pv $pv: the writer on $A ($uA); cut:$cutn ($cutu); kept: ${keepu:-none}"
  start_writer "$pod" "$A" "$pvc"

  local m; m=$(barrier_of "$A" "$handle")
  info "raid barrier at start: $m"
  if [ "$CONTROL" = 1 ]; then
    if [ -z "$m" ]; then verdict ok "$tag: control: the raid on $A has no barrier"
    else verdict bad "$tag: control: the raid on $A has a barrier ($m)"; return; fi
  elif [ -n "$m" ] && [ "$(jq -r .hold_ms <<<"$m")" = 0 ]; then
    verdict ok "$tag: the raid on $A was created with the barrier, hold_ms 0"
  else
    verdict bad "$tag: the raid on $A has no barrier ($m)"; dump_state "$tag" "$pv" "$handle" "$A"; return
  fi

  step "$tag: freeze the sync record, then cut$cutn"
  freeze "$pv"
  local off; off=$(clock_offset "$A"); info "clock offset to $A: ${off% *} s (+/- ${off#* } s)"
  local t_cut="" t t_cut_ws ips=""
  if [ "$cuts" -ge 2 ]; then # all at once, from the writer's side (see cut_from)
    for n in $cutn; do ips="${ips:+$ips,}$(node_ip "$n")"; done
    CUT_OUT="$A $ips"; t_cut_ws=$(now)
    t_cut=$(cut_from "$A" "$ips") || fail "could not cut $A's NVMe-oF to$cutn"
    info "cut$cutn ($ips) at once from $A, stamped at $t_cut on $A"
  else
    t_cut_ws=$(now)
    for n in $cutn; do
      CUT_NODES="$CUT_NODES $n"; t=$(cut_leg "$n") || fail "could not cut $n"
      [ -n "$t_cut" ] || t_cut=$t
    done
    info "first cut stamped at $t_cut"
  fi
  if ! wait_for 180 "the raid counts $cuts loss(es)" loss_counted "$A" "$handle" "$cuts"; then
    verdict bad "$tag: the raid never counted $cuts loss(es): $(raid_of "$A" "$handle" | jq -c '{num_base_bdevs_operational, membership_barrier}')"
    dump_state "$tag" "$pv" "$handle" "$A"; agent_logs "$tag" "$A" $cutn; thaw
    uncut_all $cutn; delete_pod_pvc "$pvc" "$pod"; return
  fi
  info "$cuts loss(es) counted $(secs_since "$t_cut_ws") s after the cut: $(raid_of "$A" "$handle" | jq -c '{num_base_bdevs_operational, membership_barrier}')"

  case "$variant" in
    rejoin)
      step "$tag: the cut leg(s) come back while the loss is unconfirmed"
      uncut_all $cutn ;;
    agentrestart)
      step "$tag: SIGKILL the node agent on $A while the writes are held"
      if kill_agent "$A"; then verdict ok "$tag: the node agent on $A was killed and came back while the writes were held"
      else verdict bad "$tag: the node agent on $A did not restart cleanly"; fi
      info "barrier after the agent restart: $(barrier_of "$A" "$handle")" ;;
  esac

  local end=$(( $(date +%s) + HOLD_SECS )) states=""
  while [ "$(date +%s)" -lt "$end" ]; do
    for u in $cutu; do states="$states $(leg_state "$pv" "$u")"; done
    sleep 2
  done
  dump_state "$tag-held" "$pv" "$handle" "$A"
  info "cut legs while frozen:$states; writer acks so far $(acks "$A" "$pod")"
  if [ -z "$(tr ' ' '\n' <<<"$states" | sed '/^$/d' | grep -vx in_sync)" ]; then
    verdict ok "$tag: the cut leg(s) read in_sync for the ${HOLD_SECS}s the record was frozen after the loss"
  else
    verdict bad "$tag: a cut leg's state changed while the record was frozen:$states"
  fi
  if [ "$CONTROL" != 1 ]; then
    if has_event "$pv" WritesHeld; then verdict ok "$tag: WritesHeld event"; else verdict bad "$tag: no WritesHeld event"; fi
    if [ "$variant" = rejoin ]; then
      local b; b=$(barrier_of "$A" "$handle")
      info "barrier at the end of the hold, the legs back: $b"
      if [ "$(jq -r --argjson k "$cuts" '.pending and .held > 0 and ([.lost[] | select(.confirmed | not)] | length >= $k)' <<<"$b")" = true ]; then
        verdict ok "$tag: with the leg(s) back, the loss stayed unconfirmed and the writes stayed held"
      else verdict bad "$tag: the barrier after the leg(s) came back: $b"; fi
    fi
  fi

  step "$tag: thaw the record"
  local t_lift; t_lift=$(fadd "$(now)" "${off% *}"); thaw
  for u in $cutu; do wait_for 90 "leg $u marked stale" leg_is "$pv" "$u" stale || true; done
  if [ "$CONTROL" != 1 ]; then
    wait_for 60 "the barrier confirmed" loss_confirmed "$A" "$handle" ||
      verdict bad "$tag: the barrier never confirmed: $(barrier_of "$A" "$handle")"
  fi
  sleep 5
  nx "$A" touch "$LOGDIR/$pod.log.stop"
  sleep 1
  writer_log "$A" "$pod" > "$ART/$pod.log"
  dump_state "$tag-after" "$pv" "$handle" "$A"
  agent_logs "$tag" "$A" $cutn

  for u in $cutu; do
    local reason; reason=$(leg_reason "$pv" "$u")
    info "cut leg $u: $(leg_state "$pv" "$u"), reason: $reason"
    # The reason can be rewritten within a second by the catch-up that follows
    # ("catch-up: head reverted to empty"): the leg's ReplicaStale event keeps it.
    if leg_is "$pv" "$u" stale && { grep -q "membership barrier" <<<"$reason" ||
         events_of "$pv" | grep -F "ReplicaStale: Replica $u " | grep -q "membership barrier"; }; then
      verdict ok "$tag: cut leg $u was marked stale by the barrier step, after the thaw"
    else
      verdict bad "$tag: cut leg $u after the thaw: $(leg_state "$pv" "$u") ($reason)"
    fi
  done
  for u in $uA $keepu; do
    if leg_is "$pv" "$u" in_sync; then verdict ok "$tag: the leg that was not cut ($u) stays in_sync"
    else verdict bad "$tag: the leg that was not cut ($u) reads $(leg_state "$pv" "$u") ($(leg_reason "$pv" "$u"))"; fi
  done
  if [ "$CONTROL" != 1 ]; then
    if has_event "$pv" WritesReleased; then verdict ok "$tag: WritesReleased event"; else verdict bad "$tag: no WritesReleased event"; fi
  fi

  local a; a=$(analyse "$ART/$pod.log" "$t_cut" "$t_lift"); info "$(tr '\n' ' ' <<<"$a")"
  local early resume errors last
  early=$(field early "$a"); resume=$(field resume "$a"); errors=$(field errors "$a"); last=$(field last_ok "$a")
  if [ "$early" = 0 ]; then verdict ok "$tag: no write acknowledged between the cut and the thaw"
  else verdict bad "$tag: $early writes acknowledged before the record could be written"; fi
  if [ "$resume" != none ] && python3 -c "import sys; sys.exit(0 if float('$resume') >= 0 else 1)"; then
    verdict ok "$tag: the held writes completed ${resume}s after the thaw (stall $(field stall "$a")s)"
  else verdict bad "$tag: the writes did not resume after the thaw ($resume)"; fi
  if [ "$errors" = 0 ]; then verdict ok "$tag: no write failed"; else verdict bad "$tag: $errors writes failed"; fi
  local v; v=$(kubectl -n "$NS" exec "$pod" -- python3 /drill/w.py verify /dev/xvda 0 "$last" 2>&1 | tail -1)
  info "$v"
  if grep -q "bad=0$" <<<"$v"; then verdict ok "$tag: all $((last + 1)) acknowledged writes read back"
  else verdict bad "$tag: readback: $v"; fi

  uncut_all $cutn
  delete_pod_pvc "$pvc" "$pod"
}

# ── fenced: a consumer the volume has left acknowledges nothing ──
drill_fenced() {
  local tag=fenced pvc=barrier-fenced old=writer-zombie new=writer-successor vfy=reader-successor
  step "fenced: a $REPLICAS-replica block volume, the writer on a worker holding a leg"
  make_pvc "$pvc"
  local pv handle legs A uA B uB C n u others=""
  pv=$(pv_of "$pvc"); handle=$(handle_of "$pv"); legs=$(legs_of "$pv")
  # The zombie must be a worker: the control plane's kubelet runs the API server.
  A=""; while read -r n u; do
    if [ -z "$A" ] && [ "$n" != "$CP" ]; then A=$n; uA=$u; else others="$others $u"; fi
  done <<<"$legs"
  [ -n "$A" ] || fail "no leg on a worker"
  # Move to a node with no leg if there is one, else to another leg's node.
  C=$(storage_nodes | grep -vxF "$(cut -d' ' -f1 <<<"$legs")" | grep -vx "$CP" | head -1)
  [ -n "$C" ] || C=$(cut -d' ' -f1 <<<"$legs" | grep -vx "$A" | head -1)
  info "pv $pv: legs $(tr '\n' ' ' <<<"$legs"); the old writer on $A, the new one on $C"
  iid_of "$A" >/dev/null
  start_writer "$old" "$A" "$pvc"
  if [ "$CONTROL" = 1 ]; then
    if [ -z "$(barrier_of "$A" "$handle")" ]; then verdict ok "fenced: control: the raid on $A has no barrier"
    else verdict bad "fenced: control: the raid on $A has a barrier"; return; fi
  elif [ -n "$(barrier_of "$A" "$handle")" ]; then verdict ok "fenced: the raid on $A was created with the barrier"
  else verdict bad "fenced: the raid on $A has no barrier"; return; fi

  step "fenced: stop kubelet on $A (through SSM), taint it out of service"
  STOPPED_NODE=$A
  ssm "$A" systemctl stop kubelet >/dev/null || fail "could not stop kubelet on $A"
  wait_for 180 "$A NotReady" node_not_ready "$A" || fail "$A never went NotReady"
  kubectl taint node "$A" node.kubernetes.io/out-of-service=nodeshutdown:NoExecute --overwrite >/dev/null
  wait_for 180 "the old pod deleted" pod_gone "$old" || fail "the old pod was never deleted"
  wait_for 300 "the attachment to $A gone" detached_from "$pv" "$A" || fail "the volume never detached from $A"
  info "the old writer runs on: $(acks "$A" "$old") acked so far"

  step "fenced: the volume moves to $C"
  local t_move; t_move=$(now)
  start_pod "$new" "$C" "$pvc" Block sleep infinity
  info "staged on $C $(secs_since "$t_move") s after the move"
  wait_for 150 "the old writer's writes fail" writer_failed "$A" "$old" ||
    verdict bad "fenced: the old writer never saw a failed write"
  sleep 10
  local s; s=$(nx "$A" sh -c "$(declare -f log_summary); log_summary $LOGDIR/$old.log")
  printf '%s\n' "$s" > "$ART/$old.summary-while-fenced.txt"
  dump_state fenced "$pv" "$handle" "$A"
  agent_logs fenced "$A" "$C"

  local first_err last_ok ok_after nacks first_line
  read -r first_err last_ok ok_after nacks <<<"$(sed -n 1p <<<"$s")"
  first_line=$(sed -n 2p <<<"$s")
  info "old writer: $nacks acked, last seq $last_ok; first failure: $first_line"
  if [ "$first_err" != 0 ] && [ "$ok_after" = 0 ]; then
    verdict ok "fenced: the old writer's writes failed after the move, and none was acknowledged after"
  elif [ "$first_err" = 0 ]; then verdict bad "fenced: the old writer's writes never failed ($nacks acknowledged in all)"
  else verdict bad "fenced: the old writer acknowledged $ok_after writes after its first failure"; fi
  if [ "$CONTROL" != 1 ]; then
    if has_event "$pv" WritesFailed; then verdict ok "fenced: WritesFailed event"; else verdict bad "fenced: no WritesFailed event"; fi
  fi
  info "leg $uA on $A: $(leg_state "$pv" "$uA") ($(leg_reason "$pv" "$uA"))"
  if leg_is "$pv" "$uA" stale; then verdict ok "fenced: the old node's leg is recorded stale"
  else verdict bad "fenced: the old node's leg reads $(leg_state "$pv" "$uA")"; fi
  for u in $others; do
    if leg_is "$pv" "$u" in_sync; then verdict ok "fenced: the other leg $u stays in_sync"
    else verdict bad "fenced: the other leg $u reads $(leg_state "$pv" "$u") ($(leg_reason "$pv" "$u"))"; fi
  done

  step "fenced: restore $A, and its unstage"
  kubectl taint node "$A" node.kubernetes.io/out-of-service- >/dev/null 2>&1 || true
  ssm "$A" systemctl start kubelet >/dev/null || info "kubelet start on $A failed through SSM"
  wait_for 180 "$A Ready" node_ready "$A" || info "$A did not come back Ready"
  STOPPED_NODE=""
  wait_for 60 "kubectl exec on $A" nx "$A" true || info "the nodeshell on $A does not answer"
  fetch_parked
  writer_log "$A" "$old" > "$ART/$old.log"
  local s2; s2=$(log_summary "$ART/$old.log" | sed -n 1p)
  info "old writer's log after the restore: $s2 (first-failure-line last-ok acks-after-failure acks)"
  if [ "$(cut -d' ' -f3 <<<"$s2")" = 0 ] && [ "$(cut -d' ' -f2 <<<"$s2")" = "$last_ok" ]; then
    verdict ok "fenced: the old writer's whole log, read after the restore, has no ack after its first failure"
  else verdict bad "fenced: the old writer's log after the restore: $s2 (while fenced: $(sed -n 1p <<<"$s"))"; fi
  if wait_for 300 "the old raid gone from $A" raid_gone "$A" "$handle" &&
     wait_for 120 "$A's kubelet done with the volume" volume_released "$A" "$handle"; then
    verdict ok "fenced: $A unstaged the volume: its raid is gone and kubelet holds the volume no more"
  else
    verdict bad "fenced: $A did not unstage the volume (raid: $(raid_of "$A" "$handle" | jq -c '{state, membership_barrier}'))"
  fi
  if wait_for 60 "the old consumer's kernel controller gone" no_kernel_ctrl_of "$handle" "$A"; then
    verdict ok "fenced: $A's kernel controller for the volume is gone"
  else verdict bad "fenced: $A's kernel controller for the volume is still there ($(kernel_ctrls_of "$handle" "$A"))"; fi
  dump_state fenced-restored "$pv" "$handle" "$A" "$C"
  agent_logs fenced-restored "$A"

  step "fenced: read back on $C, through the moved pod and then a fresh stage"
  local v; v=$(kubectl -n "$NS" exec "$new" -- python3 /drill/w.py verify /dev/xvda 0 "$last_ok" 2>&1 | tail -1)
  info "on $C (the moved pod): $v"
  if grep -q "bad=0$" <<<"$v"; then verdict ok "fenced: all $((last_ok + 1)) writes the old consumer acknowledged read back on $C (moved pod)"
  else verdict bad "fenced: readback on $C (moved pod): $v"; fi
  delete_pod_pvc "" "$new"
  start_pod "$vfy" "$C" "$pvc" Block sleep infinity
  v=$(kubectl -n "$NS" exec "$vfy" -- python3 /drill/w.py verify /dev/xvda 0 "$last_ok" 2>&1 | tail -1)
  info "on $C (fresh stage): $v"
  if grep -q "bad=0$" <<<"$v"; then verdict ok "fenced: all $((last_ok + 1)) writes the old consumer acknowledged read back on $C"
  else verdict bad "fenced: readback on $C: $v"; fi
  v=$(kubectl -n "$NS" exec "$vfy" -- sh -c \
    "python3 /drill/w.py write /dev/xvda /tmp/n.log 200000 100 && python3 /drill/w.py verify /dev/xvda 200000 200099" 2>&1 | tail -1)
  if grep -q "bad=0$" <<<"$v"; then verdict ok "fenced: the new consumer on $C writes and reads back"
  else verdict bad "fenced: the new consumer on $C: $v"; fi
  delete_pod_pvc "$pvc" "$vfy"
}

# ── unstage: NodeUnstage waits for a loss it can still record ──
drill_unstage() {
  local tag=unstage pvc=barrier-unstage pod=fs-writer vfy=fs-reader nfiles=200
  step "unstage: a $REPLICAS-replica filesystem volume; held writeback, then the pod is deleted"
  make_pvc "$pvc" Filesystem 1Gi
  local pv handle legs A B uB C
  pv=$(pv_of "$pvc"); handle=$(handle_of "$pv"); legs=$(legs_of "$pv")
  read -r A _ <<<"$(sed -n 1p <<<"$legs")"
  read -r B uB <<<"$(sed -n 2p <<<"$legs")"
  C=$(storage_nodes | grep -vxF "$(cut -d' ' -f1 <<<"$legs")" | grep -vx "$CP" | head -1)
  [ -n "$C" ] || C=$B
  info "pv $pv: the pod on $A, the cut on $B, the restage on $C"
  start_pod "$pod" "$A" "$pvc" Filesystem sleep infinity
  local v; v=$(kubectl -n "$NS" exec "$pod" -- python3 /drill/fs.py files /data $nfiles 2>&1 | tail -1)
  info "fsynced before the cut: $v"
  [ -n "$(barrier_of "$A" "$handle")" ] && verdict ok "unstage: the raid on $A was created with the barrier" ||
    { verdict bad "unstage: the raid on $A has no barrier"; return; }

  step "unstage: freeze the record, cut $B, then buffered writes and a host sync"
  freeze "$pv"
  CUT_NODES="$CUT_NODES $B"; cut_leg "$B" >/dev/null || fail "could not cut $B"
  local sha; sha=$(kubectl -n "$NS" exec "$pod" -- python3 /drill/fs.py fill /data/buffered 64 2>&1 | tail -1)
  info "64 MiB written buffered (no fsync), sha256 $sha"
  nx "$A" sh -c 'nohup sync >/dev/null 2>&1 &'
  wait_for 180 "the raid counts the loss" loss_counted "$A" "$handle" 1 ||
    { verdict bad "unstage: the raid never counted the loss"; dump_state unstage "$pv" "$handle" "$A"; agent_logs unstage "$A"; thaw; uncut_leg "$B"; delete_pod_pvc "$pvc" "$pod"; return; }
  info "writeback held: $(barrier_of "$A" "$handle")"

  step "unstage: delete the pod while the writeback is held"
  kubectl -n "$NS" delete pod "$pod" --wait=false >/dev/null
  local end=$(( $(date +%s) + HOLD_SECS + 30 )) held_ok=1 obs=""
  while [ "$(date +%s)" -lt "$end" ]; do
    local r; r=$(raid_of "$A" "$handle" | jq -c '{held: .membership_barrier.held, pending: .membership_barrier.pending}' 2>/dev/null)
    attached_to "$pv" "$A" && obs="$obs att" || obs="$obs det"
    [ -n "$r" ] || held_ok=0
    obs="$obs raid=${r:-gone}"
    sleep 5
  done
  info "while frozen (attachment, raid):$obs"
  agent_logs unstage-held "$A"
  info "agent on $A about the unstage: $(grep -i -E 'unstage' "$ART/unstage-held.agent.$A.log" 2>/dev/null | tail -2 | cut -c1-300)"
  if [ "$held_ok" = 1 ] && attached_to "$pv" "$A"; then
    verdict ok "unstage: the raid on $A stayed up and attached while the loss could not be recorded"
  else verdict bad "unstage: the raid or the attachment went away while the loss was unrecorded:$obs"; fi

  step "unstage: thaw the record"
  thaw
  if wait_for 180 "the raid gone from $A" raid_gone "$A" "$handle" && wait_for 180 "detached from $A" detached_from "$pv" "$A"; then
    verdict ok "unstage: after the thaw the unstage completed: the raid is gone from $A and the volume detached"
  else verdict bad "unstage: the unstage did not complete after the thaw (raid: $(raid_of "$A" "$handle" | jq -c '.membership_barrier' 2>/dev/null))"; fi
  info "leg $uB: $(leg_state "$pv" "$uB") ($(leg_reason "$pv" "$uB"))"
  if leg_is "$pv" "$uB" stale; then verdict ok "unstage: the cut leg is recorded stale"
  else verdict bad "unstage: the cut leg reads $(leg_state "$pv" "$uB")"; fi
  agent_logs unstage-after "$A"
  uncut_leg "$B"

  step "unstage: restage on $C and read back"
  start_pod "$vfy" "$C" "$pvc" Filesystem sleep infinity
  v=$(kubectl -n "$NS" exec "$vfy" -- python3 /drill/fs.py verify /data $nfiles 2>&1 | tail -1)
  info "on $C: $v"
  if grep -q "bad=0$" <<<"$v"; then verdict ok "unstage: all $nfiles fsynced files read back on $C"
  else verdict bad "unstage: fsynced files on $C: $v"; fi
  local sha2; sha2=$(kubectl -n "$NS" exec "$vfy" -- python3 /drill/fs.py sha /data/buffered 2>&1 | tail -1) || true
  if [ "$sha2" = "$sha" ]; then verdict ok "unstage: the buffered file flushed by the held unstage reads back whole on $C"
  else verdict bad "unstage: the buffered file on $C: sha $sha2, written $sha"; fi
  dump_state unstage-after "$pv" "$handle" "$C"
  delete_pod_pvc "$pvc" "$vfy"
}

# ── resize: online grow with the barrier, then a grow while writes are held ──
pvc_capacity() { kubectl -n "$NS" get pvc "$1" -o jsonpath='{.status.capacity.storage}'; }
fs_bytes() { kubectl -n "$NS" exec "$1" -- python3 -c "import os; s = os.statvfs('/data'); print(s.f_blocks * s.f_frsize)" 2>/dev/null; }
fs_at_least() { [ "$(fs_bytes "$1")" -ge "$2" ] 2>/dev/null; }
grow_pvc() { kubectl -n "$NS" patch pvc "$1" --type merge -p "{\"spec\":{\"resources\":{\"requests\":{\"storage\":\"$2\"}}}}" >/dev/null; }
drill_resize() {
  local tag=resize pvc=barrier-resize pod=fs-resize nfiles=100
  step "resize: a $REPLICAS-replica filesystem volume grows 1Gi -> 2Gi online, with the barrier"
  make_pvc "$pvc" Filesystem 1Gi
  local pv handle legs A B uB
  pv=$(pv_of "$pvc"); handle=$(handle_of "$pv"); legs=$(legs_of "$pv")
  read -r A _ <<<"$(sed -n 1p <<<"$legs")"
  read -r B uB <<<"$(sed -n 2p <<<"$legs")"
  start_pod "$pod" "$A" "$pvc" Filesystem sleep infinity
  kubectl -n "$NS" exec "$pod" -- python3 /drill/fs.py files /data $nfiles >/dev/null
  [ -n "$(barrier_of "$A" "$handle")" ] && verdict ok "resize: the raid on $A was created with the barrier" ||
    { verdict bad "resize: the raid on $A has no barrier"; return; }
  info "before: fs $(fs_bytes "$pod") B, raid $(raid_bytes "$A" "$handle") B"
  grow_pvc "$pvc" 2Gi
  if wait_for 300 "the fs grown past 1.5 GiB" fs_at_least "$pod" 1610612736; then
    verdict ok "resize: online grow to 2Gi: fs $(fs_bytes "$pod") B, raid $(raid_bytes "$A" "$handle") B, pvc $(pvc_capacity "$pvc")"
  else
    verdict bad "resize: the fs did not grow (fs $(fs_bytes "$pod") B, raid $(raid_bytes "$A" "$handle") B, pvc $(pvc_capacity "$pvc"))"
    kubectl -n "$NS" describe pvc "$pvc" > "$ART/resize.pvc.describe.txt" 2>&1 || true
  fi
  local v; v=$(kubectl -n "$NS" exec "$pod" -- python3 /drill/fs.py verify /data $nfiles 2>&1 | tail -1)
  if grep -q "bad=0$" <<<"$v"; then verdict ok "resize: all $nfiles files read back after the grow"
  else verdict bad "resize: after the grow: $v"; fi
  dump_state resize-grown "$pv" "$handle" "$A"

  # The PR's open item: raid1_resize sizes the array from every base whose
  # descriptor is open, and a lost base under the hold stays open. Recorded,
  # not judged: what the pvc, the fs and the raid do through the hold and after.
  step "resize: grow 2Gi -> 3Gi while writes are held (characterization)"
  freeze "$pv"
  CUT_NODES="$CUT_NODES $B"; cut_leg "$B" >/dev/null || fail "could not cut $B"
  kubectl -n "$NS" exec "$pod" -- sh -c 'nohup python3 /drill/fs.py fill /data/during 8 >/tmp/fill.out 2>&1 &' || true
  nx "$A" sh -c 'nohup sync >/dev/null 2>&1 &'
  wait_for 180 "the raid counts the loss" loss_counted "$A" "$handle" 1 || note "resize-hold: the loss was never counted"
  grow_pvc "$pvc" 3Gi
  local tl="$ART/resize-hold.timeline.txt" t0; t0=$(date +%s)
  : > "$tl"
  sample() {
    printf '%s +%ss %s pvc=%s fs=%s raid=%s barrier=%s conds=%s\n' "$(date -u +%H:%M:%SZ)" "$(( $(date +%s) - t0 ))" "$1" \
      "$(pvc_capacity "$pvc")" "$(fs_bytes "$pod")" "$(raid_bytes "$A" "$handle" 2>/dev/null)" \
      "$(barrier_of "$A" "$handle" | jq -c '{pending, held, lost: [.lost[].slot]}' 2>/dev/null)" \
      "$(kubectl -n "$NS" get pvc "$pvc" -o jsonpath='{range .status.conditions[*]}{.type}{","}{end}')" >> "$tl"
  }
  local i; for i in 1 2 3 4 5 6; do sample held; sleep 10; done
  thaw
  for i in 1 2 3 4 5 6 7 8 9 10 11 12; do sample thawed; sleep 10; done
  uncut_leg "$B"
  for i in 1 2 3 4 5 6; do sample uncut; sleep 10; done
  sed 's/^/    /' "$tl" >&2
  kubectl -n "$NS" describe pvc "$pvc" > "$ART/resize-hold.pvc.describe.txt" 2>&1 || true
  events_of "$pv" > "$ART/resize-hold.events.txt" 2>/dev/null || true
  agent_logs resize-hold "$A" "$B"
  if fs_at_least "$pod" 2684354560; then note "resize-hold: the fs reached 3Gi ($(fs_bytes "$pod") B) without help"
  else
    note "resize-hold: the fs stayed at $(fs_bytes "$pod") B after the thaw (the PR's known gap); retrying with 4Gi"
    grow_pvc "$pvc" 4Gi
    if wait_for 300 "the fs grown past 3.5 GiB" fs_at_least "$pod" 3758096384; then note "resize-hold: a further grow to 4Gi recovered it: fs $(fs_bytes "$pod") B"
    else note "resize-hold: a further grow to 4Gi did not recover it: fs $(fs_bytes "$pod") B, raid $(raid_bytes "$A" "$handle") B"; fi
  fi
  v=$(kubectl -n "$NS" exec "$pod" -- python3 /drill/fs.py verify /data $nfiles 2>&1 | tail -1)
  if grep -q "bad=0$" <<<"$v"; then verdict ok "resize: all $nfiles files read back after the held grow"
  else verdict bad "resize: after the held grow: $v"; fi
  info "leg $uB: $(leg_state "$pv" "$uB") ($(leg_reason "$pv" "$uB"))"
  dump_state resize-after "$pv" "$handle" "$A"
  delete_pod_pvc "$pvc" "$pod"
}

step "drill setup (artifacts in $ART)"
info "control plane $CP; region $REGION; REPLICAS=$REPLICAS; CONTROL=$CONTROL; DRILLS=$DRILLS"
ctrl=$(kubectl -n flint-system get deploy -o json |
  jq -r '.items[] | select(.spec.selector.matchLabels.app == "flint-csi-controller") | "deployment/\(.metadata.name)"' | head -1)
[ -n "$ctrl" ] || fail "no flint-csi-controller deployment"
kubectl -n flint-system patch "$ctrl" --type merge -p "$(jq -cn --arg n "$CP" '{spec: {template: {spec: {
  nodeSelector: {"kubernetes.io/hostname": $n},
  tolerations: [{key: "node-role.kubernetes.io/control-plane", operator: "Exists", effect: "NoSchedule"}]}}}}')" >/dev/null
kubectl -n flint-system rollout status "$ctrl" --timeout=300s >/dev/null || fail "the controller did not move to $CP"
apply_drill_objects
{
  echo "images:"; kubectl -n flint-system get pods -o jsonpath='{range .items[*]}{.metadata.name}{" "}{range .spec.initContainers[*]}{.image}{" "}{end}{range .spec.containers[*]}{.image}{" "}{end}{"\n"}{end}'
  for n in $(storage_nodes); do
    echo "$n: kernel $(nx "$n" uname -r) nvme_core.io_timeout=$(nx "$n" cat /sys/module/nvme_core/parameters/io_timeout 2>/dev/null) confirm_membership=$(rpc "$n" rpc_get_methods | jq -r 'index("bdev_raid_confirm_membership") != null') barrier_env=$(kubectl -n flint-system get pod "$(csi_pod_on "$n")" -o json | jq -r '[.spec.containers[].env[]? | select(.name == "FLINT_MEMBERSHIP_BARRIER") | .value] | unique | join(",")')"
  done
} > "$ART/setup.txt" 2>&1 || true
sed 's/^/  /' "$ART/setup.txt" >&2
for d in $DRILLS; do
  case "$d" in
    record) drill_record record 1 plain ;;
    record2) drill_record record2 2 plain ;;
    rejoin) drill_record rejoin 1 rejoin ;;
    agentrestart) drill_record agentrestart 1 agentrestart ;;
    fenced) drill_fenced ;;
    unstage) drill_unstage ;;
    resize) drill_resize ;;
    *) fail "unknown drill $d" ;;
  esac
done
if [ "$CONTROL" = 1 ]; then
  want=0 caught=0
  for d in $DRILLS; do
    case "$d" in
      record|record2) want=$((want + 1))
        grep -qE "^bad $d: [0-9]+ writes acknowledged before the record could be written" "$ART/verdicts.txt" && caught=$((caught + 1)) ;;
      fenced) want=$((want + 1))
        grep -qE '^bad fenced: readback on .* bad=[1-9]' "$ART/verdicts.txt" && caught=$((caught + 1)) ;;
    esac
  done
  printf '\n%s\n' "$( [ "$caught" = "$want" ] && echo "BARRIER CONTROL PASS: the drill caught the missing barrier in $caught of $want drills ($failed checks failed)" ||
    echo "BARRIER CONTROL FAIL: caught in $caught of $want drills ($failed checks failed)")" | tee -a "$ART/verdicts.txt" >&2
  [ "$caught" = "$want" ]
else
  printf '\n%s\n' "$( [ "$failed" = 0 ] && echo "BARRIER DRILL PASS" || echo "BARRIER DRILL FAIL ($failed)")" | tee -a "$ART/verdicts.txt" >&2
  [ "$failed" = 0 ]
fi
