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
#     pause       the longest gap between acked commits from the upgrade's start to the end of
#                 the PAUSE WATCH is at most PAUSE_MAX (60 s), and a gap still open at the end of
#                 the watch fails (see MODES, pause). The move pauses the I/O once: 12 s on EC2
#                 (2026-12-14). The watch here starts at convergence and ends when pg-0's raid
#                 reads base=3/3 and a commit is acked after that, or PAUSE_MAX + PAUSE_WATCH
#                 (240 s) after convergence
#   At least 10 samples, or the redundancy checks would be vacuous (INVALID).
#
# THE CONTROL. UPGRADE_CONTROL=roller-off upgrades with maintenance.drainRoll.enabled=false: the
# DS becomes RollingUpdate and Kubernetes rolls every node on pod readiness, the consumer's too,
# without the drain or the barrier (the landmine maint_roll.rs exists for). Everything else runs
# as above, and the drill must FAIL on the pause: Kubernetes restarts pg-0's node's pod, its raid
# with it, and in relocate mode nothing rebuilds the raid before the detector, about 130 s after
# the agent starts. Its last log line before the verdict says whether the pause check failed. A
# control whose pause passes means the drill cannot see a node rolled under its consumer. Not the
# redundancy checks: on EC2 (2026-12-14) the raw roll took 114 s, faster than the record follows
# (3 in_sync in every sample), and the pause was still open when the campaign converged. That run
# killed the control only on the composition, read before the detector had repaired the raid: a
# timing, not a check. The gate never sets it.
#
# MODES. UPGRADE_MODE=relocate (the default) is the drill above. UPGRADE_MODE=converge adds
# --set maintenance.drainRoll.rollConsumerNodes=true --set maintenance.bootRepair.enabled=true
# (spdk-csi-driver/docs/roll-consumer-nodes.md): the roller rolls pg-0's node itself, after every
# other node, and the new node agent rebuilds the raid as soon as it starts. The criteria follow
# the DEPLOYED setting, not the variable: when the candidate's controller renders
# FLINT_MAINT_ROLL_CONSUMER_NODES (say, a gate run with the --set in GATE_UPGRADE_ARGS), the
# converge criteria apply whatever UPGRADE_MODE says. In place of "relocation" they are:
#     no refusal  END=full; no MaintenanceNodeRefused event and no "roll refuses" log line; the
#                 roller logged "rolling a consumer node" for pg-0's node, and no other node's
#                 pod was deleted after it (consumer nodes go last)
#     no loop     no node abandoned ("abandoning a drained node"); no node had two pods deleted;
#                 every csi-node pod's node rolled
#     in place    pg-0 never moved: same node, same pod uid, no restart
#     barrier     at pg-0's node's pod delete the record read 3 in_sync, and the last sample in
#                 the 20 s before it reads base=3/3 (the pause starts with every copy in sync).
#                 The in_sync part comes from two watches, the PV's record and the csi-node pods,
#                 ordered by resourceVersion (one etcd revision space): the 4.5 s sampler cannot
#                 judge it, the roller acting about 1 s after the last replica went in_sync
#                 (EC2 2026-12-14, the gate's stage 0: the sample before the delete read 2)
#     no copy     from that delete to the end, every sample reads 3 in_sync and a raid that is
#      lost       either gone (none) or whole (base=3/3). A 2-of-3 raid there would be the
#                 degradable assembly, which the boot repair never builds
#     boot repair the new pod on pg-0's node logged "Boot repair succeeded" for the volume, and
#                 the detector's "In-place repair succeeded" did not appear for it
#     pause       the longest gap between acked commits from 5 s before that delete to the end
#                 is at most PAUSE_MAX (60 s), and so is the whole campaign's. Why 60: the
#                 detector's repair cannot land sooner than about 120 s after the agent starts
#                 (two 60 s strikes, the first tick skipped). On EC2 (2026-12-14) the boot
#                 repair's pauses were 9, 7 and 7 s, the detector's 127 s (the control below);
#                 2.11 in the 1.67.0 gate: 138 s. The first bound, 120 s, cleared the detector by
#                 7 s: a faster detector would have passed the control. 60 s leaves both sides
#                 a wide margin, pod restart and image pull included.
#                 The summary breaks the pause down: delete -> agent start -> boot repair ->
#                 first commit after the gap. "The end" is the end of the PAUSE WATCH, not the
#                 campaign's convergence: the campaign converges when the new pod on pg-0's node
#                 is Ready, about 40 s after the delete, when the pause may not have ended or even
#                 begun (the old pod's spdk-tgt serves through its termination grace). So the
#                 drill keeps sampling until the I/O is back on a rebuilt raid (the new pod's agent
#                 up, its raid base=3/3, then a commit acked after that) or PAUSE_MAX + PAUSE_WATCH
#                 (240 s) past the delete. A pause still open at the end of the watch (no commit
#                 in its last 5 s) fails, however short the gap measured so far. The composition,
#                 the agent's log and the samples are all read after the watch.
# THE CONVERGE CONTROL. UPGRADE_CONTROL=no-boot-repair (converge only) sets bootRepair.enabled=
# false: the consumer node rolls and the detector's two strikes repair it. It must FAIL on the
# pause; its last log line before the verdict says whether the pause check failed. A control
# whose pause passes means the bound cannot tell the boot repair from the detector.
# Exit 0 PASS, 1 FAIL or INVALID. Last line: "DRILL-UPGRADE PASS|FAIL|INVALID <numbers>".
set -u
OUT=${1:?usage: drill-upgrade.sh <out-dir>}; mkdir -p "$OUT"
: "${UPGRADE_CHART:?UPGRADE_CHART=<chart .tgz>}" "${UPGRADE_FROM:?UPGRADE_FROM=<version>}" "${UPGRADE_TO:?UPGRADE_TO=<version>}"
UPGRADE_ARGS=${UPGRADE_ARGS:-}
CONTROL=${UPGRADE_CONTROL:-}
MODE=${UPGRADE_MODE:-relocate}
case "$MODE" in
  relocate|converge) ;;
  *) echo "UPGRADE_MODE=$MODE: relocate or converge" >&2; exit 1 ;;
