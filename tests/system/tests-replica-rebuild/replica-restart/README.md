# Replica Restart Test

Validates that a restart of a replica node's spdk-tgt does **not** cost the
volume that replica: the node agent re-exports the restarted target's
replica legs as soon as its disks are back, inside the consumer's I/O-fail
bound, so the raid keeps the leg and nothing is rebuilt.

## What it exercises

0. The flint node pods are replaced first, so every spdk-tgt starts with no
   restart backoff. kubelet restarts a container at once only the first
   time in its pod, then waits 10 s, 20 s, 40 s, ... until it has run 10
   minutes. A held restart would miss the consumer's 20 s I/O-fail bound
   whatever the node agent does, and `replica-rebuild` runs first and
   restarts spdk-tgt. The step refuses if any flint volume exists.
1. A 2-replica volume serves a continuously fsync-ing writer.
2. The spdk-tgt on a **non-consumer** replica node is restarted (`kill 1` in
   the node DS sidecar) just after that node agent logs its 60 s monitor
   pass (`[RECONCILE] Reconciliation complete`). The next pass is then
   about a minute away, so only the restart wake can bring the leg back in
   time. A restart late in the cycle would pass without it. The test checks
   the container really restarted: a kill that did nothing would pass the
   watch for nothing.
3. For 120 s, the I/O-fail bound (20 s) plus a full pass of the consumer's
   60 s monitor, it requires:
   - the consumer's raid at 2/2 on every read (read with `rpc.py` in the
     consumer's spdk-tgt);
   - the replica `in_sync` in `disk.chert.us/replica-sync-state`;
   - no `disk.chert.us/replica-health` annotation (the volume never reads
     as degraded).
   It then checks that the restarted target serves the volume's subsystem
   again.
4. Asserts: bulk-data md5 intact, append ledger contiguous (zero acked-write
   loss), writer container restart count 0 and still making progress.

Before the node agent woke its replica-export pass on a target restart, the
legs came back only on the agent's 60 s monitor pass, and a restart kept the
leg only when that pass came inside the bound: 3 of 12 restarts in a kind
probe (2026-12-10). Timed just after a pass, as here, a restart on that
code always loses the leg.

`replica-rebuild` (next to this test) covers the other side: a leg that is
really gone (its spdk_tgt frozen) is dropped, marked stale and rebuilt.

## Requirements

- ≥ 2 workers with initialized flint storage (the 2 replicas must land on
  different nodes so a non-consumer leg exists).
- `jq` on the test runner; `rpc.py` at `/usr/local/scripts/rpc.py` in the
  spdk-tgt image.

## Cluster impact — run isolated

Replacing the node pods and restarting spdk-tgt interrupt every volume on
those nodes. This test runs in the replica-rebuild suite
(`chainsaw-replica-rebuild.yaml`, `parallel: 1`) and must not run against
a cluster carrying unrelated live volumes.

## Run

```sh
chainsaw test --config chainsaw-replica-rebuild.yaml --test-dir tests-replica-rebuild
```
