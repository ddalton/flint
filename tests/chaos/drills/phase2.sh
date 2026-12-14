#!/usr/bin/env bash
# Phase 2 drills — RWO, numReplicas=2 (harness on SC=flint-r2). One drill per
# invocation, same conventions as phase1.sh:
#
#   AWS_PROFILE=rolesanywhere KUBECONFIG=... ./phase2.sh 2.1
#
# The Phase-2 regression subset (1.2/1.3/1.4/1.6/1.9/1.10) reuses phase1.sh:
#   PHASE_LABEL=2 ./drills/phase1.sh 1.4
#
# New drills here:
#   2.1  csi-node POD delete on the REMOTE-leg node → degraded serve,
#        I/O uninterrupted (leaves the volume degraded: orchestrators are
#        default-off, so 2.5/2.6 chain onto this degraded state)
#   2.2a spdk-tgt PROCESS kill on the RAID-host node → repair_data_path
#        in-place reassembly (the v1.15.0-validated vector); needs both legs
#   2.2b csi-node POD delete on the RAID-host node → expected F8
#        reproduction on r2 (records blast radius; recovery = consumer bounce)
#   2.3  remote-leg NODE kill (kubelet stop + oos taint sim) → pod untouched
#   2.4 ☠ REAL terminate of pg's node + taint → reschedule served from the
#        surviving replica, ZERO lost acked writes (run supervised)
#   2.5  cross-node migration while degraded (run after 2.1)
#   2.6  churn ×10 while degraded (run after 2.1/2.5)
#   2.7  r3: kill BOTH remote legs simultaneously (needs r3 harness)
#   2.8 ☠ U11: terminate + delete the REMOTE-leg node → live replica
#        re-placement + full rebuild to in_sync (consumes a node)
#   2.9  F11: destroy the remote leg's lvstore → detection (3×60s) +
#        in-place re-init + catch-up rebuild to in_sync
#   2.10 v1.21.0 online expansion under writes (multi-replica fan-out;
#        run again after 2.1 to prove the degraded-refusal belt)
#   2.11 ALL-AT-ONCE: kill EVERY replica node's csi-node pod INCLUDING the
#        raid host's, simultaneously — 2.7 without its raid-host exclusion.
#        The supported all-at-once upgrade recipe in drill form: all-at-once
#        should be the CORRECTNESS-SAFEST path (no leg goes Stale because
#        nobody takes writes another misses), so the oracles are that
#        degraded-direct and acked-tail-risk NEVER appear at ANY sample.
#        Crosses the F62 shape on purpose — the raid host's tgt death
#        destroys the composition with `staged` still set, so the periodic
#        strike repair is the only inverse and recovery is MINUTES.
#   2.12 RAID-host spdk-tgt restart, then a remote leg black-holed: the raid
#        drops it inside the stall budget (the dead-target timeouts survive
#        the restart; 1.61.3-rc1's P4)
#   2.13 a BLOCK-mode volume (its own raw writer, not pg) through a RAID-host
#        spdk-tgt kill: repaired in place, no pod restart, every acked write
#        reads back (1.61.3's block repair)
#   2.14 the consumer partitioned off the network (iptables on the node,
#        self-healing timer): pg moves, the old raid acknowledges nothing, and
#        the old node's leg returns only through a rebuild
set -uo pipefail
cd "$(dirname "$0")/.."
. ./lib.sh

DRILL=${1:?drill id, e.g. 2.1}
PHASE_LABEL=${PHASE_LABEL:-2}

# ---- r2 topology helpers -----------------------------------------------

spdk_rpc() { # <node> <rpc args...> — spdk RPC via the node's spdk-tgt container
  local pod; pod=$(csi_node_pod "$1"); shift
  [ -n "$pod" ] || return 1
  kubectl exec -n "$DRIVER_NS" "$pod" -c spdk-tgt -- sh -c \
    "rpc.py $* 2>/dev/null || /usr/local/scripts/rpc.py $* 2>/dev/null || python3 /usr/local/scripts/rpc.py $* 2>/dev/null"
}

replica_nodes() { # <pv> — nodes whose spdk-tgt holds an lvol bdev for this PV
  local n hits
  for n in $(worker_nodes); do
    # grep -c, NOT grep -q — the lib.sh single_orchestrator rule applies
    # verbatim here: -q exits on the first match, `kubectl exec` takes
    # SIGPIPE, and `set -o pipefail` (top of this file) then reports the
    # whole pipeline failed, so the leg is silently dropped. It is a RACE
    # against kubectl's write, so it under-reports intermittently — which
    # reads as "the volume lost a leg" and fired 2.11's >=2 guard on a
    # cluster whose raid was demonstrably online base=2/2. Count instead:
    # counting consumes the stream, so there is no early exit to race.
    hits=$(spdk_rpc "$n" bdev_get_bdevs 2>/dev/null | grep -c "$1")
    [ "${hits:-0}" -gt 0 ] && echo "$n"
  done
}

controller_log_since() { # <t0> — controller (driver) log lines since t0
  # The claim registry and catch-up orchestrator are CONTROLLER-side, so the
  # F48 signatures live here, not in the per-node csi-node logs.
  local t; t=$(rfc3339 "$1")
  kubectl logs -n "$DRIVER_NS" -l app=flint-csi-controller --all-containers \
    --since-time="$t" --tail=-1 2>/dev/null \
    || kubectl logs -n "$DRIVER_NS" \
         "$(kubectl get pod -n "$DRIVER_NS" -o name 2>/dev/null | grep -m1 controller)" \
         --all-containers --since-time="$t" --tail=-1 2>/dev/null
}

raid_summary() { # <node> — compact raid bdev state on the node
  spdk_rpc "$1" bdev_raid_get_bdevs all 2>/dev/null \
    | jq -r '.[] | .name + " state=" + .state + " base=" + ((.base_bdevs_list // []) | map(select(.is_configured)) | length | tostring) + "/" + (.num_base_bdevs | tostring)' 2>/dev/null
}

raid_ident() { # <node> — "<uuid> <state> <configured>" of the raid raid_summary lists first
  spdk_rpc "$1" bdev_raid_get_bdevs all 2>/dev/null \
    | jq -r '.[0] // empty | (.uuid // "?") + " " + .state + " " + ((.base_bdevs_list // []) | map(select(.is_configured)) | length | tostring)' 2>/dev/null
}