esac
case "$CONTROL" in
  "") ;;
  roller-off)
    [ "$MODE" = relocate ] || { echo "UPGRADE_CONTROL=roller-off is a relocate-mode control" >&2; exit 1; }
    UPGRADE_ARGS="$UPGRADE_ARGS --set maintenance.drainRoll.enabled=false" ;;
  no-boot-repair)
    [ "$MODE" = converge ] || { echo "UPGRADE_CONTROL=no-boot-repair needs UPGRADE_MODE=converge" >&2; exit 1; } ;;
  *) echo "UPGRADE_CONTROL=$CONTROL: roller-off or no-boot-repair" >&2; exit 1 ;;
esac
if [ "$MODE" = converge ]; then
  BR=true; [ "$CONTROL" = no-boot-repair ] && BR=false
  UPGRADE_ARGS="$UPGRADE_ARGS --set maintenance.drainRoll.rollConsumerNodes=true --set maintenance.bootRepair.enabled=$BR"
fi
ROLL_BUDGET=${ROLL_BUDGET:-2400} MOVE_BUDGET=${MOVE_BUDGET:-600} CONVERGE_BUDGET=${CONVERGE_BUDGET:-1500} INSYNC_MAX=${INSYNC_MAX:-900}
PAUSE_MAX=${PAUSE_MAX:-60}
export RESULTS=${RESULTS:-$OUT/results.csv} ARTIFACTS=${ARTIFACTS:-$OUT/artifacts} BASELINE_DIR=${BASELINE_DIR:-$OUT/baseline}
HERE=$(cd "$(dirname "$0")/.." && pwd)
cd "$HERE" || exit 1
. ./lib.sh
PHASE_LABEL=${PHASE_LABEL:-0}; DRILL=U
RELEASE=${RELEASE:-flint-csi}

