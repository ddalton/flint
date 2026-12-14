# RWX Single-Replica Test

## Purpose

Tests ReadWriteMany (RWX) volume support with a single-replica volume using NFS.

## Test Scenario

1. **Create RWX PVC** (`00-pvc.yaml`)
   - Request `ReadWriteMany` access mode
   - Single replica volume (default)
   - Should trigger NFS server pod creation

2. **Deploy 3 Writer Pods** (`01-pods.yaml`)
   - All pods mount the same RWX PVC simultaneously, spread over the
     nodes (preferred anti-affinity), so more than one NFS client writes
   - Each pod writes to:
     - Shared file: `/data/shared.log`, one line a second, each append made
       holding an exclusive lock on `/data/shared.lock` (see below)
     - Individual file: `/data/writer-N.log` (per-pod file)
   - Tests concurrent writes and NFSv4 byte-range locking

3. **Verify Data Integrity** (`02-verify.yaml`)
   - Waits until all 3 writers have logged `Completed` (at most 120 s)
   - Checks that `shared.log` holds exactly 10 lines from each writer
   - Verifies individual logs exist and show completion
   - Confirms RWX volume is truly shared

4. **Cleanup** (`03-cleanup.yaml`)
   - Deletes all pods and PVC
   - NFS server pod should be automatically cleaned up

## Expected Behavior

### NFS Server Pod

- CSI controller should create `flint-nfs-<volume-id>` pod
- Pod scheduled on the node where the volume replica resides
- Exports volume over NFS on port 2049

### Client Pods

- All 3 writer pods should start successfully
- Each pod mounts NFS export (not ublk device)
- Concurrent writes to shared file work correctly
- Individual per-pod files are created

### Data Verification

- `shared.log` contains interleaved messages from all 3 writers, all 30
- Each writer's individual log shows completion
- Verifier pod can read all files

## Why the appends to `shared.log` are locked

NFS has no atomic append. A client appending with `O_APPEND` writes at the
file size it last saw, so when two clients append at nearly the same moment
both lines land at the same offset and one is lost (open(2): "O_APPEND may
lead to corrupted files on NFS filesystems if more than one process appends
data to a file at once"). This test used to append without a lock and
accept 5 of each writer's 10 lines. On 2026-12-08 it failed once on main's
CI (the verifier's output was not captured); on a kind cluster on the build
box, appends from two nodes lost lines in every round. The Linux kernel NFS
server loses
these appends the same way: in 30 rounds of rapid appends from two nodes,
knfsd lost 119 of 900 and Flint 229 of 900.

Each writer now takes an exclusive lock (`flock`, which the Linux NFS client
sends as an NFSv4 LOCK) on `shared.lock` around every append. Holding it,
the append's open sees every earlier line and its close flushes the new
line before the lock is released, so no line may be lost, and the verifier
requires all 30. A shortfall now means the lock or the server failed.

## Prerequisites

- NFS support must be enabled in Helm values (`nfs.enabled=true`)
- NFS server image must be available
- At least one node with available storage

## Running the Test

```bash
cd tests/system
chainsaw test --config chainsaw-standard.yaml --test-dir tests-standard/rwx-single-replica
```

## Success Criteria

- ✅ PVC bound successfully
- ✅ NFS server pod created and running
- ✅ All 3 writer pods running simultaneously  
- ✅ Shared log contains all 10 messages from each writer
- ✅ Verifier pod succeeds
- ✅ Cleanup completes without errors

## Failure Scenarios

### NFS Disabled

If `nfs.enabled=false`:
- PVC creation should fail with error message
- Test should fail gracefully

### NFS Server Issues

If NFS server pod fails to start:
- Writer pods will be stuck in `ContainerCreating`
- Test will timeout

### Mount Failures

If NFS mount fails:
- Pods will be stuck or in `CrashLoopBackOff`
- Check pod events and CSI driver logs

## Architecture Diagram

```
┌─────────────────────────────────────────────────────────────┐
│ Node A (has volume replica)                                 │
│                                                              │
│  ┌──────────────┐         ┌─────────────────┐              │
│  │ ublk Device  │◄────────│ NFS Server Pod  │              │
│  │ /dev/ublkb5  │         │ (flint-nfs-...) │              │
│  └──────────────┘         │                 │              │
│         ▲                 │ Exports:        │              │
│         │                 │ /exports/vol-id │              │
│    lvol UUID              └────────┬────────┘              │
│                                    │ NFS port 2049         │
└────────────────────────────────────┼────────────────────────┘
                                     │
                    ┌────────────────┼────────────────┐
                    │                │                │
         ┌──────────▼─────┐   ┌─────▼──────┐   ┌────▼────────┐
         │ Node B/C/D     │   │ Node B/C/D │   │ Node B/C/D  │
         │                │   │            │   │             │
         │ rwx-writer-1   │   │ rwx-writer-2   │ rwx-writer-3│
         │ (NFS mount)    │   │ (NFS mount)│   │ (NFS mount) │
         │ /data/         │   │ /data/     │   │ /data/      │
         └────────────────┘   └────────────┘   └─────────────┘
                    │                │                │
                    └────────────────┴────────────────┘
                                     │
                              Shared NFS export
                           All see same files
```

## Related Files

- **NFS Module**: `spdk-csi-driver/src/rwx_nfs.rs`
- **CSI Integration**: `spdk-csi-driver/src/main.rs` (CreateVolume, ControllerPublishVolume, NodePublishVolume)
- **Helm Configuration**: `flint-csi-driver-chart/values.yaml` (`nfs.enabled`)

