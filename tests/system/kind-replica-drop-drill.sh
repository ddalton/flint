#!/usr/bin/env bash
# kind-replica-drop-drill.sh — one replica of a three-replica volume drops out
# under steady writes and comes back, and every replica is read ON ITS OWN:
# at the drop, and again after catch-up and hot rejoin brought it back. Runs
# on a kind cluster that tests/system/kind-spdk.sh brought up
# (SUITES=replica-drop, or KEEP=1 and then this script with the KUBECONFIG
# it prints).
#
# A read through the volume can be served by any in-sync leg, so it cannot
# show that one leg lacks a write. This drill snapshots each leg's lvol on its
# own node, exports the snapshot over NVMe-oF, connects it from the host and
# reads it there.
#
# The writer, on node A (a worker holding a leg; A hosts the raid), writes
# 4 KiB O_DIRECT blocks one at a time (QD1): block k holds a record with
# seq k, and a failed write is retried at the same k, so the acknowledged
# writes are exactly seq 0..last. One fresh volume per arm; the fault hits
# leg C, a leg on another node:
#
# short  C's NVMe-oF port is cut for SHORT_SECS (8).
# long   C's NVMe-oF port is cut for LONG_SECS (90).
# kill   C's spdk_tgt is killed (SIGKILL) and comes back by itself. The kill
#        is checked: a new spdk-tgt container must replace the old one.
# stage  C's NVMe-oF port is cut BEFORE the writer's pod stages the volume,
#        and lifted STAGE_CUT_SECS (30) after the writer is writing: A's raid
#        is assembled without C. With an spdk-tgt that takes an empty raid1
#        slot (series patch 0016) the raid has one for C, and C rejoins it
#        live; without one, C waits for the next stage, so it is not back in
#        REJOIN_SECS and the arm fails (the control: driver.raidEmptySlots
#        disabled, or SPDK_BASE without 0016).
# stage2 the stage arm on a TWO-replica volume: one leg reachable at stage,
#        which with 0016 is a raid [A, ""], and without it a direct serve
#        (no raid on A: the arm fails).
# stage and stage2 need an spdk-tgt with 0016, so they are not in the
# default ARMS until the chart pins one.
#
# Checks, every arm:
#  - when A's raid drops C (watched through the fault and SETTLE_SECS after
#    it: A sees the loss only when a write to C fails, which after a kill is
#    seconds after the new spdk_tgt already answers), C (read at once, from a
#    snapshot) holds a GAP-FREE prefix 0..top: no write landed on it after
#    one missed it (raid1 drops a base at its first failed write);
#  - after the fault, C comes back: in_sync in the PV's sync record and
#    configured in A's raid, within REJOIN_SECS (900);
#  - stage, stage2: A's raid comes up with a slot for every leg, C's empty;
#  - then, writer stopped: EVERY leg, read on its own, holds seq 0..last
#    (no hole, nothing foreign).
# CONTROL, built in: the long arm must drop C, and C at the drop must lack
# acknowledged writes (top < last). Otherwise the drill could not tell a
# leg that missed writes from one that did not, and it fails.
#
# Needs on the host: jq, python3, nvme-cli, passwordless sudo (the host
# connects each leg's snapshot and reads it as root), and the host's
# nvme_core io_timeout at 300 s or more. While C is cut, A's raid holds the
# writer's write until it drops C (49 s on EC2), and on kind a kernel
# NVMe/TCP controller that times out and resets never reconnects: the
# writer would die with the drill's own path. tests/nightly raises it to
# 600 for the SPDK legs; by hand:
#   echo 600 | sudo tee /sys/module/nvme_core/parameters/io_timeout
#
# Env: CLUSTER (required: the kind cluster)  ARMS ("short long kill"; also
#      stage, stage2)
#      SHORT_SECS (8)  LONG_SECS (90)  STAGE_CUT_SECS (30)  REJOIN_SECS (900)
#      WRITE_IOPS (2000: the writer's cap, so it is still writing through
#      catch-up and rejoin)  POST_SECS (20: writes after C is back, before
#      the writer stops)  SETTLE_SECS (60: how long after the fault a
#      drop is still looked for)  SIZE_GI (8)  DRILL_IMAGE (python:3.12-alpine)
#      ART (artifacts dir; default mktemp)
set -euo pipefail