say() { echo "U $(date -u +%H:%M:%SZ) $*" | tee -a "$OUT/log"; }
BAD=""; bad() { say "CHECK FAILED: $*"; BAD="$BAD|$*"; }
SAMP_PID=""; CORDONED=""; WATCH_PIDS=""
kill_tree() { local c; for c in $(pgrep -P "$1" 2>/dev/null); do kill_tree "$c"; done; kill "$1" 2>/dev/null; }
cleanup() {
  [ -n "$SAMP_PID" ] && kill "$SAMP_PID" 2>/dev/null
  for p in $WATCH_PIDS; do kill_tree "$p"; done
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
on_off() {  # the settings' parse rule (maint_roll.rs, cutover.rs): enabled, true or 1, any case, is on
  case "$(printf '%s' "$1" | tr 'A-Z' 'a-z')" in enabled|true|1) echo on ;; *) echo off ;; esac
}
consumer_roll_setting() {  # FLINT_MAINT_ROLL_CONSUMER_NODES in the controller's template: on|off
  on_off "$(kubectl -n "$DRIVER_NS" get deploy flint-csi-controller -o json 2>/dev/null \
    | jq -r '[.spec.template.spec.containers[] | select(.name == "flint-csi-controller") | .env[]?
             | select(.name == "FLINT_MAINT_ROLL_CONSUMER_NODES") | .value] | first // ""')"
}
boot_repair_setting() {  # FLINT_DATA_PATH_BOOT_REPAIR in any container of the csi-node template: on|off
  on_off "$(kubectl -n "$DRIVER_NS" get ds flint-csi-node -o json 2>/dev/null \
    | jq -r '[(.spec.template.spec.initContainers // []) + .spec.template.spec.containers | .[] | .env[]?
             | select(.name == "FLINT_DATA_PATH_BOOT_REPAIR") | .value] | first // ""')"
}
ts_epoch() {  # RFC 3339 times on stdin (kubectl --timestamps, pod status), one per line -> epoch seconds
  python3 -c '
import sys, re, datetime
for l in sys.stdin:
    t = l.strip().replace("Z", "+00:00")
    if not t:
        continue
    m = re.match(r"^([^.]*\.)(\d+)(.*)$", t)   # nanoseconds: datetime keeps six digits
    if m:
        t = m.group(1) + m.group(2)[:6].ljust(6, "0") + m.group(3)
    try:
        print(int(datetime.datetime.fromisoformat(t).timestamp()))
    except ValueError:
        print("-")
'
}
roll_report() {  # <controller log, kubectl --timestamps> <consumer node>: what the roller did, key=value lines
  python3 - "$1" "$2" <<'PY'
import sys, re, datetime
log, consumer = sys.argv[1], sys.argv[2]
def ep(t):
    t = t.replace("Z", "+00:00")
    m = re.match(r"^([^.]*\.)(\d+)(.*)$", t)
    if m:
        t = m.group(1) + m.group(2)[:6].ljust(6, "0") + m.group(3)
    return int(datetime.datetime.fromisoformat(t).timestamp())
deletes, abandons, refusals = [], [], 0
for line in open(log, errors="replace"):
    ts, _, body = line.partition(" ")
    if "[MAINT]" not in body:
        continue
    try:
        t = ep(ts)
    except ValueError:
        continue
    node = re.search(r"\bnode=(\S+)", body)
    pod = re.search(r"\bpod=(\S+)", body)
    if "deleting csi-node pod" in body or "rolling a consumer node" in body:
        if node and pod:
            deletes.append((t, node.group(1), pod.group(1), "rolling a consumer node" in body))
    elif "abandoning a drained node" in body:
        abandons.append(node.group(1) if node else "?")
    elif "roll refuses" in body:
        refusals += 1
pods = {}
for t, n, p, c in deletes:
    pods.setdefault(n, set()).add(p)   # a delete retried after a failed tick names the same pod
cdel = [t for t, n, p, c in deletes if n == consumer and c]
plain = [t for t, n, p, c in deletes if n == consumer and not c]
later = [n for t, n, p, c in deletes if cdel and n != consumer and t > min(cdel)]
print("cdel=%s" % (min(cdel) if cdel else "-"))
print("cplain=%d" % len(plain))
print("after=%s" % (",".join(sorted(set(later))) or "-"))
print("rolled=%d" % len(pods))
print("nodes=%s" % (",".join(sorted(pods)) or "-"))
print("twice=%s" % (",".join("%s:%d" % (n, len(s)) for n, s in sorted(pods.items()) if len(s) > 1) or "-"))
print("abandons=%d" % len(abandons))
print("abandoned=%s" % (",".join(sorted(set(abandons))) or "-"))
print("refusals=%d" % refusals)
PY
}
kv() { sed -n "s/^$1=//p" "$2" | head -1; }  # <key> <file of key=value lines>
isnum() { case "$1" in ''|*[!0-9]*) return 1 ;; *) return 0 ;; esac; }  # a non-negative integer
last_ack() {  # epoch of the newest acked commit, or "-"
  timeout 15 kubectl exec -n "$NS" "$(load_pod)" -- sh -c 'tail -1 /acked/acked.log 2>/dev/null' \
    < /dev/null 2>/dev/null | awk 'NF {print $2; exit}' | grep . || echo -
}
stall_window() {  # <t_start> <t_end>: "<gap> <from> <to> <acks> <open>", the longest gap between acked
  # commits in the window, its two ends counted too: a pause that began before t_start or had not
  # ended by t_end is not missed (lib.sh's max_stall_* measure only between acks). <open> is the gap
  # still open at t_end: more than a few seconds and the I/O was not back by then
  kubectl exec -n "$NS" "$(load_pod)" -- sh -c "awk -v a=$1 -v b=$2 '\$2>=a && \$2<=b' /acked/acked.log" \
    < /dev/null 2>/dev/null \
    | awk -v a="$1" -v b="$2" '
        { g = $2 - (NR == 1 ? a : prev); if (g > max) { max = g; from = (NR == 1 ? a : prev); to = $2 }; prev = $2 }
        END { o = b - a; if (NR) { o = b - prev; if (o > max) { max = o; from = prev; to = b } }
              print max + 0, from + 0, to + 0, NR + 0, o + 0 }'
}
barrier_at() {  # <pv-watch.log> <pod-watch.log> <pod>: "<rv of its delete> <in_sync then> <s it had been so> <record events before>"
  # The delete is the first pod event with a deletionTimestamp; the record's state at it is the last
  # PV event with a smaller resourceVersion. "- - - 0": no delete seen; "<rv> - - 0": no record before it
  python3 - "$1" "$2" "$3" <<'PY'
import sys, json
pvl, podl, pod = sys.argv[1:4]
dl = None
for l in open(podl, errors="replace"):
    p = l.split()
    if len(p) >= 5 and p[2] == pod:
        try:
            dl = (int(p[1]), float(p[0]))
        except ValueError:
            continue
        break
if dl is None:
    print("- - - 0"); sys.exit()
rows = []
for l in open(pvl, errors="replace"):
    p = l.rstrip("\n").split(" ", 2)
    try:
        t, rv = float(p[0]), int(p[1])
        rs = json.loads(p[2]).get("replicas", []) if len(p) > 2 and p[2].strip() else []
    except (ValueError, IndexError, AttributeError):
        continue
    rows.append((rv, t, sum(1 for r in rs if r.get("sync_state") == "in_sync")))
n_at, run, nev = None, None, 0
for rv, t, n in sorted(set(rows)):
    if rv >= dl[0]:
        break
    if n != n_at:
        run = t
    n_at, nev = n, nev + 1
print("%d - - 0" % dl[0] if n_at is None else "%d %d %.1f %d" % (dl[0], n_at, dl[1] - run, nev))
PY
}
agent_started() {  # <pod>: epoch of the latest start among its node-agent containers, or "-"
  kubectl -n "$DRIVER_NS" get pod "$1" -o json 2>/dev/null \
    | jq -r '[.status.containerStatuses[]? | select(.name == "flint-csi-driver" or .name == "node-agent")
             | .state.running.startedAt // empty] | max // empty' | ts_epoch | head -1 | grep . || echo -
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
# the barrier's watches: every change of the PV's record and of a csi-node pod, each line the time
# seen and its resourceVersion (barrier_at orders the two streams by it)
stamp() { perl -MTime::HiRes=time -ne 'BEGIN { $| = 1 } printf "%.3f %s", time, $_'; }
( while :; do
    kubectl get pv "$PV" -w -o jsonpath='{.metadata.resourceVersion}{" "}{.metadata.annotations.disk\.chert\.us/replica-sync-state}{"\n"}' 2>/dev/null
    sleep 1
  done | stamp > "$OUT/pv-watch.log" ) &
WATCH_PIDS="$!"
( while :; do
    kubectl get pods -n "$DRIVER_NS" -l app=flint-csi-node -w \
      -o jsonpath='{.metadata.resourceVersion}{" "}{.metadata.name}{" "}{.spec.nodeName}{" "}{.metadata.deletionTimestamp}{"\n"}' 2>/dev/null
    sleep 1
  done | stamp > "$OUT/pod-watch.log" ) &
WATCH_PIDS="$WATCH_PIDS $!"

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
  say "CONTROL roller-off: FLINT_MAINT_DRAIN=$(roller_env), DS strategy $(strategy): Kubernetes rolls the fleet, pg-0's node too; this run must FAIL on the pause"
elif ! roller_on; then
  bad "the candidate turned the roller off (FLINT_MAINT_DRAIN=$(roller_env), DS strategy $(strategy))"; ROLL=no
fi
if [ -z "$NEW_HASH" ] || [ "$NEW_HASH" = "$PRE_HASH" ]; then
  bad "the csi-node template did not change (revision ${NEW_HASH:-none}): this upgrade exercised no roll"; ROLL=no
fi
# Which criteria apply is read off the cluster (see MODES).
CR=$(consumer_roll_setting); BRS=$(boot_repair_setting); CONVERGE=no
say "deployed: rollConsumerNodes=$CR bootRepair=$BRS (UPGRADE_MODE=$MODE)"
if [ "$CR" = on ]; then
  CONVERGE=yes
  [ "$MODE" = converge ] || say "the candidate rolls consumer nodes (FLINT_MAINT_ROLL_CONSUMER_NODES rendered): the converge criteria apply"
elif [ "$MODE" = converge ]; then
  bad "UPGRADE_MODE=converge, but the candidate's controller does not render FLINT_MAINT_ROLL_CONSUMER_NODES: the chart has no such setting, or the --set did not take"
fi
if [ "$CONTROL" = no-boot-repair ]; then
  [ "$BRS" = off ] || bad "CONTROL no-boot-repair, but the csi-node template renders FLINT_DATA_PATH_BOOT_REPAIR: the control is in the wrong configuration"
  say "CONTROL no-boot-repair: pg-0's node rolls and the detector's two strikes repair it; this run must FAIL on the pause"
elif [ $CONVERGE = yes ] && [ "$BRS" != on ]; then
  bad "the consumer node rolls without the boot repair (FLINT_DATA_PATH_BOOT_REPAIR not rendered): its pause is the detector's two minutes"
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
    # Converge: any refusal is a failure, and not every cause raises the event (a node abandoned
    # MAX_ABANDONS times is only logged). Stop on the log line instead of waiting out ROLL_BUDGET.
    if [ $CONVERGE = yes ] && [ $(( i % 6 )) = 0 ] && ctrl_log_since "$T0" | grep -q 'roll refuses'; then
      END=refused-log; break
    fi
    [ $(( i % 30 )) = 0 ] && say "campaign +$(( $(epoch) - T0 ))s: on the earlier revision: $(printf '%s\n' "$old" | awk 'NF{print $1}' | tr '\n' ' ')"
    sleep 10
  done
  T_CAMPAIGN=$(( $(epoch) - T0 ))
  cp "$OUT/fleet-now.tsv" "$OUT/fleet-campaign-end.tsv"
  case $END in
    full)    say "campaign converged at +${T_CAMPAIGN}s: every csi-node pod on $NEW_HASH, no refusal" ;;
    refused) say "campaign at +${T_CAMPAIGN}s: every pod but $REFUSED_NODE's on $NEW_HASH; the roller refused $REFUSED_NODE" ;;
    refused-log) bad "campaign at +${T_CAMPAIGN}s: the roller refused a node with rollConsumerNodes on: $(ctrl_log_since "$T0" | grep 'roll refuses' | tail -1 | sed 's/^[^[]*//' | cut -c1-220)" ;;
    *)       bad "campaign: not converged after ${ROLL_BUDGET}s (on the earlier revision: $(printf '%s\n' "$old" | awk 'NF{print $1}' | tr '\n' ' '); not Ready: $(printf '%s\n' "$unready" | awk 'NF{print $1}' | tr '\n' ' '))" ;;
  esac
  [ $CONVERGE = yes ] && [ "$END" = refused ] \
    && bad "the roller refused $REFUSED_NODE with rollConsumerNodes on (MaintenanceNodeRefused): $(ctrl_log_since "$T0" | grep 'roll refuses' | tail -1 | sed 's/^[^[]*//' | cut -c1-220)"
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