short_latch() { # <reading> <pre-kill uuid> <members> — prints the reading when it is a
  # raid CREATED AFTER the kill (another uuid), online, holding fewer legs than the volume has
  set -- $1 "$2" "$3"   # uuid state configured pre members
  [ $# -eq 5 ] || return 0
  [ "$1" != "$4" ] && [ "$2" = online ] && [ "$3" -lt "$5" ] && echo "$1 online $3/$5"
  return 0
}

ssm_sh() { # <instance-id> <shell command> — one command, sent as JSON so
  # quotes, commas and semicolons arrive as written (ssm_run's shorthand
  # `commands=...` splits on commas)
  aws ssm send-command --region "$AWS_REGION" --instance-ids "$1" \
    --document-name AWS-RunShellScript --parameters "$(jq -cn --arg c "$2" '{commands: [$c]}')" \
    --query 'Command.CommandId' --output text
}

spdk_restarts() { # <node> — spdk-tgt is a native-sidecar INIT container
  kubectl get pod -n "$DRIVER_NS" "$(csi_node_pod "$1")" \
    -o jsonpath='{.status.initContainerStatuses[?(@.name=="spdk-tgt")].restartCount}' 2>/dev/null
}

wait_acks_fresh() { # [budget_s] — until the ledger acks something NEWER than T0
  local budget=${1:-180} last now i
  for i in $(seq 1 $(( budget / 5 ))); do
    last=$(timeout 15 kubectl exec -n "$NS" "$(load_pod)" -- sh -c 'tail -1 /acked/acked.log 2>/dev/null' | awk '{print $2}')
    now=$(epoch)
    [ -n "$last" ] && [ "$last" -gt "${T0:-0}" ] && [ $(( now - last )) -lt 5 ] && return 0
    sleep 5
  done
  return 1
}

pre_r2() {
  need_env
  harness_healthy
  PRE_NODE=$(pg_node); PRE_UID=$(pg_uid); PRE_RESTARTS=$(pg_restarts)
  PRE_ORPHANS=$(orphan_data_paths | grep -c . || true)
  PV=$(pg_pv)
  RAID_HOST=$PRE_NODE
  REMOTE=$(replica_nodes "$PV" | grep -v "^$RAID_HOST$" | head -1)
  export PRE_NODE PRE_UID PRE_RESTARTS PRE_ORPHANS PV RAID_HOST REMOTE
  T0=$(epoch)
  step "T0=$T0 pg-0 on $RAID_HOST (pv ${PV:0:24}…, remote leg: ${REMOTE:-NONE-FOUND})"
  step "raid state pre: $(raid_summary "$RAID_HOST" | head -2)"
}

verify() { ./verify-drill.sh "$PHASE_LABEL" "$DRILL" "$T0"; }

evict_load_from() { # <node...> — the ledger oracle must survive the drill.
  # 2u/2.3 blinded itself: pg-load sat on the remote-leg node, the node
  # kill took acked.log (the loss ground truth) with it, and with every
  # other node cordoned/anti-affine the oracle went Pending. Relocate it
  # off the target nodes BEFORE the drill.
  local lp ln n hit=""
  lp=$(load_pod); [ -n "$lp" ] || return 0
  ln=$(kubectl get pod -n "$NS" "$lp" -o jsonpath='{.spec.nodeName}' 2>/dev/null)
  for n in "$@"; do [ "$ln" = "$n" ] && hit=1; done
  [ -n "$hit" ] || return 0
  note "ledger oracle on drill-target $ln — relocating (acked.log must survive)"
  for n in "$@"; do kubectl cordon "$n" >/dev/null 2>&1; done
  kubectl delete pod -n "$NS" "$lp" --wait=false
  # The old pod stays phase=Running through graceful termination and
  # load_pod happily returns it — wait for it to be GONE first, or the
  # "relocation" reports the terminating pod on the doomed node.
  kubectl wait --for=delete pod -n "$NS" "$lp" --timeout=120s >/dev/null 2>&1
  local i
  for i in $(seq 1 24); do
    lp=$(load_pod); [ -n "$lp" ] && break; sleep 5
  done
  for n in "$@"; do kubectl uncordon "$n" >/dev/null 2>&1; done
  [ -n "$lp" ] || fail "load pod never came back after relocation"
  ok "oracle relocated to $(kubectl get pod -n "$NS" "$lp" -o jsonpath='{.spec.nodeName}')"
}

CORDONED=""; TAINTED=""; DEAD_IID=""
restore() {
  set +e
  [ -n "$CORDONED" ] && kubectl uncordon "$CORDONED" >/dev/null 2>&1
  [ -n "$TAINTED" ] && untaint_oos "$TAINTED"
  [ -n "$DEAD_IID" ] && kubelet_start_ssm "$DEAD_IID"
}
trap restore EXIT

case "$DRILL" in

2.1) # remote-leg csi-node POD delete → degraded serve, I/O uninterrupted
  pre_r2
  [ -n "$REMOTE" ] || fail "no remote replica node found for $PV"
  CNP=$(csi_node_pod "$REMOTE")
  kubectl delete pod -n "$DRIVER_NS" "$CNP" --wait=false
  note "csi-node pod on remote leg $REMOTE deleted (raid host $RAID_HOST untouched)"
  # I/O must never stop: poll for 90s, assert continuous acking
  WORST=0
  for i in $(seq 1 18); do
    last=$(timeout 15 kubectl exec -n "$NS" "$(load_pod)" -- sh -c 'tail -1 /acked/acked.log 2>/dev/null' | awk '{print $2}')
    age=$(( $(epoch) - ${last:-0} ))
    [ "$age" -gt "$WORST" ] && WORST=$age
    sleep 5
  done
  [ "$WORST" -le 15 ] && ok "I/O uninterrupted through remote-leg loss (worst ack age ${WORST}s)" \
                      || note "I/O hiccup: worst ack age ${WORST}s"
  note "raid state post: $(raid_summary "$RAID_HOST" | head -2)"
  EXPECT_RESCHEDULE=none READY_TIMEOUT=60 \
    NOTES="remote-leg csi-node delete; worst_ack_age=${WORST}s; volume left DEGRADED" verify
  ;;

2.2a) # spdk-tgt PROCESS kill on RAID host → repair_data_path in-place
  pre_r2
  IID=$(instance_id_for_node "$RAID_HOST")
  [ -n "$IID" ] || fail "no instance id for $RAID_HOST"
  SPDK_PRE=$(spdk_restarts "$RAID_HOST")
  ssm_run "$IID" "pkill -9 -f /usr/local/bin/spdk_tgt" >/dev/null
  note "spdk-tgt SIGKILL on RAID host $RAID_HOST"
  for i in $(seq 1 24); do
    [ "$(spdk_restarts "$RAID_HOST")" != "$SPDK_PRE" ] && break; sleep 5
  done
  [ "$(spdk_restarts "$RAID_HOST")" != "$SPDK_PRE" ] || fail "spdk-tgt never restarted — kill failed?"
  ok "spdk-tgt container restarted"
  wait_acks_fresh 300 && T_RESUME=$(( $(epoch) - T0 )) || T_RESUME=-1
  [ "$T_RESUME" -ge 0 ] && ok "I/O resumed ${T_RESUME}s after kill (repair_data_path)" \
                        || note "I/O did NOT resume in 300s"
  note "raid state post: $(raid_summary "$RAID_HOST" | head -2)"
  EXPECT_RESCHEDULE=none READY_TIMEOUT=300 \
    NOTES="RAID-host spdk-tgt kill; io_resume=${T_RESUME}s; raid=$(raid_summary "$RAID_HOST" | head -1)" verify
  ;;

2.2b) # csi-node POD delete on RAID host → expected F8 on r2; recovery = bounce
  pre_r2
  CNP=$(csi_node_pod "$RAID_HOST")
  kubectl delete pod -n "$DRIVER_NS" "$CNP" --wait=false
  note "csi-node POD on RAID host $RAID_HOST deleted (F8 probe: expect no self-recovery)"
  # The old pod's tgt keeps serving through graceful termination (~30s) —
  # measuring acks from T0 races it (the first run recorded a bogus
  # "resumed 1s" while the kill hadn't landed). Outage starts when the
  # old pod is GONE; acks must be newer than that.
  kubectl wait --for=delete pod -n "$DRIVER_NS" "$CNP" --timeout=180s >/dev/null 2>&1
  T_GONE=$(epoch)
  note "old csi-node pod fully terminated at +$(( T_GONE - T0 ))s (outage starts)"
  kubectl wait --for=condition=Ready pod -l app=flint-csi-node -n "$DRIVER_NS" \
    --field-selector "spec.nodeName=$RAID_HOST" --timeout=180s >/dev/null 2>&1
  ORIG_T0=$T0; T0=$T_GONE
  RESUMED=0; wait_acks_fresh 300 && RESUMED=1
  T0=$ORIG_T0
  if [ "$RESUMED" = "1" ]; then
    T_RESUME=$(( $(epoch) - T0 ))
    ok "I/O resumed ${T_RESUME}s — BETTER than F8 predicts (r2 divergence, record it)"
    EXPECT_RESCHEDULE=none READY_TIMEOUT=120 NOTES="RAID-host csi-node POD delete: SELF-RECOVERED io_resume=${T_RESUME}s" verify
  else
    note "I/O dead at 300s — F8 reproduced on r2; recovering via consumer bounce"
    RUID=$(pg_uid)
    kubectl delete pod -n "$NS" $PG --grace-period=0 --force --wait=false
    wait_pod_replaced "$NS" $PG "$RUID" 600 || fail "bounce recovery failed"
    wait_acks_fresh 300 || fail "I/O never resumed after bounce"
    T_REC=$(( $(epoch) - T0 ))
    READY_TIMEOUT=120 NOTES="RAID-host csi-node POD delete: F8 reproduced on r2; recovery=consumer bounce, total ${T_REC}s" verify
  fi
  ;;

2.3) # remote-leg NODE kill (kubelet stop + oos taint) → pod untouched
  pre_r2
  [ -n "$REMOTE" ] || fail "no remote replica node found for $PV"
  evict_load_from "$REMOTE"
  IID=$(instance_id_for_node "$REMOTE")
  [ -n "$IID" ] || fail "no instance id for $REMOTE"
  kubelet_stop "$REMOTE"; DEAD_IID="$IID"
  wait_node_notready "$REMOTE" 180 || fail "remote node never NotReady"
  taint_oos "$REMOTE"; TAINTED="$REMOTE"
  note "remote node $REMOTE dead+tainted; watching I/O for 120s"
  WORST=0
  for i in $(seq 1 24); do
    last=$(timeout 15 kubectl exec -n "$NS" "$(load_pod)" -- sh -c 'tail -1 /acked/acked.log 2>/dev/null' | awk '{print $2}')
    age=$(( $(epoch) - ${last:-0} ))
    [ "$age" -gt "$WORST" ] && WORST=$age
    sleep 5
  done
  [ "$WORST" -le 30 ] && ok "I/O rode through remote node death (worst ack age ${WORST}s)" \
                      || note "I/O impact: worst ack age ${WORST}s"
  EXPECT_RESCHEDULE=none READY_TIMEOUT=60 \
    NOTES="remote-leg node kill (sim): worst_ack_age=${WORST}s" verify
  untaint_oos "$REMOTE"; TAINTED=""
  kubelet_start_ssm "$IID"; DEAD_IID=""
  wait_node_ready "$REMOTE" 300 && ok "remote node restored" || note "remote node not Ready — check kubelet"
  ;;