CLUSTER="${CLUSTER:?set CLUSTER to the kind cluster}"
ARMS="${ARMS:-short long kill}"
SHORT_SECS="${SHORT_SECS:-8}"
LONG_SECS="${LONG_SECS:-90}"
STAGE_CUT_SECS="${STAGE_CUT_SECS:-30}"
REJOIN_SECS="${REJOIN_SECS:-900}"
WRITE_IOPS="${WRITE_IOPS:-2000}"
POST_SECS="${POST_SECS:-20}"
SETTLE_SECS="${SETTLE_SECS:-60}"
SIZE_GI="${SIZE_GI:-8}"
IMG="${DRILL_IMAGE:-python:3.12-alpine}"
ART="${ART:-$(mktemp -d /tmp/flint-drop-drill.XXXXXX)}"
NS=flint-drop-drill
SC=flint-drop-r3
SC2=flint-drop-r2
REC=disk.chert.us/replica-sync-state
LOGDIR=/var/flint-drill   # hostPath on each kind node
SCAN_PORT=4431
SCAN_NQN=nqn.2026-12.io.flint-drill:scan
NBLK=$(( SIZE_GI * 262144 ))
mkdir -p "$ART"

step() { printf '\n▶ %s\n' "$*" >&2; }
info() { printf '  %s\n' "$*" >&2; }
fail() { printf '\n✗ %s\n' "$*" >&2; exit 1; }
failed=0
verdict() { # verdict <ok|bad> <text>
  if [ "$1" = ok ]; then printf '  ✓ %s\n' "$2" >&2; else printf '  ✗ %s\n' "$2" >&2; failed=$((failed + 1)); fi
  printf '%s %s\n' "$1" "$2" >> "$ART/verdicts.txt"
}
wait_for() { # wait_for <secs> <what> <cmd...>: poll every second until cmd succeeds
  local secs=$1 what=$2; shift 2
  local end=$(( $(date +%s) + secs ))
  until "$@" >/dev/null 2>&1; do
    [ "$(date +%s)" -lt "$end" ] || { info "timed out after ${secs}s: $what"; return 1; }
    sleep 1
  done
}
for t in jq python3 nvme sudo docker kubectl; do command -v "$t" >/dev/null || fail "$t not found in PATH"; done
sudo -n true 2>/dev/null || fail "passwordless sudo is needed (the host reads each leg)"
iot=$(cat /sys/module/nvme_core/parameters/io_timeout 2>/dev/null || echo 0)
[ "$iot" -ge 300 ] || fail "the host's nvme_core io_timeout is ${iot}s: raise it to 600 first (see the header)"

CUT_NODE=""
restore() {
  [ -z "$CUT_NODE" ] || uncut_leg "$CUT_NODE"
  # A scan this run left connected (an interrupted run).
  local s
  for s in /sys/class/nvme-subsystem/nvme-subsys*; do
    case "$(cat "$s/subsysnqn" 2>/dev/null)" in "$SCAN_NQN":*) sudo -n nvme disconnect -n "$(cat "$s/subsysnqn")" >/dev/null 2>&1 || true ;; esac
  done
}
trap restore EXIT