# ---- the pause watch (see MODES, pause; and the relocate pause criterion). In converge mode it
# runs from pg-0's node's delete, which came about 40 s before convergence; in relocate mode from
# convergence (a roller-off control's raw roll converges with pg-0's raid gone and its I/O
# hung). It ends when pg-0's raid reads base=3/3 (converge: in the new pod) and a commit is acked
# after that, or PAUSE_MAX + PAUSE_WATCH on. The sampler and the watches keep running through it.
PAUSE_WATCH=${PAUSE_WATCH:-240}
W_END=-; W_CDEL=-; W_FROM=-
if [ $T_FULL -ge 0 ]; then
  if [ $CONVERGE = yes ]; then
    ctrl_log_since "$T0" > "$OUT/controller-watch.log"
    roll_report "$OUT/controller-watch.log" "$PRE_NODE" > "$OUT/roll-report-watch.txt"
    W_CDEL=$(kv cdel "$OUT/roll-report-watch.txt")
    isnum "$W_CDEL" && W_FROM=$W_CDEL
  else
    W_FROM=$(epoch)
  fi
  if isnum "$W_FROM"; then
    W_DL=$(( W_FROM + PAUSE_MAX + PAUSE_WATCH )); W_SEEN=""; W_WHY="the watch ran out with the I/O not back on a whole raid"
    while [ "$(epoch)" -lt "$W_DL" ]; do
      W_NODE=$(pg_node); W_NEW=yes
      if [ $CONVERGE = yes ]; then
        W_TA=$(agent_started "$(csi_node_pod "$PRE_NODE")")
        isnum "$W_TA" && [ "$W_TA" -gt "$W_CDEL" ] || W_NEW=no
      fi
      if [ $W_NEW = yes ] && [ -n "$W_NODE" ] && [ "$(raid_base "$W_NODE")" = base=3/3 ]; then
        [ -n "$W_SEEN" ] || W_SEEN=$(epoch)
        W_LA=$(last_ack)
        if isnum "$W_LA" && [ "$W_LA" -gt "$W_SEEN" ]; then
          W_WHY="the I/O is back on a whole raid on $W_NODE (base=3/3 at +$(( W_SEEN - W_FROM ))s, a commit acked at +$(( W_LA - W_FROM ))s)"
          break
        fi
      fi
      sleep 5
    done
    W_END=$(epoch)
    say "pause watch: ended +$(( W_END - W_FROM ))s after $( [ $CONVERGE = yes ] && echo "pg-0's node's delete" || echo convergence ): $W_WHY"
  fi
