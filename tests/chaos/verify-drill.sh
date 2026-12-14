#!/usr/bin/env bash
# Post-drill verification checklist. Run after EVERY drill; appends one CSV
# row to results.csv and prints PASS/FAIL.
#
#   PRE_NODE=<node> PRE_UID=<uid> PRE_RESTARTS=<n> \
#   [READY_TIMEOUT=600] [EXPECT_RESCHEDULE=same|cross|any|none] [QUICK=1] \
#   [NOTES="..."] ./verify-drill.sh <phase> <drill> <t0-epoch>
#
# Checks: pod Ready + attribution, DB verdict, VA consistency, stale NVMe
# sessions, orphaned mounts, driver log scan, timing capture.
set -uo pipefail
cd "$(dirname "$0")"
. ./lib.sh

PHASE=${1:?phase}; DRILL=${2:?drill}; T0=${3:?t0-epoch}
READY_TIMEOUT=${READY_TIMEOUT:-600}
EXPECT_RESCHEDULE=${EXPECT_RESCHEDULE:-any}
NOTES=${NOTES:-}
need_env

ART="$ARTIFACTS/${PHASE}-${DRILL}-${T0}"
mkdir -p "$ART"
FAILED=""

# 1. pod Ready + attribution -------------------------------------------------
step "1/7 pod Ready (timeout ${READY_TIMEOUT}s)"
if kubectl wait --for=condition=Ready pod/$PG -n "$NS" --timeout="${READY_TIMEOUT}s" >/dev/null 2>&1; then
  T_READY=$(( $(epoch) - T0 ))
  ok "pg-0 Ready ${T_READY}s after T0"
else
  T_READY=-1; FAILED="$FAILED ready"
  note "pg-0 NOT Ready within ${READY_TIMEOUT}s"
fi
POST_NODE=$(pg_node); POST_UID=$(pg_uid); POST_RESTARTS=$(pg_restarts)
RESTART_DELTA="?"
if [ -n "${PRE_UID:-}" ]; then
  if [ "$POST_UID" = "${PRE_UID}" ]; then KIND="in-place"; else KIND="rescheduled"; fi
  # restart delta is only meaningful in-place; a replacement pod resets the
  # counter, so report its absolute (should be 0) instead.
  if [ "$KIND" = "in-place" ]; then RESTART_DELTA=$(( ${POST_RESTARTS:-0} - ${PRE_RESTARTS:-0} ))
  else RESTART_DELTA="new:${POST_RESTARTS:-0}"; fi
  case "$EXPECT_RESCHEDULE" in
    none) [ "$KIND" = "in-place" ] || { FAILED="$FAILED attribution"; note "expected in-place, got $KIND"; } ;;
    same) { [ "$KIND" = "rescheduled" ] && [ "$POST_NODE" = "${PRE_NODE:-}" ]; } || { FAILED="$FAILED attribution"; note "expected same-node replace"; } ;;
    cross) { [ "$KIND" = "rescheduled" ] && [ "$POST_NODE" != "${PRE_NODE:-}" ]; } || { FAILED="$FAILED attribution"; note "expected cross-node replace"; } ;;
  esac
  ok "attribution: $KIND (${PRE_NODE:-?}→${POST_NODE:-?}, postgres restarts ${RESTART_DELTA})"
fi

# 2. DB verdict ---------------------------------------------------------------
step "2/7 db verdict"
if QUICK=${QUICK:-0} EVIDENCE_DIR="$ART/db" ./verify-db.sh "$T0" > "$ART/db-verdict.txt" 2>&1; then
  DB=PASS; ok "db PASS"
else
  DB=FAIL; FAILED="$FAILED db"; note "db FAIL — see $ART/db-verdict.txt"
fi

# 3. VolumeAttachment consistency ---------------------------------------------
step "3/7 volumeattachments"
VA_OK=Y
PV=$(pg_pv)
kubectl get volumeattachments -o json > "$ART/vas.json" 2>/dev/null
if [ -n "$PV" ] && [ "$T_READY" -ge 0 ]; then
  if is_rwx; then
    # RWX: one VA per CONSUMER node (pg + witness — NFS mounts through
    # the flint-nfs service; the nfs pod's block stage is not VA-backed).
    WANT_NODES=$( { echo "$POST_NODE";
        kubectl get pod -n "$NS" -l app=witness -o jsonpath='{.items[*].spec.nodeName}' 2>/dev/null | tr ' ' '\n'
      } | grep . | sort -u )
    GOT_NODES=$(va_node_for_pv "$PV" | sort -u)
    [ "$GOT_NODES" = "$WANT_NODES" ] \
      || { VA_OK=N; FAILED="$FAILED va"; note "VA nodes [$(echo $GOT_NODES)] != consumers [$(echo $WANT_NODES)]"; }
  else
    VA_NODE=$(va_node_for_pv "$PV")
    N_VA=$(va_for_pv "$PV" | grep -c . || true)
    { [ "$N_VA" = "1" ] && [ "$VA_NODE" = "$POST_NODE" ]; } \
      || { VA_OK=N; FAILED="$FAILED va"; note "VA wrong: count=$N_VA node=${VA_NODE:-none} (pod on $POST_NODE)"; }
  fi