# SPDK on a node, through crictl.
spdk_ctr() { docker exec "$1" crictl ps --name '^spdk-tgt$' --state Running -q | head -1; }
rpc() {
  local n=$1; shift
  docker exec "$n" crictl exec "$(spdk_ctr "$n")" python3 /usr/local/scripts/rpc.py -s /var/tmp/spdk.sock "$@"
}
raid_of() { rpc "$1" bdev_raid_get_bdevs all | jq -c --arg r "raid_$2" '.[] | select(.name == $r)'; }
# A leg is a base of A's raid: the local lvol by its uuid, a remote one as
# the NVMe-oF bdev named for its replica index ("..._<i>n1").
leg_configured() { # <A> <handle> <index> <lvol uuid>
  raid_of "$1" "$2" | jq -e --arg i "_$3n1" --arg u "$4" \
    'any(.base_bdevs_list[]; .is_configured and ((.name // "") | (endswith($i) or . == $u)))' >/dev/null
}
leg_dropped() { ! leg_configured "$@"; }
record_of() { kubectl get pv "$1" -o json | jq -r --arg k "$REC" '.metadata.annotations[$k] // "{}"'; }
leg_state() { record_of "$1" | jq -r --arg u "$2" '.replicas[]? | select(.lvol_uuid == $u) | .sync_state'; }
# The lvol that holds a leg's data now: a full build rebuilds the leg into a
# new head lvol, named in the record as active_lvol_uuid; the leg's identity
# (lvol_uuid) stays the original's.
active_lvol() { record_of "$1" | jq -r --arg u "$2" '.replicas[]? | select(.lvol_uuid == $u) | .active_lvol_uuid // .lvol_uuid'; }
leg_back() { # <pv> <uuid> <A> <handle> <index> <replicas>
  [ "$(leg_state "$1" "$2")" = in_sync ] && leg_configured "$3" "$4" "$5" "$2" &&
    [ "$(raid_of "$3" "$4" | jq -r '.num_base_bdevs_operational')" = "$6" ]
}
events_of() {
  kubectl -n default get events --field-selector "involvedObject.kind=PersistentVolume,involvedObject.name=$1" \
    -o json | jq -r '.items[] | "\(.lastTimestamp // .eventTime) \(.type) \(.reason): \(.message)"'
}
node_ip() { docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$1"; }
cut_leg() { docker exec "$1" iptables -I INPUT -p tcp --dport 4420 -j DROP; CUT_NODE=$1; }
uncut_leg() { docker exec "$1" iptables -D INPUT -p tcp --dport 4420 -j DROP 2>/dev/null || true; CUT_NODE=""; }

# The writer's state file on its node: "<last acked seq> <failed attempts> <ns> RUN|DONE".
wstate() { docker exec "$1" cat "$LOGDIR/$2.ack" 2>/dev/null || echo "-1 0 0 NONE"; }
acked() { wstate "$1" "$2" | awk '{print $1}'; }
acked_at_least() { [ "$(acked "$1" "$2")" -ge "$3" ]; }
writer_done() { [ "$(wstate "$1" "$2" | awk '{print $4}')" = DONE ]; }

# scan_leg <label> <node> <lvol uuid> <count>: snapshot the leg's lvol on its
# own node, export the snapshot, connect it from the host, read blocks
# 0..count-1 and print one JSON line: present (blocks holding the arm's seq
# k at block k), top (the highest such k), holes (k <= top without it),
# foreign (a record that is not seq k at k), other (not a record, not zero).
scan_leg() {
  local lab=$1 n=$2 u=$3 cnt=$4 snap q ip dev="" s i out
  snap=$(rpc "$n" bdev_lvol_snapshot "$u" "dropscan-$lab" 2>>"$ART/scan.err" | tr -d '"[:space:]') ||
    { echo '{"error":"snapshot"}'; return 0; }
  q="$SCAN_NQN:$lab"; ip=$(node_ip "$n")
  if ! { rpc "$n" nvmf_create_subsystem "$q" -a -s "DS$RANDOM$RANDOM" &&
         rpc "$n" nvmf_subsystem_add_ns "$q" "$snap" &&
         rpc "$n" nvmf_subsystem_add_listener "$q" -t tcp -a "$ip" -s "$SCAN_PORT" -f ipv4; } >>"$ART/scan.err" 2>&1; then
    out='{"error":"export"}'
  elif ! sudo -n nvme connect -t tcp -a "$ip" -s "$SCAN_PORT" -n "$q" >>"$ART/scan.err" 2>&1; then
    out='{"error":"connect"}'
  else
    for i in $(seq 1 30); do
      dev=$(dev_of_nqn "$q"); [ -n "$dev" ] && break; sleep 1
    done
    if [ -n "$dev" ]; then
      out=$(sudo -n python3 - "$dev" "$cnt" "$lab" <<'PY' 2>&1
import json, mmap, os, sys
dev, n = sys.argv[1], int(sys.argv[2])
arm = sys.argv[3].split("-")[0].encode()
fd = os.open(dev, os.O_RDONLY | os.O_DIRECT)
CH = 256
buf = mmap.mmap(-1, CH * 4096)
present, foreign, other, done = set(), 0, 0, 0
while done < n:
    m = min(CH, n - done)
    got = os.preadv(fd, [memoryview(buf)[: m * 4096]], done * 4096)
    if got != m * 4096:
        print(json.dumps({"error": "short read %d at block %d" % (got, done)})); sys.exit(0)
    for j in range(m):
        b, k = buf[j * 4096 : j * 4096 + 48], done + j
        if b[:8] == b"FLINTREC":
            if b[8:16].strip() == arm and int(b[16:28]) == k:
                present.add(k)
            else:
                foreign += 1
        elif buf[j * 4096 : (j + 1) * 4096] != bytes(4096):
            other += 1
    done += m
top = max(present) if present else -1
holes = [k for k in range(top + 1) if k not in present]
print(json.dumps({"present": len(present), "top": top, "holes": len(holes),
                  "first_holes": holes[:10], "foreign": foreign, "other": other}))
PY
)
    else
      out='{"error":"no device"}'
    fi
    sudo -n nvme disconnect -n "$q" >>"$ART/scan.err" 2>&1 || true
  fi
  rpc "$n" nvmf_delete_subsystem "$q" >>"$ART/scan.err" 2>&1 || true
  rpc "$n" bdev_lvol_delete "$snap" >>"$ART/scan.err" 2>&1 || info "note: snapshot $snap on $n not deleted (see scan.err)"
  echo "$lab $n $out" >> "$ART/scans.txt"
  echo "$out"
}
# The host block device of a connected subsystem: under the subsystem with
# native multipath, under its controller without.
dev_of_nqn() {
  local s d b
  for s in /sys/class/nvme-subsystem/nvme-subsys*; do
    [ "$(cat "$s/subsysnqn" 2>/dev/null)" = "$1" ] || continue
    for d in "$s"/nvme*n* "$s"/nvme*/nvme*n*; do
      b=$(basename "$d")
      case "$b" in *c*n*) continue ;; esac
      [ -b "/dev/$b" ] && { echo "/dev/$b"; return 0; }
    done
  done
}
jget() { jq -r "$2" <<<"$1" 2>/dev/null || true; }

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
  numReplicas: "3"
  thinProvision: "true"
  nfsEmptyDir: "false"