fi
kill "$SAMP_PID" 2>/dev/null; wait "$SAMP_PID" 2>/dev/null; SAMP_PID=""
for p in $WATCH_PIDS; do kill_tree "$p"; done; WATCH_PIDS=""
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
ROLLED=$(grep -c -E 'deleting csi-node pod|rolling a consumer node' "$OUT/controller-maint.log")

# ---- converge: pg-0's node rolled in place (see MODES)
PAUSE=-1; R_AGENT=-; R_BR=-; R_BACK=-; R_DT=-
if [ $CONVERGE = yes ] && [ "$END" = full ]; then
  RR=$OUT/roll-report.txt
  roll_report "$OUT/controller.log" "$PRE_NODE" > "$RR"
  say "roller: $(tr '\n' ' ' < "$RR")"
  N_EV=$(refusals_since "$T0")
  [ "${N_EV:-0}" = 0 ] && [ "$(kv refusals "$RR")" = 0 ] \
    || bad "no refusal: ${N_EV:-?} MaintenanceNodeRefused event(s), $(kv refusals "$RR") 'roll refuses' log line(s)"
  [ "$(kv abandons "$RR")" = 0 ] || bad "no loop: the roller abandoned $(kv abandoned "$RR") ($(kv abandons "$RR") time(s)) with pg-0 never moving"
  [ "$(kv twice "$RR")" = - ] || bad "no loop: more than one pod deleted on a node in one campaign: $(kv twice "$RR")"
  [ "$(kv rolled "$RR")" = "$N_NODES" ] || bad "the roller deleted pods on $(kv rolled "$RR") of $N_NODES nodes ($(kv nodes "$RR"))"
  [ "$CONS_END" = "$PRE_NODE" ] && [ "$(pg_uid)" = "$PRE_UID" ] \
    || bad "in place: pg-0 moved or was replaced ($PRE_NODE -> ${CONS_END:-none}, uid $PRE_UID -> $(pg_uid))"
  T_CDEL=$(kv cdel "$RR")
  if ! isnum "$T_CDEL"; then
    bad "no refusal: no 'rolling a consumer node' line for $PRE_NODE: the roller did not roll pg-0's node itself ($(kv cplain "$RR") plain delete line(s) name it)"
  else
    R_CDEL=$(( T_CDEL - T0 ))
    say "the roller rolled pg-0's node $PRE_NODE at +${R_CDEL}s"
    [ "$(kv after "$RR")" = - ] || bad "order: pods on $(kv after "$RR") were deleted after pg-0's node's (consumer nodes go last)"
    CPOD=$(grep 'rolling a consumer node' "$OUT/controller.log" | grep -F "node=$PRE_NODE" | head -1 | sed -n 's/.* pod=\([^ ]*\).*/\1/p')
    read -r B_RV B_N B_SINCE B_EV <<EOF