2.4) # ☠ REAL terminate of pg's node — the headline r2 drill (run supervised)
  pre_r2
  IID=$(instance_id_for_node "$RAID_HOST")
  [ -n "$IID" ] || fail "no instance id for $RAID_HOST"
  aws ec2 terminate-instances --region "$AWS_REGION" --instance-ids "$IID" >/dev/null
  note "TERMINATED $IID ($RAID_HOST) — data must survive on $REMOTE"
  wait_node_notready "$RAID_HOST" 300
  T_NOTREADY=$(( $(epoch) - T0 ))
  taint_oos "$RAID_HOST"; TAINTED="$RAID_HOST"
  wait_pod_replaced "$NS" $PG "$PRE_UID" 600 || fail "replacement never Ready after taint"
  wait_acks_fresh 300 && T_RESUME=$(( $(epoch) - T0 )) || T_RESUME=-1
  EXPECT_RESCHEDULE=cross READY_TIMEOUT=60 \
    NOTES="r2 NODE TERMINATE: notready=${T_NOTREADY}s io_resume=${T_RESUME}s served from surviving replica" verify
  untaint_oos "$RAID_HOST"; TAINTED=""
  kubectl delete node "$RAID_HOST" >/dev/null 2>&1
  note "NEXT: scale a replacement worker via trove; volume now single-replica"
  ;;

2.5) # cross-node migration while degraded (run after 2.1)
  pre_r2
  kubectl cordon "$PRE_NODE" >/dev/null; CORDONED="$PRE_NODE"
  kubectl delete pod -n "$NS" $PG --wait=false
  wait_pod_replaced "$NS" $PG "$PRE_UID" 400 || fail "replacement never Ready"
  kubectl uncordon "$PRE_NODE" >/dev/null; CORDONED=""
  NEW_HOST=$(pg_node)
  note "raid state on new host $NEW_HOST: $(raid_summary "$NEW_HOST" | head -2)"
  EXPECT_RESCHEDULE=cross NOTES="cross-node migration while DEGRADED" verify
  ;;

2.6) # churn ×10 while degraded
  pre_r2
  for i in $(seq 1 10); do
    CUR_NODE=$(pg_node); CUR_UID=$(pg_uid); C0=$(epoch)
    if [ $(( i % 2 )) -eq 0 ]; then
      kubectl cordon "$CUR_NODE" >/dev/null; CORDONED="$CUR_NODE"
    fi
    kubectl delete pod -n "$NS" $PG --wait=false
    wait_pod_replaced "$NS" $PG "$CUR_UID" 300 || fail "cycle $i: replacement never Ready"
    [ -n "$CORDONED" ] && { kubectl uncordon "$CORDONED" >/dev/null; CORDONED=""; }
    note "cycle=$i mode=$([ $(( i % 2 )) -eq 0 ] && echo cross || echo same) secs=$(( $(epoch) - C0 )) node=$(pg_node)"
  done
  TOT_GM=0
  for n in $(worker_nodes); do TOT_GM=$(( TOT_GM + $(globalmounts "$n") )); done
  N_VA=$(kubectl get volumeattachments --no-headers 2>/dev/null | wc -l | tr -d ' ')
  [ "$TOT_GM" -eq 1 ] || note "LEAK? total globalmounts=$TOT_GM (want 1)"
  [ "$N_VA" -eq 1 ] || note "LEAK? volumeattachments=$N_VA (want 1)"
  NOTES="churn x10 degraded; tot_gm=$TOT_GM vas=$N_VA" verify
  ;;

2.7) # r3: kill BOTH remote legs simultaneously → serve continues on the
     # single local leg; both legs must re-join (survivable reconnect)
  pre_r2
  REMOTES=$(replica_nodes "$PV" | grep -v "^$RAID_HOST$")
  N_REMOTES=$(echo "$REMOTES" | grep -c .)
  [ "$N_REMOTES" -ge 2 ] || fail "need >=2 remote legs (r3 harness) — found $N_REMOTES"
  # No oracle relocation: 2.7 deletes csi-node PODS only — pg-load is not
  # a storage consumer and survives; cordoning every remote on a tight
  # fleet strands the oracle instead (nvmeof r3 run).
  for r in $REMOTES; do
    CNP=$(csi_node_pod "$r")
    kubectl delete pod -n "$DRIVER_NS" "$CNP" --wait=false
    note "csi-node pod on remote leg $r deleted"
  done
  WORST=0
  for i in $(seq 1 24); do
    last=$(timeout 15 kubectl exec -n "$NS" "$(load_pod)" -- sh -c 'tail -1 /acked/acked.log 2>/dev/null' | awk '{print $2}')
    age=$(( $(epoch) - ${last:-0} ))
    [ "$age" -gt "$WORST" ] && WORST=$age
    sleep 5
  done
  [ "$WORST" -le 30 ] && ok "I/O rode through DOUBLE remote-leg loss (worst ack age ${WORST}s)" \
                      || note "I/O impact: worst ack age ${WORST}s"
  note "raid state post: $(raid_summary "$RAID_HOST" | head -2)"
  EXPECT_RESCHEDULE=none READY_TIMEOUT=60 \
    NOTES="r3 DOUBLE remote-leg kill; worst_ack_age=${WORST}s; raid=$(raid_summary "$RAID_HOST" | head -1)" verify
  ;;

2.8) # ☠ U11: REAL terminate of the REMOTE-leg node + Node delete → the
     # controller re-places the leg on a healthy node and rebuilds
     # redundancy LIVE (raid keeps serving degraded; pg never restarts).
     # Consumes a node — run on a fleet with a spare storage node.
  pre_r2
  # Never a control-plane node: pre_r2 takes the first replica node that is not the
  # raid host, and a gate cluster's CP is a storage node too, so terminating "the
  # remote leg" could take the cluster down. Another remote leg always exists (r3).
  CPN=$(kubectl get nodes -l node-role.kubernetes.io/control-plane -o jsonpath='{range .items[*]}{.metadata.name}{"\n"}{end}' 2>/dev/null)
  if [ -n "$CPN" ] && [ -n "$REMOTE" ] && echo "$CPN" | grep -qxF "$REMOTE"; then
    REMOTE=$(replica_nodes "$PV" | grep -v "^$RAID_HOST$" | grep -vxF "$CPN" | head -1)
    note "the first remote leg is a control-plane node: the remote leg is ${REMOTE:-NONE} instead"
  fi
  [ -n "$REMOTE" ] || fail "no remote leg found"
  evict_load_from "$REMOTE"
  IID=$(instance_id_for_node "$REMOTE")
  [ -n "$IID" ] || fail "no instance id for $REMOTE"
  OVR_PRE=$(kubectl get pv "$PV" -o jsonpath='{.metadata.annotations.disk\.chert\.us/replicas-override}' 2>/dev/null)
  [ -z "$OVR_PRE" ] || note "override already present pre-drill (prior replacement)"
  aws ec2 terminate-instances --region "$AWS_REGION" --instance-ids "$IID" >/dev/null
  note "TERMINATED $IID ($REMOTE) — remote leg permanently lost"
  wait_node_notready "$REMOTE" 300
  kubectl delete node "$REMOTE" >/dev/null 2>&1
  T_NODEGONE=$(( $(epoch) - T0 ))
  note "Node object deleted at ${T_NODEGONE}s — U11 trigger armed (catch-up tick 60s)"
  T_SWAP=-1; NEW_NODE=""
  for i in $(seq 1 60); do
    OVR=$(kubectl get pv "$PV" -o jsonpath='{.metadata.annotations.disk\.chert\.us/replicas-override}' 2>/dev/null)
    if [ -n "$OVR" ] && [ "$OVR" != "$OVR_PRE" ]; then
      T_SWAP=$(( $(epoch) - T0 ))
      NEW_NODE=$(echo "$OVR" | jq -r '.[].node_name' 2>/dev/null | grep -v "^$RAID_HOST$" | head -1)
      break
    fi
    sleep 10
  done
  [ "$T_SWAP" -ge 0 ] || fail "replicas-override never appeared — U11 did not fire"
  ok "identity swapped to ${NEW_NODE:-?} at ${T_SWAP}s"
  T_SYNC=-1; ST=""
  for i in $(seq 1 120); do
    REC=$(kubectl get pv "$PV" -o jsonpath='{.metadata.annotations.disk\.chert\.us/replica-sync-state}' 2>/dev/null)
    ST=$(echo "$REC" | jq -r --arg n "$NEW_NODE" '.replicas[] | select(.node_name==$n) | .sync_state' 2>/dev/null | head -1)
    [ "$ST" = "in_sync" ] && { T_SYNC=$(( $(epoch) - T0 )); break; }
    sleep 10
  done
  if [ "$T_SYNC" -ge 0 ]; then
    ok "replacement leg in_sync at ${T_SYNC}s — redundancy restored LIVE (no restage)"
  else
    note "replacement leg NOT in_sync after 20min (state: ${ST:-unknown}) — record + investigate"
  fi
  wait_acks_fresh 60 || note "acks not fresh at drill end"
  note "raid state post: $(raid_summary "$RAID_HOST" | head -2)"
  EXPECT_RESCHEDULE=none READY_TIMEOUT=60 \
    NOTES="U11 re-placement: node_gone=${T_NODEGONE}s swap=${T_SWAP}s in_sync=${T_SYNC}s new_node=${NEW_NODE:-?}" verify
  note "fleet is one storage node down — replace via trove before node-consuming drills"
  ;;