---
apiVersion: storage.k8s.io/v1
kind: StorageClass
metadata:
  name: $SC2
provisioner: disk.csi.chert.us
reclaimPolicy: Delete
volumeBindingMode: Immediate
parameters:
  numReplicas: "2"
  thinProvision: "true"
  nfsEmptyDir: "false"
---
apiVersion: v1
kind: ConfigMap
metadata:
  name: drop-writer
  namespace: $NS
data:
  w.py: |
    # w.py <dev> <arm> <blocks> <state file> <iops cap>: block k gets a
    # record with seq k, one O_DIRECT write at a time; a failed write is
    # retried at the same k. The state file is rewritten every 0.2 s.
    import mmap, os, sys, time
    dev, arm, n, st, iops = sys.argv[1], sys.argv[2], int(sys.argv[3]), sys.argv[4], int(sys.argv[5])
    fd = os.open(dev, os.O_WRONLY | os.O_DIRECT)
    buf = mmap.mmap(-1, 4096)
    tag = (arm.encode() + b" " * 8)[:8]
    last, k, errs, t_st, t0 = -1, 0, 0, 0.0, time.monotonic()
    def state(word):
        with open(st + ".tmp", "w") as f:
            f.write("%d %d %d %s\n" % (last, errs, time.time_ns(), word))
        os.replace(st + ".tmp", st)
    while k < n:
        if k % 64 == 0 and os.path.exists(st + ".stop"):
            break
        head = b"FLINTREC" + tag + b"%012d%020d" % (k, time.time_ns())
        buf.seek(0)
        buf.write((head + (b"%012d" % k) * 341)[:4096])
        try:
            os.pwrite(fd, buf, k * 4096)
        except OSError:
            errs += 1
            time.sleep(0.2)
            continue
        last, k = k, k + 1
        now = time.monotonic()
        if now - t_st >= 0.2:
            state("RUN")
            t_st = now
        ahead = k / iops - (now - t0)
        if ahead > 0:
            time.sleep(ahead)
        elif ahead < -1:
            t0 = now - k / iops
    state("DONE")
EOF
}

make_pvc() { # <name> <storage class>
  kubectl apply -f - >/dev/null <<EOF
apiVersion: v1
kind: PersistentVolumeClaim
metadata:
  name: $1
  namespace: $NS
spec:
  storageClassName: $2
  accessModes: [ReadWriteOnce]
  volumeMode: Block
  resources:
    requests:
      storage: ${SIZE_GI}Gi
EOF
  wait_for 180 "pvc $1 bound" pvc_bound "$1" || fail "pvc $1 did not bind"
}
pvc_bound() { [ "$(kubectl -n "$NS" get pvc "$1" -o jsonpath='{.status.phase}')" = Bound ]; }
pod_running() { [ "$(kubectl -n "$NS" get pod "$1" -o jsonpath='{.status.phase}')" = Running ]; }
pv_of() { kubectl -n "$NS" get pvc "$1" -o jsonpath='{.spec.volumeName}'; }
handle_of() { kubectl get pv "$1" -o jsonpath='{.spec.csi.volumeHandle}'; }
legs_of() { # "<index> <node> <lvol uuid>" per leg, in replica order
  kubectl get pv "$1" -o json |
    jq -r '.spec.csi.volumeAttributes["disk.chert.us/replicas"] | fromjson | to_entries[] | "\(.key) \(.value.node_name) \(.value.lvol_uuid)"'
}