$(barrier_at "$OUT/pv-watch.log" "$OUT/pod-watch.log" "${CPOD:-none}")
EOF
    if [ "${B_N:--}" = - ]; then
      bad "barrier: unobserved: the watches saw no delete of ${CPOD:-pg-0's node's pod} (rv ${B_RV:--}) or no record before it (pod-watch.log, pv-watch.log)"
    elif [ "$B_N" = 3 ]; then
      say "barrier: at the delete of $CPOD (rv $B_RV) the record read 3 in_sync, so for ${B_SINCE}s ($B_EV record events before it)"
    else
      bad "barrier: at the delete of $CPOD (rv $B_RV) the record read $B_N in_sync, so for ${B_SINCE}s: the pause began short of full redundancy"
    fi
    BS=$(awk -F'\t' -v c="$R_CDEL" 'NR > 1 && $1 < c && $1 >= c - 20' "$SAMP" | tail -1)
    if [ -z "$BS" ]; then
      bad "barrier: no sample in the 20 s before pg-0's node's delete: its composition is unobserved"
    elif [ "$(printf '%s' "$BS" | cut -f3)" = base=3/3 ]; then
      say "barrier: the last sample before the delete (+$(printf '%s' "$BS" | cut -f1)s) reads base=3/3 (in_sync $(printf '%s' "$BS" | cut -f5), sampled)"
    else
      bad "barrier: the last sample before pg-0's node's delete reads $(printf '%s' "$BS" | cut -f3): the raid was short a base"
    fi
    NA=$(awk -F'\t' -v c="$R_CDEL" 'NR > 1 && $1 >= c && $5 ~ /^[0-9]+$/' "$SAMP" | wc -l | tr -d ' ')
    awk -F'\t' -v c="$R_CDEL" 'NR > 1 && $1 >= c && (($5 ~ /^[0-9]+$/ && $5 != 3) || ($3 != "none" && $3 != "base=3/3"))' \
      "$SAMP" > "$OUT/lost-after-delete.tsv"
    if [ "${NA:-0}" -lt 5 ]; then
      bad "no copy lost: only ${NA:-0} readable samples after pg-0's node's delete"
    elif [ -s "$OUT/lost-after-delete.tsv" ]; then
      bad "no copy lost: $(wc -l < "$OUT/lost-after-delete.tsv" | tr -d ' ') sample(s) after pg-0's node's delete read fewer than 3 in_sync or a partial raid, first: $(head -1 "$OUT/lost-after-delete.tsv" | tr '\t' ' ') (lost-after-delete.tsv)"
    else
      say "no copy lost: $NA samples after the delete, each 3 in_sync with the raid gone or base=3/3"
    fi
    AP=$(csi_node_pod "$PRE_NODE")
    kubectl logs -n "$DRIVER_NS" "$AP" --all-containers --timestamps --tail=-1 2>/dev/null | deansi > "$OUT/agent-$PRE_NODE.log"
    BRL=$(grep 'Boot repair succeeded' "$OUT/agent-$PRE_NODE.log" | grep -F "volume_id=$PV" | head -1)
    DTL=$(grep 'In-place repair succeeded' "$OUT/agent-$PRE_NODE.log" | grep -F "volume_id=$PV" | head -1)
    T_AG=$(agent_started "$AP"); isnum "$T_AG" && R_AGENT=$(( T_AG - T_CDEL ))
    T_BR=$(printf '%s\n' "$BRL" | awk 'NF {print $1}' | ts_epoch); isnum "$T_BR" && R_BR=$(( T_BR - T_CDEL ))
    T_DT=$(printf '%s\n' "$DTL" | awk 'NF {print $1}' | ts_epoch); isnum "$T_DT" && R_DT=$(( T_DT - T_CDEL ))
    if [ "$CONTROL" = no-boot-repair ]; then
      say "CONTROL: $PV repaired by $( [ -n "$DTL" ] && echo "the detector at +${R_DT}s" || echo "neither path, per $AP's log")"
    else
      [ -n "$BRL" ] && say "boot repair: $PV rebuilt at +${R_BR}s after the delete (agent up at +${R_AGENT}s)" \
        || bad "boot repair: no 'Boot repair succeeded' for $PV in $AP's log (agent-$PRE_NODE.log)"
      [ -z "$DTL" ] || bad "boot repair: the detector repaired $PV at +${R_DT}s: the boot repair left it to the two-strike path"
    fi
    P_END=$W_END; isnum "$P_END" || P_END=$(epoch)
    read -r PAUSE P_FROM P_TO P_N P_OPEN <<EOF