2.9) # F11: destroy the REMOTE leg's lvstore in place → the node agent
     # detects the lost store (3×60s strikes vs PV ground truth),
     # re-inits it (FLINT_STORE_REINIT default-on; all expecting volumes
     # multi-replica), and catch-up full-builds the leg back to in_sync.
     # Node survives; no operator action; oracle rides through degraded.
  pre_r2
  [ -n "$REMOTE" ] || fail "no remote leg found"
  evict_load_from "$REMOTE"
  LVS=$(kubectl get pv "$PV" -o json 2>/dev/null \
    | jq -r --arg n "$REMOTE" '(.metadata.annotations["disk.chert.us/replicas-override"] // .spec.csi.volumeAttributes["disk.chert.us/replicas"]) | fromjson | .[] | select(.node_name==$n) | .lvs_name' | head -1)
  [ -n "$LVS" ] || fail "no lvs_name for remote leg on $REMOTE"
  UUID_PRE=$(kubectl get pv "$PV" -o json 2>/dev/null \
    | jq -r --arg n "$REMOTE" '(.metadata.annotations["disk.chert.us/replicas-override"] // .spec.csi.volumeAttributes["disk.chert.us/replicas"]) | fromjson | .[] | select(.node_name==$n) | .lvol_uuid' | head -1)
  spdk_rpc "$REMOTE" bdev_lvol_delete_lvstore -l "$LVS" \
    || fail "could not delete lvstore $LVS on $REMOTE (drill needs direct RPC access)"
  note "lvstore $LVS on $REMOTE DESTROYED (F11 simulation: store gone, node alive)"
  T_REINIT=-1
  for i in $(seq 1 60); do  # detection needs 3 monitor ticks (~3-4min)
    if spdk_rpc "$REMOTE" bdev_lvol_get_lvstores 2>/dev/null | grep -q "\"$LVS\""; then
      T_REINIT=$(( $(epoch) - T0 )); break
    fi
    sleep 10
  done
  [ "$T_REINIT" -ge 0 ] || fail "store never re-initialized — F11 self-heal did not fire"
  ok "store re-initialized in place at ${T_REINIT}s"
  # F50 gate: a parked standby that flips to stale means a hot-rejoin
  # window opened on it (the intent write demotes standby BY DESIGN); the
  # leg bouncing standby→stale→standby repeatedly without ever reaching
  # in_sync is the F50 livelock (windows opened by one controller process
  # scrubbed mid-flight by another — the vestigial operator pod on runai).
  # Fail it BY NAME instead of timing out generically — a silent 15-min
  # timeout is what let F50 hide behind F48.
  T_SYNC=-1; ST=""; PREV_ST=""; F50_CYCLES=0
  for i in $(seq 1 90); do
    REC=$(kubectl get pv "$PV" -o jsonpath='{.metadata.annotations.disk\.chert\.us/replica-sync-state}' 2>/dev/null)
    ST=$(echo "$REC" | jq -r --arg n "$REMOTE" '.replicas[] | select(.node_name==$n) | .sync_state' 2>/dev/null | head -1)
    [ "$ST" = "in_sync" ] && { T_SYNC=$(( $(epoch) - T0 )); break; }
    if [ "$PREV_ST" = "standby" ] && [ "$ST" = "stale" ]; then
      F50_CYCLES=$(( F50_CYCLES + 1 ))
      note "standby→stale flip #$F50_CYCLES (a hot-rejoin window opened on the parked leg)"
      [ "$F50_CYCLES" -gt 2 ] && fail "F50: the leg is cycling standby→stale→standby ($F50_CYCLES windows opened, none landed) — admission windows are being destroyed mid-flight (docs/f50-hotrejoin-window-concurrency.md)"
    fi
    PREV_ST="$ST"
    sleep 10
  done
  if [ "$T_SYNC" -ge 0 ]; then
    ok "rebuilt leg in_sync at ${T_SYNC}s — store loss fully self-healed (window flips: $F50_CYCLES)"
  else
    note "rebuilt leg NOT in_sync after 15min (state: ${ST:-unknown}, window flips: $F50_CYCLES) — record + investigate"
  fi
  EV=$(kubectl get events -n default --field-selector reason=ReplicaStoreReinitialized --no-headers 2>/dev/null | grep -c . || true)
  [ "${EV:-0}" -ge 1 ] && ok "ReplicaStoreReinitialized event emitted" || note "no ReplicaStoreReinitialized event found"
  wait_acks_fresh 60 || note "acks not fresh at drill end"
  note "raid state post: $(raid_summary "$RAID_HOST" | head -2)"

  # ---- F48 gate (runah 2.9 run A) ---------------------------------------
  # Run A wedged this exact drill at 1/2 forever. Three signatures, each
  # tied to one fix in docs/f48-standby-rejoin-epoch-race.md:
  CLOG=$(controller_log_since "$T0")
  HEADINUSE=$(echo "$CLOG" | grep -c "ReplicaHeadInUse\|stale head is LIVE-CONSUMED" || true)
  ZOMBIE=$(echo "$CLOG" | grep -c "severing zombie consumer" || true)
  # fix 2: a resolver that finds no work must hand the reservation back, so
  # no maintainer should ever yield for more than about one 60s tick.
  MAXRES=$(echo "$CLOG" | grep -o "reserved_secs=[0-9]*" | cut -d= -f2 | sort -n | tail -1)
  MAXRES=${MAXRES:-0}
  RELEASED=$(echo "$CLOG" | grep -c "released its reservation" || true)
  # fix 3: the -32603 duplicate shape must be adopted, not fatal.
  EFDUP=$(echo "$CLOG" | grep -c "Unable to create subsystem" || true)

  [ "$ZOMBIE" = "0" ] \
    && note "no zombie consumers needed severing this run" \
    || ok "F48 fix 1 FIRED: severed $ZOMBIE zombie consumer(s) — pre-fix this run would have wedged at 1/2"
  [ "$MAXRES" -le 65 ] \
    && ok "no reservation starvation (max reserved_secs=${MAXRES}s, releases=$RELEASED)" \
    || note "RESERVATION STARVATION: a maintainer yielded up to ${MAXRES}s (releases=$RELEASED) — F48 fix 2 shape"
  [ "$EFDUP" = "0" ] \
    && ok "no E_f duplicate-create errors" \
    || note "E_f duplicate shape seen ${EFDUP}x — adopted if the rebuild still converged (F48 fix 3)"

  EXPECT_RESCHEDULE=none READY_TIMEOUT=60 \
    NOTES="F11 self-heal: reinit=${T_REINIT}s in_sync=${T_SYNC}s lvs=$LVS old_uuid=${UUID_PRE:0:8}; F48: head_in_use=$HEADINUSE zombies_severed=$ZOMBIE max_reserved=${MAXRES}s releases=$RELEASED efdup=$EFDUP" verify

  # THE F48 VERDICT: run A ended here with in_sync never reached, the raid
  # slot unconfigured, and the F36 defer looping on a zombie controller.
  [ "$T_SYNC" -ge 0 ] \
    || fail "2.9 FAIL (F48): the rebuilt leg never reached in_sync (state='${ST:-unknown}') — head_in_use=$HEADINUSE zombies_severed=$ZOMBIE max_reserved=${MAXRES}s; the volume is stuck degraded 1/2 with no self-heal"
  # NOT a hard gate: a high reserved_secs is only starvation if it BLOCKED the
  # rebuild, and the in_sync assertion above already proves it did not. A
  # resolver legitimately holding its reservation across a long catch-up shows
  # the same number, so failing on it alone red-flags healthy runs.
  [ "$MAXRES" -le 65 ] \
    || note "max reserved_secs=${MAXRES}s exceeded one tick (releases=$RELEASED) — benign here since the leg still reached in_sync, but worth a look if it grows"
  ;;