start_writer() { # <arm> <node> <pvc>
  local arm=$1 node=$2 pvc=$3
  docker exec "$node" sh -c "mkdir -p $LOGDIR && rm -f $LOGDIR/$arm.ack $LOGDIR/$arm.ack.stop"
  kubectl apply -f - >/dev/null <<EOF
apiVersion: v1
kind: Pod
metadata:
  name: writer-$arm
  namespace: $NS
spec:
  nodeName: $node
  restartPolicy: Never
  terminationGracePeriodSeconds: 5
  containers:
  - name: w
    image: $IMG
    imagePullPolicy: IfNotPresent
    command: [sh, -c, "python3 -u /drill/w.py /dev/xvda $arm $NBLK /log/$arm.ack $WRITE_IOPS; sleep infinity"]
    volumeDevices: [{name: data, devicePath: /dev/xvda}]
    volumeMounts:
    - {name: drill, mountPath: /drill}
    - {name: log, mountPath: /log}
  volumes:
  - {name: data, persistentVolumeClaim: {claimName: $pvc}}
  - {name: drill, configMap: {name: drop-writer}}
  - {name: log, hostPath: {path: $LOGDIR, type: DirectoryOrCreate}}
EOF
  wait_for 420 "writer-$arm running" pod_running "writer-$arm" ||
    { kubectl -n "$NS" describe pod "writer-$arm" > "$ART/writer-$arm.describe.txt" 2>&1 || true; fail "writer-$arm did not start"; }
  wait_for 90 "1000 acked writes" acked_at_least "$node" "$arm" 1000 || fail "writer-$arm is not writing: $(wstate "$node" "$arm")"
}

dump_state() { # <tag> <pv> <handle> <A>
  record_of "$2" | jq . > "$ART/$1.record.json" 2>/dev/null || true
  events_of "$2" > "$ART/$1.events.txt" 2>/dev/null || true
  raid_of "$4" "$3" > "$ART/$1.raid.json" 2>/dev/null || true
}
agent_logs() { # <tag> <nodes...>
  local tag=$1 n c; shift
  for n in "$@"; do
    c=$(docker exec "$n" crictl ps -a --name '^flint-csi-driver$' -q | head -1)
    [ -z "$c" ] || docker exec "$n" crictl logs "$c" > "$ART/$tag.agent.$n.log" 2>&1 || true
  done
  # The controller's log too: the drill's last step (the epoch interval
  # restored) replaces the controller pod, and its log with it.
  kubectl -n flint-system logs "deploy/$ctrl" -c "$cctr" > "$ART/$tag.controller.log" 2>&1 || true
}

