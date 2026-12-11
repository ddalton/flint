# rwx-replicated

A ReadWriteMany claim on a 2-replica class (`numReplicas: "2"`) is served
by one NFS server over the volume's raid1, and holds what two nodes write.

1. A StorageClass with two replicas and an RWX claim on it.
2. Two pods on two nodes (required anti-affinity) mount the claim. Each
   checks that `/data` is an NFS mount, writes 64 MiB of random data with
   its checksum and 500 small files (each phase timed), then waits for the
   other's `done-*` marker and checks the other's data: the checksum and
   the file count.
   The claim must be NFS-served (`nfs.chert.us/enabled`), with two replica
   nodes, from an NFS server on one of them.
3. Both replicas are `in_sync` in the PV's `disk.chert.us/replica-sync-state`:
   both legs took the writes.
4. The pods and the claim are deleted; the PV and the NFS server's backing
   PV (`flint-nfs-pv-<pv>`) must be gone within 300 s.

Before this test, the suites covered RWX only on single-replica volumes and
replicated volumes only as ReadWriteOnce; nothing ran the NFS server over
a raid1. On 2026-12-11 (kind, box) a 2-replica RWX writer of 200 MB and
2000 small files took 457 s, where a 1-replica one took 74 s; the waits
here allow for that. The cause was the rig, not the driver: every kind
node's SPDK target polled core 0 of the one host, and a replicated
volume's I/O waited on two of them in turn (with a core each, a 2-replica
RWX fsync'd file took 8.8 ms instead of 210 ms; branch
tests/kind-spdk-cores gives each target its own core).