2.10) # v1.21.0 online expansion under writes (multi-replica RWO).
  # ACCEPTANCE for the expand fan-out (volume-expansion doc §2): patch the
  # PVC +1Gi while pg writes; the resizer→controller fan-out grows every
  # leg, SPDK propagates lvol→nvmf→bdev_nvme→raid automatically, kubelet's
  # NodeExpand passes the device-size guard and grows the fs. Assert the
  # END-TO-END truth (PVC status + df inside the consumer), not the plumbing.
  # Variant: run after 2.1 (degraded r2) — the expand must REFUSE (event
  # ExpandRefusedReplicasNotInSync, PVC stays pending, I/O unaffected) and
  # then complete on its own after the leg rejoins.
  pre_r2
  PGPVC=$(kubectl get pod -n "$NS" $PG -o json | jq -r '.spec.volumes[] | select(.persistentVolumeClaim) | .persistentVolumeClaim.claimName' | head -1)
  [ -n "$PGPVC" ] || fail "no PVC behind $PG"
  VOLNAME=$(kubectl get pod -n "$NS" $PG -o json | jq -r --arg c "$PGPVC" '.spec.volumes[] | select(.persistentVolumeClaim.claimName==$c) | .name')
  MP=$(kubectl get pod -n "$NS" $PG -o json | jq -r --arg v "$VOLNAME" '.spec.containers[0].volumeMounts[] | select(.name==$v) | .mountPath')
  DF_PRE=$(kubectl exec -n "$NS" $PG -- df -m "$MP" 2>/dev/null | awk 'NR==2{print $2}')
  SC=$(kubectl get pvc -n "$NS" "$PGPVC" -o jsonpath='{.spec.storageClassName}')
  [ "$(kubectl get sc "$SC" -o jsonpath='{.allowVolumeExpansion}' 2>/dev/null)" = "true" ] \
    || fail "SC $SC lacks allowVolumeExpansion:true — patch the SC first (the API refuses the PVC edit otherwise)"
  CUR=$(kubectl get pvc -n "$NS" "$PGPVC" -o jsonpath='{.status.capacity.storage}')
  case "$CUR" in *Gi) ;; *) fail "PVC capacity '$CUR' not in Gi — adjust the drill" ;; esac
  NEW="$(( ${CUR%Gi} + 1 ))Gi"
  step "expanding $PGPVC $CUR → $NEW under live writes (mount $MP, df_pre=${DF_PRE}M)"
  kubectl patch pvc -n "$NS" "$PGPVC" --type merge -p "{\"spec\":{\"resources\":{\"requests\":{\"storage\":\"$NEW\"}}}}" >/dev/null || fail "PVC patch refused"
  T_DONE=-1
  for i in $(seq 1 60); do
    ST=$(kubectl get pvc -n "$NS" "$PGPVC" -o jsonpath='{.status.capacity.storage}')
    [ "$ST" = "$NEW" ] && { T_DONE=$(( $(epoch) - T0 )); break; }
    sleep 5
  done
  if [ "$T_DONE" -lt 0 ]; then
    kubectl get events -n "$NS" --field-selector "involvedObject.name=$PGPVC" --no-headers | tail -5
    kubectl get events -n default --field-selector reason=ExpandRefusedReplicasNotInSync --no-headers 2>/dev/null | tail -3
    fail "expansion did not complete in 300s (status=$ST) — if the volume is degraded this is the DESIGNED refusal; heal the leg and re-check"
  fi
  ok "PVC reports $NEW after ${T_DONE}s"
  DF_POST=$(kubectl exec -n "$NS" $PG -- df -m "$MP" 2>/dev/null | awk 'NR==2{print $2}')
  [ "${DF_POST:-0}" -gt "${DF_PRE:-0}" ] && ok "consumer filesystem grew ${DF_PRE}M → ${DF_POST}M" \
    || fail "filesystem did NOT grow (${DF_PRE}M → ${DF_POST:-?}M) — device-size guard should have refused NodeExpand; investigate"
  for n in $RAID_HOST $REMOTE; do
    # On a leg host the lvol is ALIASED "<lvs>/<pv>"; on the raid host the raid
    # and its nvme legs carry the pv in the bdev NAME and are aliased by uuid —
    # match either or the raid host silently reports "n/a".
    [ -n "$n" ] && note "leg bytes on $n: $(spdk_rpc "$n" bdev_get_bdevs 2>/dev/null | jq -r --arg pv "$PV" '[.[] | select((.name | contains($pv)) or ((.aliases // [])[]? | contains($pv))) | .block_size * .num_blocks] | max // "n/a"')"
  done
  note "raid state post: $(raid_summary "$RAID_HOST" | head -2)"
  wait_acks_fresh 60 || fail "acks stalled after expansion"
  EXPECT_RESCHEDULE=none READY_TIMEOUT=60 \
    NOTES="online expand ${CUR}->${NEW} in ${T_DONE}s under writes; df ${DF_PRE}M->${DF_POST}M; raid=$(raid_summary "$RAID_HOST" | head -1)" verify
  ;;

2.11) # ALL-AT-ONCE: kill EVERY replica node's csi-node pod INCLUDING the raid
  # host's, simultaneously.  2.7 does this for the REMOTE legs only (it greps
  # the raid host out); dropping that exclusion is the entire difference, and
  # it changes the drill from "can the raid ride out losing its legs" to "can
  # the VOLUME come back when every tgt under it dies at once".
  #
  # WHY THIS SHAPE IS WORTH TESTING: it is the supported all-at-once upgrade
  # recipe (pre-pull -> patch maxUnavailable="100%" -> helm upgrade -> revert),
  # and on paper all-at-once is the CORRECTNESS-SAFEST path — simultaneous tgt
  # death means nobody takes writes another misses, so no leg goes Stale and
  # full membership is available on recovery.  A rolling upgrade, by contrast,
  # always makes the rolled leg stale.  This drill is what turns that argument
  # into a supported procedure, or refutes it.
  #
  # It also crosses the F62 shape deliberately: killing the RAID HOST's tgt
  # destroys the composition while `staged` stays set, so NodeStage is never
  # called again and the shipped periodic strike repair (repair_data_path, 2
  # strikes) is the only inverse.  Recovery is therefore expected in MINUTES,
  # not seconds.
  #
  # NEVER --force: a forced delete converts the safe UBLK_F_USER_RECOVERY
  # quiesce into the DEAD case and costs the mount (runy2/runz).
  pre_r2
  ALL=$(replica_nodes "$PV")
  N_ALL=$(echo "$ALL" | grep -c .)
  [ "$N_ALL" -ge 2 ] || fail "need >=2 replica legs — found $N_ALL"
  echo "$ALL" | grep -q "^$RAID_HOST$" \
    || fail "2.11 requires the raid host among the replica nodes (got: $(echo $ALL)) — without it this is just 2.7"
  EXPECT_BASE="$N_ALL"
  note "killing csi-node on ALL $N_ALL replica nodes INCLUDING raid host $RAID_HOST"

  dd_ann()   { kubectl get pv "$PV" -o jsonpath='{.metadata.annotations.chert\.us/degraded-direct}'   2>/dev/null; }
  # The raid before the kill, by uuid (bdev_raid_create without one makes a new uuid): only a
  # raid assembled AFTER the kill speaks for how the stage assembled (short_latch).
  PRE_UUID=$(raid_ident "$RAID_HOST" | awk '{print $1}')
  [ -n "$PRE_UUID" ] && [ "$PRE_UUID" != "?" ] \
    || fail "2.11: no raid uuid on $RAID_HOST before the kill ($(raid_summary "$RAID_HOST" | head -1)) — the stage oracle would be blind"
  note "raid before the kill: $PRE_UUID"
  risk_ann() { kubectl get pv "$PV" -o jsonpath='{.metadata.annotations.chert\.us/acked-tail-risk}'  2>/dev/null; }

  for n in $ALL; do note "spdk-tgt restarts pre on $n: $(spdk_restarts "$n")"; done
  for n in $ALL; do
    kubectl delete pod -n "$DRIVER_NS" "$(csi_node_pod "$n")" --wait=false
    note "csi-node pod on $n deleted"
  done

  # SAMPLE THROUGHOUT — never at the end.  chert.us/degraded-direct is CLEARED
  # by the next >=2-leg assembly (driver.rs, the annotation-homing comment), so
  # a single post-hoc check would find it absent precisely BECAUSE the volume
  # recovered through a degraded serve.  That is the checkpoint-phase luck that
  # hid F55 in every earlier 3.6e run.  Same for the raid base count.
  DD_SEEN=""; RISK_SEEN=""; SHORT_SEEN=""; WORST=0; BACK=""; TORN=""
  for i in $(seq 1 60); do   # 60 x 5s = 5 min, sized for the strike ladder
    D=$(dd_ann); [ -n "$D" ] && [ -z "$DD_SEEN" ] && { DD_SEEN="$D"; note "degraded-direct OBSERVED at t+$((i*5))s: $D"; }
    # The stage that rebuilt the composition left a leg out. degraded-direct covers this
    # only where a 1-leg stage serves direct: where spdk-tgt takes an empty raid1 slot
    # (series 0016) that stage is a raid [leg, ""], and a 2-of-3 stage was always a raid.
    # Either one marks the left-out leg stale, and hot rejoin can then fill the slot back to
    # N/N inside this window: the base-count oracle below would pass it.
    S=$(short_latch "$(raid_ident "$RAID_HOST" 2>/dev/null)" "$PRE_UUID" "$EXPECT_BASE")
    [ -n "$S" ] && [ -z "$SHORT_SEEN" ] && { SHORT_SEEN="t+$((i*5))s $S"; note "composition rebuilt WITHOUT a leg OBSERVED at $SHORT_SEEN"; }
    R=$(risk_ann); [ -n "$R" ] && [ -z "$RISK_SEEN" ] && { RISK_SEEN="$R"; note "acked-tail-risk OBSERVED at t+$((i*5))s: $R"; }
    last=$(timeout 15 kubectl exec -n "$NS" "$(load_pod)" -- sh -c 'tail -1 /acked/acked.log 2>/dev/null' | awk '{print $2}')
    age=$(( $(epoch) - ${last:-0} )); [ "$age" -gt "$WORST" ] && WORST=$age
    B=$(raid_summary "$RAID_HOST" 2>/dev/null | head -1)
    # TWO-PHASE LATCH — the composition must be observed GONE before any
    # $EXPECT_BASE/$EXPECT_BASE reading may be counted as RECOVERY.
    #
    # The delete is graceful by design (never --force), so for the first tens
    # of seconds the OLD spdk-tgt is still up and still answering this very
    # RPC with the PRE-KILL state.  A one-phase latch therefore records
    # "recovered" from a reading taken before anything died: runaq's first run
    # reported base_back=5s when the replacement tgt did not start until t+35s
    # and the in-place repair did not report success until t+170s.  It cannot
    # be back 30s before the process that rebuilds it exists.
    #
    # That is the SAME checkpoint-phase luck this drill's header calls out for
    # degraded-direct, reappearing in the recovery oracle: a pass earned by
    # sampling the wrong side of the event.  Requiring TORN first makes the
    # number mean "time to rebuild" instead of "time to notice nothing yet".
    case "$B" in
      *"base=$EXPECT_BASE/$EXPECT_BASE"*)
        [ -n "$TORN" ] && [ -z "$BACK" ] \
          && { BACK=$((i*5)); note "base back to $EXPECT_BASE/$EXPECT_BASE at t+${BACK}s (torn at t+${TORN}s)"; } ;;
      *)
        [ -z "$TORN" ] && { TORN=$((i*5)); note "composition observed GONE at t+${TORN}s (raid: ${B:-unreachable})"; } ;;
    esac
    sleep 5
  done

  # ORACLES.  The first two are the point of the drill: all-at-once is only a
  # supported recipe if the volume never degrades to a single-survivor DIRECT
  # serve and never has to surface an acked tail.
  [ -z "$DD_SEEN" ]   && ok "no degraded-direct at any sample (never fell to single-survivor direct serve)" \
                      || fail "2.11 FAIL: degraded-direct raised — all-at-once DID lose redundancy: $DD_SEEN"
  [ -z "$SHORT_SEEN" ] && ok "no raid assembled after the kill held fewer than $EXPECT_BASE legs at any sample" \
                       || fail "2.11 FAIL: the composition was rebuilt without a leg (that leg went stale) — all-at-once DID lose redundancy: $SHORT_SEEN"
  [ -z "$RISK_SEEN" ] && ok "no acked-tail-risk at any sample" \
                      || fail "2.11 FAIL: acked-tail-risk raised — acked writes were at risk: $RISK_SEEN"
  # Three outcomes, not two.  A run that never saw the composition go down has
  # not shown recovery is fast — it has shown the sampler missed the event, and
  # that must not be reported as a pass (it is how base_back=5s got into
  # results.csv as if it were a measurement).
  if [ -z "$TORN" ]; then
    fail "2.11 INCONCLUSIVE: composition never observed torn down — every sample read $EXPECT_BASE/$EXPECT_BASE, so recovery was never witnessed (stale RPC from the terminating tgt, or the kill did not land). Worst ack age ${WORST}s"
  elif [ -n "$BACK" ]; then
    ok "composition back to $EXPECT_BASE/$EXPECT_BASE in ${BACK}s (torn at t+${TORN}s, rebuild took $((BACK - TORN))s)"
  else
    fail "2.11 FAIL: torn at t+${TORN}s but base never returned to $EXPECT_BASE/$EXPECT_BASE within 300s (last: $(raid_summary "$RAID_HOST" | head -1))"
  fi
  note "worst ack age ${WORST}s (ublk holds I/O rather than erroring, so a long stall is not loss)"
  for n in $ALL; do note "spdk-tgt restarts post on $n: $(spdk_restarts "$n")"; done
  note "raid state post: $(raid_summary "$RAID_HOST" | head -2)"

  EXPECT_RESCHEDULE=none READY_TIMEOUT=120 \
    NOTES="all-at-once ${N_ALL}-node csi-node kill incl raid host; degraded_direct=${DD_SEEN:-none}; short_rebuild=${SHORT_SEEN:-none}; acked_tail_risk=${RISK_SEEN:-none}; torn=${TORN:-NEVER}s; base_back=${BACK:-NEVER}s; rebuild=$([ -n "$TORN" ] && [ -n "$BACK" ] && echo $((BACK - TORN)) || echo NA)s; worst_ack_age=${WORST}s; raid=$(raid_summary "$RAID_HOST" | head -1)" verify
  ;;