$(stall_window $(( T_CDEL - 5 )) "$P_END")
EOF
    if ! isnum "${P_N:-}" || [ "$P_N" -lt 2 ]; then
      PAUSE=-1; bad "pause: ${P_N:-no} acked commit(s) read from 5 s before the delete on: the pause is unmeasured"
    elif ! isnum "${P_OPEN:-}" || [ "$P_OPEN" -gt 5 ]; then
      bad "pause: the I/O was not back at +$(( P_END - T_CDEL ))s, the end of the watch: no commit acked in its last ${P_OPEN:-?}s (agent up +${R_AGENT}s, boot repair +${R_BR}s, detector +${R_DT}s)"
    else
      R_BACK=$(( P_TO - T_CDEL ))
      if [ "$PAUSE" -le "$PAUSE_MAX" ]; then
        say "pause: ${PAUSE}s (bound ${PAUSE_MAX}s): delete +0, agent up +${R_AGENT}s, boot repair +${R_BR}s, first commit after the gap +${R_BACK}s"
      else
        bad "pause: ${PAUSE}s, over PAUSE_MAX=${PAUSE_MAX}s (delete +0, agent up +${R_AGENT}s, boot repair +${R_BR}s, detector +${R_DT}s, first commit after the gap +${R_BACK}s)"
      fi
    fi
  fi
  [ "${STALL:-0}" -le "$PAUSE_MAX" ] 2>/dev/null \
    || bad "stall: the campaign's longest commit gap is ${STALL}s, over PAUSE_MAX=${PAUSE_MAX}s"
