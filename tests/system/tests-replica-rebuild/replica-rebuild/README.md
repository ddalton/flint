# Incremental Replica Rebuild Test

Validates the Tier-1/Tier-2 self-healing pipeline end to end as part of the
baseline gate: a replica leg is killed under active writes and must return to
full redundancy **without touching the workload**.

## What it exercises

1. A 2-replica volume serves a continuously fsync-ing writer.
2. The spdk_tgt on a **non-consumer** replica node is frozen (`SIGSTOP` in
   the node DS sidecar). The consumer's command watchdog (30 s) resets the
   leg's controller, the reconnect cannot complete, and after the I/O-fail
   bound (20 s) the raid degrades to 1/2 but keeps serving.
3. The consumer-side health monitor marks the replica `stale`
   (`ReplicaStale`, ~50 s after the freeze). Only then is the frozen
   spdk_tgt `SIGKILL`ed, so its container restarts with its data. It is
   never resumed, because a resumed target would still execute the
   commands queued in its sockets, which the consumer has already counted
   as failed. A plain restart (`kill 1`) does not reliably make a replica
   stale: the node agent's 60 s monitor pass re-exports the replica leg
   0-60 s after the restart, and when that lands inside the I/O-fail
   bound no I/O fails and the replica correctly stays `in_sync` (about
   one restart in three).
4. Catch-up rebuilds it incrementally from epoch snapshots
   (`ReplicaCatchupStarted`, or `ReplicaFullBuildStarted` when the volume is
   younger than the T_back safety margin — both are valid here), chases to
   `standby`, and hot rejoin re-admits the leg into the live raid
   (`HotRejoinSucceeded`, `--skip-rebuild`).
5. Asserts: replica back to `in_sync` with an admission event, bulk-data
   md5 intact, append ledger contiguous (zero acked-write loss), writer
   container restart count 0 and still making progress.

## Requirements

- ≥ 2 workers with initialized flint storage (the 2 replicas must land on
  different nodes so a non-consumer leg exists).
- `jq` on the test runner.
- spdk_tgt running as a **child** of the sidecar's PID 1 (kindMode, or the
  ublk backend): a signal sent from inside the container cannot stop a
  PID 1. Step 03 checks this and fails with a clear message.
- spdk-tgt image with the raid `skip_rebuild` patch set (any release ≥ 1.4.0).

## Cluster impact — run isolated

- Freezing spdk-tgt degrades **every** volume with a leg or consumer on the
  target node. This suite runs with `parallel: 1` in its own suite file
  (`chainsaw-replica-rebuild.yaml`) and must not run against a cluster
  carrying unrelated live volumes — same isolation contract as
  clean-shutdown.
- Step 00 enables `FLINT_EPOCH_SCHEDULER` / `FLINT_CATCHUP` /
  `FLINT_HOT_REJOIN` (and pins `FLINT_EPOCH_INTERVAL_SECS=30` when the
  configured interval is absent or > 60s) on the controller if they are not
  already on; step 07 restores the exact prior values (including removing
  vars that were absent). The controller rolls twice as a result — expected.

## Run

```sh
chainsaw test --config chainsaw-replica-rebuild.yaml --test-dir tests-replica-rebuild
```

First live validation: 2026-07-04 on cluster `runk` (see
`spdk-csi-driver/docs/` cluster-restart drill record).