2.12) # RAID-host spdk-tgt restart, THEN a remote leg black-holed: the
  # restarted spdk-tgt must still carry the dead-target timeouts, so the raid
  # drops the silent leg inside the stall budget instead of waiting on TCP.
  #
  # Found live on 1.61.3-rc1 (2026-10-30, "P4"): the timeouts were applied
  # only before a target's FIRST controller attach, so after an spdk-tgt
  # restart a black-holed leg stalled every write for 150 s or more. Every
  # gate drill restarts things, and none cut a leg afterwards, so the gate
  # passed. Budget: 8 s of unacked TCP + the 30 s command timeout land the
  # failure inside 60 s (nvme_recovery.rs DeadTargetTimeouts); the drill
  # allows CUT_STALL_MAX (90).
  #
  # The cut is iptables DROP on the remote leg's NVMe-oF port, on that node.
  # A timer on the node lifts it after CUT_SELF_HEAL (900 s) even if SSM
  # cannot reach it again.
  pre_r2
  [ -n "$REMOTE" ] || fail "no remote replica node found for $PV"
  IID=$(instance_id_for_node "$RAID_HOST"); RIID=$(instance_id_for_node "$REMOTE")
  [ -n "$IID" ] && [ -n "$RIID" ] || fail "no instance id for $RAID_HOST or $REMOTE"
  N_BASE=$(raid_summary "$RAID_HOST" | head -1 | sed -n 's/.*base=\([0-9]*\)\/\([0-9]*\).*/\2/p')
  [ -n "$N_BASE" ] && raid_summary "$RAID_HOST" | head -1 | grep -q "base=$N_BASE/$N_BASE" \
    || fail "raid not whole before the drill: $(raid_summary "$RAID_HOST" | head -1)"
  SPDK_PRE=$(spdk_restarts "$RAID_HOST")
  ssm_run "$IID" "pkill -9 -f /usr/local/bin/spdk_tgt" >/dev/null
  note "spdk-tgt SIGKILL on RAID host $RAID_HOST"
  for i in $(seq 1 24); do
    [ "$(spdk_restarts "$RAID_HOST")" != "$SPDK_PRE" ] && break; sleep 5
  done
  [ "$(spdk_restarts "$RAID_HOST")" != "$SPDK_PRE" ] || fail "spdk-tgt never restarted: the kill did not land"
  ok "spdk-tgt on $RAID_HOST restarted ($SPDK_PRE -> $(spdk_restarts "$RAID_HOST"))"
  wait_acks_fresh 300 || fail "I/O did not resume within 300 s of the restart (2.2a's failure, not this drill's)"
  for i in $(seq 1 60); do
    raid_summary "$RAID_HOST" | head -1 | grep -q "base=$N_BASE/$N_BASE" && break; sleep 5
  done
  raid_summary "$RAID_HOST" | head -1 | grep -q "base=$N_BASE/$N_BASE" \
    || fail "raid not whole again 300 s after the restart: $(raid_summary "$RAID_HOST" | head -1)"
  ok "I/O resumed and the raid is whole again ($(raid_summary "$RAID_HOST" | head -1))"

  CUT="iptables -I INPUT -p tcp --dport 4420 -j DROP"; UNCUT="iptables -D INPUT -p tcp --dport 4420 -j DROP"
  ssm_sh "$RIID" "$CUT && systemd-run --on-active=${CUT_SELF_HEAL:-900} --unit flint-drill-uncut $UNCUT" >/dev/null
  T_CUT=$(epoch)
  note "remote leg $REMOTE: NVMe-oF port black-holed (self-heal in ${CUT_SELF_HEAL:-900}s)"
  restore_cut() { ssm_sh "$RIID" "$UNCUT; systemctl stop flint-drill-uncut.timer 2>/dev/null; true" >/dev/null; }
  T_DROP=""; WORST=0
  for i in $(seq 1 36); do   # 36 x 5 s = 180 s cut
    last=$(timeout 15 kubectl exec -n "$NS" "$(load_pod)" -- sh -c 'tail -1 /acked/acked.log 2>/dev/null' | awk '{print $2}')
    age=$(( $(epoch) - ${last:-0} )); [ "$age" -gt "$WORST" ] && WORST=$age
    if [ -z "$T_DROP" ] && ! raid_summary "$RAID_HOST" | head -1 | grep -q "base=$N_BASE/$N_BASE"; then
      T_DROP=$(( $(epoch) - T_CUT )); note "the raid dropped a leg ${T_DROP}s into the cut: $(raid_summary "$RAID_HOST" | head -1)"
    fi
    sleep 5
  done
  restore_cut; T_UNCUT=$(( $(epoch) - T_CUT ))
  note "cut lifted after ${T_UNCUT}s; worst ack age during the cut ${WORST}s"
  [ -n "$T_DROP" ] || fail "2.12 FAIL: the raid never dropped the black-holed leg in 180 s (dead-target timeouts lost after the restart?)"
  [ "$WORST" -le "${CUT_STALL_MAX:-90}" ] \
    || fail "2.12 FAIL: writes stalled ${WORST}s with a leg black-holed after a restart (budget ${CUT_STALL_MAX:-90}s)"
  ok "the black-holed leg was dropped ${T_DROP}s into the cut; worst ack age ${WORST}s (budget ${CUT_STALL_MAX:-90}s)"
  T_BACK=""
  for i in $(seq 1 ${REJOIN_STEPS:-180}); do   # 180 x 5 s = 15 min for catch-up + hot rejoin
    raid_summary "$RAID_HOST" | head -1 | grep -q "base=$N_BASE/$N_BASE" && { T_BACK=$(( $(epoch) - T_CUT )); break; }
    sleep 5
  done
  [ -n "$T_BACK" ] && ok "the leg rejoined ${T_BACK}s after the cut began ($(raid_summary "$RAID_HOST" | head -1))" \
                   || note "the leg had not rejoined after $(( ${REJOIN_STEPS:-180} * 5 ))s: $(raid_summary "$RAID_HOST" | head -1)"
  EXPECT_RESCHEDULE=none READY_TIMEOUT=120 \
    NOTES="restart then black-hole: drop=${T_DROP}s worst_ack_age=${WORST}s rejoin=${T_BACK:-NO}s; raid=$(raid_summary "$RAID_HOST" | head -1)" verify
  [ -n "$T_BACK" ] || fail "2.12: the cut leg never rejoined (verify above ran; the volume is left degraded)"
  ;;