elif [ $CONVERGE = yes ]; then
  say "converge criteria not evaluated: the campaign ended ${END:-unconverged} (already a failed check)"
fi

# ---- relocate: the pause over the whole campaign (see the relocate pause criterion)
if [ $CONVERGE = no ] && [ $T_FULL -ge 0 ]; then
  P_END=$W_END; isnum "$P_END" || P_END=$(epoch)
  read -r PAUSE P_FROM P_TO P_N P_OPEN <<EOF
$(stall_window "$T0" "$P_END")
EOF
  if ! isnum "${P_N:-}" || [ "$P_N" -lt 2 ]; then
    PAUSE=-1; bad "pause: ${P_N:-no} acked commit(s) from the upgrade's start on: the pause is unmeasured"
  elif ! isnum "${P_OPEN:-}" || [ "$P_OPEN" -gt 5 ]; then
    bad "pause: the I/O was not back at +$(( P_END - T0 ))s, the end of the watch: no commit acked in its last ${P_OPEN:-?}s (the gap from +$(( P_FROM - T0 ))s)"
  elif [ "$PAUSE" -le "$PAUSE_MAX" ]; then
    say "pause: ${PAUSE}s (bound ${PAUSE_MAX}s), the longest commit gap from the upgrade's start to the end of the watch: +$(( P_FROM - T0 ))s to +$(( P_TO - T0 ))s"
  else
    bad "pause: ${PAUSE}s, over PAUSE_MAX=${PAUSE_MAX}s: no commit acked from +$(( P_FROM - T0 ))s to +$(( P_TO - T0 ))s"
  fi
fi
if [ "$CONTROL" = roller-off ]; then
  case "$BAD" in
    *"|pause:"*) say "CONTROL roller-off: the pause check FAILED, as it must" ;;
    *)           say "CONTROL roller-off: the pause check PASSED: the drill cannot see a node rolled under its consumer" ;;
  esac
fi
if [ "$CONTROL" = no-boot-repair ]; then
  case "$BAD" in
    *"|pause:"*) say "CONTROL no-boot-repair: the pause check FAILED, as it must" ;;
    *)           say "CONTROL no-boot-repair: the pause check PASSED: the bound cannot tell the boot repair from the detector" ;;
  esac
fi

NUM="${CONTROL:+control=$CONTROL }mode=$( [ $CONVERGE = yes ] && echo converge || echo relocate ) from=$UPGRADE_FROM to=$UPGRADE_TO end=${END:-none} refused=${REFUSED_NODE:-none} moved_to=${MOVED_TO:-none} helm=+${T_UP}s campaign=+${T_CAMPAIGN}s move=${T_MOVE}s converged=+${T_FULL}s in_sync=+${T_INSYNC}s drains=$DRAINS rolled=$ROLLED min_in_sync=$MIN_SYNC unfenced=$UNFENCED samples=$NSAMP stall=${STALL}s"
NUM="$NUM pause=${PAUSE}s"
[ $CONVERGE = yes ] && NUM="$NUM agent_up=+${R_AGENT}s boot_repair=+${R_BR}s detector=+${R_DT}s io_back=+${R_BACK}s"
NUM="$NUM watch=+$( isnum "$W_END" && isnum "$W_FROM" && echo $(( W_END - W_FROM )) || echo - )s"
say "$NUM"
EXPECT_RESCHEDULE=$ER READY_TIMEOUT=300 NOTES="upgrade $UPGRADE_FROM->$UPGRADE_TO end=${END:-none} converged=+${T_FULL}s stall=${STALL}s min_in_sync=$MIN_SYNC" \
  ./verify-drill.sh "$PHASE_LABEL" "$DRILL" "$T0" > "$OUT/verify.log" 2>&1
V=$(python3 -c 'import csv,sys; r=list(csv.reader(open(sys.argv[1]))); print(r[-1][13] if len(r) > 1 and len(r[-1]) > 13 else "NONE")' "$RESULTS" 2>/dev/null)
[ "$V" = PASS ] || bad "verify-drill.sh: ${V:-NONE} ($(grep -E '^✗|FAIL' "$OUT/verify.log" | tail -1 | cut -c1-160))"

if [ -z "$BAD" ]; then echo "DRILL-UPGRADE PASS $NUM verify=$V" | tee -a "$OUT/log"; exit 0; fi
echo "DRILL-UPGRADE FAIL $NUM verify=${V:-NONE} failed:${BAD}" | tee -a "$OUT/log"; exit 1
