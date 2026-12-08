# A ROX reader on another node must not cut the NFS server off from its disk

A ReadOnlyMany volume is served by an NFS server pod. The pod runs on the
volume's node and reaches its disk through the synthetic backing PV
(`flint-nfs-pv-<id>`), over NVMe-oF with the chart's default `nvmeof`
backend. The readers mount NFS: their VolumeAttachments are on the ROX PV
itself, and they never connect to the disk.

Until 2026-12-08 the node agent's export rehydration pass (every 60 s)
skipped only ReadWriteMany PVs as NFS-served. A ROX PV was processed as a
block volume, and its reader's VolumeAttachment was taken for the block
consumer. The storage node then rebuilt the volume's export for that reader:
it admitted the reader's node and removed the NFS server's own node. SPDK
drops a removed host's controllers, so the NFS server's kernel lost its
backing disk, and its reconnects were refused until a later pass put it back.
On kind a reconnect never succeeds, so the controller sat in error recovery
until `ctrl_loss_tmo` (300 s), dropping the server's pending writes, and every
`sync` on the host hung behind it (this is what failed `clean-shutdown`).

## What the test does

1. Writes a file to an RWO volume and snapshots it.
2. Restores the snapshot as a ROX PVC and starts ONE reader, pinned to a node
   other than the source volume's. The restore lands on the snapshot's node,
   and so does the NFS server.
3. Checks the layout it depends on (the NFS server is not on the reader's
   node), then watches the NFS server node's kernel controller for the
   volume, from a pod on that node, every 5 s for 150 s (two rehydration
   passes). Every sample must read `live`.

It fails before the fix within one pass of the reader attaching. With the
`ublk` backend a same-node backing disk has no NVMe-oF connection, and the
test says SKIP.