2.13) # A BLOCK-mode multi-replica volume through a RAID-host spdk-tgt kill:
  # the repair must restore its data path in place, with no pod restart.
  #
  # Found live on 1.61.3 (2026-10-31): the repair's "is it staged here" test
  # read only the filesystem staging layout, so pair_data_path refused EVERY
  # block volume ("volume not staged on this node per kubelet") and a block
  # volume stayed VolumeDataPathLost until its pod restarted. Every gate drill
  # used postgres on a filesystem volume. This one runs its own workload: a
  # raw-block writer, one 4 KiB O_DIRECT write at a time, block k holding seq
  # k, a failed write retried at the same k, so the acknowledged writes are
  # exactly 0..last; at the end every one is read back through the volume.
  need_env
  BNS=${BLK_NS:-$NS}; BSC=${BLK_SC:-flint-r3}; BPOD=blk-writer; BPVC=blk-writer
  kubectl get sc "$BSC" >/dev/null 2>&1 || fail "no StorageClass $BSC (BLK_SC)"
  kubectl apply -n "$BNS" -f - >/dev/null <<EOF
apiVersion: v1
kind: PersistentVolumeClaim
metadata: {name: $BPVC}
spec:
  storageClassName: $BSC
  accessModes: [ReadWriteOnce]
  volumeMode: Block
  resources: {requests: {storage: 4Gi}}
---
apiVersion: v1
kind: Pod
metadata: {name: $BPOD, labels: {app: flint-chaos-blk}}
spec:
  restartPolicy: Never
  terminationGracePeriodSeconds: 5
  containers:
  - name: w
    image: ${BLK_IMAGE:-python:3.12-alpine}
    command: [python3, -u, -c]
    args:
    - |
      import mmap, os, time
      fd = os.open("/dev/xvda", os.O_RDWR | os.O_DIRECT)
      n = os.lseek(fd, 0, os.SEEK_END) // 4096
      buf = mmap.mmap(-1, 4096)
      last, k, errs, t = -1, 0, 0, 0.0
      def state(w):
          open("/tmp/ack.tmp", "w").write("%d %d %d %s\n" % (last, errs, time.time(), w)); os.replace("/tmp/ack.tmp", "/tmp/ack")
      while k < n and not os.path.exists("/tmp/stop"):
          buf.seek(0); buf.write(("blkrec %012d\n" % k).encode().ljust(4096, b"."))
          try:
              os.pwrite(fd, buf, k * 4096)
          except OSError:
              errs += 1; time.sleep(0.2); continue
          last, k = k, k + 1
          if time.monotonic() - t >= 0.2:
              state("RUN"); t = time.monotonic()
          time.sleep(0.002)
      state("DONE")
      bad = 0
      for j in range(last + 1):
          os.preadv(fd, [buf], j * 4096)
          if bytes(buf[:20]) != ("blkrec %012d\n" % j).encode():
              bad += 1
      open("/tmp/verify", "w").write("verified 0..%d bad=%d\n" % (last, bad))
      time.sleep(86400)
    volumeDevices: [{name: data, devicePath: /dev/xvda}]
  volumes: [{name: data, persistentVolumeClaim: {claimName: $BPVC}}]
EOF
  blk_cleanup() { kubectl delete -n "$BNS" pod "$BPOD" --wait=true --timeout=120s >/dev/null 2>&1
                  kubectl delete -n "$BNS" pvc "$BPVC" --wait=false >/dev/null 2>&1; }
  kubectl wait -n "$BNS" --for=condition=Ready pod "$BPOD" --timeout=420s >/dev/null 2>&1 \
    || { kubectl describe -n "$BNS" pod "$BPOD" | tail -20; blk_cleanup; fail "the block writer never started"; }
  bstate() { kubectl exec -n "$BNS" "$BPOD" -- cat /tmp/ack 2>/dev/null; }
  backed() { bstate | awk '{print $1}'; }
  BUID=$(kubectl get pod -n "$BNS" "$BPOD" -o jsonpath='{.metadata.uid}')
  RAID_HOST=$(kubectl get pod -n "$BNS" "$BPOD" -o jsonpath='{.spec.nodeName}')
  BPV=$(kubectl get pvc -n "$BNS" "$BPVC" -o jsonpath='{.spec.volumeName}')
  for i in $(seq 1 30); do [ "$(backed)" -ge 1000 ] 2>/dev/null && break; sleep 2; done
  [ "$(backed)" -ge 1000 ] 2>/dev/null || { blk_cleanup; fail "the block writer is not writing: $(bstate)"; }
  T0=$(epoch)
  note "block writer on $RAID_HOST (pv ${BPV:0:24}…), at seq $(backed); raid: $(raid_summary "$RAID_HOST" | grep "$BPV" | head -1)"
  IID=$(instance_id_for_node "$RAID_HOST")
  [ -n "$IID" ] || { blk_cleanup; fail "no instance id for $RAID_HOST"; }
  SPDK_PRE=$(spdk_restarts "$RAID_HOST")
  ssm_run "$IID" "pkill -9 -f /usr/local/bin/spdk_tgt" >/dev/null
  note "spdk-tgt SIGKILL on RAID host $RAID_HOST"
  for i in $(seq 1 24); do [ "$(spdk_restarts "$RAID_HOST")" != "$SPDK_PRE" ] && break; sleep 5; done
  [ "$(spdk_restarts "$RAID_HOST")" != "$SPDK_PRE" ] || { blk_cleanup; fail "spdk-tgt never restarted: the kill did not land"; }
  ok "spdk-tgt on $RAID_HOST restarted"
  SEQ_KILL=$(backed); T_RESUME=""
  for i in $(seq 1 60); do   # 300 s
    s=$(backed); [ -n "$s" ] && [ "$s" -gt "$((SEQ_KILL + 100))" ] && { T_RESUME=$(( $(epoch) - T0 )); break; }
    sleep 5
  done
  FAILS=""
  [ -n "$T_RESUME" ] && ok "block writes resumed ${T_RESUME}s after the kill (seq $SEQ_KILL -> $(backed))" \
                     || { FAILS="$FAILS resume"; note "block writes did NOT resume in 300 s (seq $(backed), state $(bstate))"; }
  [ "$(kubectl get pod -n "$BNS" "$BPOD" -o jsonpath='{.metadata.uid}')" = "$BUID" ] && \
    [ "$(kubectl get pod -n "$BNS" "$BPOD" -o jsonpath='{.status.containerStatuses[0].restartCount}')" = 0 ] \
    && ok "the writer pod was neither replaced nor restarted" || { FAILS="$FAILS pod"; note "the writer pod was replaced or restarted"; }
  LOST=$(kubectl get events -A --field-selector "involvedObject.name=$BPV" -o jsonpath='{range .items[*]}{.reason}{"\n"}{end}' 2>/dev/null | grep -c VolumeDataPathLost)
  [ "${LOST:-0}" = 0 ] && ok "no VolumeDataPathLost event" || { FAILS="$FAILS datapath"; note "$LOST VolumeDataPathLost events on $BPV"; }
  kubectl exec -n "$BNS" "$BPOD" -- touch /tmp/stop
  V=""; for i in $(seq 1 60); do V=$(kubectl exec -n "$BNS" "$BPOD" -- cat /tmp/verify 2>/dev/null) && [ -n "$V" ] && break; sleep 5; done
  echo "$V" | grep -q " bad=0$" && ok "readback: $V" || { FAILS="$FAILS readback"; note "readback: ${V:-none} ($(bstate))"; }
  note "raid state post: $(raid_summary "$RAID_HOST" | grep "$BPV" | head -1)"
  VERDICT=PASS; [ -z "$FAILS" ] || VERDICT=FAIL
  csv_append "$(rfc3339 "$T0"),$PHASE_LABEL,$DRILL,${T_RESUME:--1},,0,$RAID_HOST,$RAID_HOST,,,,${V:-none},,$VERDICT,\"block-mode RAID-host spdk-tgt kill; resume=${T_RESUME:-NO}s${FAILS:+ failed:$FAILS}\""
  blk_cleanup
  [ "$VERDICT" = PASS ] && ok "2.13 PASS" || fail "2.13 FAIL:$FAILS"
  ;;

