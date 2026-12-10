# pvc-clone-replicated

A 2-replica volume (`numReplicas: "2"`) through the two paths csi-sanity's
r3 pass found missing (fixed 2026-12-10):

1. **Expand before first use.** The PVC grows from 1Gi to 2Gi before any
   pod has used it; the PV must reach 2Gi without a stage. The expand used
   to wait for the replica sync record, which the first stage writes.
2. **Clone of a replicated volume.** A writer fills the source and holds it
   staged; a clone PVC of it must bind with two replicas, carry the
   payload (md5), and get its second replica built from it before a pod
   first stages it; that stage admits the replica, so both are in sync.
   A replicated clone source used to be refused with FAILED_PRECONDITION.
   (Built after the stage, the replica could rejoin the serving raid only
   through an empty slot, which needs an spdk-tgt with series patch 0016:
   until then it waits for the next stage.)

The writer also checks that the filesystem has the expanded size.