fi
STALE=$(stale_vas 120)
[ -z "$STALE" ] || { VA_OK=N; FAILED="$FAILED stale-va"; note "stale VAs: $STALE"; }
[ "$VA_OK" = "Y" ] && ok "VA consistent ($(is_rwx && echo "consumer nodes covered" || echo "1 VA on $POST_NODE"), none stale)"

# 4. Data-path sessions --------------------------------------------------------
# Fail if the LIVE volume's data path is broken. Backend-aware: nvmeof mode
# checks kernel nvme sessions; ublk mode checks the ublk disk is served by
# spdk-tgt on the pod's node (there are no kernel sessions — the remote leg
# is an SPDK-internal initiator controller). Orphans (path for a deleted PV)
# are a leak: recorded, failed only when NEW ones appear during this drill.
step "4/7 data-path sessions ($(backend_mode))"
NVME_OK=Y
if [ "$(backend_mode)" = "ublk" ]; then
  for n in $(worker_nodes); do
    { echo "== $n =="; flint_ublk_disks "$n"; flint_spdk_controllers "$n" | sed 's/^/ctrl /'; } >> "$ART/ublk.txt"
  done
  if [ -n "$PV" ] && [ "$T_READY" -ge 0 ]; then
    if is_rwx; then
      # RWX: the block volume is served on the flint-nfs pod's node.
      NFS_NODE=$(rwx_nfs_node_for_pv "$PV")
      UBLK_ID=$(rwx_ublk_id_for_pv "$PV")
      if [ -n "$NFS_NODE" ] && [ -n "$UBLK_ID" ] \
        && flint_ublk_disks "$NFS_NODE" | awk -v id="$UBLK_ID" -F'\t' '$1==id{f=1} END{exit !f}'; then
        ok "rwx ublk disk $UBLK_ID served on nfs node $NFS_NODE"
      else
        NVME_OK=N; FAILED="$FAILED nvme"
        note "rwx ublk disk id='${UBLK_ID:-?}' not served on nfs node '${NFS_NODE:-?}'"
      fi
    else
      UBLK_ID=$(pv_ublk_id "$PV")
      if [ -n "$UBLK_ID" ] && flint_ublk_disks "$POST_NODE" | awk -v id="$UBLK_ID" -F'\t' '$1==id{f=1} END{exit !f}'; then
        ok "pg ublk disk $UBLK_ID served on $POST_NODE"
      else
        NVME_OK=N; FAILED="$FAILED nvme"
        note "pg ublk disk id='${UBLK_ID:-?}' not served on $POST_NODE"
      fi
    fi
  fi
else
  for n in $(worker_nodes); do
    echo "== $n ==" >> "$ART/nvme.txt"; nvme_subsys "$n" >> "$ART/nvme.txt"
  done
  # our pg volume must be present and live somewhere
  if [ -n "$PV" ] && [ "$T_READY" -ge 0 ]; then
    PV_STATE=$(for n in $(worker_nodes); do flint_sessions "$n"; done | awk -v pv="$PV" '$1==pv {print $2}' | head -1)
    if [ "$PV_STATE" = "live" ]; then ok "pg volume session live"
    else NVME_OK=N; FAILED="$FAILED nvme"; note "pg volume session state='${PV_STATE:-absent}' (want live)"; fi
  fi
fi
ORPH=$(orphan_data_paths); echo "${ORPH:-none}" > "$ART/orphan-sessions.txt"
N_ORPH=$(printf '%s' "$ORPH" | grep -c . || true)
if [ "$N_ORPH" -gt "${PRE_ORPHANS:-0}" ]; then
  NVME_OK=N; FAILED="$FAILED nvme-leak"
  note "orphaned data paths rose ${PRE_ORPHANS:-0}→$N_ORPH (leak):"; echo "$ORPH" | sed 's/^/    /'