2.14) # NETWORK PARTITION of the consumer (pg's node, the RAID host): pg
  # moves to another node while the old one still runs it and still holds
  # its raid. The old raid can reach neither its remote legs nor the API, so
  # with the membership barrier it acknowledges nothing; the volume serves
  # from the new node; and when the partition heals, the old node's own leg
  # (which may hold writes the old raid issued but never acknowledged) comes
  # back only through a rebuild, never as in_sync.
  #
  # 2.3 and the barrier drill stop kubelet, which leaves the node's network
  # and the csi-node pod's API access up; this cuts the node off. The
  # partition drops every packet between the node and each other node's
  # InternalIP (the API server among them), on the node itself, so SSM (to
  # AWS endpoints) still reaches it. A timer on the node lifts it after
  # PART_SELF_HEAL (1200 s) even if SSM cannot.
  pre_r2
  CP_NODES=$(kubectl get nodes -l node-role.kubernetes.io/control-plane -o jsonpath='{.items[*].metadata.name}')
  for c in $CP_NODES; do
    [ "$c" = "$RAID_HOST" ] || continue
    # Partitioning the control plane would cut the API off: move pg first.
    note "pg is on the control plane ($c): moving it to a worker first"
    kubectl cordon "$c" >/dev/null; CORDONED="$c"
    kubectl delete pod -n "$NS" $PG --wait=false
    wait_pod_replaced "$NS" $PG "$PRE_UID" 600 || fail "pg did not move off the control plane"
    kubectl uncordon "$c" >/dev/null; CORDONED=""
    wait_acks_fresh 300 || fail "no acks after moving pg off the control plane"
    pre_r2
  done
  IID=$(instance_id_for_node "$RAID_HOST")
  [ -n "$IID" ] || fail "no instance id for $RAID_HOST"
  evict_load_from "$RAID_HOST"
  PEERS=$(kubectl get nodes -o jsonpath='{range .items[*]}{.metadata.name} {.status.addresses[?(@.type=="InternalIP")].address}{"\n"}{end}' |
    awk -v me="$RAID_HOST" '$1 != me {print $2}')
  API=$(kubectl get endpoints kubernetes -n default -o jsonpath='{.subsets[0].addresses[*].ip}')
  IPS=$(printf '%s\n' $PEERS $API | sort -u | tr '\n' ' ')
  [ -n "$IPS" ] || fail "no peer addresses to cut"
  PART=""; HEAL=""
  for ip in $IPS; do
    PART="$PART iptables -I INPUT -s $ip -j DROP; iptables -I OUTPUT -d $ip -j DROP;"
    HEAL="$HEAL iptables -D INPUT -s $ip -j DROP; iptables -D OUTPUT -d $ip -j DROP;"
  done
  ssm_sh "$IID" "printf '%s\\n' '#!/bin/sh' '$HEAL true' > /run/flint-drill-heal.sh && chmod +x /run/flint-drill-heal.sh && systemd-run --on-active=${PART_SELF_HEAL:-1200} --unit flint-drill-heal /run/flint-drill-heal.sh && $PART true" >/dev/null
  T_PART=$(epoch)
  heal() { ssm_sh "$IID" "/run/flint-drill-heal.sh; systemctl stop flint-drill-heal.timer 2>/dev/null; true" >/dev/null; }
  note "$RAID_HOST partitioned from $IPS(self-heal in ${PART_SELF_HEAL:-1200}s)"
  wait_node_notready "$RAID_HOST" 300 || { heal; fail "$RAID_HOST never went NotReady: the partition did not land"; }
  note "$RAID_HOST NotReady $(( $(epoch) - T_PART ))s into the partition"
  taint_oos "$RAID_HOST"; TAINTED="$RAID_HOST"
  wait_pod_replaced "$NS" $PG "$PRE_UID" 900 || { heal; fail "pg was not replaced on another node within 900 s"; }
  NEW_HOST=$(pg_node)
  wait_acks_fresh 300 && T_RESUME=$(( $(epoch) - T_PART )) || T_RESUME=-1
  [ "$T_RESUME" -ge 0 ] && ok "pg serves from $NEW_HOST, acks resumed ${T_RESUME}s into the partition" \
                        || note "acks did NOT resume within 300 s of the replacement"
  note "legs while partitioned: $(kubectl get pv "$PV" -o jsonpath='{.metadata.annotations.disk\.chert\.us/replica-sync-state}' | jq -c '[.replicas[] | {node: .node_name, state: .sync_state}]' 2>/dev/null)"
  sleep "${PART_HOLD:-60}"
  heal; untaint_oos "$RAID_HOST"; TAINTED=""
  T_HEAL=$(( $(epoch) - T_PART ))
  wait_node_ready "$RAID_HOST" 300 && ok "partition lifted at ${T_HEAL}s; $RAID_HOST Ready again" \
                                   || note "$RAID_HOST not Ready 300 s after the heal"
  # The old node's leg must come back through a rebuild. Watch its record
  # entry: it must leave in_sync (stale) before it is in_sync again, with a
  # catch-up or full build in between.
  OLD_LVOL=$(kubectl get pv "$PV" -o jsonpath='{.spec.csi.volumeAttributes.disk\.chert\.us/replicas}' |
    jq -r --arg n "$RAID_HOST" '.[] | select(.node_name == $n) | .lvol_uuid')
  old_state() { kubectl get pv "$PV" -o jsonpath='{.metadata.annotations.disk\.chert\.us/replica-sync-state}' |
    jq -r --arg u "$OLD_LVOL" '.replicas[] | select(.lvol_uuid == $u) | .sync_state' 2>/dev/null; }
  SEEN_STALE=""; BACK=""
  for i in $(seq 1 ${REJOIN_STEPS:-180}); do
    s=$(old_state)
    [ "$s" != in_sync ] && [ -n "$s" ] && SEEN_STALE="${SEEN_STALE:-$s}"
    [ -n "$SEEN_STALE" ] && [ "$s" = in_sync ] && { BACK=$(( $(epoch) - T_PART )); break; }
    sleep 5
  done
  # The catch-up's Events name the leg by its node ("Catch-up of replica on
  # <node> started: head reverted to <epoch>"), not by its lvol; only those
  # since the partition count (earlier drills rebuilt legs of this PV too).
  REBUILT=$(kubectl get events -A --field-selector "involvedObject.name=$PV" -o json 2>/dev/null |
    jq --arg since "$(rfc3339 "$T_PART")" --arg n "$RAID_HOST" '[.items[]
      | select((.eventTime // .lastTimestamp // .metadata.creationTimestamp) >= $since)
      | select(.reason == "ReplicaCatchupStarted" or .reason == "ReplicaFullBuildStarted")
      | select(.message | contains("replica on " + $n + " "))] | length' 2>/dev/null)
  # A raid assembled without the leg has no slot for it, so a hot rejoin must
  # refuse before its window. 1.66.0-rc1 (gate166, 12-09) quiesced the raid,
  # cut E_f and failed the add every ~7 min: "unwound: skip_rebuild add: ...
  # Code=-22". An unreadable answer fails the check; it never reads as 0.
  ADDFAILS=$(kubectl get events -A --field-selector "involvedObject.name=$PV" -o json 2>/dev/null |
    jq --arg since "$(rfc3339 "$T_PART")" '[.items[]
      | select((.eventTime // .lastTimestamp // .metadata.creationTimestamp) >= $since)
      | select(.reason == "HotRejoinUnwound")
      | select(.message | contains("skip_rebuild add"))] | length' 2>/dev/null)
  FAILS=""
  case "$ADDFAILS" in
    0) ok "no hot-rejoin window failed its add" ;;
    ''|*[!0-9]*) FAILS="$FAILS events-unreadable"; note "the PV's Events could not be read" ;;
    *) FAILS="$FAILS rejoin-add-failed"; note "$ADDFAILS hot-rejoin window(s) quiesced the raid and then failed the add (a raid with no slot for the leg)" ;;
  esac
  [ -n "$SEEN_STALE" ] && ok "the old node's leg was marked $SEEN_STALE" || { FAILS="$FAILS never-stale"; note "the old node's leg never left in_sync"; }
  [ "${REBUILT:-0}" -gt 0 ] && ok "a catch-up or full build of that leg started ($REBUILT events)" \
                            || { FAILS="$FAILS no-rebuild"; note "no catch-up/full-build Event for the replica on $RAID_HOST since the partition"; }
  # The new raid was assembled without the old leg, so it has no slot for it:
  # the leg waits as a warm standby for the next reassembly (an RWO pod bounce
  # is opt-in, cutover.rs). Being back in sync is reported, not required.
  [ -n "$BACK" ] && ok "that leg is in_sync again ${BACK}s after the partition began" \
                 || note "that leg was not in_sync again within $(( ${REJOIN_STEPS:-180} * 5 ))s (state $(old_state); a warm standby rejoins at the next reassembly)"
  [ -z "$FAILS" ] || note "2.14 checks failed:$FAILS"
  EXPECT_RESCHEDULE=cross READY_TIMEOUT=120 \
    NOTES="consumer partition: notready, resume=${T_RESUME}s heal=${T_HEAL}s old-leg=${SEEN_STALE:-never-stale} rebuilds=${REBUILT:-0} add-fails=${ADDFAILS:-?} back=${BACK:-NO}s${FAILS:+ failed:$FAILS}" verify
  [ -z "$FAILS" ] || fail "2.14 FAIL:$FAILS"
  ;;

*) fail "unknown drill '$DRILL' (phase-1 regression subset: PHASE_LABEL=2 ./drills/phase1.sh <id>)" ;;
esac