drill_arm() {
  local arm=$1 pvc=drop-$1 R=3 sc=$SC
  [ "$arm" = stage2 ] && R=2 sc=$SC2
  step "$arm: a $R-replica block volume, ${SIZE_GI} GiB, the writer capped at $WRITE_IOPS IOPS"
  make_pvc "$pvc" "$sc"
  local pv handle legs workers A="" iA uA C="" iC uC i n u
  pv=$(pv_of "$pvc"); handle=$(handle_of "$pv"); legs=$(legs_of "$pv")
  [ "$(wc -l <<<"$legs")" = "$R" ] || fail "$arm: $pv does not have $R legs: $legs"
  workers=$(kubectl get nodes -l '!node-role.kubernetes.io/control-plane' -o jsonpath='{.items[*].metadata.name}')
  while read -r i n u; do
    if [ -z "$A" ] && tr ' ' '\n' <<<"$workers" | grep -qx "$n"; then A=$n iA=$i uA=$u
    elif [ -z "$C" ]; then C=$n iC=$i uC=$u; fi
  done <<<"$legs"
  [ -n "$A" ] && [ -n "$C" ] || fail "$arm: no worker leg for the writer, or no second leg: $legs"
  info "pv $pv: legs $(tr '\n' ';' <<<"$legs") writer on A=$A (leg $iA), fault on C=$C (leg $iC)"
  local t0 dropped=no at_drop="" seq_drop="" old new back=no slots
  case "$arm" in
    stage|stage2)
      # C is unreachable when A stages the volume (the writer's pod).
      step "$arm: cut C's NVMe-oF, then stage the volume on A"
      t0=$(date +%s)
      cut_leg "$C"
      start_writer "$arm" "$A" "$pvc"
      info "writer staged and writing $(( $(date +%s) - t0 ))s after the cut, at seq $(acked "$A" "$arm")"
      dump_state "$arm-staged" "$pv" "$handle" "$A"
      slots=$(raid_of "$A" "$handle" | jq -c '[.base_bdevs_list[] | {name, is_configured}]' 2>/dev/null)
      # No raid on A is a direct serve (a 1-of-N stage without empty
      # slots): the verdict below names it; there are no slots to check.
      if [ -n "$slots" ]; then
        while read -r i n u; do
          [ "$i" = "$iC" ] && continue
          leg_configured "$A" "$handle" "$i" "$u" ||
            fail "$arm: precondition: leg $i ($n) is not a configured base of A's raid (see $ART/$arm-staged.raid.json)"
        done <<<"$legs"
        leg_dropped "$A" "$handle" "$iC" "$uC" ||
          fail "$arm: precondition: C (leg $iC) is configured in A's raid though it was cut off at the stage"
      fi
      if [ "$(raid_of "$A" "$handle" | jq -r '.num_base_bdevs' 2>/dev/null)" = "$R" ] &&
         [ "$(raid_of "$A" "$handle" | jq -r '[.base_bdevs_list[] | select(.name == null and (.is_configured | not))] | length')" = 1 ]; then
        verdict ok "$arm: A's raid was staged with a slot for every leg, C's empty: $slots"
      else
        verdict bad "$arm: A's raid was staged without an empty slot for C (${slots:-no raid on A: served direct}): C can rejoin only at the next stage"
      fi
      info "$arm: writing ${STAGE_CUT_SECS}s more with C cut off"
      sleep "$STAGE_CUT_SECS"
      uncut_leg "$C"
      info "cut lifted $(( $(date +%s) - t0 ))s after it began; writer at seq $(acked "$A" "$arm")"
      ;;
    *)
      start_writer "$arm" "$A" "$pvc"

      # Precondition: every leg is a configured base of A's raid, under the name
      # leg_configured looks for. Otherwise "dropped" could not be read.
      while read -r i n u; do
        leg_configured "$A" "$handle" "$i" "$u" || { dump_state "$arm-pre" "$pv" "$handle" "$A"
          fail "$arm: precondition: leg $i ($n) is not a configured base of A's raid (see $ART/$arm-pre.raid.json)"; }
      done <<<"$legs"
      info "all $R legs configured in A's raid; writer at seq $(acked "$A" "$arm")"
      ;;
  esac

  # watch_drop <secs> <what>: poll A's raid every second for <secs>; at the
  # first sign C left it, note the writer's seq and read C at once (before a
  # rebuild can touch it).
  watch_drop() {
    local end=$(( $(date +%s) + $1 ))
    while [ "$(date +%s)" -lt "$end" ]; do
      if [ $dropped = no ] && leg_dropped "$A" "$handle" "$iC" "$uC"; then
        dropped=yes; seq_drop=$(acked "$A" "$arm")
        info "C's leg left A's raid $(( $(date +%s) - t0 ))s after the fault began ($2); writer at seq $seq_drop"
        at_drop=$(scan_leg "$arm-atdrop" "$C" "$(active_lvol "$pv" "$uC")" "$NBLK")
        info "C at the drop: $at_drop"
      fi
      sleep 1
    done
  }
  case "$arm" in stage|stage2) ;; *) t0=$(date +%s) ;; esac
  case "$arm" in
    stage|stage2) ;;  # cut and lifted above, before the stage and after it
    short|long)
      local secs=$SHORT_SECS; [ "$arm" = long ] && secs=$LONG_SECS
      step "$arm: cut C's NVMe-oF for ${secs}s"
      cut_leg "$C"
      watch_drop "$secs" "during the cut"
      uncut_leg "$C"
      info "cut lifted after $(( $(date +%s) - t0 ))s"
      ;;
    kill)
      step "$arm: SIGKILL C's spdk_tgt"
      old=$(spdk_ctr "$C")
      docker exec "$C" pkill -9 -f '(^|/)spdk_tgt( |$)' || fail "$arm: no spdk_tgt process on $C to kill"
      new=""
      for i in $(seq 1 300); do
        new=$(spdk_ctr "$C")
        [ -n "$new" ] && [ "$new" != "$old" ] && rpc "$C" spdk_get_version >/dev/null 2>&1 && break
        new=""; sleep 1
      done
      if [ -n "$new" ]; then verdict ok "$arm: C's spdk-tgt was killed and replaced ($old -> $new) in $(( $(date +%s) - t0 ))s"
      else verdict bad "$arm: C's spdk-tgt did not come back as a new container in 300s (still $old?)"; return; fi
      ;;
  esac
  # A's raid notices a lost leg only when a write to it fails, which can be
  # well after the fault (the kill: A's controller resets and the write
  # times out). Until SETTLE_SECS have passed, "C never left" is not known,
  # and "C is back" would be read before the loss was even seen. (stage:
  # C was never in A's raid, so there is no drop to watch for.)
  case "$arm" in stage|stage2) ;; *)
    watch_drop "$SETTLE_SECS" "after the fault"
    [ $dropped = yes ] || info "C's leg did not leave A's raid within ${SETTLE_SECS}s of the fault" ;;
  esac
  dump_state "$arm-fault" "$pv" "$handle" "$A"

  if [ $dropped = yes ]; then
    local top holes foreign
    top=$(jget "$at_drop" .top); holes=$(jget "$at_drop" .holes); foreign=$(jget "$at_drop" .foreign)
    if [ "$(jget "$at_drop" '.error // empty')" != "" ] || [ -z "$top" ]; then
      verdict bad "$arm: C at the drop could not be read: $at_drop"
    elif [ "$top" = -1 ] && [ "$arm" = kill ]; then
      info "C after its restart held no record (catch-up reset it before the read): the prefix check is vacuous here"
    elif [ "$top" = -1 ]; then
      verdict bad "$arm: C at the drop, still cut off, held no record: $at_drop"
    elif [ "$holes" = 0 ] && [ "$foreign" = 0 ]; then
      verdict ok "$arm: C at the drop holds a gap-free prefix, seq 0..$top"
    else
      verdict bad "$arm: C at the drop holds a write past one it missed: $at_drop"
    fi
  else
    case "$arm" in stage|stage2) ;; *) info "C's leg never left A's raid" ;; esac
  fi

  step "$arm: wait for C back in sync and in A's raid (up to ${REJOIN_SECS}s)"
  if wait_for "$REJOIN_SECS" "C back" leg_back "$pv" "$uC" "$A" "$handle" "$iC" "$R"; then
    back=yes
    verdict ok "$arm: C back in_sync and configured $(( $(date +%s) - t0 ))s after the fault began"
  else
    verdict bad "$arm: C not back in ${REJOIN_SECS}s: state $(leg_state "$pv" "$uC"), raid $(raid_of "$A" "$handle" | jq -c '[.base_bdevs_list[] | {name, is_configured}]')"
  fi
  dump_state "$arm-after" "$pv" "$handle" "$A"
  local seq_back; seq_back=$(acked "$A" "$arm")
  sleep "$POST_SECS"
  info "writer at seq $seq_back when C was back, $(acked "$A" "$arm") after ${POST_SECS}s more"

  docker exec "$A" touch "$LOGDIR/$arm.ack.stop"
  wait_for 30 "the writer stops" writer_done "$A" "$arm" || verdict bad "$arm: the writer did not stop: $(wstate "$A" "$arm")"
  local st last errs; st=$(wstate "$A" "$arm"); last=$(awk '{print $1}' <<<"$st"); errs=$(awk '{print $2}' <<<"$st")
  info "writer stopped: acked seq 0..$last, $errs failed attempts (retried)"
  [ "$last" -lt $(( NBLK - 1 )) ] || info "note: the writer reached the volume's end"
  events_of "$pv" > "$ART/$arm.events.txt" 2>/dev/null || true
  agent_logs "$arm" "$A" "$C"

  # The oracle binds the legs the record calls in_sync AFTER the last
  # acknowledgement: the writer's last write can wait on a lost leg until
  # the barrier records it stale, so a leg read as back before that can be
  # stale by the time the writer stops (the first kill run, 2026-12-09:
  # "back" 3 s after the kill, the held write released 16 s later with C
  # recorded stale). A leg that is not in_sync now is reported as such, not
  # judged against writes it was recorded as missing.
  dump_state "$arm-end" "$pv" "$handle" "$A"
  local js act lst
  while read -r i n u; do
    act=$(active_lvol "$pv" "$u")
    js=$(scan_leg "$arm-leg$i" "$n" "$act" "$(( last + 4096 < NBLK ? last + 4096 : NBLK ))")
    info "leg $i ($n, lvol $act$( [ "$act" != "$u" ] && echo ", rebuilt from $u")): $js"
    lst=$(leg_state "$pv" "$u")
    if [ "$lst" != in_sync ] || ! leg_configured "$A" "$handle" "$i" "$u"; then
      verdict bad "$arm: leg $i ($n$( [ "$i" = "$iC" ] && echo ", C")) is $lst$(leg_configured "$A" "$handle" "$i" "$u" || echo ", not configured in A's raid") once the writer stopped: $( [ $back = yes ] || [ "$i" != "$iC" ] && echo "it left after C was back" || echo "C never came back") (see $ART/$arm-end.*)"
      continue
    fi
    if [ "$(jget "$js" .present)" = "$((last + 1))" ] && [ "$(jget "$js" .top)" = "$last" ] &&
       [ "$(jget "$js" .holes)" = 0 ] && [ "$(jget "$js" .foreign)" = 0 ]; then
      verdict ok "$arm: leg $i ($n$( [ "$i" = "$iC" ] && echo ", C")) holds every acknowledged write, 0..$last"
    else
      verdict bad "$arm: leg $i ($n$( [ "$i" = "$iC" ] && echo ", C")) does not hold acked 0..$last: $js"
    fi
  done <<<"$legs"

  if [ "$arm" = long ]; then
    if [ $dropped = yes ] && [ "$(jget "$at_drop" .top)" -ge 0 ] 2>/dev/null && [ "$(jget "$at_drop" .top)" -lt "$last" ]; then
      verdict ok "$arm: control: the cut dropped C, and C at the drop lacked acked writes $(( $(jget "$at_drop" .top) + 1 ))..$last"
    else
      verdict bad "$arm: control: the cut did not drop C with writes missing (dropped=$dropped, at drop: $at_drop): the drill cannot tell a leg that missed writes"
    fi
  fi

  kubectl -n "$NS" delete pod "writer-$arm" --wait=true --timeout=120s >/dev/null 2>&1 || true
  kubectl -n "$NS" delete pvc "$pvc" --wait=true --timeout=180s >/dev/null 2>&1 || true
}