elif [ "$N_ORPH" -gt 0 ]; then
  note "$N_ORPH pre-existing orphaned path(s) (no increase; see orphan-sessions.txt)"
fi
[ "$NVME_OK" = "Y" ] && ok "data path clean (live volume healthy, no new leaks)"

# 5. mounts -------------------------------------------------------------------
step "5/7 orphaned mounts"
MOUNTS_OK=Y
for n in $(worker_nodes); do
  GM=$(globalmounts "$n")
  ORPH=$(orphan_pod_mounts "$n")
  echo "$n globalmounts=$GM orphans='${ORPH}'" >> "$ART/mounts.txt"
  [ -z "$ORPH" ] || { MOUNTS_OK=N; FAILED="$FAILED mounts"; note "$n orphan pod mounts: $ORPH"; }
done
[ "$MOUNTS_OK" = "Y" ] && ok "no orphaned pod mounts"

# Node filesystem pressure (capture + warn, not a gate — instrumentation
# first: runag 3.6e run 4's only red mark was a DiskPressure eviction whose
# cause nothing had measured). Reads the kubelet stats summary per node.
capture_node_fs "$ART/node-fs.txt"
note "node fs pressure captured ($ART/node-fs.txt)"

# 6. driver log scan ----------------------------------------------------------
step "6/7 driver logs since T0"
SINCE=$(rfc3339 "$T0")
LOG_OK=Y
{ kubectl logs -n "$DRIVER_NS" "$(controller_pod)" -c flint-csi-controller --since-time="$SINCE" 2>/dev/null
  for n in $(worker_nodes); do
    p=$(csi_node_pod "$n"); [ -n "$p" ] && kubectl logs -n "$DRIVER_NS" "$p" -c flint-csi-driver --since-time="$SINCE" 2>/dev/null
  done
} | deansi > "$ART/driver-logs.txt"
# deansi: the driver logs with_ansi(true) (main.rs), so each line starts with
# an escape sequence and the '^[0-9T:.-]+Z' timestamp match below never hit
# -- LAST_TS was always empty and the "still erroring in final 60s" gate
# could not fire.
# RWX: the flint-nfs SERVER log is the authoritative record of restart
# behavior (fh.key load, state-DB restore counts, EXCHANGE_ID/session
# decisions, per-op error replies). Its absence blocked the 3.2 fsync-
# PANIC attribution (testflnt2, 2026-07-20) — capture is best-effort but
# FULL history (no --since): the startup lines are the evidence. A
# deleted+recreated pod loses its predecessor's logs, so --previous only
# helps for same-pod container restarts; both are taken when present.
NFS_POD_CUR=$(rwx_nfs_pod_for_pv "$PV")
if [ -n "$NFS_POD_CUR" ]; then
  kubectl logs -n "$DRIVER_NS" "$NFS_POD_CUR" > "$ART/nfs-server.log" 2>/dev/null || true
  kubectl logs -n "$DRIVER_NS" "$NFS_POD_CUR" --previous > "$ART/nfs-server-previous.log" 2>/dev/null \
    || rm -f "$ART/nfs-server-previous.log"
