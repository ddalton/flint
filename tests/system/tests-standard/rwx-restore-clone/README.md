# rwx-restore-clone

A ReadWriteMany claim made from a data source must be served through an
NFS server like any other RWX claim, so that pods on different nodes share
one filesystem.

1. A ReadWriteOnce source claim gets a file (`source.txt`), then a
   VolumeSnapshot of it.
2. Two ReadWriteMany claims: `rwxr-restored` from the snapshot and
   `rwxr-cloned` from the source claim.
3. Two pods per claim, on two nodes (required anti-affinity). Each checks
   the source's file, writes its own file and waits up to 180 s for its
   partner's. Only a shared filesystem shows the partner's file.
4. The pods and both claims are deleted; both PVs must be gone within
   300 s.

On a failure the catch prints, for each claim, its PV's attributes,
whether a `flint-nfs-<pv>` server pod exists, and the VolumeAttachments
of the PV and of its NFS backing PV.

Until 2026-12-11 a restore or clone never got `nfs.chert.us/enabled` in
its volume context. ControllerPublish routes a ReadWriteMany publish on
that key, so it attached such a claim as a block device to each node
that mounted it. The node side and the background loops classify by the
PV's access modes and took it for NFS-served. On main 54a8454d (kind): the
second node's stage ran `e2fsck -fy` on the disk live on the first node
and refused to mount it; when it retried, the first node lost its path to
the disk and its ext4 shut down; and after the pods went, the node's
unmount-only unstage left the disk connected, so the lvol refused to be
destroyed and the PV stayed Released (step 4 checks this).

Needs two schedulable nodes with flint storage; with one, a pod stays
Pending and the step times out.