step "drill setup (artifacts in $ART)"
docker image inspect "$IMG" >/dev/null 2>&1 || docker pull -q "$IMG" >/dev/null
kind load docker-image --name "$CLUSTER" "$IMG" >/dev/null 2>&1 || info "kind load failed: the nodes pull $IMG"
# Catch-up's epochs: the chart's default interval is 1800 s; a test cluster
# runs 30 (as the replica-rebuild suite does), restored after.
ctrl=$(kubectl -n flint-system get deploy -o json |
  jq -r '.items[] | select(.spec.selector.matchLabels.app == "flint-csi-controller") | .metadata.name' | head -1)
[ -n "$ctrl" ] || fail "no flint-csi-controller deployment"
cctr=$(kubectl -n flint-system get deploy "$ctrl" -o jsonpath='{.spec.template.spec.containers[*].name}' | tr ' ' '\n' | grep '^flint' | head -1)
ival=$(kubectl -n flint-system get deploy "$ctrl" -o json |
  jq -r --arg c "$cctr" '.spec.template.spec.containers[] | select(.name == $c) | .env[]? | select(.name == "FLINT_EPOCH_INTERVAL_SECS") | .value')
for v in FLINT_EPOCH_SCHEDULER FLINT_CATCHUP FLINT_HOT_REJOIN; do
  [ "$(kubectl -n flint-system get deploy "$ctrl" -o json | jq -r --arg c "$cctr" --arg v "$v" \
      '.spec.template.spec.containers[] | select(.name == $c) | .env[]? | select(.name == $v) | .value')" = enabled ] ||
    fail "$v is not enabled on the controller: the drill tests catch-up and hot rejoin"
done
if [ -z "$ival" ] || [ "$ival" -gt 60 ]; then
  info "FLINT_EPOCH_INTERVAL_SECS ${ival:-unset} -> 30 for the drill"
  kubectl -n flint-system set env "deploy/$ctrl" -c "$cctr" FLINT_EPOCH_INTERVAL_SECS=30 >/dev/null
  kubectl -n flint-system rollout status "deploy/$ctrl" --timeout=300s >/dev/null || fail "the controller did not roll"
  trap 'restore; kubectl -n flint-system set env "deploy/$ctrl" -c "$cctr" FLINT_EPOCH_INTERVAL_SECS='"${ival:-1800}"' >/dev/null 2>&1 || true' EXIT
fi
apply_drill_objects
for a in $ARMS; do
  case "$a" in
    short|long|kill|stage|stage2) drill_arm "$a" ;;
    *) fail "unknown arm $a" ;;
  esac
done
printf '\n%s\n' "$( [ "$failed" = 0 ] && echo "REPLICA DROP DRILL PASS" || echo "REPLICA DROP DRILL FAIL ($failed)")" | tee -a "$ART/verdicts.txt" >&2
[ "$failed" = 0 ]