fi
# Errors mentioning our volume in the final 60s = unresolved at drill end.
# A lookup that finds nothing is not one: the driver probes subsystems by NQN
# (nvmeof_export.rs get_subsystem, e.g. a leg's legacy "nfs-server-<pv>_N"
# export) and reads a miss as "absent", but the transport still logs the
# failed RPC at ERROR. SPDK v26.05 answered "-19 No such device", which names
# no volume; v26.09 (spdk-tgt 1.8.0 on) answers "Subsystem with NQN '<nqn>'
# not found", and the NQN names the volume, so the scan counted every miss
# (gate1650, 2026-12-07: drills 2.2a and 1.9). Only that exact miss is
# dropped; every other error naming the volume still counts.
LOOKUP_MISS="nvmf_get_subsystems.*Subsystem with NQN '[^']*' not found"
# A delete that finds nothing is not one either, for the operation-scoped objects whose
# cleanup is missing-tolerant by design: a hot rejoin deletes its E_f export
# (`:hotrejoin:`) and its pad export (`_hrpad<i>`) on EVERY in-sync node and ignores the
# answer (hot_rejoin.rs, "Cleanup, all missing-tolerant"); the node agent logs each miss
# at ERROR. 2.8 ends as its replacement leg's hot rejoin completes, so that cleanup fell
# in its final 60 s (gate166b, 2026-12-09: the only failing check of the gate). Only
# "not found" on those two NQN shapes is dropped: any other answer, and a miss on any
# other subsystem, still counts. Since 2026-12-10 the node agent logs such absences at
# DEBUG (guarded_destroy::rpc_failure_is_absence); both exemptions stay for controls
# run on older releases.
OPSCOPED_MISS="nvmf_delete_subsystem.*Subsystem with NQN '[^']*(:hotrejoin:[^']*|_hrpad[0-9]+)' not found"
VOLID=$(kubectl get pv "$PV" -o jsonpath='{.spec.csi.volumeHandle}' 2>/dev/null || echo "$PV")
CUTOFF=$(( $(epoch) - 60 ))
# A retry that a later restore resolved is not unresolved either. After an
# spdk-tgt restart the node agent re-creates exports, and an attempt made
# before the lvol's lvstore has loaded fails and says so: "re-export failed
# (retry next tick)" (NVMe recovery #1) or "lvol not loaded yet -- retrying
# next tick" (rehydrate). The next tick restores it: "re-exported" (recovery,
# logged with the nqn) or "[REHYDRATE] rebuilt ...". Whether such a line fell
# in the final 60 s depended on how fast the drill ran: 1.61.3's 3.3a had one
# and passed, gate1650's 3.3a and 3.3a-again (2026-12-07) failed. A retry
# line is dropped when a later restore names the same volume; one with no
# restore after it still counts, and so does every other error.
RESOLVED_RETRY=" $(awk '
  /retry(ing)? next tick/ && match($0, /pvc-[0-9a-f-]+/) { fail[NR] = substr($0, RSTART, RLENGTH) }
  (/\[NVME-RECOVERY #1\] re-exported/ || /\[REHYDRATE\] rebuilt/) && match($0, /pvc-[0-9a-f-]+/) { ok[substr($0, RSTART, RLENGTH)] = NR }
  END { for (l in fail) if ((ok[fail[l]] + 0) > (l + 0)) printf "%d ", l }' "$ART/driver-logs.txt") "
RECENT_ERR=$(grep -n -iE "error|panic" "$ART/driver-logs.txt" | grep -F "${VOLID:-___}" | grep -vE "$LOOKUP_MISS" | grep -vE "$OPSCOPED_MISS" \
  | awk -v skip="$RESOLVED_RETRY" '{ n = substr($0, 1, index($0, ":") - 1) } index(skip, " " n " ") == 0' \
  | cut -d: -f2- | tail -20 || true)
if [ -n "$RECENT_ERR" ]; then
  # crude recency filter: driver logs carry RFC3339 timestamps at line start
  LAST_TS=$(echo "$RECENT_ERR" | tail -1 | grep -oE '^[0-9T:.-]+Z' || true)
  if [ -n "$LAST_TS" ]; then
    LAST_EPOCH=$(date -j -u -f "%Y-%m-%dT%H:%M:%SZ" "$(echo "$LAST_TS" | cut -c1-19)Z" +%s 2>/dev/null || echo 0)
    [ "$LAST_EPOCH" -lt "$CUTOFF" ] || { LOG_OK=N; FAILED="$FAILED logs"; note "volume still erroring in final 60s"; }
  fi
fi
[ "$LOG_OK" = "Y" ] && ok "no unresolved volume errors (full scan in $ART/driver-logs.txt)"

# 7. timings + CSV ------------------------------------------------------------
step "7/7 timings"
STALL=$(max_stall_since "$T0")
ok "max ledger stall ${STALL:-?}s"

[ -z "$FAILED" ] && VERDICT=PASS || VERDICT=FAIL
if [ "$VERDICT" = FAIL ]; then
  collect_failure_evidence "$ART/evidence" "$T0"
  note "failure evidence kept in $ART/evidence (and $ART/db)"
fi
csv_append "$(rfc3339 "$T0"),$PHASE,$DRILL,$T_READY,${STALL:-},$RESTART_DELTA,${PRE_NODE:-},${POST_NODE:-},$VA_OK,$NVME_OK,$MOUNTS_OK,$DB,$LOG_OK,$VERDICT,\"${NOTES}${FAILED:+ failed:$FAILED}\""

printf '\n%s: drill %s/%s — ready=%ss stall=%ss %s\n' "$VERDICT" "$PHASE" "$DRILL" "$T_READY" "${STALL:-?}" "${FAILED:+(failed:$FAILED)}"
[ "$VERDICT" = "PASS" ]
