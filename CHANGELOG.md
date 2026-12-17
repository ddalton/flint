# Changelog

All notable changes to Flint CSI will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

The public API surface for SemVer purposes is the CSI gRPC verbs, the
StorageClass `parameters` schema, and the `volume_context` key
namespace. Internal Rust types and node-agent HTTP routes are not
covered by the stability guarantee.

## [Unreleased]

### Added

- **The node pods can set the kernel's default workqueue affinity scope**
  (`node.workqueueAffinityScope`, empty by default, which changes nothing). On
  a 96-core Graviton4 client reading pNFS at about 30 GiB/s, `cpu` cut client
  CPU from 1.2-1.4 to 0.6-0.7 cores per GiB/s at nconnect 8 and 16 (kernel
  6.18). It is a node-wide setting, so measure other workloads first. Needs
  kernel 6.6 or later; kernel 7.1 changed its own default to `cache_shard`,
  which targets the same contention.
- **The maintenance roller can roll a node that hosts a consumer's raid**,
  where it refuses today (`maintenance.drainRoll.rollConsumerNodes`, off by
  default). Such a node is taken last. Its csi-node pod is deleted only with
  every replica of what is consumed there in sync, the node agent rebuilds the
  raids in place, and each consumer on the node pauses until it has. A node
  drained while its volume was consumed elsewhere, onto which that consumer
  then moves, is still abandoned and taken last. A node abandoned three times
  in one campaign is no longer drained and is reported. With the setting off
  the roller behaves as before. Design and model: `spdk-csi-driver/docs/roll-consumer-nodes.md`.
  Drilled on EC2 (3 nodes, a three-replica postgres under load, upgraded from
  1.67.0 with both settings on): the consumer's node was rolled last, the
  consumer never moved, and its commits paused 7 to 9 s.
- **The node agent can rebuild a raid it owes as soon as it starts**
  (`maintenance.bootRepair.enabled`, off by default). On the nvmeof backend a
  restarted csi-node pod's consumers wait about two minutes today, for the
  detector to see the raid missing twice; the rebuild itself takes under a
  second. With this on the agent tries at once and every five seconds, and
  rebuilds only if every replica is recorded in sync and attaches. Otherwise
  it creates nothing and the detector's repair runs when it would have. On
  EC2 the consumer of a rolled node paused 7 to 9 s with it and 127 s without
  it, and the restart gate's kill of every csi-node pod at once (2.11) stalled
  18 s, against 138 s for 1.67.0.

### Changed

- The `MaintenanceNodeRefused` event no longer says that nothing rebuilds the
  raid after a consumer node's pod is deleted. The node agent does; the roller
  refuses because the consumer would pause while it does.

- **A diagram of a three-replica block volume**, `docs/architecture/csi/` (SVG,
  PNG and the script that draws it): the application's node runs the RAID1 in its
  SPDK target over the local replica and NVMe-oF/TCP legs to the other two nodes,
  every write goes to all three replicas, and each read goes to the replica with
  the fewest reads in flight.
- **An article on the restart drills**, `docs/articles/2026-12-restart-drills.md`:
  what the restart gate runs before every release, the rejoin race it caught in
  1.67.0-rc1, how the gate itself was tested, and a brief benchmark beside
  Mayastor 2.12.2 on EC2.
- **The record shape's volume resize, model-checked at three replicas**
  (`formal/results/2026-12-07-record-resize/`): every arm holds in the lost,
  crash, zombie and both shapes, up to 49.5 B states, and fails without the
  barrier. It was queued at 1.65.0; the resize is model-checked, not proved.

### Fixed

- **A lean writer's orphan sweep no longer deletes a UI save that committed
  during its collection pass.** The sweep judged what is cited by the document
  the writer's own commit installed. The gateway commits without the writer's
  lease, so a save that lands after that commit is cited only by a newer
  document, and only its 600 s write-age grace kept the sweep off its handle.
  A pass that reached its orphan sweep later than that took the handle, and
  the live document then cited bytes that no longer existed. The same held for
  a save that sat that long between its PUT and its commit. The sweep now
  re-reads the pointer before it deletes, and spares what the current document
  cites as well. That costs one GET, plus a document load when the pointer
  moved. Found while modelling lean snapshots.
- **A block-class (scsi layout) READ layout covers up to 1 GiB from the read,
  so an O_DIRECT reader no longer needs a LAYOUTGET for every read.** The MDS
  granted exactly the range asked for, and Linux asks for only the I/O's own
  range on O_DIRECT reads, so each read of a cold pass waited for its own
  LAYOUTGET, one at a time. On the box rig (stock 6.12 client, NVMe/TCP over
  loopback, a 1 GiB file), one pass took 1,024 LAYOUTGETs at 1 MiB per read
  and ran at 1.44 GiB/s, or 8,192 at 128 KiB and 0.21 GiB/s, against 3.44
  GiB/s raw; with the window it takes one, at 2.96 and 4.22 GiB/s. The window
  stops at EOF, so its NONE_DATA filler stays inside the file, and it is
  never smaller than what was asked. `FLINT_PNFS_SCSI_READ_WINDOW` (bytes)
  changes it. Buffered reads already asked to EOF and are unchanged.
- **A multi-replica volume's legs are spread over the nodes, and one is on
  the consumer's node.** Placement took the first nodes in the API's list
  order and each one's first disk with room, and ignored the topology hint,
  so every multi-replica volume landed on the same first nodes and the
  consumer's raid often had no local leg. The first leg now goes on the
  consumer's node (WaitForFirstConsumer's selected node) when it has room;
  the rest go on the nodes with the fewest lvols, then the most free space,
  each on its emptiest disk. The lvol count comes first because an unwritten
  thin volume takes no free space. Existing volumes keep their legs. Two
  volumes created at once can still pick the same disk: placement reserves
  no space.
- **pNFS READ and RW layouts cover the whole file, so a reread or a write
  to a file already open no longer goes through the MDS.** The MDS granted
  the range the client asked for, and Linux asks for a single page whenever
  the file has cached pages or a layout is already held. Each grant also
  carried a new stateid, which Linux treats as new state: it drops the
  reply, marks the layout it holds for return and sends the I/O through the
  MDS. On EC2, with four data servers, the MDS relayed about 77% of a cold
  Sail run's 12.7 GB of reads; with whole-file layouts it relayed 0.01 GB.
  Ten cold queries over a 10.8 GB Parquet table went from 57.3 to 44.4 s
  with Comet and from 50.2 to 44.2 s with Sail. RFC 8881 allows a reply
  wider than the request, and nothing in flint reads a granted range back.
- **A pNFS client that holds a layout keeps its stateid when it asks for
  more** (RFC 8881 §12.5.3). A LAYOUTGET presenting a layout stateid now
  extends that layout in place, with the seqid bumped, instead of minting
  a second one, which Linux drops. A write to a file that a reader on the
  same client held a READ layout for went entirely through the MDS: on a
  test rig, 256 MB through the MDS before, 0 after, all of it to the data
  servers. A layout stateid the MDS revoked, or holds for another client or
  file, or with a seqid ahead of its own, is refused NFS4ERR_BAD_STATEID,
  and the client asks again with its OPEN stateid.
- **A pNFS LAYOUTRETURN returns only the iomode it names.** A writer
  closing while a reader on the same client has the file open returns RW
  and keeps READ, and the reply now says which stateid the READ segments
  are still held under. The whole layout was dropped, so the reader's next
  read cost a LAYOUTGET.
- **A CB_LAYOUTRECALL answered NFS4ERR_DELAY is sent again**, with the same
  stateid, until the client takes it or the callback timeout passes. Linux
  answers DELAY when the recall overtakes the LAYOUTGET reply it follows.
  The MDS counted DELAY as a refusal and revoked the layout, which the
  client went on holding.
- **A LAYOUTGET for iomode ANY is refused NFS4ERR_BADIOMODE**, as RFC 8881
  §18.43.3 requires, before it can start a delegation recall.
- The pNFS state database keys a layout by its stateid's `other`, so a
  layout whose seqid moved on leaves no stale row for the next MDS start to
  load. The schema moves from 13 to 14, and flint has no migrations: an MDS
  started on a database written by an older build stops and says so.
  Delete the state file and the MDS rebuilds it.
- **A pNFS block-layout (SCSI) client can write a second range of a file
  it holds.** Linux asks for a block layout per contiguous run of dirty
  pages, so a second LAYOUTGET while the first layout is held is the normal
  case. Every one minted a new stateid, which Linux drops, and the write
  went to the MDS, which answers NFS4ERR_IO for a block-layout file. The
  MDS now extends the held layout under its stateid. A stateid it revoked,
  or holds for another client or file, is refused NFS4ERR_BAD_STATEID
  before anything is allocated. A LAYOUTRETURN of part of the layout keeps
  the rest and says so in the reply. A LAYOUTGET and a LAYOUTRETURN for one
  file no longer interleave between the extent allocator and the layout
  the recall path finds.
- **Block layouts work for every client id.** Client ids are random 64-bit
  values, and the extent allocator refused any of 2^63 or more when it
  granted, returned or fenced, so about half of all clients got
  NFS4ERR_LAYOUTTRYLATER for every block LAYOUTGET. The allocator stores
  the id's bits, as the rest of the state database already did.
- **A block-layout client that answers a recall is no longer fenced for
  it.** When the MDS reclaims a file's extents (a truncate or a remove), it
  recalled each holder's layout and revoked the layout at once, whatever
  the client answered, so a client that took the recall and returned its
  layout was fenced anyway. The MDS now waits, up to the callback timeout,
  for the clients that took the recall to return their layouts, and
  fences only the ones still holding extents then. On a remove, a client
  that answers it holds no layout for the file has its grant rows dropped.
  The recall now names the SCSI layout type, not the files type. While a
  file's extents are being reclaimed, a new block LAYOUTGET for it is
  refused NFS4ERR_RECALLCONFLICT, as knfsd does, and grants already in
  flight finish first. A LAYOUTRETURN that arrives after the file was
  removed now drops the client's rows.

## [1.67.0] - 2026-12-12

The CSI driver moves, and every image and chart moves with it. A replica
that is unreachable when its volume is staged now gets an empty slot in
the volume's raid and rejoins it while the volume serves, instead of
waiting until the volume is next staged (series patch 0016). A replicated
volume can be cloned, and expanded before its first use. A restore or
clone that was interrupted part way is finished by the provisioner's
retry. A ReadWriteMany or ReadOnlyMany claim restored or cloned is served
through NFS. A replica on a node whose spdk-tgt restarts keeps its place
in the raid, and a replica that hot-rejoined from a copy on the consuming
node keeps its connection. A volume whose pod moved to another node can
be deleted again. A hot rejoin whose copy fails after the replica has
joined the raid is handed to the reconciler at its next tick, instead of
after a five-minute grace. The README has a quick start for the block
driver. `spdk-tgt` moves to **1.11.0**, the first published
image with patch 0016. Published at `1.67.0` (and `1.67`, `1`, `latest`),
multi-arch (amd64 + arm64): `flint-driver`, `flint-pnfs`,
`flint-lite-operator` (with its `flint-lean-operator` alias),
`flint-sync`, `flint-passthrough-mounter`, `flint-s3-csi`,
`flint-s3-worker`, `flint-s3-worker-lean`, `flint-forge-operator`,
`flint-forge-syncer` and `flint-forge-git`; and `spdk-tgt:1.11.0`, amd64
as before. Charts, all at appVersion `1.67.0`: `flint-csi-driver-chart`
1.67.0, `flint-lite` 0.7.15, `flint-lite-operator` 0.6.15,
`flint-nfs-client` 0.2.15, `flint-forge` 0.8.13, `flint-lean` 0.14.19,
`flint-passthrough` 0.5.19 and `flint-s3-csi` 0.5.17. The crates are not
republished. Every image is built on the Chainguard bases that were
current on 2026-12-12.

**The restart gate passed on rc2** (`tests/chaos/restart-gate.sh`; the
record is `tests/chaos/gate-records/flint-csi-driver-chart-1.67.0.txt`).
It ran on EC2, i4i.2xlarge spot nodes, against a release candidate built
from this release's source: `flint-driver:1.67.0-rc2` (main at #123 plus
#124; the published driver differs from it only by the version pins and
the refreshed bases) with `spdk-tgt:1.11.0-rc1`, the image published as
1.11.0. Every drill ran on one cluster and passed, 2.8 included: a node
holding a remote replica was terminated, and the replica was re-placed and
back in sync in 349 s, live. The run before it, on rc1, failed one check:
replicas were not in sync five minutes after 2.13, because a hot rejoin
whose copy had failed waited out the 300 s reconcile grace (fixed in #124;
see Fixed). A reproduction of that fault on the same cluster demoted the
replica 296 s after the fault on rc1, and 53 s after it on rc2.

Performance, on the same cluster before the gate (rc1, `bench/run-fio.sh`):
a 3-replica volume did about 179,000 random-read and 110,000 random-write
IOPS at queue depth 32 × 4, and a 4 KiB write took about 110 µs at queue
depth 1 (medians of 3 runs). Against 1.60.0's run of the same harness in
October, on other nodes, random reads matched (179,168 against 179,327
IOPS) and random writes were faster (110,130 against 66,149). The
write figure is the hardware's: 110,000 4 KiB random writes a second is
the i4i.2xlarge drive's published limit, and each replica writes every
block to its own drive. October's run also took an epoch snapshot every
300 s, against every 1800 s since 1.60.2.

Validated 2026-12-12, on the build box, on the release tree (main at #125
plus this release's pins). The advisory gate is clean across 7 lockfiles;
every Chainguard pin is current; the lite chart render matches its
fixture; and `crdgen` reproduces the three CRDs. Every shipped binary
builds `--locked` for x86_64 and aarch64 musl, and the binaries carry the
new pins and a marker of each fix that has one (#108, #112, #114, #117,
#118, #122 and #124), along with the barrier, kube 4.2.1 and rusqlite
0.43. Only `flint-nfs-server`, `flint-nfs-proxy` and `flint-pnfs-mds`
link SQLite. The `spdk-csi-driver` lib suite passes 2890 with 0 failed (7
ignored), and the s3csi tests run as root pass 128. `spdk-tgt` 1.11.0 is
not rebuilt: it is the image the restart gate ran (image
`sha256:d796a6d5…`), tagged 1.11.0, and its inputs (`Dockerfile.spdk` and
the patch series) have not changed since it was built. rust-ci passed on
main at #124, and system-chainsaw at #125.

### Added

- The README has a quick start for the block driver: prepare each node
  (hugepages, the NVMe-over-TCP initiator), install the chart from the
  registry, initialize the disks in the dashboard, and mount a test volume.
  The chart README's Quick Start now installs the released chart and points
  to it, instead of a checkout-only install that left out node preparation
  and disk setup.
- spdk-tgt can create a raid1 with an empty slot (series patch 0016):
  `bdev_raid_create` takes `""` for a base bdev of a raid1 without a
  superblock, the raid comes online with the members it names, and
  `bdev_raid_add_base_bdev` fills the slot later. This is the groundwork
  for a replica that is unreachable when its volume is staged: today the
  volume's raid is built without it and has no slot for it, so the replica
  rejoins only when the raid is next assembled. The driver now passes it
  (below). SPDK v26.09 refuses `""`; any request that names every base bdev
  behaves as before.
- Chart, kind mode only: `spdkTarget.kindMode.coreByNode` (`node:core;…`)
  gives each kind node's SPDK target a core of its own, and
  `tests/system/kind-spdk.sh` sets it (`SPDK_CORES=shared` keeps the old
  behavior). Without it every node's target polled core 0 of the one host
  and they shared it: on the test box a 2-replica volume's fsync took
  66-69 ms (ReadWriteOnce) and 210 ms (ReadWriteMany), against 3.1 and
  8.8 ms with a core each. Production clusters run one target per host and
  are not affected.

### Changed

- A replica that is unreachable when its volume is staged rejoins the
  volume's raid while it serves, once it returns and catches up, instead of
  waiting until the volume is next staged. NodeStage now creates the raid
  with an empty slot for each replica it leaves out, which needs an
  spdk-tgt with series patch 0016. A 2-replica volume staged with one
  replica reachable is now a raid with one empty slot, not served direct
  without a raid (`chert.us/degraded-direct`), so it gets its redundancy
  back the same way. With an spdk-tgt that refuses empty slots the stage
  assembles as before. The chart value `driver.raidEmptySlots: disabled`
  turns the empty slots off. While a slot is empty, the volume reads
  as degraded (`disk.chert.us/replica-health`, `VolumeDegraded` events),
  as for a raid that lost a replica while serving; before, a raid built
  without a replica read as healthy.
- The node agent logs an SPDK lookup or teardown that finds its object
  already gone at DEBUG instead of ERROR. These answers are routine: a hot
  rejoin's cleanup deletes its exports on every in-sync node, and probes
  look up exports that may not exist. They made up most of the driver's
  ERROR lines (67 of 79 in a restart-gate run) and hid the real ones. Any
  other failure of those calls, and every failure of any other call, is
  still an ERROR.

### Fixed

- A replica that hot-rejoined a raid, then lost its leg before its data
  was copied over (its copy source's spdk-tgt restarted), stayed recorded
  as a standby for up to five minutes before it was demoted and rebuilt.
  When the hot rejoin's own copy fails after the leg has joined the raid,
  the controller now hands the rejoin to the reconciler, which takes it at
  the next catch-up tick (60 s) instead of after the 300 s grace that
  guards a rejoin window possibly still live in another controller process.
  A rejoin window that has not yet joined the raid keeps the grace. Found
  by the 1.67.0 restart gate on EC2: the leg was lost 24 s after the copy
  source's restart and demoted 272 s later, so the volume missed the
  gate's five-minute deadline for all replicas in sync. No data was at
  risk: the record never called the replica in sync, and the volume served
  on its other replicas.
- A volume whose pod moved to another node could not be deleted: its PV
  stayed `Released`, and every DeleteVolume failed with `guarded_destroy:
  lvol is namespaced by subsystem … with live controller(s)`. The node
  agent's export rehydration pass (every 60 s) rebuilds the consumer side
  of each volume a VolumeAttachment names this node for, and a
  VolumeAttachment stays attached through NodeUnstage and for seconds
  after it, until the volume is detached. A pass in that time, for a volume
  stored on another node, rebuilt what the unstage had torn down: an SPDK
  initiator connected to the storage node's export, and a loopback export
  for a kernel that had disconnected. Nothing removed them,
  and the initiator's live controller kept the lvol from being deleted. The
  pass now rebuilds a volume's consumer side (its loopback export, its
  remote initiator chain, its ublk disk, and the detector entries that
  rebuild them) only when it can take the volume's lock without waiting, so
  never beside a NodeStage or NodeUnstage, and while a stage of the volume
  is mounted on the node. After a csi-node pod restart, the case the pass
  is for, the stage's mount is still there and it rebuilds as before. Found
  on kind, where the replica-restart test refused to start because the
  standard suite had left rwo-pvc-migration's volume behind. Without this
  change the suite left it in 3 of 6 runs; with it, in none of 5.

- A ReadWriteMany claim restored from a snapshot or cloned from another
  claim is served through an NFS server, as a new ReadWriteMany claim is.
  It was attached as a block device to every node that mounted it. The
  first node mounted the volume's ext4 filesystem. The stage on a second
  node ran `e2fsck -fy` on the same disk, live on the first node, and
  refused to mount it, so pods there never started; when that stage
  retried, the first node lost its path to the disk and its filesystem
  shut down, failing the writes in flight. When the pods were gone, the
  node's unstage took the volume for NFS-served and left its disk
  connected, so deleting the claim never finished: the lvol refused to be
  destroyed under a live controller, and the PV stayed Released. A
  ReadOnlyMany claim restored or cloned was served over NFS, but the NFS
  server reconciler, which recreates a dead server for its attached
  clients, skipped it, and its export root did not get the class's
  `nfs.chert.us/dirMode`. CreateVolume now records the NFS keys on a
  restore or clone of a ReadWriteMany or ReadOnlyMany claim, and checks
  the class's `dirMode` before it creates anything, as for a new claim.
- A replica on a node whose spdk-tgt restarts keeps its place in the
  volume's raid instead of dropping out and being rebuilt. The node agent
  brought a restarted target's disks and local exports back within seconds,
  but re-exported the replicas it serves to other nodes only on its next
  60-second pass. A consumer drops a replica it cannot reach for 20 seconds,
  so about two restarts in three left each such volume degraded until
  catch-up had rebuilt the replica. The agent now re-exports them as soon as
  the restarted target's disks are back.
- A PVC clone of a replicated volume (`numReplicas` > 1) is created instead
  of refused with FAILED_PRECONDITION. The driver snapshots the source on
  each in-sync replica, restores the clone from that snapshot with the
  class's replica count, and then deletes the snapshot, as a user would
  through a VolumeSnapshot. The copy the clone was made from stays until the
  clone is deleted, as after a restore.
- A replicated volume can be expanded before it is first used. The expand
  waited for the volume's replica sync record, which is written when the
  volume is first staged, so a resize of a new, unused PVC stayed pending
  until a pod mounted it. A volume without a record now reads as its
  initial record (every replica in sync), as everywhere else in the driver.
- A restore from a snapshot, or a PVC clone, that was interrupted part way
  is finished by the provisioner's retry instead of failing for good. The
  retry found the clone the interrupted attempt had made and failed "File
  exists" on every attempt, and the claim stayed Pending: the orphan sweep
  never reaps lvols of a claim that is still waiting for its volume. A
  restore or clone now takes over the clone (and the temporary snapshot a
  single-replica PVC clone cuts) that an earlier attempt made under the same
  name. It also runs to the end when the provisioner gives up waiting on it,
  as a plain create already does, and the provisioner's retry is answered
  from that run.

- A replica that hot-rejoined a volume's raid from a copy on the consuming
  node lost its connection to the raid again straight after the rejoin. This
  is the case when the consumer holds the volume's only in-sync replica, as
  for a 2-replica volume served where its healthy replica lives. The rejoin's
  cleanup took the copy source's access off the rejoined replica, and here
  the copy source was the consumer itself. Writes then waited on the
  rejoined replica until it dropped out of the raid, and the volume was
  degraded again. The cleanup now leaves the consumer's access in place.

## [1.66.0] - 2026-12-10

The CSI driver moves, and every image and chart moves with it. An fsync
on a flint volume now reaches the drive of every replica (series patch
0015). Hot rejoin no longer pauses a volume's writes for an add that
cannot succeed, and no longer fails its quiesce window on a scheduler cut
or on SPDK's examine. A ReadOnlyMany reader on another node no longer cuts
the volume's NFS server off from its disk. `osv-scanner.toml` now accepts
three advisories, all unmaintained-crate notices with no fix; the
GHSA-qwgh-2vcv-g2f7 entry, which matched nothing, is gone. `spdk-tgt`
moves to **1.10.0**, the first published image with patch 0015. Published
at `1.66.0` (and `1.66`, `1`, `latest`), multi-arch (amd64 + arm64):
`flint-driver`, `flint-pnfs`, `flint-lite-operator` (with its
`flint-lean-operator` alias), `flint-sync`, `flint-passthrough-mounter`,
`flint-s3-csi`, `flint-s3-worker`, `flint-s3-worker-lean`,
`flint-forge-operator`, `flint-forge-syncer` and `flint-forge-git`; and
`spdk-tgt:1.10.0`, amd64 as before. Charts, all at appVersion `1.66.0`:
`flint-csi-driver-chart` 1.66.0, `flint-lite` 0.7.14,
`flint-lite-operator` 0.6.14, `flint-nfs-client` 0.2.14, `flint-forge`
0.8.12, `flint-lean` 0.14.18, `flint-passthrough` 0.5.18 and
`flint-s3-csi` 0.5.16. The crates are not republished. Every image is
built on the Chainguard bases that were current on 2026-12-10.

**The restart gate passed, over two runs on one cluster**
(`tests/chaos/restart-gate.sh`; the record is
`tests/chaos/gate-records/flint-csi-driver-chart-1.66.0.txt`). It ran on
EC2, i4i.2xlarge spot nodes, against a release candidate built from this
release's source: `flint-driver:1.66.0-rc2` (main with #108; the
published driver differs from it only by the version pins and the
refreshed bases) with `spdk-tgt:1.10.0-rc1`, the image published as
1.10.0. The gate now also runs three drills for faults found live after
earlier releases had passed it (2.12, 2.13 and 2.14), and, with a fourth
node, 2.8, which terminates the node of one of a volume's remote replicas.
An earlier run, on rc1, ended in a spot reclaim, but its 2.14 had shown
hot rejoin pausing a raid that had no slot for the returning replica,
every ~7 minutes (fixed in #108; see Fixed). On rc2, every drill passed
but 2.8, which failed one check: its driver-log scan counted the hot
rejoin's own cleanup, which deletes its temporary exports on every node
and logs each miss at ERROR. Every product check of that 2.8 passed. With
the scan fixed, 2.8 ran again on the same cluster after a fresh install,
and passed: the lost replica was re-placed and back in sync in 275 s,
live. The record keeps both runs' result lines, the failed 2.8 included.
Two known-bad configurations failed the drills as they must: 2.14 on the
rc1 driver, and 2.12 with all three dead-path bounds turned off.

Validated 2026-12-10, on the build box, on the release tree (main at #110
plus this release's pins). The advisory gate is clean across 7 lockfiles,
with the three accepted unmaintained-crate notices; every Chainguard pin
is current; the lite chart render matches its fixture; and `crdgen`
reproduces the three CRDs. Every shipped binary builds `--locked` for
x86_64 and aarch64 musl, and the binaries carry the new pins and a
marker of each fix above (#99, #101, #106 and #108), along with the
barrier, kube 4.2.1 and rusqlite 0.43. Only `flint-nfs-server`,
`flint-nfs-proxy` and `flint-pnfs-mds` link SQLite. The `spdk-csi-driver`
lib suite passes 2871 with 0 failed (7 ignored), and the s3csi tests run
as root pass 128. `spdk-tgt` 1.10.0 is not rebuilt: it is the image the
restart gate ran (image `sha256:bb53497d…`), tagged 1.10.0, and its
inputs (`Dockerfile.spdk` and the patch series) have not changed since it
was built. rust-ci and system-chainsaw passed on main at #108.

### Fixed

- A replica that came back after dropping out of a 2- or 3-replica volume
  could take many times longer than it should to rejoin, or not rejoin
  within 15 minutes. Two things failed the hot rejoin's quiesce window, and
  each failure sent the replica back through a full catch-up before the next
  try. First, the epoch scheduler and a hot rejoin could take the same epoch
  number: the scheduler checked for a hot rejoin, a rejoin claimed the
  volume a moment later and picked the next epoch for its final snapshot,
  and the scheduler then cut that epoch first. The window refuses a snapshot
  name that already exists, so it unwound. Now a hot rejoin waits for a
  scheduler cut already in flight before it picks. Second, the window cloned
  the replica's new head from the final snapshot as soon as that snapshot's
  bdev appeared on the replica's node, while SPDK was still examining it and
  held it open for writing. SPDK then made the clone degraded, with no bdev,
  yet reported success, and the window removed the replica export's
  namespace before it failed to add the missing head. Now the window waits
  for SPDK's examine, and checks that the head is a bdev before it touches
  the namespace. No data was at risk: the replica was stale for the whole
  window. A kind drill that drops one replica of a 3-replica volume found
  both: after a 90 s network cut, three windows in a row failed (one of
  each, then the clone again), and the replica was still not back 15
  minutes later.

- A hot rejoin no longer pauses a volume's writes every few minutes for an
  add that cannot succeed. When a 3-replica volume's pod moves while one
  replica is unreachable, the volume's new raid is built from the two
  replicas it can reach and has no slot for the third. The returning
  replica is correctly rebuilt and then waits as a standby until the raid
  is next assembled. Until now, hot rejoin did not check for a free slot.
  Every ~7 minutes it paused the live raid's I/O (about 0.4 s), snapshotted
  every replica, and failed the add ("no empty slot found", -22). The
  failure sent the standby back through catch-up, and the controller the
  attempt connected was left for catch-up to cut. Now hot rejoin refuses
  before it pauses anything when the raid has no empty slot, and an attempt
  that fails detaches the controller it connected. No data was at risk: the
  add failed before it changed the raid. The restart gate's 2.14 drill on
  EC2 found it.

- An fsync on a flint volume was acknowledged with the data possibly still
  in the drive's volatile write cache, so a power loss could take writes an
  application had been told were durable. Nothing below a volume ever
  flushed the drive: the io_uring disk bdev took no FLUSH, the blobstore
  never flushed its device, and a 2- or 3-replica volume's remote legs
  completed every FLUSH without sending it (SPDK's `bdev_nvme` default
  `enable_flush = false`). The NVMe-oF target also dropped the FUA bit, which
  Linux sets on journal commits and `O_DSYNC` writes instead of sending a
  FLUSH. Now a FLUSH reaches every replica's drive, and a FUA write completes
  only after a FLUSH that follows it (SPDK patch 0015, and the node agent
  always sets `enable_flush`). On the box, 200 fsyncs went from 0 drive
  FLUSHes to 402 on a 1-replica volume and to 804 on a 2-replica volume
  (both replicas' drives), and 200 `O_DSYNC` writes from 0 to 202 and 404.
  On a drive with a volatile cache an fsync now waits for that flush, as it
  does on a local disk. Drives that report no volatile write cache, such as
  AWS i4i instance storage, are unaffected: the kernel and `bdev_nvme` skip
  the flush, so it costs nothing there.

- A ReadOnlyMany volume read from a node other than its NFS server's could
  cut the NFS server off from its own disk. The node agent's export
  rehydration pass, which runs every 60 s on every node, treated only
  ReadWriteMany volumes as served through NFS, which it has done since it
  arrived in 1.16.0; flint serves ROX through NFS too. On the volume's node,
  the pass took a ROX reader's VolumeAttachment for the volume's block
  consumer: it rebuilt the volume's NVMe-oF export for the reader's node
  and removed the NFS server's node from the export's allowed hosts. SPDK
  drops a removed host's connections, so the NFS server lost its backing
  disk within a minute of the reader attaching, and its reconnects were
  refused until a later pass put its node back (60 s later in the run that
  found it). With the chart's default `nvmeof` backend this includes an NFS
  server on the volume's own node. Meanwhile the server's I/O stalled and
  readers' uncached reads hung. On the reader's node the same pass built an
  NVMe-oF chain to a volume it only mounts over NFS. On a kind cluster the
  cut never healed (a reconnect there is always refused), so the server's
  writes were dropped at `ctrl_loss_tmo` and every `sync` on the host hung
  behind it, which is what failed the `clean-shutdown` system test in the
  standard suite. The pass now uses the CSI RPCs' own classification:
  a volume is NFS-served when its access modes include ReadWriteMany or
  ReadOnlyMany. As a second check, it treats a PV that has an NFS backing
  PV as NFS-served whatever its access modes say, and logs a warning.
  Six other places told NFS-served volumes apart with the same RWX-only
  test, and now use the same classification: replica export
  reconciliation, lost-data-path detection, hot-rejoin, catch-up, the
  maintenance roll and the cutover planner's flag clearing. No failure
  from them was observed: a two-replica ROX volume read from its NFS
  server's node ran 180 s with no false data-path loss and no server
  bounce before this change. A new system test in the standard suite,
  `rox-cross-node-reader`, puts a ROX volume's only reader on a node other
  than its NFS server's and watches the server node's connection to its
  disk for two passes. Built from main before this fix, it failed 36 s
  into the watch, when the pass ran; with the fix the connection stayed
  live for all 150 s.
- The `rwx-single-replica` system test (nfs-only and standard suites)
  appended to one shared file from several NFS clients without a lock and
  accepted 5 of each writer's 10 lines. NFS has no atomic append, so two
  clients appending at once can write at the same offset and lose a line.
  On 2026-12-08 the test failed once on main's CI (its verifier's output
  was not captured); on a kind cluster on the build box, appends from two
  nodes lost lines in every round. The Linux kernel NFS server loses these
  appends too: in 30 rounds of rapid appends from two nodes, knfsd lost
  119 of 900 and Flint 229 of 900. Each append is now made holding an
  exclusive `flock` (an NFSv4 LOCK), the writers are spread over the
  nodes, and the verifier requires all 30 lines. It now waits for the
  writers to complete instead of sleeping a fixed 15 s, and on failure CI
  captures the verifier's and the writers' output.

### Known limitations

- **A sudden power loss can damage the volumes on a drive with a volatile
  write cache.** SPDK's blobstore, which keeps the map of every volume on
  a disk, assumes the disk keeps writes in the order they complete. A
  drive with a volatile cache (`write back` in
  `/sys/block/<disk>/queue/write_cache`, as on most consumer SSDs) can
  write its cache out in any order, so after a power loss a volume, or
  every volume on the disk, can fail to open, two volumes can end up
  sharing space, a deleted volume can come back with its data cleared, and
  a thin volume can show data from a volume deleted earlier. Data an
  application flushed is on the drive (the fsync fix above), but cannot be
  read if its volume no longer opens. Drives that report no volatile cache
  (many datacenter SSDs with power-loss protection, AWS i4i instance
  storage, EBS) are not affected, and neither is a crash or restart that
  keeps the drive powered. The README's "Drives with a volatile write
  cache" says how to check a disk and what to do. Turning a consumer
  drive's cache off fixes it but costs almost all of its write speed: on a
  Crucial P310, random 4 KiB writes to a thick volume dropped from 516,000
  to 22,500 IOPS. An SPDK patch that orders the blobstore's writes passes
  SPDK's unit and functional suites but, as written, costs thin volumes
  82-95% of their first-write speed on such a drive, so it is not shipped.

### Changed

- `osv-scanner.toml` no longer ignores GHSA-qwgh-2vcv-g2f7. On 2026-10-30
  the advisory narrowed to block-buffer 0.11.0 up to 0.12.1. Flint's
  lockfiles carry 0.10.4, outside that range, and 0.12.1, which has the fix,
  so the entry matched nothing and osv-scanner reported it unused. The three
  unmaintained-crate acceptances stay.

## [1.65.0] - 2026-12-08

The CSI driver moves, and every image and chart moves with it. raid1
gets a membership barrier: a lost leg is recorded before the writes that
missed it are acknowledged (series patch 0014; a new chart value,
`driver.membershipBarrier`, default on, so this is a minor release). A
restage no longer serves a stale leg beside an in-sync one. kube moves to
4.2.1 and serde_json to 1.0.157 for three advisories, and rusqlite to 0.43
(SQLite 3.54.1) for a fourth, which 1.63.0 and 1.64.0 shipped accepted.
`osv-scanner.toml` accepts three advisories, all unmaintained-crate
notices with no fix. (Corrected after the release: this line said four,
counting GHSA-qwgh-2vcv-g2f7, but that entry had matched nothing since the
advisory narrowed to block-buffer 0.11.0 up to 0.12.1 on 2026-10-30.)
`spdk-tgt` moves
to **1.9.0**, the first published image with patch 0014. Published at
`1.65.0` (and `1.65`, `1`, `latest`), multi-arch (amd64 + arm64):
`flint-driver`, `flint-pnfs`, `flint-lite-operator` (with its
`flint-lean-operator` alias), `flint-sync`, `flint-passthrough-mounter`,
`flint-s3-csi`, `flint-s3-worker`, `flint-s3-worker-lean`,
`flint-forge-operator`, `flint-forge-syncer` and `flint-forge-git`; and
`spdk-tgt:1.9.0`, amd64 as before. Charts, all at appVersion `1.65.0`:
`flint-csi-driver-chart` 1.65.0, `flint-lite` 0.7.13,
`flint-lite-operator` 0.6.13, `flint-nfs-client` 0.2.13, `flint-forge`
0.8.11, `flint-lean` 0.14.17, `flint-passthrough` 0.5.17 and
`flint-s3-csi` 0.5.15. The crates are not republished. Every image is
built on the Chainguard bases that were current on 2026-12-08.

**The restart gate passed** (`tests/chaos/restart-gate.sh`; the record
is `tests/chaos/gate-records/flint-csi-driver-chart-1.65.0.txt`) on EC2,
three i4i.2xlarge spot nodes with the barrier on, against a release
candidate built from this release's source: `flint-driver:1.65.0-rc4`
(main with #95, on this release's base images; the published driver
differs from it only by the version pins) with `spdk-tgt:1.9.0-rc1`, the
image published as 1.9.0. It took four runs. The first failed five
checks: a stage that ran before its node's lvstore had loaded left a
3-replica volume on two legs after drill 2.7 (fixed: see the barrier
entry), and four drills failed only on the driver-log scan: in 2.2a and
1.9 it counted SPDK v26.09's "not found" answer to a lookup, and in both
3.3a runs it counted NVMe re-export and rehydrate retries that succeeded
on the next tick (both fixed in the scan, and the re-export now logs its
success). The second run, with the fixes, passed; the third, on kube
4.2.1, passed again; and the fourth, on a new cluster after the SQLite
upgrade (SQLite is the NFS state store that the stage-3 drills restart
and move), passed as well. In it all ten drills passed, a stage waited
for its lvstore in 2.2a, 1.9 and 1.9-again (1 to 20 s), 2.7's double
leg kill stalled writes 7 s with all three legs back, and the NFS pod
deleted in 3.2 was serving again in 30 s with no stale file handle.

Validated 2026-12-08, on the build box, on the release tree (main at #95
plus this release's pins). The advisory gate is clean across 7 lockfiles,
every Chainguard pin is current, the lite chart render matches its
fixture, and `crdgen` reproduces the three CRDs. Every shipped binary
builds `--locked` for x86_64 and aarch64 musl, and the binaries carry the
new pins, the barrier, the lvstore wait, kube 4.2.1 and rusqlite 0.43;
only `flint-nfs-server`, `flint-nfs-proxy` and `flint-pnfs-mds` link
SQLite. The `spdk-csi-driver` lib suite passes 2862 with 0 failed (7
ignored), and the s3csi tests run as root pass 128. `spdk-tgt` 1.9.0 is
not rebuilt: it is the image the restart gate and the barrier drills ran
(image `sha256:0966cad8…`), tagged 1.9.0, and its inputs (`Dockerfile.spdk`
and the patch series) have not changed since it was built. rust-ci and
system-chainsaw (nfs-only, Kerberos) passed on each of #92 to #95.

### Added

- **The raid1 membership barrier: a lost leg is recorded before the
  writes that missed it are acknowledged** (2026-12-05; series patch 0014,
  `membership_barrier.rs`, chart `driver.membershipBarrier`, env
  `FLINT_MEMBERSHIP_BARRIER`, default on).

  Until now raid1 acknowledged a write that one leg missed, and the node
  agent's 60 s monitor marked that leg stale a minute or more later. A
  consumer crash or pod move inside that window let the next NodeStage
  trust the record and assemble the leg that missed acknowledged writes
  (§6's survivor divergence in `docs/incremental-replica-rebuild.md`,
  `Inv_NoNewLoss` violated at depth 9).

  Patch 0014 makes raid1 hold such a write until the loss is confirmed.
  NodeStage creates every raid1 with the barrier and no timeout of its own
  (`barrier_hold_ms: 0`, as md keeps a failed member's writes blocked
  until its metadata is updated) when the node's spdk-tgt has the patch,
  which it learns by probing `rpc_get_methods`. An older spdk-tgt is served
  exactly as before. The node agent then works each raid that holds writes,
  once a second, acting only on a settled report:
  - **This node serves the volume** (its VolumeAttachment names this node):
    the agent marks stale every in-sync leg no healthy base backs, then
    confirms.
  - **Another node serves it, the volume is detached, or the PV is gone:**
    the agent fails the held writes, so a consumer the volume has left
    acknowledges nothing.
  - **The lookup fails:** the writes stay held.

  With the barrier:
  - the stage's assembly record write must land before the raid serves;
  - F36c's last-writer defer is dropped while an in-sync leg attaches
    (with none attached it defers as before);
  - NodeUnstage confirms a pending loss before the unmount and returns
    Unavailable while it can't. A raid whose held writes were already
    failed, for a consumer the volume has left, unstages at once;
  - hot rejoin and the maintenance drain skip a raid that holds writes.

  The cost: one sync-record write per leg loss in the path of the writes
  in flight, and a stall of those writes while the API server is
  unreachable. The record shape is §5's arm (b), the configuration the
  model verified (`Inv_NoNewLoss` held on the zombie move, the consumer
  crash and the lost mark, with the defer dropped). Checked again on the
  model's final rules at two and three replicas, with up to two failures,
  over the full space, up to 8.8 B states; without the barrier the same
  arms fail at depth 6 or 7. The model has since added the unstage
  capture as shipped, the crash with the zombie move, and the volume
  resize as the code does it with no stamp (leg-size guard on every
  stage, high-water floor, fs grown behind the barrier). All of it holds
  at two replicas, and the capture and the two faults also hold at three;
  the resize at three replicas is queued. The shape is also proved safe
  in TLAPS for any number of replicas, with the crash and the zombie move
  on (resize model-checked only).
  Drilled on kind and on EC2, each with a control run without the
  barrier.

  A known limit, in SPDK and not fixed here: `raid1_resize` sizes the
  array from every base whose descriptor is open, and a lost base under
  the hold keeps its descriptor open. A grow requested while writes are
  held keeps the old size, and nothing re-runs the resize when the base
  is removed; the expand is refused while a leg lags, so the volume
  grows at its next stage. No write is lost.

  A stage now waits up to 60 s for the lvstores of its node's legs
  before it judges them. Without the barrier the freshness defer held
  back a stage whose writer's leg was missing; with the barrier it does
  not, and the restart gate (2026-12-07) found what that wait had
  covered: after spdk-tgt restarted on the node serving a volume, the
  stage ran before the node's lvstore had loaded, read the local leg as
  missing and assembled the raid without it. The leg stayed out until
  the next stage, so a 3-replica volume ran on two, and a later loss of
  both remote legs stalled its writes for 60 s instead of 5 s. No
  acknowledged write was at risk.

  Tests:
  - `bdev_raid_ut` and `raid1_ut` (16 and 6 tests, valgrind clean) and
    every suite `spdk-patches.sh test` runs;
  - `scripts/spdk-barrier-live.sh` on an x86 image (writes held,
    released, timed out and failed; a wrong-uuid confirm refused);
  - `membership_barrier`, `replica_sync::healthy_set_*`,
    `node_agent::barrier_step_tests`,
    `freshness_gate::the_barrier_drops_the_defer_only_while_an_in_sync_leg_attaches`,
    `hot_rejoin::a_raid_holding_writes_for_an_unrecorded_loss_waits_for_the_confirm`
    and `membership_barrier::an_unstage_waits_only_for_a_loss_it_can_still_record`;
  - `tests/system/kind-barrier-drill.sh` on kind (`kind-spdk.sh
    SUITES=barrier`), two drills:
    - **record:** the sync record frozen while the remote leg is cut. No
      write was acknowledged until the record could be written; then the
      leg read stale and every acknowledged write read back.
    - **fenced:** the consumer's node lost its kubelet and the volume
      moved. The old consumer's writes failed, none was acknowledged after
      the move, and every write it had acknowledged read back on the new
      node.

    The drill found that the old node's unstage waited for ever; that is
    fixed. The control (`CONTROL=1`, `driver.membershipBarrier: disabled`)
    catches the missing barrier in both drills:
    - **record:** 2,408 writes were acknowledged while the frozen record
      still called the cut leg in sync.
    - **fenced:** 32,014 of the 35,460 writes the old consumer
      acknowledged were missing on the new node.
  - `tests/system/cluster-barrier-drill.sh` on EC2 (2026-12-07; five
    i4i.xlarge spot nodes, instance-store NVMe), at two and three
    replicas:
    - **record:** one leg cut, and at three replicas two legs cut at
      once. The raid counted the loss about 39 s after the cut, no write
      was acknowledged while the record was frozen, every cut leg read
      stale once it thawed, the held writes completed 1 to 5 s after the
      thaw, and every acknowledged write read back.
    - **fenced:** no write was acknowledged after the old consumer's
      first error, and every write it had acknowledged (7,465 at three
      replicas) read back on the new node, through the moved pod and
      through a fresh stage.
    - **edge cases:** with the cut leg back before the record, the loss
      stayed unconfirmed and the writes held. With the node agent
      SIGKILLed while writes were held, spdk-tgt kept the hold and the
      restarted agent recorded the loss and released them. With the pod
      deleted while writeback was held, the unstage waited and then
      completed, and the restaged volume read back whole (after the fix
      below). An online grow from 1 Gi to 2 Gi kept every file.
    - **the control** caught the missing barrier in every drill: 3,131,
      3,186 and 3,239 writes were acknowledged while the record still
      called a cut leg in sync, and 38,989 of 46,545 (three replicas) and
      40,994 of 48,202 (two replicas) acknowledged writes were missing on
      the new node.

### Fixed

- **A restage no longer serves a stale replica beside an in-sync one,
  which could wipe a filesystem volume** (2026-12-07;
  `spdk-csi-driver/src/driver.rs`, `replica_sync::forced_stale_quota`).
  When a stage leaves a stale replica out, a last-resort fallback keeps
  the volume available. It admitted stale replicas until the raid had two
  bases, a rule from when assembly needed two. Since 2026-07-17 one
  attached in-sync leg assembles alone, so the fill only ever put a stale
  leg beside an in-sync one. raid1 reads from either leg, so the volume
  served a mix of the two images.
  - Found on EC2 while testing PR #92: a two-replica filesystem volume was
    restaged right after one leg had been recorded stale. The stage's
    `fsck -fp` read the root directory from the in-sync leg and the inode
    table from the stale one, cleared all 201 entries, and raid1 wrote
    that repair to both legs. The in-sync copy lost every file name; the
    data blocks stayed on disk with nothing pointing at them.
  - The fallback now admits a stale replica only when no leg attached,
    and then exactly one, serving alone: an older but consistent image,
    evented by `StaleReplicaAdmitted` as before. With the fix, the same
    drill serves the in-sync leg alone and reads all 200 files back.
  - The models had the same rule. `formal/FlintReplication.tla` keeps the
    old fill behind `StaleFloorMixes` and adds `Inv_StaleServesAlone`,
    which the fill must violate (`FlintReplicationGateRealStaleMix.cfg`)
    and the fix keeps. `formal/FlintLocalLeg.tla` keeps it behind
    `StageFillsToTwo` for the configs that model the code before
    2026-10-28: their violations need the fill.

### Security

- **kube 4.2.1, for RUSTSEC-2026-0600; the CVE gate is green again**
  (2026-12-07; `spdk-csi-driver/Cargo.toml` + `Cargo.lock`,
  `spdk-csi-driver/src/lib.rs` `kube_client`). kube's `openssl-tls`
  connector trusted OpenSSL's default CA store beside the configured
  cluster CA (GHSA-hm5x-4x3m-4w8m). flint builds kube with rustls only and
  never compiled that connector, but no kube 3.x release has the fix, so
  kube moves from 3.0.0 to 4.2.1 and k8s-openapi from 0.27 to 0.28 (whose
  `latest` is Kubernetes 1.36's API). The daily scan had been red since
  the advisory came out on 2026-11-24.
  - **No client behavior changes.** kube 4 changed two client defaults:
    it dropped the 295 s read timeout on every request, and it retries a
    429, 503 or 504 inside the call, up to 15 times with a backoff that
    grows to 1000 s. Every flint binary now builds its client through
    `spdk_csi_driver::kube_client()`, which puts both back as kube 3.0.0
    had them. A test fails if any source file calls
    `Client::try_default()` instead. Connect and write timeouts are the
    same in both versions.
  - `TokenReviewSpec.token` is a plain `String` in k8s-openapi 0.28; the
    three token reviews (s3csi broker, pNFS control auth, lite gateway
    git) changed with it.
  - The FlintShare, FlintRepo and FlintLeanWorkspace CRDs, regenerated by
    `crdgen`, lose an empty `categories: []`: kube-derive 4 leaves it out.
    The schemas are otherwise byte-identical. kube-derive 4 also takes an
    enum's doc comment over its field's, so `Reclaim` now carries
    `spec.reclaim`'s full text ("Absent = `Retain`. The BUCKET is never
    touched"), which would otherwise have dropped out of `kubectl explain`.
  - kube 4's controller error now names its source in its own text, so
    the lite operator's `controller error:` line gives the watch failure
    once, where kube 3 needed the source chain to show it at all.
  - The restart gate ran again on a driver built with kube 4.2.1.
- **serde_json 1.0.157 in every lockfile, for RUSTSEC-2026-0649 and
  RUSTSEC-2026-0650** (2026-12-07; the six `Cargo.lock`s that have it).
  Both came out on 2026-12-06 and turn on serde_json's private `RawValue`
  marker key in untrusted input: one lets a `RawValue` deserialized from a
  `Map` hold text that is not a single JSON value, the other gets past the
  128-level nesting limit and can overflow the stack while parsing a
  `Value`. flint parses JSON from the network (the S3 and lite gateway
  APIs, the node agent's), so these are fixed, not accepted. The driver
  moves from 1.0.140, the other crates from 1.0.151.
- **rusqlite 0.43 (bundled SQLite 3.54.1), for RUSTSEC-2026-0459; the
  advisory is fixed, no longer accepted** (2026-12-08;
  `spdk-csi-driver/Cargo.toml` + `Cargo.lock`, `osv-scanner.toml`). The
  SQLite bundled before 3.54.0 (CVE-2026-119375) could return stale
  page-cache memory from a query on a crafted database whose `-wal` file
  has a mismatched page size. The attacker must plant both files where
  the process opens its database, so 1.63.0 and 1.64.0 shipped with the
  advisory accepted. SQLite is the NFSv4 and pNFS state store
  (`state_backend/sqlite.rs`, `extent_alloc.rs`), linked by the
  per-volume NFS server, the pNFS server and the lite NFS proxy. rusqlite
  moves from 0.31.0 to 0.43.0 and libsqlite3-sys from 0.28.0 (SQLite
  3.45.0) to 0.40.0 (SQLite 3.54.1). The acceptance is removed from
  `osv-scanner.toml`: the CVE gate passes without it, and fails on this
  advisory with the old lockfile.
  - rusqlite is built with only the `cache` default feature
    (`prepare_cached`). The other default, `ffi-sqlite-wasm-rs`, is for
    wasm targets and would add two crates to the lockfile.
  - rusqlite no longer binds a `u64` unless its `fallible_uint` feature is
    on. The state backend already binds offsets and ids as `i64`; one
    extent-allocator test bound a `u64` and now casts it the same way.

## [1.64.0] - 2026-11-24

The CSI driver moves, and every image and chart moves with it. A
per-volume NFS volume's export root can now be given a mode
(`nfs.chert.us/dirMode`, a new StorageClass parameter, so this is a minor
release). `spdk-tgt` moves to SPDK v26.09 as **1.8.0**, the first
published image with patch 0013 and the 0008/0009 fixes. Published at
`1.64.0` (and `1.64`, `1`, `latest`), multi-arch (amd64 + arm64):
`flint-driver`, `flint-pnfs`, `flint-lite-operator` (with its
`flint-lean-operator` alias), `flint-sync`, `flint-passthrough-mounter`,
`flint-s3-csi`, `flint-s3-worker`, `flint-s3-worker-lean`,
`flint-forge-operator`, `flint-forge-syncer` and `flint-forge-git`; and
`spdk-tgt:1.8.0`, amd64 as before. Charts, all at appVersion `1.64.0`:
`flint-csi-driver-chart` 1.64.0, `flint-lite` 0.7.12,
`flint-lite-operator` 0.6.12, `flint-nfs-client` 0.2.12, `flint-forge`
0.8.10, `flint-lean` 0.14.16, `flint-passthrough` 0.5.16 and
`flint-s3-csi` 0.5.14. The crates are not republished. Every image is
built on the Chainguard bases that were current on 2026-11-24.

**The restart gate was waived by the user for this release**, although
it changes two things on that gate's list: the `spdk-tgt` image, and the
arguments of every kernel `nvme connect` (`--disable-sqflow`). No
restart drill (`tests/chaos/restart-gate.sh`) has run against
`spdk-tgt` 1.8.0 or this driver, and neither have the cluster-only
v26.09 checks (hot-rejoin scrub, the F5 dirty-restart drill, the
adversarial set).

Validated 2026-11-24, on the build box, on the release tree (main at
#89 plus this release's pins). The advisory gate is clean across 7
lockfiles, every Chainguard pin is current, and the lite chart render
matches its fixture. Every shipped binary builds `--locked` for x86_64
and aarch64 musl, and the binaries carry the new pins and #89. The
`spdk-csi-driver` lib suite passes 2833 with 0 failed (7 ignored), and
the s3csi tests run as root pass 128. The `spdk-tgt` 1.8.0 build
reproduces, layer for layer, the image built on 2026-11-03 for the
0008/0009 fixes (image `sha256:98721fab…`), and no input to it has
changed since. The v26.09 checks of 2026-11-02 (`spdk-2609-upgrade/`)
ran on the image before those two fixes. #89 was tested
end to end on kind before its merge, as its entry says, and rust-ci and
system-chainsaw (nfs-only, Kerberos) passed on it and on main after it.

### Added

- **`nfs.chert.us/dirMode`: the export root's mode for per-volume NFS
  volumes** (2026-11-24; StorageClass parameter, chart
  `storageClass.parameters.dirMode`). The per-volume server exports its
  backing directory as it is: an emptyDir or the lvol's filesystem root,
  both owned by root with mode 0755. Where the server enforces
  permissions (`nfs.enforcePermissions: enforce`, or under Kerberos, whose
  default is enforce), a pod running as any other uid got EACCES on its
  first create: an agent platform whose runners run as uid 65532 found
  their RWX scratch claim unwritable. Under the chart's AUTH_SYS default,
  `warn`, the server evaluates permissions but denies nothing, so such a
  pod could already write. pNFS volumes have had
  `pnfs.chert.us/dirMode`; this is the same parameter for RWX, ROX and
  `nfsEmptyDir` volumes. It takes the same octal forms (`1777`, `0777`,
  `0o777`), from 1 to 7777. CreateVolume refuses anything else with
  INVALID_ARGUMENT and records it in the volume context. The controller
  passes it to the server pod (`--dir-mode`), and the server applies it
  to the export root at every start, after F30 has accepted the export.
  If the mode can't be applied, the server fails to start. A mode that
  gives "other" no access is refused, as pNFS refuses one without a
  `dirGid`: the root is root's, so under enforced permissions only a root
  pod could write. A volume
  whose class doesn't set it, including every existing one, is served
  exactly as before. Tests: `nfs_dir_mode` (parsing, refusals, the
  context round trip, applying a mode to a directory) and
  `rwx_nfs::tests::the_class_dir_mode_reaches_the_server`.

### Changed

- **spdk-tgt is built on SPDK v26.09** (2026-11-02;
  `spdk-csi-driver/spdk-patches/`, `docker/Dockerfile.spdk`). The base
  moves from v26.05, and Flint's patch series moves with it: the raid
  skip_rebuild and leased-quiesce patch (0006) now declares its RPCs in
  v26.09's generated `schema/schema.yaml`, with its raid code unchanged,
  and the other eleven carry over unchanged. Published as `spdk-tgt`
  1.8.0, which the chart now pins; 1.7.3 was the last v26.05 image. The
  assessment and every check below are in
  `spdk-csi-driver/docs/spdk-2609-upgrade/README.md`.
- **An lvol or raid export still receives FLUSH on v26.09** (new patch
  0013). v26.09 advertises a volatile write cache only for a bdev that
  reports one, and lvol and raid bdevs never did. A kernel nvme-tcp host
  then ran the device write-through and never sent FLUSH, so the lvol
  FLUSH handler that commits blob metadata (the F5 fix) never ran.
  Measured on the box: without 0013 the host reads `write through` and an
  fsync sends no FLUSH; with it, `write back` and one FLUSH, as on v26.05.
- **A read keeps costing one PDU on v26.09** (`nvme_recovery.rs`,
  `spdk_native.rs`). v26.09 skips the response capsule after a READ's
  data only for a host that disabled SQ flow control when it connected.
  So every kernel `nvme connect` now passes `--disable-sqflow`, and every
  TCP `bdev_nvme_attach_controller` asks for
  `disable_sq_flow_control: true` when the local spdk-tgt is v26.09 or
  later. An older target is never sent that parameter, since v26.05
  refuses an attach that names it; a v26.05 target ignores the kernel
  request. Measured over loopback (4 KiB random reads, QD1, IOPS):
  kernel path 41.4k without the request, 62.8k with it, 61.9k on v26.05;
  through bdev_nvme and ublk 49.4k, 61.5k and 61.6k.
- `scripts/spdk-patches.sh test` also runs the nvmf controller unit test,
  which links again: patch 0001 gained the stub it needed.
### Fixed

- **spdk-tgt: a snapshot no longer races a cluster allocation, and a write
  is acknowledged only once its new cluster's mapping is on disk**
  (2026-11-03; `spdk-csi-driver/spdk-patches/` 0008 and 0009). These are
  two findings from an automated review of the SPDK changes we filed
  (Gerrit 29555 and 29556). Both were reproduced against our own patches
  on v26.09, and both have been in every spdk-tgt since 1.7.1.
  - A snapshot taken while a cluster allocation's extent page write was in
    flight swapped the volume's cluster map out from under it. If that
    write then failed, the volume's allocated-cluster count wrapped to
    2^64-1, and the cluster was freed while the snapshot's in-memory map
    still held it. The live volume reads through that map, until the next
    restart. A freeze now waits for the volume's in-flight allocations, so
    the swap cannot happen mid-allocation.
  - A write from a second SPDK thread to a cluster being allocated was
    acknowledged before the cluster's mapping was on disk, and a FLUSH at
    that moment was acknowledged too. A crash then lost the acknowledged,
    flushed write. A new cluster is now mapped only once its extent page is
    on disk, so such a write waits and lands in the same cluster. Flint's
    default single reactor has one ublk thread and one NVMe-oF thread per
    node, and no path was found where both write one volume; a reactor mask
    in `spdkTarget.extraArgs` would have made it reachable.

  `spdk-tgt` 1.8.0 is the first published image with the fixes.

### Security

- **The CVE gate is green again** (2026-11-24; five `Cargo.lock`s,
  `osv-scanner.toml`). url moves to 2.5.9 in every lockfile
  (RUSTSEC-2026-0592: `Url::origin()` on a deeply nested `blob:` URL
  overflowed the stack; flint never calls it), with form_urlencoded
  1.2.3, which url 2.5.9 requires. The daily scan had been red since
  2026-11-22. libsqlite3-sys 0.28 (RUSTSEC-2026-0459, CVE-2026-119375)
  stays accepted until 2027-01-20, re-accepted by the user for this
  release. Unlike 1.63.0, this release ships the binaries that link
  SQLite: `flint-nfs-server` in `flint-driver`, `flint-pnfs-mds` in
  `flint-pnfs`, and `flint-nfs-proxy` in `flint-lite-operator`. The
  ground is that the read is local: it needs a crafted database + `-wal`
  pair planted in flint's own state directory.
  The fix, rusqlite past 0.31, is its own change.

## [1.63.0] - 2026-11-20

Two front ends move, together. **flint passthrough** can pull its images
from a registry that needs a login (#85), and **flint lean** takes a
peer's publish in parallel (lean 1a, #84). They move as one release
because they ship as one: the `flint-s3-csi` chart runs the lean worker
as well as the passthrough one, and the lean worker is built FROM
`flint-sync` at the chart's own appVersion. Published at `1.63.0`,
multi-arch (amd64 + arm64): `flint-s3-csi`, `flint-s3-worker`,
`flint-s3-worker-lean`, `flint-passthrough-mounter`, `flint-sync` and
`flint-lite-operator` (with its `flint-lean-operator` alias). Charts:
`flint-passthrough` 0.5.15, `flint-s3-csi` 0.5.13 and `flint-lean`
0.14.15, all at appVersion `1.63.0`.

Nothing else republishes. The CSI driver, lite, lite-operator,
nfs-client and forge charts stay at 1.62.1, and `spdk-tgt` stays at
1.7.3, so the SPDK v26.09 work stays under Unreleased.
`flint-lite-operator:1.63.0` also carries the lite operator from this
tree, but the `flint-lite-operator` chart still pins 1.62.1, so no lite
install runs it. The crates are not republished. Every image is built on
the Chainguard bases that were current on 2026-11-20.

Validated 2026-11-20, on the build box. On the PR's code, before the
dependency and base-pin refresh: the `spdk-csi-driver` lib suite passed
2826 / 0 failed, and the s3csi tests run as root passed 128 with nothing
skipped. The new worker and parser tests each fail under a mutant.
`tests/system/chart-s3csi-pull-secrets.sh` passes 13/13, and 12 of those
checks fail on the 1.62.1 chart. `s3csi/e2e/private-registry.sh` passes
28/28 on kind, against a registry that refuses an anonymous pull, with a
control in which the worker's pull is refused. On the release tree: the
advisory gate is clean across 7 lockfiles, and every Chainguard pin is
current. Every shipped binary builds `--locked` for x86_64 and aarch64
musl. The s3csi (128), passthrough CRD parity (8) and lean guide-pin
tests pass. Of this release's binaries, only `flint-nfs-proxy` links
SQLite. rust-ci and system-chainsaw ran on the release head before the
merge (PR #86).

### Added

- **flint-s3-csi pulls its images from a registry that needs a login**
  (2026-11-19, #85; `flint-s3-csi-chart`, `s3csi/worker.rs`,
  `s3csi/node.rs`). Before, no pod in the chart could be given a pull
  secret. A worker named neither `imagePullSecrets` nor a ServiceAccount,
  so it pulled with whatever the namespace's `default` account carried. On
  a private registry it sat in ImagePullBackOff, and every S3 mount on the
  cluster hung in ContainerCreating. The node plugin's prepull did not
  cover this: under kubelet's `KubeletEnsureSecretPulledImages`, a pod
  that presents no credential is sent back to the registry even for an
  image already on the node.
  - `global.imagePullSecrets` (Secret names, or `{name: ...}` maps)
    reaches the node DaemonSet's pod (its prepull init containers
    included), the broker's pod, and every worker, passthrough and lean.
    `node.`, `broker.` and `workers.imagePullSecrets` override it per
    component, and an empty list there means none.
  - The workers' list reaches the plugin as
    `FLINT_S3CSI_WORKER_IMAGE_PULL_SECRETS`, and the plugin sets it on
    every worker's `spec.imagePullSecrets`. Like the worker images, it is
    fixed by the chart: neither a CR nor a tenant pod can name one. The
    Secrets must exist in `workers.namespace`, and NOTES prints the
    `kubectl get secret` to check them, per namespace.
  - `workers.serviceAccountName` (`FLINT_S3CSI_WORKER_SERVICE_ACCOUNT`)
    runs every worker as a ServiceAccount the operator manages in place of
    `default`, still with no token mounted. The worker admission policy now
    admits only that account (or `default` when it is unset).
  - A name no Secret or ServiceAccount can have fails the render, and the
    plugin refuses it at startup, each naming the key.
    `tests/system/chart-s3csi-pull-secrets.sh` checks the rendered objects
    in CI. `s3csi/e2e/private-registry.sh` runs the chart on kind against
    a registry that refuses an anonymous pull, with every image the chart
    runs served from it. With the workers given no secret, the worker's
    pull is refused (the control). With the fix, a mount on a node without
    the worker image reads the seeded bytes, and no ServiceAccount is
    patched. The admission policy, asked as the plugin's own token, admits
    a worker only under the configured account. The prepull pulls under
    the node's list. 28/28 on the box, 2026-11-20.

### Changed

- **lean: a tree takes what a peer published in parallel, and a large
  object in ranges** (2026-11-11; `lean/syncer/src/checkout.rs`,
  `barrier.rs`, `sync.rs`;
  `docs/plans/flint-lean-latency-plan-2026-10-23.md` §18). A barrier's
  consume and a `sync` fetched the files a tree is owed one whole-object
  GET at a time, and held each body in memory until it was on disk. A
  peer's bulk publish therefore arrived at one round trip per file, and a
  large object took its own size of the worker's memory, whose limit is
  1 Gi by default. Both now use the fetcher a checkout uses: `fanout`
  requests in flight (128), an object larger than one 16 MiB range as
  parallel ranges written at their offsets, and at most
  `fetch_inflight_max_bytes` (128 MiB) of bodies in memory. Measured on
  the in-memory store at 25 ms a request (three runs each), a consume of
  2,000 files of 8 KiB went from 53.2–53.4 s to 0.59–0.63 s and a sync
  from 53.5–53.6 s to 0.83 s, with the same 2,002 GETs. At memory speed
  the wall time barely moves and the fetch takes more CPU: 0.74 s and
  1.8 s for a 20,000-file consume.
  - What a live tree needs is kept. A path the agent writes while its
    object is being fetched is never renamed over: the check is made again
    with the bytes in the temp file, immediately before the rename, for a
    ranged object as for a whole one. An object that is gone, or whose
    bytes do not hash to the cited CRC-64, leaves the path owed under the
    record it always had. The conflict records, the trace and a sync's
    report are still in path order.
  - A store failure still ends the pass. The fetches already in flight
    (up to `fanout`) finish, and no other is started.
  - Paths are decided, fetched and recorded 8,192 at a time, so the
    memory a pass holds does not grow with the size of the arrival.
  - Three things read differently in a `sync`. A path that can never be
    written here is refused before its object is fetched, not after. A
    version whose object carries no generation stamp is recorded with the
    document's generation, not 0. A document entry with no CRC-64 is
    checked against the store's own checksum, as the consume always did;
    the sync used to fail on it.
  - In a sync and a consume alike, a path's parent directory is now made
    before its fetch, so a fetch that fails can leave an empty directory
    behind.

### Fixed

- **An s3csi-scoped release can publish** (2026-11-20;
  `scripts/stage-prebuilt.sh`, `scripts/publish-images.sh`,
  `scripts/release.sh`). The scope had not cut a release since the lean
  worker image moved FROM `flint-sync:<version>`, and two defects were
  found by reading it before the first one. It never staged or published
  `flint-sync`, so the lean worker's base did not exist at any new
  version. And it republished the `flint-lean-operator` alias from a
  `flint-lite-operator:<version>` it never builds, the hole the forge and
  lite scopes had already closed. The scope now stages and publishes
  `flint-sync` before the lean worker, unless the release's lean scope has
  already published it (it is never rebuilt over a published tag). It
  skips the alias in both its guards, and release.sh checks `flint-sync`
  with the four s3csi images.

### Security

- **A release now refuses a stale Chainguard base pin** (2026-11-02,
  #74; `scripts/base-pin-gate.sh`, `scripts/publish-images.sh`,
  `scripts/release.sh`). 1.62.0 shipped every image on bases pinned on
  2026-10-19, at least four days after Chainguard published bases that
  fixed a critical CVE in `ca-certificates-bundle` and a high one in
  brotli. The CVE gate reads only the `Cargo.lock` files, and nothing ran
  `scripts/refresh-chainguard-bases.sh`. Now `publish-images.sh` refuses
  to build, and `release.sh images`, `chart` and `all` refuse to push,
  unless every Dockerfile's Chainguard base pin is its tag's current
  digest; a base that is not pinned, or a registry that does not answer,
  refuses too. `publish-images.sh --dry-run` and `release.sh check`
  report instead. A pin is stale as soon as its tag moves, so refresh the
  pins as the last edit before a release commit;
  `BASE_PIN_WAIVER="<why>"` lets one run through and is printed in the
  release log.

- **The CVE gate is green again** (2026-11-20; `osv-scanner.toml`, five
  `Cargo.lock`s). rustix moves to 1.1.6 in every lockfile that carries it
  (RUSTSEC-2026-0486: its xattr calls marked unwritten bytes initialized
  on a zero-length size query); in spdk-csi-driver that brings bitflags
  2.13.2 and linux-raw-sys 0.12.1, which rustix 1.1 requires. Accepted
  until 2027-01-20, each with its reason in `osv-scanner.toml`: pin-utils
  (RUSTSEC-2026-0441) and chrono (RUSTSEC-2026-0543), unmaintained with no
  fixed version and reached only transitively; and libsqlite3-sys 0.28
  (RUSTSEC-2026-0459, CVE-2026-119375), a local read of stale memory that
  needs a crafted database + `-wal` pair in flint's own state directory.
  SQLite is linked by the NFS/pNFS state backend and the nfs proxy, and by
  no s3csi or lean binary of this release. pin-utils had kept the daily
  scan red since 2026-11-05.

## [1.62.1] - 2026-11-02

A patch release. Every image is rebuilt on current Chainguard bases,
which fix a critical and a high CVE in OS packages the 1.62.0 images
shipped (#74). No flint source changed beyond version pins. The CSI gRPC
verbs, StorageClass parameters and volume_context keys are as in 1.62.0,
the crates are unchanged (`flint-lean` 0.12.0, `flint-lean-gateway`
0.10.0, `flint-store` 0.2.1), and `spdk-tgt` stays 1.7.3.

Validated 2026-11-02, only as far as the user asked: no gates for this
release, so the CSI driver's restart gate is waived and no test suites
or E2E ran. Each new pin is the current index digest of its tag and
carries linux/amd64 and linux/arm64 (`scripts/refresh-chainguard-bases.sh
--check`). Read from the registry on both arches, `wolfi-base`
`sha256:fd50bd0c…` carries `ca-certificates-bundle` 20261020-r0 and
`libbrotli*` 1.2.1-r3, and `static` `sha256:fc42af33…` carries
`ca-certificates-bundle` 20261020-r0; the old pins carried 20260909-r2
and 1.2.0-r6. The advisory gate is clean across 7 lockfiles, the lite
chart render matches its fixture, and every shipped binary builds
`--locked` for x86_64 and aarch64 musl.

### Security

- **Every image is rebuilt on current Chainguard bases** (2026-11-02,
  #74; `spdk-csi-driver/docker/Dockerfile*`). The 1.62.0 images carried
  `ca-certificates-bundle` 20260909-r2 (CVE-2026-91403, critical;
  CVE-2026-111943, medium), and those on `wolfi-base` also
  `libbrotlicommon1`, `libbrotlidec1` and `libbrotlienc1` 1.2.0-r6
  (CVE-2026-111497, high). Each Dockerfile pins its base by digest,
  `wolfi-base` in nine and `static` in the two operator images, and the
  pins had not moved since 2026-10-19. `apk add --no-cache` installs what
  a base lacks but does not upgrade what it already has, so those
  packages stayed at the pinned versions however recently an image was
  built, and the S3 worker images inherit them from the mounter and sync
  images they are built `FROM`. The pins now name `wolfi-base`
  `sha256:fd50bd0c…` and `static` `sha256:fc42af33…`, with
  `ca-certificates-bundle` 20261020-r0 and `libbrotli*` 1.2.1-r3. The
  release's advisory gate reads only the `Cargo.lock` files, so it never
  saw these OS packages; scanning the built images is still open in #74.
- **`pulldown-cmark` 0.13.6** (2026-11-02, #75;
  `spdk-csi-driver/Cargo.lock`). RUSTSEC-2026-0433: quadratic parsing of
  nested image wikilinks, only with `ENABLE_WIKILINKS`. It is a build
  dependency (`tonic-prost-build` → `prost-build`, which tidies the doc
  comments of flint's own `.proto` files) and in no shipped binary; the
  bump clears the release's advisory gate and the daily scan.

## [1.62.0] - 2026-11-01

A minor release. A passthrough mount's `spec.mountOptions` becomes an
allowlist of mount-s3 flags, set by the operator with the S3 CSI chart's
new `node.mountOptionsAllow` (#60), and its values may no longer hold
control characters (#72); deleting a single-replica volume no
longer unstages every other filesystem volume on its storage node, and
it cleans up a raw block volume's staged device; and an NFS server in
attached-nodes mode no longer watches every Node in the cluster. The CSI
gRPC verbs, StorageClass parameters and volume_context keys are as in
1.61.3, and the crates are unchanged (`flint-lean` 0.12.0,
`flint-lean-gateway` 0.10.0, `flint-store` 0.2.1). One change a CR author
may notice: a passthrough CR whose `spec.mountOptions` carries a flag off
the built-in list (`--debug`, `--log-directory`, `--profile`, ...) is
refused at publish until the operator adds that flag (see Security).

Validated 2026-11-01. The CSI driver's restart gate was waived for this
release: no code on the restart path changed since 1.61.3 (the
force-unstage fix runs only from DeleteVolume, and the NFS watch change
only with Kerberos). On the Linux box, against the release candidate
(`flint-driver:1.62.0-rc1`, `sha256:9c0d17b5…`, built from acec6f72) and
S3 CSI images built from the release's source:
- **kind, SPDK on malloc disks:** deleting a single-replica volume left
  another filesystem volume staged on its node mounted, and unbound a raw
  block volume's staged device. The published 1.61.3 driver unmounted the
  first and left the second bound.
- **kind, RustFS as the store:** the S3 CSI legs S1-S6 and S38 passed 57
  ok, 0 bad. `node.mountOptionsAllow` ran live in every mode, 55 ok, 0 bad,
  both before and after #72:
  - unset, with every refusal by name and no worker
  - a list, as a string and as a YAML list with a short flag
  - set but empty
  - an entry no list admits, which stops the plugin by name
  - a shared read-only mount
  - both operator lists at once

  A `--user-agent-prefix` value with CR/LF is refused at publish with no
  worker; before the fix, mount-s3 1.24.0 sent no request carrying it.
- **kind, Kerberos:** the RWX suite (`rwx-krb5`) against the candidate and
  the pNFS suite (`pnfs-krb5`, built from the same commit) passed. Their
  servers now watch VolumeAttachments without Nodes.

Everything was built `--locked`:
- the advisory gate is clean across 7 lockfiles
- spdk-csi-driver's lib: 2,816 passed
- the lite operator and s3csi tests: 291 passed
- the s3csi root tests: 3 of 3 under sudo, none skipped
- the lite chart render matches its fixture
- the driver, flint-sync, gateway, forge and s3-worker build for x86_64
  and aarch64 musl

CI is green on 7ca82dd7.

### Changed

- **An NFS server no longer watches every Node in the cluster**
  (2026-10-31; `spdk-csi-driver/src/nfs/node_authz.rs`). With
  `nfs.kerberos.attachedNodesOnly`, an RWX volume's server and the pNFS
  MDS and data servers watched Nodes as well as VolumeAttachments, and
  listed every VolumeAttachment again on each Node update anywhere in the
  cluster. There is one server per RWX volume, so that load grew with the
  number of nodes times the number of volumes. A server reads a Node only
  for its `Hostname` address, fresh at every list, so the Node watch is
  gone: attaches and detaches still arrive through the VolumeAttachment
  watch at once, and a node whose `Hostname` address changes while
  attached is picked up by the 60 s list. The servers' roles are
  unchanged; they still `get` Nodes.

### Fixed

- **Deleting a single-replica volume no longer unstages every other
  filesystem volume on its storage node, and cleans up a raw block
  volume's stage** (2026-10-31; `spdk-csi-driver/src/node_agent.rs`).
  DeleteVolume asks the volume's storage node to force-unstage it, in
  case kubelet skipped NodeUnstageVolume. The node agent then unmounted
  every mounted `globalmount` under the driver's kubelet dir, not only
  the deleted volume's, so each single-replica delete pulled the staging
  mount from under every other filesystem volume staged on that node. A
  running pod kept its own bind mount; the volume's next NodePublish found
  the staging path unmounted and staged it again (F29). The cleanup also
  never looked at the block layout, so a raw block volume's staged device
  stayed bound while its ublk device was stopped, a number the kernel can
  give to the next volume. It now acts only on the deleted volume's stage,
  found from kubelet's own records as the data-path repair does: the
  `globalmount` beside a `vol_data.json` naming the volume, and the staged
  device under `volumeDevices/staging/<pv>/`, which it unbinds before the
  ublk stop, as NodeUnstageVolume does.

### Security

- **A passthrough mount's `spec.mountOptions` is now an allowlist of
  mount-s3 flags, and the list is the operator's** (2026-10-31, #60;
  `spdk-csi-driver/src/passthrough/mount_options.rs`,
  `spdk-csi-driver/src/s3csi/node.rs`, `flint-s3-csi-chart`). The S3 CSI
  node passed every `spec.mountOptions` entry to mount-s3 except `-o` and
  `--endpoint-url` (#49). A CR author could add flags that send the
  worker's traffic or data where `node.endpointAllow` never judges
  (`--cache-xz` writes object content to another bucket, signed with the
  mount's credential; `--transfer-acceleration`, `--dual-stack`,
  `--otlp-endpoint`, `--bind`), change its credential or trust store
  (`--profile`, `--no-sign-request`, `--ca-bundle`), or turn on file and
  debug logging in the worker. Now each flag must be on the new chart
  value `node.mountOptionsAllow`. Unset, that is a built-in list: the
  tuning flags, `--file-mode` and `--dir-mode`, and attributes of the
  objects written (`--storage-class`, `--sse`, `--upload-checksums` and
  the like), which covers every use the docs and the rig's fixtures
  show. Set, it replaces the built-in list; set but empty, no flag is
  allowed (unlike `node.endpointAllow`, where empty admits any). A flag
  the mounter sets from a spec field (`--prefix`, `--region`,
  `--endpoint-url`, `--force-path-style`, `--read-only`, `--uid`,
  `--cache` and the rest) is refused whatever the list, naming the field
  to set instead, and so are `--foreground`, `--allow-other`, `--help`
  and `--version`; listing one, or a flag mount-s3 1.24.0 does not have,
  stops the plugin at start-up by name. Entries are read the way mount-s3
  reads them (`--flag value`, `--flag=value`, `-d`, `-l value`), and a
  stray positional, a missing value, a value that starts with `-`, a
  value on a switch, or a flag given twice is refused by name instead of
  making mount-s3 exit. Every refusal comes at publish, before any worker
  exists. One change a CR author may notice: a CR that uses a flag off
  the built-in list (`--debug`, `--log-directory`, `--profile`, ...) is
  refused until the operator adds that flag.
- **A passthrough mount's `spec.mountOptions` values may no longer hold
  control characters** (2026-11-01, #72;
  `spdk-csi-driver/src/passthrough/mount_options.rs`). A value was
  checked only for being missing or starting with `-`, so one with CR,
  LF, TAB or another control character reached mount-s3 as written.
  Several flags on the built-in list put their value into an HTTP header
  on every request the worker signs with the mount's credential
  (`--user-agent-prefix`, `--storage-class`, `--sse`, `--sse-kms-key-id`,
  `--expected-bucket-owner`), where CR/LF would try to add headers of
  the CR author's choosing. On kind, mount-s3 1.24.0 sent no request
  carrying such a value (the mount failed instead, while a plain value
  reached a raw listener named as the endpoint), so no header got through
  there, but nothing in flint relied on that. Such a value is now refused
  at publish by name, shown escaped, before any worker exists.

## [1.61.3] - 2026-10-31

A fix release. The replicated block path closes several ways its staging,
catch-up, rebuild and rejoin paths could serve a replica leg missing
acknowledged writes, or an empty or half-built one; a replica that goes
silent now faults out of its raid after spdk-tgt restarts instead of
hanging the volume's I/O; a raw block volume's raid is rebuilt after its
node's spdk-tgt restarts instead of staying gone until the pod restarts;
an NFS server whose attachment watch misses a node now admits it within a
minute instead of refusing it until a restart; and the S3 CSI node
driver's `node.endpointAllow` judges the endpoint a mount's worker
actually uses (#49). The CSI gRPC verbs, StorageClass parameters and
volume_context keys are as in 1.61.2, and the crates are unchanged
(`flint-lean` 0.12.0, `flint-lean-gateway` 0.10.0, `flint-store` 0.2.1).
One change an operator may notice: with `node.endpointAllow` set, a CR
must name its store in `spec.endpoint`, and `--endpoint-url` in a
passthrough mount's `spec.mountOptions` is refused (see Security).

Validated 2026-10-31. The CSI driver's restart gate ran on EC2 (3 x
i4i.2xlarge spot, us-east-2) against `flint-driver:1.61.3-rc3`
(`sha256:31498fbc…`, built from the release's source, dd8e9e76) and
spdk-tgt 1.7.3: the kernel deadline checks and every drill (2.2a, 1.9
twice, 2.7, 2.11, 3.1, 3.2, 3.3a twice, 3.8) passed; the record is
`tests/chaos/gate-records/flint-csi-driver-chart-1.61.3.txt`. On the same
cluster, for a raw block and a filesystem volume at three replicas,
spdk-tgt was killed on the consumer's node: the raid came back with all
three legs 16 s (block) and 28 s (filesystem) after the kill, the
dead-target timeouts were applied before the first attach, and no repair
was refused; one remote leg was then cut off for 150 s under a writer,
the raid dropped it 48 s after the cut, and the writer kept writing with
no errors. The gate run before it, on rc2, passed the drills but found
the block-volume defect fixed here (the raid was still gone 521 s after
the kill). The S3 CSI legs S1-S6 and S38 ran on kind against images
built from 6d22dc99 (no s3csi source changed after it): 54 ok, 0 bad.
On the Linux box, everything `--locked`: the advisory gate is clean
across 7 lockfiles; spdk-csi-driver's lib 2,797 passed; the lite
operator and s3csi tests 290 passed, and the s3csi root tests 3 of 3
under sudo with none skipped; the lite chart render matches its fixture;
the driver, flint-sync, gateway, forge and s3-worker build for x86_64
and aarch64 musl. CI is green on dd8e9e76.

### Added

- **csi-sanity on the kind tier** (2026-10-28; `tests/sanity/`).
  `kind-sanity.sh` builds the driver from the tree, brings up a three-node
  kind cluster with SPDK on in-memory disks, and runs csi-sanity v5.6.0 at
  one and three replicas in two modes: raw, against the controller (argument
  checks, error codes, PV-free idempotency), and through `coshim`, a test-only
  gRPC proxy that does the external-provisioner's and attacher's parts (a PV
  per CreateVolume under a `pvc-<uuid>` name, a VolumeAttachment per
  ControllerPublish) so the calls that read them are reached. After each
  pass a census lists the lvols, PVs and host NVMe controllers left behind.
  The first runs found the fixes listed below; the known remaining failures
  are in `tests/sanity/README.md`.

### Changed

- **The dashboard reads only what its backend emits** (2026-10-27;
  `spdk-dashboard/`). The UI still keyed cards, filters, a progress bar
  and a whole graph layer on fields the live dashboard backend never
  populates (`raid_status`/`rebuild_info`, `rebuild_progress`,
  `is_new_replica`, `raw_volumes`, `local_nvme`, the NVMe-oF and ublk
  descriptors), so the "Orphaned" card always read 0, "Local NVMe" always
  equalled Total, a "RAID status is not available" banner showed on every
  volume, and the Volumes-tab orphan delete called a route that does not
  exist. Now: replica recovery is the sync record alone (the "Recovering"
  card, filter and chart banner); "Orphaned" counts the per-disk orphan
  lvols and opens the Disks tab, whose new `orphaned` filter lists the
  disks carrying them (the per-row delete was already there); the volume
  topology is built from `consumer_raids` (consumer node → the raid it
  assembled, with its configured-base count → legs, local or NVMe-oF,
  animated while not in sync → disks); single-replica cards shrink to the
  one datum the backend has; and a "Recovery activity" panel (the
  volume's catch-up, hot-rejoin and health events) appears under the
  replica table while any replica is not in sync. The `local-nvme` filter
  is retired (`?filter=local-nvme` degrades to all). The dashboard
  backend drops the dead fields from the wire (`raid_status`,
  `rebuild_progress`, `raw_volumes`, `local_nvme`, the access and
  transport descriptors, `is_local`; `api/openapi.json` regenerated) and
  projects two markers the sync record already carried: `maint_drain`
  (a leg fenced out for a planned csi-node roll renders "draining") and
  `rebuild_base` (an epoch name for a delta catch-up, `"empty"` for the
  thin-aware full build, which the indicator now names instead of a
  bare "catching up"). Still not published anywhere: byte-level copy
  progress during a catch-up (`spdk-dashboard/docs/improvement-plan.md`,
  2026-10-27 section). A live drill on a four-worker i4i.large cluster
  then found two more wire-to-screen lies, both fixed: an NFS share (the
  `nfsEmptyDir` class) read "Unknown, 0/1, 1 replica not in sync" with a
  red "No node information", because the backend verified a non-existent
  lvol on an empty node name — it now emits an NFS-share row (no legs, no
  epoch, an informational note naming the backend) and the table shows a
  dash and a gray note; and a disk with no logical volume store read
  "100% used" in the Disks tab, the Nodes tab and the node summary,
  because the agent reports `free_space` 0 for it — all three now show
  "not initialized" with nothing allocated (and the Disks tab's average
  utilization, which divided GB by bytes, is a real average; the node
  summary sums its stores from +0.0, since f64's empty sum is -0.0 and the
  first live build of this backend wrote `-0.0` for that node). Rolling the
  csi-node DaemonSet on that cluster found three more: the Events tab and
  the recovery panel had been empty on every live cluster because the
  engine stamps its PV events `disk.chert.us/node-agent` and the backend
  kept only `disk.csi.chert.us*` (fixed; `Maintenance*` reasons get their
  own category); a single-replica volume whose node agent was restarting
  read "failed · 1 replica not in sync" when the backend had only failed
  to verify it (now "unknown" / "1 replica unverified" with the message);
  and a drained leg's nulled raid slot was an anonymous "failed slot"
  beside a separate card for the leg (the backend now names the leg that
  held the slot, by position, and the topology draws one card with the
  leg's own state). Two more from the snapshot and node-loss drills: the
  Snapshots tab counted the engine's epoch snapshots and the user's
  VolumeSnapshots as one "Total Snapshots" figure with every row typed
  "Bdev" — the backend now sends `kind` (`user` / `epoch` / `other`,
  from the lvol name the engine itself chose), the tab counts "User
  Snapshots" and "Engine Epochs" apart, labels each row, and filters by
  kind; and a replica whose node has left the cluster (the record still
  listed it `in_sync` after the Node object was deleted) is now struck
  through in the Volumes tab's node column with a note. The Snapshots
  list and detail views no longer date every snapshot with the node
  agent's list stamp (SPDK stores no creation time for an lvol; the
  Timeline view has the real ones). Four presentation changes from the
  same drill: the Snapshots list is a compact table with the per-node
  copies unfolding on demand (eight snapshots made a 6,000 px page of
  cards and boilerplate); the Overview's "Disk Status by Node" bar chart,
  whose bars were all one unit tall, is a per-node strip of disk cells
  with a counted legend; a first load that outlasts five seconds says why
  (the backend polls every node agent, and one that does not answer holds
  the page); and overhead figures the backend built on a logical-size
  fallback are labelled "(est.)" and raise no efficiency alert (the
  backend now sends `estimated` and emits no "HIGH PRIORITY" line on an
  estimate).

### Fixed

- **A raw block volume's raid comes back after spdk-tgt restarts on its
  node, instead of staying gone until the pod restarts** (2026-10-31;
  `spdk-csi-driver/src/node_agent.rs`). When spdk-tgt restarts on the node
  a volume is attached to, the node agent rebuilds the volume's raid in
  place, but only while kubelet still has the volume staged there. It
  looked for kubelet's staging record only where kubelet keeps it for a
  filesystem volume, so for a raw block volume (`volumeMode: Block`) it
  always concluded the volume was not staged and refused the repair: the
  raid stayed gone, the device had no data path, and the agent raised
  `VolumeDataPathLost` until the pod was restarted. On the 1.61.3
  release-gate cluster a block volume's raid was still gone 521 s after
  its node's spdk-tgt was killed. The check now also reads kubelet's
  block record (`volumeDevices/staging/<pv>` and the volume's
  `vol_data.json`). Filesystem volumes, which the restart drills use,
  were repaired before and still are.

- **An NFS server that misses an attachment admits the node within a
  minute, instead of refusing it until the server restarts** (2026-10-31;
  `spdk-csi-driver/src/nfs/node_authz.rs`). With
  `nfs.kerberos.attachedNodesOnly`, an RWX volume's server, and a pNFS
  MDS or data server, admits only the nodes its volumes are attached to.
  It learns them by listing VolumeAttachments, and listed again only when
  a watch reported a change. When the watch went quiet, the server never
  listed again: in CI a volume's server found no nodes at its start, then
  heard nothing for five minutes while both of the volume's
  VolumeAttachments read attached, and every mount of the volume failed
  with "access denied by server". The servers now also list every 60 s,
  and kubelet's next mount retry is admitted. A change that only the
  timed list finds is logged as a missed watch event, and a failed watch
  is logged and retried with backoff instead of at once.

- **A replica that stops answering faults out of its raid after spdk-tgt
  restarts, instead of hanging the volume's I/O** (2026-10-30;
  `spdk-csi-driver/src/spdk_native.rs`). Flint bounds how long SPDK waits
  on a silent replica (`bdev_nvme_set_options`: a TCP retransmission
  timeout and a 30 s command timeout with reset), so a replica on a dead
  or partitioned node fails out of the raid within about a minute and the
  volume runs degraded. SPDK accepts those options only before its first
  NVMe controller is attached. After spdk-tgt restarted, the node agent
  re-applied them from its disk discovery, but the data-path repair or the
  reconcile's remote re-attach could attach a replica's controller first,
  and the options were then refused until the next restart. A
  replica that went silent in that state never faulted out: on the 1.61.3
  release-gate cluster, after four spdk-tgt kills on one node, a replica
  cut off from it stayed in the raid for over ten minutes with the
  application's I/O stuck, where the same cut before those restarts
  faulted the replica out in 49 s. The attach now applies the options
  itself when it is the target's first controller, whichever path makes
  it. A target already running without them keeps that state until its
  next restart.

- **A node a volume has moved away from no longer marks the new consumer's
  replicas stale** (2026-10-30; `spdk-csi-driver/src/node_agent.rs`). Each
  node's raid-health monitor marks the replicas missing from its online
  raid as stale, and sets the PV's degraded or healthy annotation from
  that raid. A node whose unstage never ran keeps its raid after the
  volume moves, and the new consumer's export fence takes that raid's
  remote replicas away. Its monitor then marked them stale every minute,
  though they were the replicas the new consumer was serving from, and
  its annotation fought the consumer's. The monitor now records only for
  a raid on the node that the volume's VolumeAttachment names; for an RWX
  volume that is the NFS server's node. If the VolumeAttachment lookup
  fails it records as before, since holding back a real stale mark is the
  direction that can lose writes.

- **A replica that falls behind while an epoch is being recorded keeps its
  catch-up mark** (2026-10-29; `spdk-csi-driver/src/replica_sync.rs`). The
  epoch scheduler snapshots every in-sync replica, then records the new
  epoch on each replica it snapshotted. A replica could fail, be reverted,
  copied up to the previous epoch and made a standby while that cut was
  still in flight; the record write then moved its catch-up mark to the new
  epoch. Catch-up starts the standby's remaining copies from that mark, so
  they could skip writes acknowledged before the new epoch, and the replica
  could be readmitted without them. The record now advances the mark only
  on replicas that are still in sync when it is written. Model:
  formal/FlintCatchupT.tla (flint-e4), where the shipped behaviour loses an
  acknowledged write and the fix does not, within the bounds checked.

- **A hot rejoin no longer puts back a replica that is missing acknowledged
  writes** (2026-10-29; `spdk-csi-driver/src/hot_rejoin.rs`). Hot rejoin
  adds a caught-up replica back into the live raid without a restage. It
  took its copy source from the sync record, and based the replica's
  localization on the newest snapshot it held. A replica can be in sync in
  the record while it already misses acknowledged writes, in the health
  monitor's detection lag or when its stale mark never landed. A rejoin
  could then copy from it, or rebase on a copy made from it, and put the
  replica back without those writes. This is the hot-rejoin counterpart of
  the catch-up loss fixed below. Now the window copies only from a
  replica the live raid holds as a configured member, rechecked once
  writes are paused. Every copy source is recorded, and a rejoin whose
  sources no longer vouch for the replica is refused: the replica is
  taken out of the raid if it is in it, and demoted for a fresh catch-up.
  Localization picks its base by catch-up's rules (the lookback and the
  stale episode's floor), falls back to a full build when no source still
  holds that base, and removes the replica's newer snapshots as catch-up
  does. Model: formal/FlintCatchupN.tla (flint-e4). The shipped hot rejoin loses
  an acknowledged write; with these four changes it holds (195,931,627
  states at three replicas), and dropping any one of them loses it again.
  Like the catch-up fix, it assumes the record learns of a replica's
  failure before the next restart: the unstage capture covers a clean
  unstage, not a consumer crash.

- **Racing NFS opens and closes of one file keep its open list exact**
  (2026-10-29; `spdk-csi-driver/src/nfs/v4/state/stateid.rs`). The server
  keeps, per file handle, a list of who has the file open, which the check
  before a read delegation consults. When one client opened and closed the
  same file at the same moment through the same open owner, the list could
  keep an entry with no open behind it, never removed for the life of the
  server, or lose the entry of an open that was still live. With
  delegations on (`FLINT_NFS_DELEGATIONS=1`), the second could let a read
  delegation be granted while that open wrote. An open's list entry now
  changes under the same lock as the open itself.

- **An NFS read delegation is no longer granted over a live write open**
  (2026-10-29; `spdk-csi-driver/src/nfs/v4/state/stateid.rs`). Applies only
  with delegations on (`FLINT_NFS_DELEGATIONS=1`; they are off by default).
  Before granting a read delegation the server checks that no client has
  the file open for writing, finding the file's opens through an index of
  its handles. When one client closed the last open on a handle while
  another opened the same handle for writing, the close could drop the
  handle from that index after the new open had registered. The writer's
  open was then invisible to the check, and a read delegation could be
  granted while it wrote, letting the holder cache data that was changing
  underneath it. A second interleaving lost the handle the same way: an
  open could find the handle half-removed and take it for indexed. The
  close now checks for remaining opens and updates the index under the
  lock an open takes, and an open always restores its handle in the
  index.

- **A replica fence no longer passes on a check that failed** (2026-10-28;
  `spdk-csi-driver/src/nvmeof_export.rs`). Staging a volume on a new node
  fences the previous consumer off each replica's export, then waits until
  that consumer's NVMe-oF controllers are gone before the new raid uses
  the replica. A controller query that failed, or a reply without a
  controller list, counted as "none connected". The fence could therefore
  pass while the old consumer was still connected and able to write a
  replica the new raid then served. A Flint host that had connected while
  the export admitted any host was never checked at all: it is in no host
  list, and turning off allow-any-host disconnects nobody. The check now
  passes only when a query succeeds and shows no Flint host outside the
  admitted list. Otherwise the attach fails after the existing 10 s bound,
  and the replica is left out of the raid and marked stale. Exports
  created with fencing disabled (`FLINT_NVMF_FENCING=disabled`) remain
  unfenced. The pNFS block layout's fence of a client (2026-10-30;
  `pnfs/mds/block_export.rs`) goes on past this one failure to its
  reservation preempt, because the preempt is what shuts the lingering
  controller out: stopping before it had left that controller, and the
  fenced client, free to write. Any other export failure still stops the
  fence, and releasing a fence still fails on it.

- **A file created while another's removal was still being recorded is
  no longer dropped from the tier** (2026-10-28;
  `spdk-csi-driver/src/tier/identity.rs`, `nfs/v4/operations/fileops.rs`).
  REMOVE, and a RENAME over an existing file, record the dead file by its
  inode number and apply that record at a later drain, after the unlink.
  ext4 hands a freed inode number straight back, so a file created in that
  window could be given the same number. The drain then treated the new
  file as the removed one: it deleted the new file's dirty row and forgot
  its capture state and eviction marker. The write was acknowledged, but
  the file was never uploaded to the bucket. The handlers now hold the dead
  file's inode open (an `O_PATH` descriptor taken before the unlink) until
  its record has applied, so no new file can take the number in between.
  Found through a lib-suite flake. In 3 of 5 full runs a pNFS drill test's
  own removals cleared the eviction markers of tier tests' new files, and
  in 2 a tier test failed; with the fix, none of 10 full runs failed a tier
  test. Not reproduced on a live hub: the production window was
  read from the code, and it needs a create to land between a REMOVE's
  unlink and its drain.

- **A clean unstage now records which replicas its raid had lost**
  (2026-10-28; `spdk-csi-driver/src/driver.rs`, `replica_sync.rs`). The
  raid-health monitor marks a replica stale on its one-minute tick, and
  only while the raid exists. A replica that failed in the minute before a
  clean unstage, or whose stale mark did not land, stayed in_sync in the
  record, and the next stage assembled it as in sync while it was missing
  writes the raid had acknowledged. NodeUnstage now reads the raid's base
  list after serving stops and before it deletes the raid, and marks every
  in-sync replica that is not a configured base stale, in one record
  write. It writes only when this node is still the volume's consumer: the
  attached VolumeAttachment names it, and every configured base belongs to
  the record's writer set. A late unstage on a former consumer, whose raid
  lost exactly the healthy legs fenced off from it, writes nothing. A
  failed lookup or write leaves the record as it was and never fails the
  unstage, and nothing changes on the data path. Design:
  `spdk-csi-driver/docs/incremental-replica-rebuild.md` §5, "Source trust".
  The gate matters. Without it, a former consumer's late capture would mark
  stale the healthy legs fenced off from its raid, even after a clean move.
  The new consumer marks the leg the old raid kept, so no in-sync leg would
  remain.
  Limits: this does not close a consumer leaving inside a failure window.
  If the consumer crashes (no unstage runs), or its pod moves while the old
  raid stays alive (the gate refuses that raid's late capture), the record
  never learns which legs the old raid had lost. When the only leg holding
  an acknowledged write is the one left behind, the new assembly takes the
  others and the write can be lost outright, under any admission policy
  (§6's survivor divergence).

- **A rebuilt replica is no longer admitted holding a copy from a source
  that was already missing acknowledged writes** (2026-10-28;
  `spdk-csi-driver/src/catchup.rs`, `replica_sync.rs`). The catch-up picks
  its copy source from the sync record, preferring a leg off the consumer's
  node. A leg whose data path to the consumer has just failed is still
  record in_sync for the monitor's detection lag (up to a minute), or
  indefinitely if its stale mark fails to land. Its epochs miss every write
  acked since. A replica rebuilt and chased from it, then admitted with a
  final delta that copies only from its mark on, went into the raid without
  those writes. Reproduced live on kind with three replicas: after a 1 MiB
  O_DIRECT write was acknowledged, every read of its range returned the old
  data. The fix has three parts.
  - Each copy session records its source, before the copy starts, in a new
    `copied_from` list on the replica's sync record. Admission refuses the
    replica unless every listed source is still in_sync, unchanged since
    the copy, and attached (`ReplicaSourceTieBroken`).
  - A refused or otherwise demoted standby must revert again (`must_revert`)
    instead of resuming onto its copied head. Its revert marker stays, so
    the forced-stale fallback still skips it.
  - A new `base_floor` (the lowest base any revert of the stale episode used)
    caps every later base. Above it the replica's own epochs are copies.
  Model: formal/FlintCatchupN.tla (flint-e4, rev 7 md5 05918a21). The shipped
  code loses an acked write under both failure premises, and TLC agrees.
  The fix holds: 6,143,546 states on TLC and tla-mc, and 173.5M / 163.0M at
  the larger bound on tla-mc. Each part is needed: without base inclusivity,
  the back-off, the MIN floor, or the forced re-revert, it loses the write.
  Hot rejoin has the same exposure and is fixed separately.
  Limits: this guards the catch-up's admission. A lagging leg whose stale
  mark never lands can still be assembled as in_sync at a restage: NodeUnstage
  writes nothing to the record, and the stage path's model treats a reachable
  leg as current. The unstage capture above closes this for a clean
  unstage. And by design a complete standby whose source is up to date but
  not attached at the next stage is demoted and re-copied from its floor.
  The design records this fix as the interim, conservative form of its
  per-epoch trust rule: `spdk-csi-driver/docs/incremental-replica-rebuild.md`
  §5, "Source trust".

- **One stale replica whose catch-up always fails no longer starves the
  others** (2026-10-28; `spdk-csi-driver/src/catchup.rs`). Each tick rebuilt
  only the first stale leg in the record. When that leg's copy path to every
  source was down while its node stayed Ready (so it is never re-placed),
  its catch-up failed every tick and the stale legs behind it were never
  rebuilt; the volume stayed one leg short. Seen on the kind tier with three
  replicas. Every stale leg now gets an attempt each tick, in order, and a
  failure moves on to the next. Model: formal/FlintCatchupNTick.tla
  (flint-e4). The old rule starves a leg (a fair lasso, 134,749 states) and
  the new one holds (394,430), on TLC and tla-mc alike.

- **A catch-up no longer deletes a stale leg that a raid on its own node
  is serving** (2026-10-28; `spdk-csi-driver/src/catchup.rs`). When too few
  in-sync legs attach, the forced-stale fallback serves a stale leg, and
  the leg stays stale in the record. If that leg was on the consumer's own
  node, the raid held it as a local base, with no nvmf export. The F36
  guard looks only for an export with live controllers, so it let the
  catch-up through. The catch-up's revert then ran `bdev_lvol_delete` on
  the head, and SPDK pulled it out of the live raid (lvol delete checks no
  claim). If the raid's other leg had faulted out while its record still
  said in_sync (the monitor's detection lag, or a failed best-effort
  record write at assembly), every write acked since then lived only on
  that head, and the delete destroyed it. clear_head_sb's refusal of an
  ONLINE raid came later, at attach, after the head was gone. It also
  refused when the raid did not hold the head at all, so a stale leg on
  the consumer's node was never rebuilt while the pod stayed.
  Now the catch-up and the standby chase both defer (`ReplicaHeadIsLocalBase`,
  failing closed when the node's raids cannot be read) while any raid on
  the replica's node holds the head as a configured base, before anything
  touches it. clear_head_sb refuses only an ONLINE raid that holds the head,
  and it never deletes an ONLINE raid, so a leg on the consumer's node is
  rebuilt beside the live raid and hot-rejoined. Model: formal/FlintLocalLeg.tla
  (flint-e4, md5 3a8813da, TLC 1.7.4). The shipped code loses an acked write
  at depth 10 (FlintLocalLegShippedLoss, also at 3 legs). Either half of
  the fix alone fails: the precise refusal alone still loses the write, and
  the pre-revert check alone never rebuilds the leg. Both together hold every
  invariant and the leg is rebuilt (7,075 states, 158,065 at 3 legs).
  Deleting the online raid breaks it (FlintLocalLegDeleteOnline).

- **A VolumeSnapshot keeps its data after its source PVC is deleted**
  (2026-10-28; `spdk-csi-driver/src/driver.rs`, `orphan_sweep.rs`,
  `node_agent.rs`, chart `rbac.yaml`). Two deleters treated a user
  snapshot (`snap_<vol>_*`) as part of its source volume: the replicated
  DeleteVolume's teardown sweep deleted every copy with the volume, and the
  node orphan sweep condemned a single-replica volume's snapshot once its PV
  was gone, three cycles (~3 min) later. Either way the VolumeSnapshot
  stayed `readyToUse` and a restore from it failed NOT_FOUND, forever.
  Reproduced on the kind tier at one and three replicas (write, snapshot,
  delete the PVC, restore). CSI lets a snapshot outlive its source, and
  DeleteSnapshot already finds and deletes copies by name when the PV is
  gone. Now volume teardown never deletes a user snapshot (heads go first,
  then epochs newest first; deleting an epoch under a user snapshot is safe,
  SPDK merges a snapshot with one clone into it), and the orphan sweep
  reaps one only when its PV is gone and no VolumeSnapshotContent names it
  or its uuid. That list needs the node ClusterRole's new `list` on
  `volumesnapshotcontents`; when it cannot be read, every user snapshot is
  spared.
- **A repeated NodePublish no longer stacks a second mount, and
  NodeUnpublish no longer reports success over a mount it left**
  (2026-10-28; `spdk-csi-driver/src/main.rs`, `mount_util.rs`). Found by
  csi-sanity's idempotency spec on the kind tier: ten NodePublish calls
  for one target bound the staging mount onto it ten times; NodeUnpublish
  removed one, logged "still shows as mounted" and answered OK; NodeUnstage
  then disconnected the device under the other nine, and the next unmount
  slept in D state until the initiator's `ctrl_loss_tmo`, refusing every
  connection to the node plugin meanwhile. CSI makes publish idempotent,
  and kubelet retries a timed-out publish. Now a target that already shows
  this volume's staging mount (same device, root and read-only flag) is
  published as is, and any other mount there is refused with
  ALREADY_EXISTS. NodeUnpublish unmounts through the bounded helper (a
  lazy unmount that drops the last mount of a superblock syncs it inside
  the syscall, so `umount -l` does block on a dead device), peels any
  mounts still stacked on the target by reading the mount table, and
  fails rather than succeeds while one remains.
- **Replicated (numReplicas > 1) volumes report usage and health to
  kubelet, and pass ValidateVolumeCapabilities** (2026-10-28;
  `spdk-csi-driver/src/main.rs`, `driver.rs`). Both RPCs looked a volume up
  through the single-replica attributes (node name, lvol uuid) that a
  replicated volume's PV does not carry, so NodeGetVolumeStats returned no
  usage and an abnormal "Volume not found" condition for every r2/r3
  volume, and ValidateVolumeCapabilities answered NOT_FOUND. Found by
  csi-sanity's r3 pass with the provisioner stand-in (`tests/sanity`). Same
  pass: a replicated CreateVolume whose legs exist with a smaller size
  answers ALREADY_EXISTS (its legs' error was wrapped as INTERNAL); cloning
  a replicated volume, which this path never supported, answers
  FAILED_PRECONDITION and names snapshot-and-restore instead of an INTERNAL
  the provisioner retried forever; and a replicated CreateVolume no longer
  spends ~2 s retrying a PV patch that cannot succeed (the provisioner
  writes the PV after CreateVolume returns).
- **CreateSnapshot is idempotent for single-replica volumes, and
  ControllerPublish answers NOT_FOUND for a node that does not exist**
  (2026-10-28; `spdk-csi-driver/src/snapshot/snapshot_csi.rs`, `main.rs`,
  `driver.rs`). The single-replica snapshot was named for the current unix
  second: a retry within the second failed with SPDK's "File exists" and a
  later one cut a second snapshot. It is now named from the CSI request
  name, as the multi-replica path already was, and a retry adopts the
  snapshot it finds under that name. ControllerPublish to a made-up node
  id used to succeed.
- **DeleteVolume no longer answers success without deleting**
  (2026-10-28; `spdk-csi-driver/src/main.rs`, `driver.rs`). When reading
  the volume's PV failed for any reason, DeleteVolume returned OK with
  every lvol still on disk; the orphan sweep removed them minutes later,
  but a transient API error was enough to make the CO forget a volume
  nothing had looked at. Now a failed read answers UNAVAILABLE, and a
  successful read that finds no PV deletes the volume's lvols by name on
  every node (head, legs, hot-rejoin heads, epochs newest first, the clone
  source; never a user snapshot, which CSI lets outlive its volume).
- **Every CSI RPC refuses a missing required field with INVALID_ARGUMENT
  before doing anything** (2026-10-28; new `spdk-csi-driver/src/csi_args.rs`,
  `identity.rs`). csi-sanity v5.6.0 found DeleteVolume, ControllerUnpublish,
  DeleteSnapshot, NodeUnpublish and NodeGetVolumeStats succeeding with an
  empty id or path; CreateVolume with no name creating an lvol named
  `vol_` that the orphan sweep can never reap; and other RPCs answering
  NOT_FOUND, UNAVAILABLE or INTERNAL from a PV lookup under an empty name,
  or doing real work first (NodePublish made its target directory and
  attempted a restage). Also: a CreateVolume whose name already exists
  with a smaller size, or whose create with other parameters is still
  running, answers ALREADY_EXISTS instead of INTERNAL; `numReplicas` and
  `thinProvision` values that do not parse are refused instead of read as
  1 and true; NodeGetVolumeStats and NodeExpandVolume answer NOT_FOUND for
  a volume path that does not exist. CreateVolume refuses names longer
  than 46 bytes and names outside `[A-Za-z0-9.-]`: lvol, epoch and
  snapshot names are minted from the volume name, SPDK caps lvol names at
  63 bytes (a longer name failed INTERNAL after some legs were made), and
  a `_` would let `<id>_replica_3` parse back as another volume's leg,
  which is what the orphan sweep condemns by. Kubernetes' `pvc-<uuid>`
  names are 40 bytes and always pass; csi-sanity's 128-byte name spec
  stays refused.
- **`release.sh` no longer reads "the registry did not answer" as "the
  image is not published"** (2026-10-27; `scripts/release.sh`). Its
  registry check threw away `imagetools inspect`'s error, so every
  failure counted as absent. The 1.61.2 chart step refused an image
  pushed seven minutes earlier, and nothing recorded what the registry
  had said. Where absent means build or push, a transient error would
  re-push a published chart under a new digest, send `images` to rebuild
  a published tag, or skip the spdk-tgt staleness check; with Docker Hub
  unreachable, `check` listed all four published images as missing and
  said to run `images`. Now only the registry's "not found" counts as
  absent. Any other error
  is printed and asked again, five times over about 100 seconds, and then
  the release stops. A missing alias in the forge and lean digest checks
  now prints its refusal; `set -e` used to end the script there without
  a word.

- **A replica leg on a deleted node is re-placed even when nothing
  consumes the volume** (2026-10-27; `spdk-csi-driver/src/replica_replace.rs`,
  `src/catchup.rs`). On dash1 the Node object of a terminated worker was
  deleted while a three-replica volume nobody had staged kept one leg
  there: the record read "3/3 in_sync" forever, no replacement happened and
  no event said why. Two gates, both silent. The replacement pre-pass only
  considered stale or standby legs, and a detached volume has no raid, so
  nothing ever demoted the leg; and it refused to swap while the record
  held no epoch, "waiting a tick for the scheduler", which never cuts
  epochs on a volume with no writer. Now any unmarked leg whose node is
  gone (Node deleted, or NotReady past `FLINT_REPLICA_REPLACE_AFTER_SECS`)
  is a candidate, provided another leg is in_sync (never the candidate
  itself, which may be the only copy — that case is a
  `ReplicaReplacementBlocked` event, not silence) and provided it is not
  an in_sync member of the recorded writer set: the formal model
  (`formal/FlintReplication.tla`, flint-e4's gone-node tranche) showed
  that swapping such a leg prunes it from the set and lets the next
  assembly pass the F36c gate with an acknowledged write silently lost,
  so that leg stays, named in a `ReplicaReplacementBlocked` event, until
  the gate rules at the next assembly (a volume never assembled has no
  writer set and heals; one assembled and now detached waits for its
  next stage); and the catch-up cuts
  the volume's first epoch on demand (`EpochCutForRebuild`) when a stale
  leg has a source and no epoch exists, so the thin-aware full build has
  its target. The epoch scheduler's cadence and its skipping of detached
  volumes are unchanged; the on-demand cut happens only for a leg that
  must be rebuilt, and only while the full build is enabled.
- **A restore from a `VolumeSnapshot` honors the StorageClass's
  `numReplicas` and records its `size`** (2026-10-27;
  `spdk-csi-driver/src/snapshot/restore.rs`, `src/main.rs`,
  `src/replica_sync.rs`). A `dataSource: VolumeSnapshot` claim on a
  three-replica class came up as a single-replica volume, with no `size`
  attribute: the restore cloned one verified copy and stopped. It still
  clones one copy — the copies of a multi-replica snapshot are equivalent
  crash-consistent images, not identical ones, so cloning each would make
  a raid whose legs differ — but the clone is now leg 0 (named
  `vol_<vol>_replica_0`) and the other legs are empty placeholders on the
  freest other nodes, seeded stale; the catch-up cuts the first epoch on
  the clone and full-builds them from it, the same machinery a re-placed
  leg uses. The seeded-stale list also rides in volumeAttributes
  (`disk.chert.us/replicas-seeded-stale`), because the sync-record
  annotation is patched best-effort after CreateVolume and a record
  synthesized without it would read an empty leg as in_sync. The
  placeholders are also marked empty, and the two staging rules below keep
  them out of service until they are built: the first stage of a
  WaitForFirstConsumer claim comes seconds after CreateVolume, before any
  epoch, and a first version of this change let it assemble the clone with
  both empty legs, after which the node formatted the raid over the clone
  (caught on dash1 and reverted before release). Too few nodes with room
  is a refusal (`RESOURCE_EXHAUSTED`), as on a plain create, never a
  volume with fewer copies than promised. A single-replica class restores
  exactly as before, plus `size`.
- **Staging never assembles a stale replica leg, whether or not the
  volume has epochs yet** (2026-10-27; `spdk-csi-driver/src/driver.rs`).
  Stale legs were excluded only once the volume's record held an epoch;
  before the first cut, staging attached every leg and stamped them all
  in_sync. A leg faulted out of the raid on a fresh volume, before its
  first epoch, therefore came back as a full member at the next stage and
  the writes it missed were silently gone (flint-e4's TLA+ model,
  `formal/FlintReplication.tla`, FreshStaleLoss; the gap predates this
  release). The exception existed because without epochs nothing could
  rebuild an excluded leg; the catch-up now cuts a first epoch on demand
  for exactly that leg. With the replication orchestrators or the full
  build disabled, a stale leg stays out and the volume runs degraded,
  never wrong.
- **The forced-stale fallback never serves an empty or half-built leg**
  (2026-10-27; `spdk-csi-driver/src/driver.rs`, `src/replica_sync.rs`).
  When exclusions leave fewer than two legs, staging force-admits stale
  ones rather than refuse the volume — a trade of a missed tail for
  availability. A leg re-placed off a lost node holds nothing until its
  full build, and on a two-replica volume whose one survivor attached, the
  fallback admitted that empty leg as a raid member (the model's
  EmptyHeadU11; present since re-placement shipped). Replacement and
  restore placeholders now carry an `empty_head` mark in the sync record
  until they reach standby, and the fallback skips them and any leg whose
  catch-up is in flight, both when filling to two legs and when a single
  admitted leg would serve alone. A catch-up in flight counts as unbuilt
  even for a delta: the head was reverted to an epoch older than the leg's
  own data and is refilled cluster by cluster in address order, so an
  interrupted copy is a mix of two epochs, not a missed tail.
- **A replica is never re-placed onto the node that is serving the
  volume** (2026-10-27; `spdk-csi-driver/src/replica_replace.rs`). The
  catch-up refuses to build a leg on a node where the volume's raid is
  online, so a replacement that landed on the consumer's node stayed stale
  for as long as the consumer stayed there (seen on dash1; the model's
  GoneConsumerNode found it even with a spare node free). The consumer's
  node is now excluded from the targets. When it was the only node with
  room, `ReplicaReplacementBlocked` says so, and the leg is re-placed once
  the consumer moves or a node with room joins.
- **A standby is never admitted in sync through a leftover snapshot older
  than its source** (2026-10-27; `spdk-csi-driver/src/catchup.rs`,
  `src/epoch_scheduler.rs`). At reassembly the admission cuts a final
  epoch named one past the newest and copies the standby up to it. The
  scheduler's cuts use the same name, and when one of them aborted, its
  rollback was best-effort (and a controller crash skipped it), so a
  snapshot under that name could survive on a source. The admission took
  "already exists" as success, so its final epoch was that leftover,
  older than the source's head: the standby was admitted in sync without
  the writes acknowledged after it, and the raid then served stale blocks
  from it. flint-e4's TLA+ model of the catch-up (`formal/FlintCatchup.tla`)
  found the trace. The admission's cut now refuses a name that already
  exists, deletes only the snapshots it created itself, and defers the
  standby; the volume stages on its in-sync legs, the scheduler adopts
  the leftover as an ordinary epoch at its next cut, and the next stage
  admits at the following one. Hot rejoin's cut already refused the same
  way.
- **A full rebuild clears the stale leg's own snapshots under live epoch
  names, so a later catch-up cannot restart from a dirty one**
  (2026-10-27; `spdk-csi-driver/src/catchup.rs`). A leg that is failing
  can still be snapshotted during the detection lag, while it reads in
  sync, and that snapshot carries a retained epoch name together with a
  write that was never acknowledged. When the leg then needs a full
  rebuild, the head was recreated empty but those snapshots were left in
  place. The rebuild took the dirty snapshot's name as already done, and
  a later catch-up after a second failure could pick it as its base, since
  the base test is by name and age: the unacknowledged write then survived
  into an in-sync leg and reads differed by leg (flint-e4's TLA+ model of
  the catch-up, `formal/FlintCatchup.tla`). The full rebuild now deletes
  the leg's epoch snapshots at or above the oldest retained epoch, newest
  first, before it records the revert, as the delta catch-up already did
  for snapshots newer than its base. Older ones stay for the epoch
  cleanup.

### Security

- **`node.endpointAllow` now judges the endpoint a mount's worker
  actually uses** (2026-10-31, #49; `spdk-csi-driver/src/s3csi/node.rs`,
  `spdk-csi-driver/src/passthrough/spec.rs`). The list was checked only
  when a CR set `spec.endpoint`. A CR that left it out still sent its
  worker somewhere, signing requests with the mount's credential: to
  AWS's endpoint for its region, or to any host named by `--endpoint-url`
  in `spec.mountOptions`, which the mounter passes through as it stands.
  Both were reproduced on v1.58.0 (kind, Istio ambient): with the list
  set to one in-cluster store, such a CR mounted through a host the list
  refused, sent its signed requests to another in-cluster store, or went
  to AWS S3. The secret itself is never sent, but the access key ID and a
  signature are. Now, while the list is set, a CR with no `spec.endpoint`
  is refused at publish by name (for AWS, write
  `https://s3.<region>.amazonaws.com`; a `FlintPassthroughMount` with an
  endpoint sends path-style requests unless it sets `pathStyle: false`),
  and a `FlintPassthroughMount` with `--endpoint-url` in
  `spec.mountOptions`, in either form, is refused whatever the list
  says. Both refusals come before any worker exists. With the list
  empty, which is the chart's default, a CR may still leave its endpoint
  to AWS.

- **The CSI driver's build no longer pulls a vulnerable `pulldown-cmark`**
  (2026-10-29; `spdk-csi-driver/Cargo.lock`). `tonic-prost-build`, which
  generates the gRPC bindings when the driver is built, brought in
  `pulldown-cmark` 0.13.4 (RUSTSEC-2026-0414, rated High) through
  `prost-build`. It is now 0.13.5. The crate runs only in the build
  script, so no shipped binary contained it. Lockfile change only; no flint
  code changed (issue #42).

## [1.61.2] - 2026-10-27

A security patch release. Every image that talks to S3 or STS shipped
`rustls-webpki` 0.103.15, which accepted certificate paths through the
compromised eMudhra intermediates (CVE-2026-111943), and the door's JWT
verifier shipped `jsonwebtoken` 9.3.1 (CVE-2026-25537). No flint source
changed except one test: the door builds against `jsonwebtoken` 11.1 with
its code as before, and the CSI driver, its StorageClass parameters and
its volume_context keys are as in 1.61.1. The crates are unchanged
(`flint-lean` 0.12.0, `flint-lean-gateway` 0.10.0, `flint-store` 0.2.1),
since only their lockfiles moved. Releases now refuse a known advisory
(`scripts/cve-gate.sh`), and this one passed that check.

Validated 2026-10-27 on the Linux box, everything `--locked`. With default
features, flint-store's 37 tests pass, lean/syncer's 413, lean/gateway's
69, forge/syncer's 217 and spdk-csi-driver's lib 2,695. With the release
features (`s3`; `s3,gitcgi` for forge) they pass 55, 413, 69 and 222, and
`rustls-webpki` 0.103.16 is in every shipped dependency graph. The lean
syncer passes as a non-root uid with none skipped, and the s3csi module's
124 tests pass as root with none skipped. The new JWT test fails on
`jsonwebtoken` 9.3.1 and passes on 11.1. On the release tree, the lite
operator and s3csi suites pass 289 tests, the 29 render and guide-pin
tests among them, and the render fixture is current. The CSI driver's
restart gate is waived: no flint code on the restart path changed, and
`tokio` 1.53.1 to 1.53.3 is a bug-fix patch release.

### Security

- **TLS no longer accepts the compromised eMudhra intermediates**
  (2026-10-27; every `Cargo.lock`). `rustls-webpki` 0.103.15 accepted
  certificate paths through the eight emSign intermediates whose private
  keys turned out to be recoverable (RUSTSEC-2026-0382,
  CVE-2026-111943), and 1.61.1 shipped it in every image that talks to
  S3 or STS. It is now 0.103.16, which refuses those keys whatever roots
  are trusted; this matters because the AWS SDK path trusts the image's
  CA bundle, not a bundled list. `webpki-roots` (the CSI driver's
  `reqwest`) is 1.0.11, without the emSign G3, C1 and ECC C3 roots. In
  the same pass: `tokio` 1.53.3 (RUSTSEC-2026-0386, `AsyncFd` I/O
  safety) and `ctutils` 0.4.4 (RUSTSEC-2026-0385, a timing leak).
  Lockfile changes only; no flint code changed.
- **The door refuses a JWT whose `nbf` is not a number** (2026-10-27;
  `spdk-csi-driver/Cargo.toml`, `lite_gateway/jwt.rs`). `jsonwebtoken`
  9.3.1 (CVE-2026-25537) read a standard claim of the wrong JSON type as
  absent and skipped its check, so a token its issuer signed with
  `"nbf": "<string>"` was accepted before its not-before time. `exp` was
  never exposed, because the door reads it as a required integer. Now
  `jsonwebtoken` 11.1 on the `aws_lc_rs` backend, the provider rustls
  already uses here, so no crypto library is added. A regression test
  mints the string `nbf` with the door's own test key, against a numeric
  control, and fails on 9.3.1.
- **A release now refuses a known advisory** (2026-10-27;
  `scripts/cve-gate.sh`, `osv-scanner.toml`,
  `.github/workflows/cve-scan.yml`). Nothing in the build or the release
  checked dependencies, which is how 1.61.1 shipped six days after the
  advisory above. `stage-prebuilt.sh`, `publish-images.sh` and
  `release.sh` (except `check`, which reports) now scan every committed
  `Cargo.lock` with osv-scanner, which reads both RustSec and GitHub's
  advisory database, and refuse on any finding not accepted in
  `osv-scanner.toml` with a reason and an end date. CI runs the same scan
  on lockfile changes and daily, and a failing daily run opens a tracking
  issue. `cargo-deny` alone would have missed two of today's findings:
  `jsonwebtoken`'s CVE-2026-25537 and `block-buffer`'s
  GHSA-qwgh-2vcv-g2f7 are GitHub-only, and on default features it never
  saw `rustls-webpki` in `flint-store`, `lean/syncer` or `forge/syncer`.
  Two findings are accepted until 2027-01-27, each with its reason in
  `osv-scanner.toml`: `block-buffer` 0.10.4 (the fix needs the next
  generation of the RustCrypto crates) and the unmaintained
  `unsafe-libyaml` (no fix exists; it comes in through `serde_yaml`).

### Fixed

- **The README covers the S3-backed front ends, and its block install
  steps are current** (2026-10-26; `README.adoc`, `docs/images/`). It
  described only the CSI driver. It now has a section on lite, lean,
  passthrough and forge, a table to choose between them, and an install
  for each that pins the chart version. A pin is needed:
  `flint-s3-csi` and `flint-lite-operator` share a Docker Hub repository
  with an image of the same name, so an unpinned `helm install` picks an
  image tag and fails with `manifest does not contain minimum number of
  descriptors`. The block prerequisites asked for 2 GB of hugepages; the
  chart reserves 8Gi by default. The example values pinned image tags
  from 1.18.0, and the old diagram named `scripts/setup-nodes.sh`, which
  does not exist. The three diagrams are SVGs generated by
  `docs/images/readme_diagrams.py`, and follow the viewer's dark mode.

## [1.61.1] - 2026-10-26

A patch release: six lean defects, all found by a new hostile-tree fuzzer
(`lean/syncer/src/tests_fuzz.rs`). Nothing outside lean changed: the CSI
driver, its StorageClass parameters and its volume_context keys are as in
1.61.0.

Lean: a file made and removed while a barrier ran no longer fails the
barrier (L-144), so a tree under a build, a package manager or `git`
keeps publishing; a path too long for an S3 key is held instead of
stopping every publish, and the gateway refuses to save one (L-145); a
checked-out setuid or setgid file keeps its bits (L-146); a held path
withholds only its own deletes (L-147); the gateway serves files under a
`.flint-sync` directory below the workspace root (L-148); and a
same-size rewrite that keeps its old mtime (`cp -p`, `rsync -t`) is now
published, where before a UI save could be installed over it (L-149).
The syncer now records each file's ctime and inode, so agents may
preserve timestamps.

Crates: `flint-lean` 0.12.0 and `flint-lean-gateway` 0.10.0 change public
types (`ScanEntry`, `BaselineEntry`, `Scan`, `confirm_racy`); a baseline
written by 1.61.0 still reads.

Validated 2026-10-26 on a kind rig with MinIO. The lean boundary-verbs
suite: 16 of 16 legs on the release and on 1.61.0, run as the control.
The s3csi lean legs (S11-S14, S17, S17f, S18, S20, S33, S34) match
1.61.0's run section by section: S12 and S13 fail on both because the
rig reads an object by its path, and S34's first run missed its join's
timing window, for a reason not yet known, and said it had proved
nothing; run alone it passed 61 of 61, as on 1.61.0. The hostile-tree
fuzzer ran 16,000 cases with none failing. The racy-clean model
(`lean/formal/LeanScanRacy.tla`) now lets the agent set mtime and holds
(427,534 states; 91,384,520 in its wide world); the code before L-149
and a racy window measured from mtime alone each violate it, and TLAPS
proves the rule in 41 obligations. The lean syncer's lib suite passes
413 as a non-root uid with none skipped, the gateway's 69, the
code-trace check 84 of 84; spdk-csi-driver's lib 2,694. The CSI driver's
restart gate is waived: no spdk-csi-driver source changed since 1.61.0
but version pins.

### Fixed

- **lean: a file or directory removed while a barrier ran failed the
  whole barrier, so a tree in which anything makes and removes files
  stopped publishing for as long as it did** (L-144). A name listed by the
  walk and gone by the time it stat'ed it, a directory gone or replaced by
  a file by the time it opened it, a file gone by the time the upload
  opened it: each failed the barrier, and so did a declared boundary's
  check of a cited file whose directory had become a file. Builds,
  package managers, `git`'s `index.lock` and editors' swap files do this
  all the time; on the build box, 50 short-lived files a second failed 60
  of 60 barriers. Every look a barrier takes at the tree by name now
  sorts its error by one rule: a name that is gone, or that something
  else has replaced, is absent from this scan (the two-scan rule makes
  that safe, as it always has for a rename mid-walk), and a file gone
  before its upload is deferred to the next barrier, which reads it as a
  first absence. A name the syncer may not read is still held, and every
  other error still fails the barrier. In every release.

- **lean: a file whose path was longer than 956 bytes less its
  workspace's prefix would stop every publish in that workspace on S3**
  (L-145). A handle key is
  `<prefix>/files/<path>@<flush>` and nothing bounded the path; S3 refuses
  a key over 1,024 bytes, so the upload's PUT, and with it the barrier,
  would fail at every tick until the file was renamed. Such a file is now
  held, as a name that is not UTF-8 is, and the gateway refuses to save a
  file, a draft or a rename's destination at such a path (400,
  `bad-path`). The limit leaves room for the longest flush id anyone
  mints (`LeanConfig::key_fits`), so a path the agent can publish the UI
  can save too.

- **lean: a checkout or a consume dropped setuid and setgid, and that
  tree's next barrier published the stripped mode** (L-146). The syncer
  set a materialised file's mode before writing its bytes, and a write by
  a process without `CAP_FSETID` clears setuid, and setgid with
  group-execute, so the file came out `0755` under a document citing
  `4755`. The tree's next scan saw a mode change and re-uploaded the file
  with `0755`: a replacement pod did this to every such file. The mode is
  now set after the bytes. A fidelity loss, never an exposure: on an
  s3csi workspace, mounted `nosuid` since 1.61.0, the bit did nothing
  anyway.

- **lean: a held path withheld deletes that were not its own** (L-147,
  and the collision L-141 accepted). A held path stood for itself and
  everything under the name it was shown by. So a file the syncer may not
  read, standing where a published directory was, kept every file of that
  directory cited (a first absence at every barrier) for as long as it
  stayed unreadable; and a directory whose name is not UTF-8, `caf\xe9/`
  shown as `caf\u{FFFD}/`, kept the deleted files of a real directory
  spelled `caf\u{FFFD}` cited for as long as it stood. What a held path
  stands for is now kept apart from how it is shown: a directory the walk
  may not list, or a name it may not stat, holds everything under it; a
  file holds itself; a name that is not UTF-8 holds no key at all.

- **lean: a same-size rewrite under a restored mtime was never
  published, and a UI save could be installed over it** (L-149). The
  syncer judged a file unchanged when its size, mtime and mode were as
  recorded, so a rewrite that kept the old mtime (`cp -p`, `rsync -t`,
  `touch -d`) was invisible once the file was past its racy window, and a
  UI save of that path, finding the tree's copy clean, replaced the
  agent's unpublished bytes. AGENTS.md forbade preserving timestamps for
  that reason. The syncer now records each file's ctime and inode, which
  no process in the pod can set: one that moved while size, mtime and
  mode did not is confirmed by the bytes, so the rewrite publishes, the
  consume leaves it alone, and a chmod or rename over the same bytes
  costs one hash. The racy window is measured from the later of mtime
  and ctime. The rule is proved in `lean/formal/LeanScanRacy.tla` with
  the agent free to set mtime (TLAPS, 41 obligations); AGENTS.md no
  longer asks agents not to preserve timestamps.

- **lean gateway: a file under a `.flint-sync` directory below the
  workspace root could be neither read, saved, removed nor renamed**
  (L-148). The syncer reserves `.flint` and `.flint-sync` at the root
  only, and publishes `notes/.flint-sync/x` like any file; the gateway
  refused a `.flint-sync` segment at any depth, and its every file verb
  asks that rule. It now asks the syncer's own (`scan::is_control_path`),
  so the two can no longer disagree. AGENTS.md said files under
  `.flint-sync/` are never published; it now says at the root.

## [1.61.0] - 2026-10-26

A minor release: three security fixes, lean's latency work, and four
lean defects that each stopped a whole workspace from publishing.

Security: a lean workspace is now mounted `nodev,nosuid`, so a
checked-out setuid binary cannot run as the workspace's uid; a lean
workspace's uid is its CR's, and a pod that names a different one is
refused (a pod may restate it); and the forge server pod runs as
non-root, so a Pod Security `restricted` namespace admits it.

Lean: the levers of `docs/plans/flint-lean-latency-plan-2026-10-23.md`
cut the work a barrier does in proportion to the workspace; each lever's
measured effect is under Changed (the last of them, the parallel walk,
took a 1M-file idle tick and one-file publish from 2.3 s to about 1 s on
the shipped build). A peer's change reaches an active agent within
seconds instead of at the next minute, the first barrier after a checkout
no longer re-hashes the tree, and at a million files a UI save in the
gateway takes 0.17 s instead of 3.7 s. A `chmod` on its own is now
published. One unreadable directory (L-140), one file name that is not
UTF-8 (L-141), and one name holding a `\`, which a UI save could create
(L-142), each stopped every publish in its workspace: the first two are
now held while the rest of the tree publishes, and the third is
published under its own name. A lean workspace that filled its s3csi
quota stopped publishing and could not drain (L-143); its image now keeps
a reserve that only the syncer's bookkeeping may spend.

Validated 2026-10-24 to 2026-10-26 on a kind rig with MinIO, each suite
run on the release's code and, as a control, on 1.60.3. The s3csi lean
legs (S11-S14, S17, S17f, S18, S20, S33, S34): 172 checks pass, and the
two that fail (S12, S13) read an object by its path, which lean stopped
using as a key in September, and fail on 1.60.3 too. The lean
boundary-verbs suite: 16 of 16 legs on 1.60.3; on the release, four legs
whose fixtures predated latency levers B and D failed, and once their
fixtures were corrected they pass on both builds. The lean syncer's lib
suite passes 399 as a non-root uid with none skipped, the gateway's 67,
the code-trace check 84 of 84; spdk-csi-driver's lib 2,694, and its
root-only mount tests 15 of 15 as root. The CSI driver's restart gate is
waived: nothing on its restart path changed since 1.60.3.

### Security

- **A lean workspace was mounted `suid` and `dev`.** Checkout restores
  each file's mode bits, setuid and setgid included, and the pod's
  read-write bind of the tree (and the quota's loop mount) carried the
  node root filesystem's flags, so any process in the pod could run a
  checked-out setuid binary as the workspace's uid. Every bind into a
  pod is now `nodev,nosuid`, read-write ones included. It is made from a
  staging mount that already has the flags, so the host's copy, the one
  kubelet hands the container, has them too. The loop mount is
  `loop,nodev,nosuid,noatime`. Passthrough mounts were already
  `nodev,nosuid`.
- **forge: the server pod ran as root.** The operator rendered it with
  no securityContext, and both server images inherit wolfi-base's
  default user, root. So `git http-backend`, the receive hooks and the
  syncer ran as uid 0 with the runtime's default capabilities, and
  every pushed pack was unpacked as root. A namespace that enforces Pod
  Security `restricted` refused the pod outright: the Deployment
  existed and the repository never served. Both containers now run as
  `nonroot` (65532:65532, an account the images already carry), with
  every capability dropped, no privilege escalation, seccomp
  `RuntimeDefault` and a read-only root filesystem (`/tmp` is an
  emptyDir). The two share one uid because git's `receive-pack` refuses
  a repository that another uid owns. The images are unchanged. Upgrading the
  operator recreates each server pod, which restores from its bucket
  as on any restart.
- **lean: a pod chose the uid its workspace's syncer ran as.** A pod's
  `chert.us/uid` and `chert.us/gid` volume attributes replaced the
  workspace's `spec.uid`/`spec.gid`, and stood in for a missing
  `spec.uid`. So any pod allowed to mount a workspace chose the uid of
  its syncer, and of the host files chowned to it: the tree and the
  syncer's credential files. The workspace's uid now comes from the CR,
  as the design always said. A pod may restate it; a pod that names a
  different uid or gid, or names one where the CR has none, fails to
  mount with an error naming the attribute. `spec.uid` and `spec.gid`
  values outside the id range, which used to wrap, are refused too.
  Passthrough is unchanged: there the pod's uid is only what its own
  mount presents.

### Added

- **lean: a barrier says where its time went.** With the event trace
  on (`spec.eventTrace`, `FLINT_SYNC_EVENT_TRACE=1`), `barrier_end`
  carries `steps`: each step of the barrier in order (consume, walk,
  classify, upload, claim, load, merge, cas, the sweeps, release, ...),
  its wall time in microseconds, and the requests the store sent during
  it. The steps account for every request the barrier makes. Measured on
  loopback MinIO (`lean/e2e/perf/results/barrier-steps-2026-10-23.md`),
  a one-file publish takes 195 ms, 835 ms and 8.5 s at 20k, 100k and 1M
  files. At 1M about 96% of that time grows with the size of the
  workspace, not with the change.

### Changed

- **lean: a manifest load fetches only the chunks it does not already
  have** (`docs/plans/flint-lean-latency-plan-2026-10-23.md`, lever A).
  Every load used to fetch every chunk of the manifest, one at a time:
  220 sequential GETs at 1M files, on every pointer move, in a barrier's
  consume and again in its commit, and twice per UI save. The syncer now
  keeps chunks under `.flint-sync/chunk-cache/` and the gateway keeps
  them in memory. Each body is checked against its content address
  before it is used. A load fetches the rest 16 at a time, and lists the
  chunk prefix once to prove the chunks it took from the cache are still
  in the bucket, so a manifest with a missing chunk is still refused,
  never served short. A UI save on a workspace the gateway holds reads the
  pointer twice instead of loading the whole manifest twice.
  Measured at 25 ms per request on the in-memory store, taking a peer's
  one-file change at 200k files went from 2.7 s and 50 GETs to 1.5 s and
  5 requests, and a publish's manifest load from 1.4 s to 0.25 s; at memory
  speed both shapes take the same time. `FLINT_SYNC_CHUNK_CACHE=off` and
  `FLINT_SYNC_CHUNK_FETCH_PARALLELISM` are the syncer's knobs, and
  `Workspace::without_chunk_cache` the gateway's.

- **lean: garbage collection runs every few minutes, not on every
  publish** (lever C). The retire ledger, the reap and the orphan,
  generation and chunk sweeps were three LISTs and four GETs inside every
  commit section, under the lease. They now run as one pass, still under
  the lease, once `FLINT_SYNC_COLLECT_EVERY_SECS` has passed since the
  writer's last pass: half the retire age by default, 300 s. A replaced
  version is collected within about 1.5 times the retire age instead of
  once it. The pass reads the retire logs it has not seen in parallel.
  0 collects at every commit, as before. With A, a one-file publish at
  200k files went from 3.6 s and 66 requests to 2.2 s and 13 at 25 ms per
  request (20k files: 867 ms to 570 ms; 1M files: 16.2 s and 238 requests
  to 10.3 s and 13).

- **lean: the baseline is parsed once per process, and a save writes only
  what it changed** (lever D). Every barrier parsed
  `.flint-sync/baseline.json` twice, the floor tick twice more, and every
  publish rewrote it whole: at 1M files about 1.3 s a parse and 0.85 s a
  write. The syncer now holds it in memory (the state directory's lock
  already made it the only writer). A save appends what it changed to
  `.flint-sync/baseline.log` beside the snapshot, as one checksummed line.
  A torn or corrupt line is a save that never happened. A journal that
  passes a quarter of its snapshot's size is folded into a new snapshot.
  `flint-sync status` reads both files. On the in-memory store, the idle
  tick at 200k files went from 962–987 ms to 445–450 ms and a one-file
  publish from 1844–1855 ms to 1223–1235 ms; at 1M files, from 5.1 s to
  2.4 s and from 9.7 s to 6.9 s. The cost is memory: the baseline stays
  resident between barriers, roughly 200 MiB a writer at 1M files.

- **lean: a peer's change reaches an active agent's tree within seconds,
  not at the next minute** (lever B). A syncer read the bucket only inside
  a barrier, and a barrier ran at the floor tick (60 s) unless its agent
  published, so a peer's or the UI's change, and a gateway boundary
  request, waited up to a minute. While the workspace is active (anything
  published, taken or asked for in the last five minutes) the syncer now
  reads the manifest pointer, and a writer its inbox, every second
  (`FLINT_SYNC_NEWS_POLL_SECS`, 0 = off). News moves `.flint/remote.seq` at
  once and runs the floor's barrier early, at most once every five seconds
  (`FLINT_SYNC_NEWS_MIN_INTERVAL_SECS`), so an active agent's unpublished
  edits now also publish when news arrives. A gateway boundary request is
  honoured within about a second, under the sentinel's minimum interval
  and hourly budget as before. It costs two GETs a second per active
  writer and one per reader; an idle workspace
  (`FLINT_SYNC_NEWS_ACTIVE_SECS`, 300) polls nothing. Two writers on a
  loopback MinIO: a peer's one-file change reached the other tree 0.42 to
  0.45 s after its publish (12 runs), against 48.5 to 52.5 s with the poll
  off (8 runs, each started just after the floor tick; a change at a
  random moment waits 30 s on average).

- **lean: a commit reads and rewrites only the chunks it changes** (lever
  G). Under the lease, a publish used to load every chunk of the manifest,
  clone it twice, diff it whole against the merge base, and split and hash
  it whole again: about 4.1 s of a one-file publish at a million files. A
  commit now reads the pointer, the tombstones object and one LIST proving
  every chunk the pointer names exists, parses only the chunks its paths
  fall in, and merges path by path. It re-chunks from the first changed
  key until its boundaries line up with the old ones again, so the chunk
  list it writes is the whole re-split's, byte for byte. Whether a replaced
  handle is still cited elsewhere is answered from the path its key names
  and, per chunk, the entries whose key names another path (a rename's
  destination), kept by chunk address. The collection pass still reads the
  whole document, every 300 s. `FLINT_SYNC_CHUNK_VIEW=off` loads and merges
  the whole document, as before. On a store answering in 25 ms, a one-file
  publish at a million files went from 7.0 to 3.1 s (the commit's own steps
  from 4.1 to 0.3 s), and at 200,000 files from 1.5 to 0.87 s, with the
  same requests. Taking a peer's change is unchanged.

- **lean gateway: a UI save, rename or delete rewrites only the chunks it
  changes, and holds what it installed.** Each UI commit used to clone the
  whole manifest, edit it, and re-split, re-hash and diff all of it, and
  the next verb then re-assembled the whole document because the
  gateway's own commit had moved the pointer: about 3.7 s per verb at a
  million files. An edit now writes only the paths it changes. The commit
  re-chunks from the first changed chunk until the boundaries line up again,
  and publishes only the new chunks. The document it installed is held for
  the next verb, made in place from the one it edited. The bucket gets
  exactly the document, chunks and retire set it got before.
  `Workspace::without_chunk_view()` keeps the old shape, and
  `Workspace::view()` is now public: the document the gateway holds.
  On a store answering in 25 ms, at a million files: a UI save went from
  2.9 to 0.17 s, a rename or delete from 2.8 to 0.14 s (3.7 s each before
  either change on this list), and what is left is the requests.
- **lean gateway: the binary uses mimalloc** (`fastalloc`, on by default),
  as flint-sync and the NFS server do. The static musl binary's own malloc
  is one process-wide lock. A UI save at a million files took 2.9 s on
  mimalloc against 3.7 s on musl's allocator, before the change above. An
  embedder of the library keeps its own allocator.
- **lean: G's numbers above were measured on glibc.** The test binary
  never had flint-sync's allocator. As flint-sync ships (static musl with
  mimalloc), a one-file publish at a million files went from 7.3 to 2.7 s,
  and at 200,000 from 1.7 to 0.86 s; the commit's own steps from 4.8 to
  0.2 s.
- **lean: the first barrier after a checkout no longer re-reads the
  tree.** The racy-clean rule (L-138) hashes a file whose stat was taken
  within two seconds of its mtime, and a checkout stats each file the
  moment it writes it, so the first scan hashed every file it had just
  written (21.6 s at 200,000 files, 107 s at a million). No agent can
  write the tree before the checkout's marker exists, so the checkout now
  measures each flag then, just before the marker. When the files it
  wrote in its last two seconds are many (`FLINT_SYNC_RACY_WAIT_MIN`,
  10,000), it first waits until they are two seconds old, at most 2 s,
  and the first scan hashes none. The first scan went from 21.6 s to
  0.5 s at 200,000 files and from 108 s to 2.4 s at a million; the
  checkout took 0.9 and 0.3 s longer. The racy model (`LeanScanRacy.tla`) gained
  that gate and was re-proved; an agent writing before the marker is the
  mutation that breaks it. `FLINT_SYNC_RACY_AT_GATE=off` keeps the shape
  before.

- **lean: the scan walks the tree with several threads, and without the
  libc** (lever E). The walk read one directory at a time and stat'ed
  every entry by its full path. Workers now take directories from one
  queue, read each with `getdents64` and stat each name relative to the
  directory's descriptor, making both calls themselves: std made the stat
  relative on glibc only, and on musl, which `flint-sync` ships with, it
  stat'ed by the full path and read directories 2 KiB at a time. The
  workers find exactly what the one-thread walk found, and an error still
  fails the whole walk (what the syncer may not read is now held instead;
  see Fixed). `FLINT_SYNC_SCAN_THREADS` sets the number of workers
  (default: the CPUs the process may use, at most 8; 1 walks on the
  syncer's own thread). In the barrier's `steps`, `scan` is now `walk` and
  `classify`. Built as shipped (static musl, mimalloc), on the in-memory
  store with 8 cores, against main before it: at 200k files the idle tick
  went from about 445 ms to about 185 ms and a one-file publish from about
  480 ms to about 205 ms; at 1M files from 2.3 s to 0.96 s and from 2.3 s
  to 0.98 s. With one CPU, at 1M both go from 2.3 s to 1.7 s. Peak memory
  is about 40 MiB higher at 200k files and not measurably higher at 1M.
  inotify was considered and not used: it cannot see every completed
  write, so a publish would still have to walk. `flint-lean` now depends
  on `rustix` (already built for its tests).

### Fixed

- **lean: re-verifying the files a checkout finds already in the tree no
  longer allocates 1 MiB per file.** A checkout resumed after it was
  interrupted, and a scope widen that finds its files already present,
  check each file's CRC-64 against the manifest before adopting it. Each
  check allocated and zeroed a fresh 1 MiB read buffer, even for an
  8 KiB file. The buffer is now the file's size, at most 1 MiB. The
  result of the check is unchanged. Measured on the shipped build (musl
  + mimalloc), warm page cache: re-verifying 200k files of 8 KiB took
  1.24 s instead of 4.26 s (6.2 µs a file instead of 21.3, nearly all of
  it user CPU); 300 MiB files are unchanged. About 0.15 s saved on a
  10,000-file workspace's resume.
- **lean gateway docs: a boundary request is not a one-second door.**
  `lean/gateway/README.md` said a syncer honours `request_boundary` "at
  its next poll (about a second)". A syncer reads the request at the
  start of its next barrier, which is its next cadence tick (`floorSecs`,
  60 s by default) unless its agent publishes first. The one-second poll
  reads only the agent's local `.flint/` files. The README now says so.
- **passthrough docs: chmod, chown and touch were undocumented.** They
  are refused. mount-s3 1.24.0 shows every file with the mount's owner
  and its `--file-mode`/`--dir-mode` (0644 and 0755 by default). It
  ignores the mode and owner in every `setattr`, create and mkdir, and
  refuses `chmod`, `chown`, `chgrp` and `touch` on an existing file
  with EPERM; on a file still being written they succeed and change
  nothing. The bucket stores neither owner nor mode. So `chmod +x`
  cannot make a script executable; only `--file-mode` in the CR's
  `mountOptions` can, and then for every file. The FlintPassthroughMount
  CRD (top, `uid`, `mountOptions`), both charts' NOTES and
  `s3csi/SECURITY.md` now say so. Read from mount-s3 1.24.0's source and
  semantics doc; not yet drilled on a flint mount.

- **lean: a `chmod` on its own is published.** The manifest cites each
  file's mode and checkout restores it, but the barrier's scan compared
  only size and mtime, and a `chmod` moves neither. A `chmod +x` with no
  edit stayed in the tree that made it until the file next changed. The
  baseline now records the mode each file's version is cited with, and
  the scan compares the tree's against it, so the new mode is published
  by the next barrier. A consume used to skip any entry whose etag it
  already held, and a mode change publishes the same bytes under the
  same etag; it now skips only when the cited mode matches too, so the
  new mode reaches every live tree as well as every checkout. A change
  of mode alone uploads the file again under a new handle, and each
  live tree fetches it again, as for an edit. A file the syncer cannot
  read after the change (`chmod 000`) is held, as an edited unreadable
  file is (next entry). Ownership is not published: no syncer could
  restore it without privilege.

- **lean: one unreadable directory stopped every publish in its
  workspace.** The barrier's walk failed on anything the syncer may not
  read, and so did an upload it could not open. So a `0700` directory
  made by a process running as a uid other than the workspace's, or a
  file set to `chmod 000`, kept the whole tree from publishing until it
  was readable again. Skipping such a path would be worse: a path missing
  from two scans is published as deleted. It is now held: nothing at or
  under it is published or deleted, its citation and object stay, and
  the rest of the tree publishes. A path removed while it was held is,
  once readable, a first absence, so its delete still waits for a second
  scan. While anything is held, a `publish` ack is `partial` and
  `report.dropped` names it, the gauges' `withheld_reason` is
  `unreadable` (`flint_lean_withheld_reason` 2), the preStop drain does
  not attest the tree, `sync` leaves it with a `sync-unreadable` record,
  a narrow keeps it, and each barrier logs the held paths. Every other
  error still fails the barrier, and so does an unreadable workspace
  root. Each file a barrier is about to upload is first asked about with
  one `access(2)` call, so a tick whose only change is a held file stays
  idle.

- **lean: one file name that is not UTF-8, or that holds a `\`, stopped
  every publish in its workspace.** The barrier's walk made each path's
  key from a lossy copy of its names, with each `\` turned into `/`. So
  the key of a Latin-1 `caf\xe9.txt` was `caf\u{FFFD}.txt` and the key of
  `a\b` was `a/b`, files that are not there. The upload opened the key,
  failed with ENOENT, and the barrier failed with it, at every tick, until
  the file was renamed or removed. The gateway takes a `\` in a path, so
  one UI save of `x\y` stopped every tree that then held the file. A key
  is now the path's names byte for byte, so `a\b` is published, consumed
  and checked out as `a\b`. A name that is not UTF-8 cannot be a key: it
  is held, as an unreadable path is (previous entry), and logged with
  U+FFFD in place of each invalid byte, until it is renamed. No two files
  share a key any more, so the walk's rule for choosing between two names
  for one path is gone.

- **s3csi: a lean workspace that filled its quota stopped publishing,
  and could not drain.** With `workers.quota` on, the tree is an ext4
  image of `sizeLimitGib`, and the syncer keeps its own bookkeeping (the
  intent journal, the baseline) in `.flint-sync/` inside it. The syncer
  runs as the workspace's uid, so a tenant that filled the image left it
  no room: every barrier failed at its first journal write, so nothing
  the tenant wrote last was published, and at the pod's delete the drain
  failed the same way. The worker stood Terminating for its whole grace
  and the image stayed mounted on the node; the tree was kept, not lost.
  The image is now 1/16 larger than the ceiling, and that 1/16 is
  reserved (`mkfs -m 6.25`, mounted `resgid=65530`) for a group only the
  lean worker pod carries. The tenant still stops at the ceiling it
  declared, and the syncer's bookkeeping still writes. The syncer keeps
  the files it writes into the tree (checkout, consume, `sync`) out of
  the reserve (`FLINT_SYNC_TREE_RESERVE=on`, set by the plugin), so a
  peer's file cannot spend it. Inodes are not reserved: a tenant that
  uses every inode (one per 16 KiB of ceiling) still stops its syncer.
  An image made by an earlier release keeps its old layout, with no
  reserve, until its volume is unpublished.

- **lean: a live tree applies the mode the document cites.** The barrier's
  consume and `sync` set a file's mode from its object's stamp, and a
  UI edit through the gateway stamps none, so a UI edit of an executable
  came out `0644` in every live tree while a fresh checkout kept it
  executable. Both now apply the document's mode, as checkout does. A
  resumed checkout no longer adopts a file on disk whose bytes are the
  cited ones but whose mode is not.

## [1.60.3] - 2026-10-23

A patch release for a cross-tenant data leak and three defects. On a disk
that cannot unmap -- EC2 instance storage, attached through SPDK's
`uring` bdev -- a new volume could read a deleted volume's data where it
had never written; spdk-tgt 1.7.3 zeroes a cluster before a volume maps
it unwritten, and thick volumes are zeroed as they are created. Raw
block PVCs (`volumeMode: Block`) now work. A thick multi-replica volume
no longer loses a replica to the orphan sweep while it is being
created, and its replicas are created at once. A CreateVolume that
outlives the provisioner's deadline now finishes instead of retrying
forever.

Validated on EC2 2026-10-22/23 (bench8, bench9; 3 x i4i spot): the leak
reproduced with zeroing switched off and never with it on. Whole-volume
replica scrubs on the release candidate: 0 of 12,288 chunks differing
(thick), 0 of 12,288 chunks differing (thin). Restart gate PASS on the
release's driver and spdk-tgt (10 drills and the kernel deadline checks).
spdk-csi-driver lib 2,683 pass / 0 fail.

### Security

- **A new volume could read a deleted volume's data** where it had never
  written. On EC2 the node agent attaches each disk as an SPDK `uring` bdev,
  which cannot unmap; SPDK then completes the "clear" of a deleted volume's
  clusters (`clear_method: unmap`) as a no-op, and a new thin volume maps
  such a cluster on its first write without zeroing the rest of it. The
  same held for a retired epoch snapshot's clusters, for a thick volume
  (never zeroed at all), and for a disk holding data from before Flint.
  Reproduced on the build box in all four cases (2026-10-22); it also made
  replicas disagree on never-written blocks, which the bench4 scrub read as
  divergence. Fixed in spdk-tgt 1.7.3: a
  cluster is zeroed before it is mapped unwritten, thin on its first write,
  thick when the volume is created or grown (series patch 0010,
  `SPDK_BS_ZERO_NEW_CLUSTERS=0` restores the old behaviour for A/B). The
  `uring` bdev now zeroes through the kernel (the drive's Write Zeroes
  command, no data transferred) where the disk supports it (0011); i4i's
  instance store does not (bench8: `write_zeroes_max_bytes` 0, DLFEAT 0),
  so there the zeroing is data writes. A write that covers the whole new
  cluster needs no zeroes: its data goes into the cluster before the
  cluster is mapped, and it is the cluster's only write (0012), so
  sequential writes of 128 KiB and up, bulk loads and replica rebuilds pay
  nothing (bench9, 1 MiB first writes of a 48 GiB file, thin, 3 replicas:
  695 MiB/s, as with no zeroing at all, 696; zeroing without 0012, 519).
  What remains is a new volume's first small random writes: on bench9
  (4 KiB QD32) they ran at 20%, 31%, 72% and 97% of normal in the first
  four 15 s windows of a 48 GiB file (bench8: 20-25% for about a minute),
  then at normal speed; nothing after a cluster's first write.

### Changed

- **Thick volumes (`thinProvision: "false"`) are zeroed as they are
  created**, so creating one takes about as long as writing it. The node's
  SPDK deadline and the controller's request to it now scale with the size
  at a floor rate (chart `driver.thickZeroFloorMiBps`, 256 MiB/s;
  `FLINT_THICK_ZERO_MIBPS`); growing a thick volume scales the same way.
- **csi-provisioner `--timeout` 60s and `--retry-interval-max` 30s** (chart
  `csiSidecars.externalProvisioner.timeout` / `.retryIntervalMax`; they were
  the sidecar's defaults, 10s and 5m).
- **A multi-replica volume's replicas are created at the same time**, not
  one after another: a thick 3-replica volume binds in about the time of
  one replica's zeroing instead of three.
- **The csi-node ClusterRole reads PVCs** (`get`, `list`), for the orphan
  sweep below. The sweep reads them only when some volume on the node has
  no PV.

### Fixed

- **Raw block PVCs (`volumeMode: Block`) could not be used.**
  NodePublishVolume looked for `/dev/ublkb<id>` whatever the configured
  backend, so on the default `nvmeof` backend every Block PVC failed with
  `ublk device ... not found` (bench4, 2026-10-21); it also made kubelet's
  target a directory, which a device cannot be bound onto, so the `ublk`
  backend failed too. NodeStage now binds the device it connected, NVMe-oF
  namespace or ublk disk, onto a file in the staging directory, and
  NodePublish binds that file onto the target file, re-driving NodeStage
  when the staged device is gone (a node reboot). NodeUnpublish and
  NodeUnstage unbind and remove both. A raw block volume is never
  `wipefs`ed at stage: it never carries the filesystem-initialized marker,
  so every restage looked brand new. NodeGetVolumeStats reports a block
  volume's size. On EC2 (bench9): the driver before the fix failed with
  `ublk device /dev/ublkb857320 not found`; with the fix a pod wrote 8 MiB
  to a 3-replica Block PVC and a pod on another node read the same bytes
  back.
- **The orphan sweep could delete a replica of a volume still being
  created.** A node deletes a Flint lvol whose PV does not exist after
  three sweeps 60 s apart; a volume has no PV until CreateVolume returns,
  and replicas were created one after another, so replica 0 waited PV-less
  while the others were made. With thick volumes zeroed as they are created
  (about 1 s per GiB on i4i), that wait passes the three sweeps from about
  96 GiB at 3 replicas, and the volume started with a replica missing. The
  sweep now spares a volume whose PVC is still unbound (its PV will be
  `pvc-<PVC uid>`), however long the create takes, and the replicas are
  created at once. On EC2 (bench9, i4i): a 128 GiB thick 3-replica
  volume on the driver before the fix bound after 376 s with replica 0
  already swept, and its pod never started (`Failed to create RAID`);
  with the fix it bound in 130 s, its replicas made within a second,
  none swept.

- **A CreateVolume that outlived the provisioner's deadline never
  finished.** The provisioner cancels the call at its `--timeout` and
  retries the same name; the retry did not look for the volume already
  being created, so on the same lvstore it failed `File exists` on every
  retry until the orphan sweep deleted the half-made volume and the cycle
  began again, and on another node it created a duplicate. CreateVolume
  now runs one detached create per volume name: a cancelled call leaves the
  create running, a retry waits on it, and a retry that finds the volume
  still being created by an earlier controller answers `ABORTED` (in
  progress) or adopts the finished lvol after checking its size.

### Internal

- **Flint's SPDK patches are a series**: `spdk-csi-driver/spdk-patches/`
  holds `BASE` (the upstream tag) and the numbered patches in `git
  format-patch` form, applied by `Dockerfile.spdk` with `git apply`, which
  fails on a patch that no longer applies exactly instead of applying it
  with fuzz. `scripts/spdk-patches.sh` builds a scratch clone of upstream
  SPDK with the series as commits (`tree`), runs the unit tests the series
  touches (`test`), writes the series back (`export`), and checks it applies
  (`check`); an SPDK upgrade is `tree DIR <tag>` and a rebase. The
  conversion is byte-identical (v26.05 + the series == v26.05 + the old
  loose patches). `release.sh` counts the whole directory as spdk-tgt's
  build input.

## [1.60.2] - 2026-10-22

A patch release for six defects and two defaults. spdk-tgt 1.7.2 closes
the last gap in 1.60.1's replica-divergence fix: a discard in a cluster's
allocation window could still overtake the earlier write there, so
replicas could still disagree. The node agent no longer takes ten seconds
to list the disks on a node that has a blank one. A StorageClass's
`mountOptions` now reach ReadWriteOnce filesystem volumes; they were
ignored. A restart of spdk-tgt under a mounted volume no longer turns
into I/O errors and a read-only filesystem when the target takes more
than 20 seconds to come back: the volume waits for it. Replicated volumes now
cut epoch snapshots every 30 minutes instead of every 5, which takes most
of the copy-on-write cost off their writes, and the catch-up bug that a
longer interval would have made common (F75) is fixed with it. Every chart is a patch bump;
appVersion 1.60.2. Guides and their PDFs re-pinned; the lite
render-parity fixture regenerated.

### Changed

- **Epoch snapshots every 30 minutes, not 5** (chart
  `replication.orchestrators.epochIntervalSecs` 300 -> 1800, new
  `epochRetain` 4, was 6 fixed; `FLINT_EPOCH_INTERVAL_SECS` /
  `FLINT_EPOCH_RETAIN`). After each epoch cut, the next write to every
  cluster of a replicated volume copies the cluster first (F74), so the
  cadence sets how often a volume pays that cost. On bench4 (3x
  i4i.2xlarge, 3 replicas, 2026-10-21), the same Flint with epochs off
  against epochs every 300 s: 4K random write 110,130 vs 66,149 IOPS
  (p99 1.4 vs 14.9 ms), queue-depth-1 write 163 vs 481 us p50, 70/30 mixed
  148,623 vs 128,082 IOPS. Longer intervals land between those. Retention
  is now 4 epochs, so a returning replica still heals incrementally after
  an outage of up to 2 hours (was 30 minutes); a longer outage takes a full
  build, as before. A standby can now trail by up to 30 minutes of writes:
  when its final copy at attach does not fit the 60 s budget, the volume
  attaches degraded and the background chase admits the standby later, as
  before.

- **A volume's kernel NVMe controller now waits out a restart of the
  spdk-tgt on its own node instead of failing I/O on a timer** (node
  agent). Since 2026-08-02 every consumer controller failed queued I/O
  20 s after losing its target (`fast_io_fail_tmo`), to stop a dead target
  from hanging a consumer, an unmount or a reboot in D-state. But a
  restart of the target under a mounted volume routinely takes longer:
  27 to 42 s for a killed target, 95 s when every csi-node pod is killed at
  once (bench5/bench6, 2026-10-22), more with kubelet's restart backoff or
  a larger disk. Linux arms that timer once, when the connection drops,
  and cannot extend it, so no fixed value fits. A controller whose target
  is on the same node (the raid host's own mount, an NFS server's backing
  disk) now has no fail-fast timer: its I/O waits for the target and
  resumes, with a 2 s reconnect delay, as soon as the export is back. It
  is failed early on evidence instead of time: when kubelet unstages the
  volume while its target is down, the consumer has left, and Flint fails
  the queued I/O so the unmount cannot hang. The kernel's `ctrl_loss_tmo`,
  300 s (`FLINT_NVME_SAME_NODE_CTRL_LOSS_TMO`), remains the backstop for
  when no Flint process is alive to recover: the controller is then
  removed and the consumer gets EIO. A controller whose target is on
  another node keeps a fixed bound, raised from 20 to 60 s
  (`FLINT_NVME_FAST_IO_FAIL`), because the local agent cannot see that
  target restart.

### Fixed

- **A restart of spdk-tgt could leave a mounted volume read-only** (node
  agent, found 2026-10-22). After the target restarts, the node agent
  re-attaches the data disk and reloads the lvstore before it can rebuild
  the volume's raid and re-export it, but it noticed the restart only on
  its 30-second disk-discovery tick. When the tick came late, the volume
  was back about 42 s after the kill, the consumer's kernel initiator had
  already failed its queued I/O at 20 s, and ext4 remounted read-only
  (chaos drill 1.9; 2.2a, the same kill two minutes earlier, passed
  because the tick happened to land a second after the restart). An RWX
  volume's NFS server lost its backing filesystem the same way (drill
  3.3a). A restarted target re-creates its RPC socket, so the agent now
  checks that file every second and starts disk recovery at once,
  polling until the new target answers; when the disk is back it wakes
  the export loss-detector instead of waiting for its 10 s tick; with the
  change above, a same-node controller waits for that recovery instead of
  failing at 20 s. On bench7 (3 x i4i.2xlarge, 2026-10-22) every
  restart drill passed: a target kill under the raid host's mount (I/O
  back in 20 s), the same kill twice more (36 s, and 48 s under kubelet's
  restart backoff), all three csi-node pods killed at once (writes stalled
  up to 125 s, then resumed without an error; on bench6, with a 60 s
  timer, postgres crash-looped), and a target kill under an RWX volume's
  NFS server, twice (21 s and 32 s, the server never restarted). A
  node-level test of the mechanism: a 30 s target outage failed no write
  and I/O resumed 4 s after the export returned; with a 40 s test
  backstop, writes failed at 43 s and the controller was removed; and
  deleting a stuck controller let a blocked unmount finish in 4 s. Present
  since 2026-08-02, when the kernel bound was introduced; the drills last
  ran before that.
- **Boot rehydrate re-exported an RWX volume's backing lvol under the
  wrong NQN every minute** (node agent). Stage serves the backing volume
  under the storage id (`…:volume:<pv>`, F47), but rehydrate derived the
  NQN from the backing handle (`…:volume:nfs-server-<pv>`), so it never
  saw the live export and tried to add the lvol to a second subsystem
  each pass ("already claimed"). Harmless to the data path, but it filled
  the log with errors and failed the chaos harness's log check (drill
  3.2). Rehydrate now uses the inner NQN.
- **A returning replica could keep a pre-failure snapshot under a live
  epoch name** (F75, controller). The catch-up reverts a stale replica to
  an older epoch but left its own epochs newer than that in place. The
  re-alignment then took SPDK's "already exists" for that name as done, so
  the replica's copy of the epoch was its pre-failure snapshot, and a
  second failure soon after could revert to it and bring back writes the
  first revert had discarded. The revert now deletes those epochs (newest
  first, before the record marks the head reverted, so a crash re-runs it).
  Found by code review on 2026-10-08; with 5-minute epochs it needed an outage
  shorter than the interval, and with 30-minute epochs most outages are.
  The test that pinned it is no longer ignored; with the fix removed it
  fails.
- **Replicas could still diverge after a discard** (spdk-tgt 1.7.2,
  2026-10-21). 1.60.1's `blob-alloc-window-order.patch` queued writes
  and write_zeroes that reached a cluster during its allocation's insert
  window behind the parked earlier write, but not UNMAPs. A discard of a
  block in a cluster being allocated (`fstrim`, `blkdiscard`, or ext4's
  online discard, now that `mountOptions` work) could still overtake the parked write on one replica: that replica
  then kept the older data, or the zeroes, while the others kept the
  newer, and the replicas disagreed on the block. The patch now queues
  unmaps in the window too, as the upstream version of the fix (Gerrit
  29556) already did, and the overlap log line names the operation
  (`alloc-window unmap overlaps a parked write ...`). A new blob unit
  test covers a whole-cluster unmap in the window: with
  `SPDK_BS_ORDER_ALLOC_WINDOW=0` (the old order) the earlier write lands
  after the unmap; with the fix, the unmap wins. Removing just the unmap
  hook fails exactly those assertions, in 5 suites; blob_ut 540/540.
  On EC2 (bench5: 3 x i4i.2xlarge, one 3-replica volume, epochs every
  30 s, 2026-10-22), three runs of 4-job random writes under file churn
  sent 2,317 to 11,645 unmaps to each replica (online discard, and an
  `fstrim` loop: 1,189 of 1,189 calls succeeded) with every replica
  identical over the 10 GiB file and no write overtaking a parked one; the
  lvstores reloaded clean after a graceful restart. No unmap happened to
  overlap a parked write in those runs, so that exact case rests on the
  unit test. `images.spdkTarget.tag` is now 1.7.2.
- **Listing disks on a node with a blank disk took ten seconds** (node
  agent, 2026-10-21). The node agent's `GET /api/disks` runs the startup
  auto-recovery, which waited for SPDK to find an lvstore on each data
  disk by polling `bdev_lvol_get_lvstores` for up to 10 s. A disk with
  no lvstore (new, or just wiped) never gets one, so every such call
  waited out the whole 10 s (about 10.6 s measured on EC2, against about
  80 ms once the disk was initialized). It now calls SPDK's
  `bdev_wait_for_examine`, which returns as soon as the lvol module has
  finished examining the disks, and then looks once; a target without
  that RPC falls back to the old poll. Found when the benchmark install
  script's 2 s readiness timeout tripped on it. On bench5 the first call
  on each of three blank disks answered in 0.33 to 0.39 s. New tests in
  `minimal_disk_service.rs`; a mutant that skips the examine wait fails
  the clean-disk test after 10.03 s.
- **A StorageClass's `mountOptions` were ignored for ReadWriteOnce
  filesystem volumes** (node agent, found 2026-10-22). NodeStage mounted
  the device with no options at all, so `discard`, `noatime` and the like
  never reached the filesystem; the NFS paths have honoured them since
  2026-08-02, this one never did. On bench4, a volume whose StorageClass
  set `discard` received no unmaps on any replica during 2,442 file
  deletes. The stage mount (and the ephemeral publish, which mounts
  without a stage) now passes the operator's options, split and
  de-duplicated as on the NFS paths; a read-only ephemeral publish still
  forces `ro`. A volume without `mountOptions` mounts exactly as before
  (no `-o`). Options take effect the next time the volume is staged on a
  node: one already staged keeps the options it was mounted with until its
  pod moves to another node or the node restarts. On bench5 a volume of the
  same `discard` StorageClass is mounted with `discard`, and each
  replica received 2,317 and 2,709 unmaps in two runs. Three new unit tests
  in `mount_opts.rs`.


## [1.60.1] - 2026-10-21

A patch release for three defects in the spdk-tgt image. The first is
a metadata corruption that makes a node's whole lvstore fail to load at
the next restart; the second let the replicas of a volume end up
holding different data for the same block. spdk-tgt 1.7.1 fixes both
(races in stock SPDK v26.05's blobstore, reported upstream) and, third,
finally carries F74 change 2: 1.59.0 and 1.60.0 pinned spdk-tgt 1.7.0,
built before it. Every chart is a
patch bump; appVersion 1.60.1. Guides and their PDFs re-pinned; the
lite render-parity fixture regenerated.

### Fixed

- **An epoch snapshot could overwrite the lvstore's super blob, and the
  lvstore then failed to load** (2026-10-21). A race in stock SPDK
  v26.05 (`lib/blob/blobstore.c`, still in upstream master): a
  copy-on-write cluster allocation claims a new extent page only if the
  blob's extent-table slot is empty when it starts; when a snapshot's
  map swap (`bs_snapshot_swap_cluster_maps`) empties the slot while the
  allocation is in flight -- `blob_freeze_io` does not wait for
  allocations already running -- the insert on the metadata thread
  wrote the extent page to page number 0, the lvstore super blob,
  guarded only by an assert that release builds compile out. Nothing
  shows while running; at the next spdk-tgt restart the lvstore fails
  to load (`blob_parse: Blobid (0x100000000) doesn't match what's in
  metadata (0x100000001)`) and every replica on the node is gone. Seen
  on EC2 (3 x i4i.2xlarge, 1.60.0 as released, one r3 volume under
  random writes, four 300 s epoch cuts): two of three nodes' lvstores
  failed to load after a graceful restart; their md page 0 held an
  extent page of the replica lvol with exactly one entry. The race
  predates 1.59.0 -- every release since epoch snapshots (1.5.0) is
  exposed -- but 1.59.0's 128 KiB clusters made it common: most writes
  after a cut are copy-on-write allocations, so many are in flight when
  the next cut lands. New `blob-extent-page-md0.patch`: the metadata
  thread claims a fresh extent page (searching from 1) when the slot and
  the allocation's page are both 0, the extent-page writer refuses page
  0 with an error, and a failed extent-page write no longer leaves a
  cluster mapped in memory but unpersisted. Three new blob unit tests
  reproduce the race deterministically (they fail on the unpatched tree
  with the exact error above); blob_ut 540/540, lvol_ut 37/37,
  vbdev_lvol_ut 23/23. Reported upstream on spdk/spdk#3113 (closed in 2024 as
  unreproducible), with a stock-master reproducer and a fix for review
  (https://review.spdk.io/c/spdk/spdk/+/29555).
- **Replicas could end up with different data for the same block**
  (2026-10-21). Another race in stock SPDK's blobstore, also in upstream
  master: a cluster allocation maps the new cluster in memory before it
  persists the extent page, and re-runs the write that triggered it only
  after that persist. A second write to the same cluster arriving in
  between went straight to disk -- ahead of the earlier write, which
  then landed on top of it. Because each replica runs its own
  allocations, a replica that hit this window kept the older of two
  overlapping writes while the others kept the newer, and the volume's
  replicas disagreed on that block from then on (which one a read
  returned depended on the leg it was served from). The same window also
  acknowledged the second write before the cluster mapping was on disk,
  so a crash at that moment lost a completed write (spdk/spdk#2144).
  Seen on EC2 (3 x i4i.2xlarge, r3, 30 s epoch cuts, 4 fio jobs of 4K
  random writes on a fresh volume): one 4 KiB block differed between
  replicas in about one run in three; in every case the divergent
  replica's spdk-tgt had logged the overtaking write at exactly that
  block, and that replica held the earlier write. Every release with
  epoch snapshots is exposed; F74 change 2's concurrent allocations make
  it more frequent. New `blob-alloc-window-order.patch`: a write to a
  cluster whose allocation is still in flight on the channel waits
  behind it, so writes apply in arrival order and none completes before
  the mapping is persisted. A write that overlaps a parked one is logged
  (`alloc-window write overlaps a parked write ... queued behind it`).
  `SPDK_BS_ORDER_ALLOC_WINDOW=0` on the spdk-tgt container restores the
  old order, for diagnosis only. A blob unit test reproduces the race
  deterministically on both write paths; on EC2, 0 differing blocks in
  8 runs with the fix (the overtakes were logged as queued)
  against differences in 2 of 5 runs without it. Reported upstream on
  spdk/spdk#2144 (closed in 2024 as stale), with a fix for review
  (https://review.spdk.io/c/spdk/spdk/+/29556).
- **The spdk-tgt image now actually carries F74 change 2**
  (2026-10-21). `blob-parallel-cluster-alloc.patch` (a blobstore channel
  runs up to 32 copy-on-write cluster allocations at once instead of
  one) landed on 2026-10-08 and `Dockerfile.spdk` applies it, but the
  chart's `images.spdkTarget.tag` stayed at 1.7.0, published on
  2026-09-28, and `scripts/release.sh` never rebuilds a tag that is
  already published. So 1.59.0 and 1.60.0 shipped change 1 (128 KiB
  clusters) alone, and every replicated volume (r >= 2) on them still
  had the collapsed copy-on-write write path. The 1.59.0 entry's
  statement that "the spdk-tgt image gains
  `blob-parallel-cluster-alloc.patch`" was wrong for the released
  images; it described the test images. Measured on EC2 (3 x
  i4i.2xlarge, r3, 300 s epochs, 4K random writes at QD32 x 4 jobs):
  1.60.0 as released did 3,464 IOPS (p50 49 ms) in a rep whose epoch
  cut fell 50 s before the end (2026-10-21); with change 2 (test image
  `1.7.0-f74c2`, bench3, 2026-10-08), a rep with the same cut timing
  did 35,675 IOPS, and change 2's best rep 68,997. `images.spdkTarget.tag`
  is now 1.7.1.
- **`release.sh check` refuses a stale spdk-tgt pin** (2026-10-21). It
  fails when `Dockerfile.spdk` or a patch it applies changed after the
  commit that set the chart's pinned spdk-tgt tag, so an SPDK image
  change can no longer ship as a claim without its image.

## [1.60.0] - 2026-10-20

A minor release: forge's plain export, and every known advisory cleared.
The images move to current Chainguard bases (glibc's four medium CVEs:
16 Trivy findings per Wolfi image, now 0), and the Rust dependencies to
versions with no RustSec vulnerability (tonic 0.14, warp 0.4, reqwest
0.12, the AWS SDK's current HTTPS client). Three fixes found while
testing: lean published a same-size rewrite late or lost it to a peer
(L-138), forge's git image lacked the credential helper its guide
configures, and a forge batch now takes a pack it names off retention.
No deployment exists, so nothing here is an upgrade step. Charts:
flint-csi-driver 1.60.0, flint-forge 0.8.0 (its CRD gained
`export.format`, `keep`, `graceSecs`), and patch bumps for the rest:
flint-lean 0.14.5, flint-lite 0.7.2, flint-lite-operator 0.6.2,
flint-nfs-client 0.2.2, flint-passthrough 0.5.5, flint-s3-csi 0.5.3.

### Security

- **Every image moves to current Chainguard bases**: `wolfi-base` to
  `sha256:c2a4815b…` and `static` to `sha256:fe55470f…`, from the pins of
  2026-09-16. The old `wolfi-base` carried glibc 2.44-r6 with four
  medium CVEs (CVE-2026-8674, CVE-2026-86805, CVE-2026-89092,
  CVE-2026-95818), reported against `glibc`, `glibc-locale-posix`,
  `ld-linux` and `libcrypt1`; the new base carries 2.44-r8, which fixes
  them. Trivy 0.75.0 on the seven Wolfi-based 1.59.1 images: 16 medium
  each; the same binaries rebuilt on the new base: 0. The two `static`
  images had none before and none after. Trivy sees OS packages only:
  our Rust binaries are not built with `cargo auditable`, so their
  dependencies were checked separately with `cargo audit` (next entry).
- **No known advisories left in the Rust dependencies.** `cargo audit`
  reports 0 vulnerabilities in every shipped lockfile, down from 22 in
  the driver and 10–11 in each of the others (rustls 0.21, 0.22 and
  0.23.x, rustls-webpki, h2 0.3, tracing-subscriber, crossbeam-epoch).
  - **The AWS SDK uses its current HTTPS client** (`default-https-client`:
    hyper 1, rustls 0.23 on aws-lc-rs) for every S3 and STS call, in
    place of the legacy hyper 0.14 / rustls 0.21 client.
  - **gRPC moves to tonic 0.14 and prost 0.14** (hyper 1, h2 0.4) for the
    CSI and pNFS control servers and clients. The wire protocol is
    unchanged.
  - **warp 0.4** serves every HTTP endpoint: health, dashboard, hub and
    lean gateways, metrics, and the MDS status and file API.
  - **reqwest 0.12.** HTTP/2 stays off, and roots are still the bundled
    webpki set.
  - **The S3 broker's HTTPS listener** is now tokio-rustls 0.26 (rustls
    0.23 on aws-lc-rs; it was rustls 0.22 on ring), with the same ALPN
    (`h2`, `http/1.1`) and the same cert and key paths. A client must
    now finish the TLS handshake within 10 seconds.

  - **aws-sdk-s3 1.152**, which moves its S3 Express session cache to
    `lru` 0.18 and clears RUSTSEC-2026-0253 (`lru` 0.16.4, unsound).

  Still flagged, with no fix published: `unsafe-libyaml` (unmaintained,
  through `serde_yaml`).

### Added

- **forge: a plain export for consumers that read S3 keys.**
  `FlintRepo.spec.export.format: plain` publishes the exported ref as
  `commits/<sha>/<path>`, a `manifests/<sha>.json` per commit, and a
  `CURRENT` pointer written last by compare-and-swap. Spark, Airflow,
  NiFi or a Snowflake stage can resolve `CURRENT` and read the tree with
  no flint code. A superseded commit stays readable for `graceSecs`
  (default 3600), and the newest `keep` (default 5) are never collected.
  `format: lean` stays the default.

### Fixed

- **forge: a pack a batch names leaves retention when it is listed.** A
  client retry can reproduce a pack whose name retention already holds,
  and the batch's needed listing then names that retained pack. Its safety
  rested on two guards: `unlink_retained` never runs mid-batch, and it
  never deletes a pack the snapshot names. Without those guards the TLA+
  model lost a landed push one lease renewal beyond the gate's bound. The
  batch now takes the pack off retention as soon as it lists it, so that
  safety no longer depends on when unlinks are scheduled.
- **lean: a same-size rewrite inside one mtime tick is published, and a
  peer's version no longer replaces it.** The kernel stamps mtime from a
  coarse clock, so two same-size writes a few milliseconds apart can
  leave identical stat. The second one was invisible to the scan until
  the file changed again, and a consume treated the file as clean and
  could install a peer's bytes over it. lean now applies git's
  racy-clean rule: a baseline entry recorded within 2 s of its file's
  mtime is trusted only after its CRC matches. After a checkout, the
  first barrier hashes the checked-out files once and then stops.
  (L-138; found as a test that failed 9 of 20 runs.)
- **forge: the `flint-forge-git` image now ships `flint-forge-credential`.**
  The forge agent guide tells an agent to configure that helper, which
  turns the pod's projected token into git's basic password. The image
  agents run carried `git propose` but not the helper, so an agent
  following the guide on it had nothing to point git at. The export
  cluster drill found it.
- **forge docs: the lean-shaped export is not a plain tree.** The forge
  guide and design called it "legible". Since 1.57.0 lean stores
  `files/<path>@<flush>`, so it is readable only through lean, lite or
  passthrough's `lean` mode. The guide also said a foreign write into
  the export prefix is overwritten by the next export, which composition
  drill C3 had already shown to be false.

## [1.59.1] - 2026-10-19

A patch release for one defect that shipped in 1.59.0 and earlier: the
lean operator's stale-upload sweep matched a workspace's `keyPrefix`
without its trailing slash, so it also aborted multipart uploads older
than an hour under sibling prefixes (`proj/agents` reached
`proj/agents-out/`). It never deleted stored objects. Two limits remain:
an abort rule an older operator wrote keeps its wider filter until you
delete it by hand, and the lite server still accepts a slash-less tier
`key_prefix` from a hand-written config (the FlintShare CRD and, now, the
flint-lite chart refuse it). Every chart is a patch bump; appVersion
1.59.1.

### Fixed

- **lean: the operator's stale-upload sweep no longer reaches a sibling
  prefix** (2026-10-19). The operator kept a workspace's `keyPrefix`
  without its trailing slash and handed that to the store, which matches
  keys by plain string prefix. A workspace at `proj/agents` therefore
  aborted every multipart upload older than an hour under
  `proj/agents-out/` too, such as a long Spark job's pending commit
  sharing the project prefix. The bucket's 3-day abort rule the
  operator installs had the same filter, and the bootstrap's probe
  upload landed at `proj/agentsflint-bootstrap-probe`, outside the
  workspace. The sweep, the rule and the probe now take the prefix with
  its separator (`store_prefix`). An abort rule an older operator
  already wrote keeps its wider filter, since a rule covering the
  prefix is left in place; delete it by hand if a sibling prefix needs
  multipart uploads older than three days.
- **flint-lite chart: `tier.keyPrefix` must end with `/`** (2026-10-19).
  A hub's takeover sweep aborts every in-flight upload under its prefix,
  so `vol1` without the slash would abort `vol10/`'s publishes. The
  FlintShare CRD already refused this; the chart now fails the render
  the same way.

### Changed

- **crates.io: flint-lean 0.10.0 and flint-lean-gateway 0.8.0**
  (2026-10-19), carrying lean's 1.59.0 fixes (L-132 to L-137, MN2, the
  8-part upload window). A minor bump, not a patch: `state::Carrier`
  gained a public field (`published`, the checksum each carried upload
  published), which breaks a struct literal. The gateway re-exports
  flint-lean types, so it moves with it; its own source is unchanged.
  flint-store stays 0.2.0.

## [1.59.0] - 2026-10-19

Lean's correctness fixes since 1.58.0, and Kerberos for flint lite and
pNFS. Lean: the publish ack no longer says `ok` for bytes a later barrier
lost track of (L-133 to L-137), a live holder is no longer deposed during
a long commit section (L-132), a UI edit whose CAS landed behind a lost
response is answered committed (MN2), and a large object uploads 8 parts
at a time. Charts: flint-lite 0.7.0, flint-lite-operator 0.6.0 and
flint-nfs-client 0.2.0 are minor bumps (new Kerberos values); flint-lean
0.14.3, flint-s3-csi 0.5.1, flint-passthrough 0.5.3 and flint-forge 0.7.4
are patch bumps; flint-csi-driver 1.59.0. Guides and their PDFs re-pinned;
the lite render-parity fixture regenerated.

### Security

- **pNFS: a detach revokes a node's layouts at the data servers**
  (2026-10-17; `docs/plans/pnfs-kerberos-plan.md`, Phase 4b). A signed
  data server handle now names the volume its file is in (version 6, the
  volume under the MAC), and with `attachedNodesOnly` each data server
  keeps the per-volume attachment map the MDS keeps: it serves a handle
  only while its volume is attached to the caller's node. Before, a node
  detached from a volume was refused at the MDS but could keep using
  handles it already held at the data servers.
- **pNFS data servers: sessions bound to the machine** (2026-10-17;
  `docs/plans/pnfs-kerberos-plan.md`, Phase 3b). A data server grants
  SP4_MACH_CRED to a `krb5i`/`krb5p` client, as the MDS does, where it
  answered SP4_NONE: such a session is used only on connections its machine
  bound (CREATE_SESSION, or the new BIND_CONN_TO_SESSION), and its
  session-management ops need the machine's key (WRONG_CRED, CLID_INUSE
  otherwise). So a session id seen on the wire no longer lets another node
  use the session, or the handles signed for that node. The data servers
  now follow `pnfs.kerberos.requireMachCred` (default true). Fixed on the
  way: a data server served a compound's I/O without a SEQUENCE, and after
  a refused one; every op but the session-less five now needs SEQUENCE
  first (OP_NOT_IN_SESSION), and a compound stops at its first error.
- **flint lite: Kerberos for a share** (2026-10-17; plan
  `docs/plans/flint-lite-kerberos-plan.md`, L1). FlintShare
  `spec.security.kerberos` gives the hub its own server principal from
  krb5-operator (`nfs/<share>.<namespace>.svc.<clusterDomain>`, plus the
  advertised name), owned by the share, and the RWX servers' settings: a
  `krb5i` floor, a principal allowlist, an idmap and anonymous identity,
  LDAP, SP4_MACH_CRED, and enforced permissions by default. It fails
  closed: a bad setting, a missing keytab or the NFS proxy (which does not
  end GSS) is a `Kerberos=False` condition and no hub, and a running
  `sec=sys` hub is scaled to zero. `status.kerberos.serverName` is the name
  to mount by. Operator chart `kerberos.enabled` grants
  `kerberosprincipals`; `kerberos.clusterDomain` names the domain.
  `flint-lite-chart` has the same under `security.kerberos` (L2).
- **flint lite: Kerberos client nodes** (2026-10-17; plan L3).
  `flint-nfs-client-chart` `kerberos.enabled` gives every node its machine
  keytab (krb5-operator `KerberosNodeKeytab`) and runs
  `flint-nfs-client-identity --krb5-hosts`, which keeps the host's
  `/etc/hosts` mapping each Kerberos hub's ClusterIP to its server name
  (`status.kerberos.clusterIP`, new), so PVs mount a hub by name.
  `tls.enabled` (default true) now switches the mTLS agent, for clusters
  that only mount Kerberos hubs.

- **pNFS: per-pod identities on the control path** (2026-10-16; plan
  Phase 5b). TLS (Phase 5a) protected the shared control token on the
  wire, but every holder of it could still register a data server, create
  and delete volumes, or command a data server. Now each caller presents
  its own pod-bound ServiceAccount token, projected for the server it
  calls, and the MDS or data server reviews it (`TokenReview`, cached a
  minute) against a role table: only `flint-pnfs-ds` registers, and only
  as its own pod; only `flint-csi-controller` manages volumes; a node
  plugin opens block sessions only for its own node; only `flint-pnfs-mds`
  commands a data server. The shared token is not accepted then. Chart
  `pnfs.controlAuth.serviceAccounts` (default on with the in-chart
  server): ServiceAccounts for the MDS and the data servers, a ClusterRole
  with `tokenreviews: create`, projected tokens for every caller.
- **pNFS: a refused data server handle names its node** (2026-10-17). A
  data server's `DS PUTFH refused` line now says which attached node the
  handle was signed for, and its file and stripe; the MDS logs the node it
  signs each layout's handles for. A handle of one node on another node's
  session is a stolen handle, or a client kernel without 6b9785dc8b13
  (shared pNFS DS connections across network namespaces, as on kind).
- **pNFS: TLS on the control path** (2026-10-16; plan Phase 5a). The
  MDS's gRPC (data server registration, heartbeats, the CSI controller's
  volume calls) and each data server's DsControl (truncates, the MDS's
  relay of a client's I/O) were plaintext: the shared control token
  crossed the network in the clear, and anyone who read it could register
  a data server and attract stripe writes. They now speak TLS 1.3 by
  default (`pnfs.controlTls`): one chart-generated CA and certificate
  (Secret `flint-pnfs-control-tls`, kept across upgrades), checked by every
  client. A bad `FLINT_PNFS_CONTROL_TLS_DIR` stops the process at startup.
- **pNFS: signed data server filehandles** (2026-10-16; plan Phase 4).
  The data server handles in a files layout were `file_id` and stripe in
  the clear, so whoever reached a data server and knew or guessed a file
  id read and wrote its stripes. The MDS now signs each handle
  (HMAC-SHA256, version 5), bound under Kerberos to the machine of the
  session that asked for the layout, and the data servers serve only
  handles that verify for the caller's session
  (`FLINT_PNFS_DS_FH_AUTH=enforce`); anything else gets NFS4ERR_BADHANDLE,
  and the client fetches a fresh layout or goes through the MDS. Chart
  `pnfs.dsAuth` (on with pNFS Kerberos via `pnfs.kerberos.dsAuth`), key
  Secret `flint-pnfs-fh-key` (generated once; rotation keeps a `previous`
  key verifying). A legacy pin (no file id) gets no layout while signing.
- **pNFS Kerberos: no layouts for Kerberos callers while a data server
  would take AUTH_SYS** (2026-10-16). A Linux client that cannot get a GSS
  context with a data server sends it the data as AUTH_SYS; only the data
  server's floor stops that (the client then falls back to the MDS). Each
  data server now reports its posture when it registers (a keytab, and its
  `FLINT_NFS_MIN_SEC`), and the MDS answers a Kerberos caller's files
  LAYOUTGET with LAYOUTUNAVAIL while any registered data server lacks a
  keytab or a floor of krb5 or stronger, including one from before the
  report. The chart cannot render such a data server; this covers one
  started by hand, by an older image, or with its env edited.
- **pNFS Kerberos: the data servers do Kerberos, and Kerberos callers get
  layouts again** (2026-10-16; plan Phase 3). With `pnfs.kerberos.enabled`,
  the new `pnfs.kerberos.dataServers` (default `true`) gives each data
  server pod its own principal,
  `nfs/flint-pnfs-ds-<i>.flint-pnfs-ds-headless.<ns>.svc.<domain>`
  (krb5-operator `hostPrincipals`, Secret `flint-pnfs-ds-krb5`, each pod
  mounting only its own key), and the MDS's floor and allowlist. The data
  server runs RPCSEC_GSS through the MDS's own front end (now shared,
  `nfs::gss_front`), signs or seals its replies, turns splice off under
  GSS, and refuses AUTH_SYS under the floor. Before, it ignored every
  credential: it answered RPCSEC_GSS calls unauthenticated. The nodes map
  every data server address to its principal's name, and the MDS hands
  layouts to Kerberos callers, so their data is striped and protected end
  to end (`FLINT_PNFS_LAYOUTS_FOR_GSS=true`; `dataServers: false` keeps
  every byte on the MDS, as before). Also fixed on the data server:
  SECINFO_NO_NAME did not read its argument and offered AUTH_NONE first
  and Kerberos it could not do; EXCHANGE_ID read only the discriminant of
  `state_protect4_a` and part of `impl_id`, misreading the next operation.
  With `attachedNodesOnly`, the data servers serve only nodes attached to
  some pNFS volume (ServiceAccount `flint-pnfs-ds`, the MDS's read-only
  ClusterRole).
- **pNFS Kerberos: each volume only to the nodes it is attached to**
  (2026-10-16; plan Phase 2). With `pnfs.kerberos.enabled`, the new
  `pnfs.kerberos.attachedNodesOnly` (default `true`; needs `minSec`) makes
  each MDS shard watch the pNFS PersistentVolumes and their
  VolumeAttachments: only attached nodes' machine principals make clients
  and sessions, and a node reaches only the volumes attached to it. A
  PUTFH or RESTOREFH into another volume, and a LOOKUP, OPEN by name,
  CREATE, REMOVE, RENAME or LINK of another volume's name, answer
  NFS4ERR_ACCESS; a detach revokes at the node's next call. The MDS runs
  as ServiceAccount `flint-pnfs-mds` with a read-only ClusterRole on
  persistentvolumes, volumeattachments and nodes. Before, every node with
  a machine key reached every pNFS volume of a shard. The MDS refuses to
  start with `FLINT_NFS_ATTACHED_NODES_ONLY` in standalone (hub) mode.
- **A Kerberos caller is never unchecked, even with no identity map**
  (2026-10-16). An NFS server run without `FLINT_NFS_GSS_IDMAP` and
  without an LDAP directory gave every RPCSEC_GSS call no uid, and the
  permission check then evaluated nothing, in `enforce` mode too: a
  principal with a ticket read a 0600 file it did not own, and its writes
  landed (`tests/krb5/run-authz-gss.sh`, CONFIRMED on 2026-10-16 against
  main). Such a caller is now the anonymous identity (`FLINT_NFS_GSS_ANON`,
  nobody by default). The chart always sets the map when
  `nfs.kerberos.enabled`, so chart installs were not exposed; servers
  started by hand or by a rig were.

- **pNFS volumes can mount with Kerberos; the MDS does it, the data
  servers not yet** (2026-10-16). `pnfs.kerberos.enabled` (off by
  default; needs the in-chart MDS and krb5-operator) gives each MDS shard
  its own principal, `nfs/flint-pnfs-mds-<i>.<ns>.svc.<domain>` (keytab
  Secret `flint-pnfs-mds-<i>-krb5`, mounted by that shard only), and the
  RWX servers' security env: the `krb5i` floor, the allowlist, `idmap`
  and the directory, enforced permissions, root squash and required
  SP4_MACH_CRED (`pnfs.kerberos.{minSec, requireMachCred,
  enforcePermissions}`; the realm and the rest are `nfs.kerberos`'s). The
  MDS now refuses to start on a bad `FLINT_NFS_MIN_SEC` or
  `FLINT_NFS_REQUIRE_MACH_CRED`, and honours the latter (it ignored it).
  ControllerPublish names the volume's shard, and the node maps the MDS IP
  to that name before a `sec=krb5*` mount, refusing the mount without
  one. New StorageClass `flint-pnfs-krb5` (`sec=krb5i`). The data servers
  do no Kerberos, and a Linux client that cannot get a GSS context with a
  DS sends it the data as AUTH_SYS, silently (measured), so with a keytab
  the MDS answers LAYOUTGET from a Kerberos caller with
  NFS4ERR_LAYOUTUNAVAIL: **all of a Kerberos client's I/O goes through
  the MDS**, under Kerberos. AUTH_SYS callers get layouts as before
  (`FLINT_PNFS_LAYOUTS_FOR_GSS=true` turns layouts back on for Kerberos
  callers, for when the DSes do Kerberos). Consequences: no striping for
  Kerberos clients; files they write stay on the MDS's PVC, and stay there
  later too (the F67 guard never pins a file that has bytes); no
  attached-nodes-only on the MDS yet. Before enabling, drain every
  `sec=sys` pNFS mount from each node: the kernel reuses a node's AUTH_SYS
  client for new mounts of the same MDS, which the floor refuses. With
  `pnfs.kerberos.enabled` false the chart renders exactly as before.
  The kind suite: `KRB5=1 PNFS=1 tests/system/kind-nfs-only.sh`
  (`tests-pnfs-krb5/`; `PNFS=1` alone runs an AUTH_SYS pNFS control,
  `tests-pnfs-only/`), which builds the `flint-pnfs` image too.
  See docs/nfs-kerberos.md, "pNFS".

- **Kerberos nodes: krb5-operator 0.4.0, and the node agent can start
  `rpc.gssd`** (2026-10-16). krb5-operator 0.4.0 gives each node its keys
  in a Secret of its own that only that node's agent mounts, so root on
  one node can no longer read every node's keys (0.3 kept them all in one
  Secret every agent mounted). The kind suite now installs 0.4.0. New
  value `nfs.kerberos.nodeKeytab.restartServices` (e.g. `[rpc-gssd]`,
  needs 0.4.0): the agent starts the unit once the keys are in and
  restarts it when they change, since nfs-utils' `rpc-gssd` runs only
  once `/etc/krb5.keytab` exists. Off by default: the agent then mounts
  the host's systemd socket. The kind suite sets it instead of restarting
  `rpc-gssd` by hand.

- **Each NFS volume's server has a Kerberos key of its own** (2026-10-16).
  Every NFS server pod used to mount the one shared keytab
  (`nfs/flint-nfs.<ns>.svc.<domain>`), so anyone who got into one server
  pod could read the tickets nodes present to every other volume's server
  and pass for any of them. With `nfs.kerberos.perVolumeKeys` (default
  `true`), the controller creates a `KerberosPrincipal` for each new
  volume, `nfs/<volume>.<shared server name>`, whose keytab Secret only
  that volume's server mounts. The node maps the volume's ClusterIP to
  that name in `/etc/hosts` (it gets the name in the publish context).
  Deleting the volume deletes its principal. Volumes made before keep the
  shared principal until they are recreated. The chart gives the
  controller a Role for `kerberosprincipals` in the NFS namespace.
  `perVolumeKeys: false` keeps the shared key for every volume.

- **Every Kerberos client must bind its sessions to its machine**
  (2026-10-16). A client that did not ask for SP4_MACH_CRED (no
  `rpc.gssd`, a non-Linux client, or one downgraded on purpose) got
  SP4_NONE, and its session id, in the clear under `krb5i`, could be used
  by any other allowed principal. With the new
  `nfs.kerberos.requireMachCred` (`FLINT_NFS_REQUIRE_MACH_CRED`), on by
  default with `nfs.kerberos.enabled`, the server refuses an EXCHANGE_ID
  that does not ask for SP4_MACH_CRED with NFS4ERR_ACCESS. The Linux
  client asks whenever `rpc.gssd` runs, since it then makes its client
  over `krb5i` whatever the mount's `sec=`, so `krb5`, `krb5i` and
  `krb5p` mounts keep working. `minSec: ""` with `requireMachCred` on
  fails to render, since a `sec=sys` mount cannot ask. A value of the
  variable that is neither true nor false stops the server from starting.
  **Breaking for Kerberos installs** whose clients do not ask: set
  `requireMachCred: false` for them. Unit tests and the chart test cover
  it, and `tests/krb5/run-mach-cred.sh` passes 22/22 against the kernel
  client (Ubuntu 24.04, kernel 6.8): a `sec=krb5` mount still gets
  SP4_MACH_CRED, an SP4_NONE client cannot mount (its EXCHANGE_ID is
  refused), and the knob-off control is served.

- **Kerberos users' identities can come from LDAP** (2026-10-16).
  `FLINT_NFS_GSS_IDMAP` maps the principals it names, and everyone else was
  nobody and refused by the allowlist. With `nfs.kerberos.ldap` (off by
  default), each NFS server looks user principals up in an LDAP directory
  (RFC 2307: `uid` or `krbPrincipalName`, `uidNumber`, `gidNumber`,
  `posixGroup` `memberUid` or `member`), over `ldaps://` or StartTLS with
  rustls, and caches the answers (300 s for a user found, 60 s for one not
  found). An `idmap` rule still wins, so machine principals keep
  `machineIdentity`. A user the directory has may connect without being
  in `allowedPrincipals`. The directory fails closed. It never makes uid
  or gid 0 (unless `allowRoot`), it refuses two entries for one principal,
  and the entry must name the principal exactly, since LDAP compares
  `uid` without case and Kerberos with it. When the directory is
  unreachable or slow (a 5 s timeout, 4 lookups at once per server), a
  cached user keeps working until its TTL runs out and anyone else is
  refused, never made anonymous. A call whose cached identity has
  expired gets `RPCSEC_GSS_CREDPROBLEM`. The bind password reaches the
  servers as a Secret reference only. New dependency: `ldap3` 0.12
  (rustls on aws-lc-rs, no OpenSSL). `chart-kerberos-defaults.sh` checks
  the chart side; there is no kind leg yet (docs/nfs-kerberos.md, "Tests").

- **Kerberos sessions are bound to their machine** (2026-10-16). Under
  `krb5i` a session id crosses the wire in the clear, and any allowed
  principal holding one could use the session from its own connection,
  bind connections to it, or destroy it. The server now grants
  SP4_MACH_CRED (RFC 8881 §18.35), which it used to decode and drop, as
  knfsd does. It grants it only to a `krb5i` or `krb5p` EXCHANGE_ID; the
  Linux client asks for it on every Kerberos mount.
  BIND_CONN_TO_SESSION, CREATE_SESSION, DESTROY_SESSION and
  DESTROY_CLIENTID need the client's machine principal (otherwise
  NFS4ERR_WRONG_CRED). A SEQUENCE on a connection not bound to the
  session gets NFS4ERR_CONN_NOT_BOUND_TO_SESSION, and the client binds it
  with its machine key. While its lease runs, no other principal can take
  over the client's owner. The protection is persisted with the client
  record (an SQLite column, backfilled on existing databases).
  `tests/krb5/run-mach-cred.sh` passes 17/17 against the kernel client,
  including a stolen session id refused and an SP4_NONE control.

- **Kerberos is secure by default** (2026-10-16). With
  `nfs.kerberos.enabled`, the chart now defaults to `minSec: krb5i`,
  `attachedNodesOnly: true` and `nfs.enforcePermissions: enforce`. Before,
  each was opt-in, so turning Kerberos on alone still let `sec=sys` mounts
  claim any uid, let any node with a machine key reach every volume, and
  only logged permission denials. **Breaking for Kerberos installs:** every
  RWX volume is Kerberos only, and a `sec=sys` StorageClass stops
  mounting. Each setting can be relaxed explicitly; `minSec: ""` with
  `attachedNodesOnly` on fails to render, since it would refuse every
  mount. `tests/system/chart-kerberos-defaults.sh` checks the defaults and
  opt-outs, and the kind Kerberos suite now runs on the defaults.

- **krb5 0.12.1** (2026-10-15), from 0.2. The NFS server's RPCSEC_GSS
  acceptor parses AP-REQs from any peer that reaches port 2049; before
  krb5 0.12.1 a malformed one could panic it before any decryption (found
  by the crate's fuzzing). Since 0.11 the acceptor also refuses a replayed
  AP-REQ (a process-wide replay cache over the skew window, as MIT's
  acceptors have). No code changes: the crate's breaking changes are new
  fields on types flint does not build. `tests/krb5/run-krb5i.sh` (8/8)
  and `run-krb5p.sh` (6/6) pass against the kernel client.

- **Client and session ids are unguessable** (2026-10-15). They were
  counters: clientids 1, 2, 3..., and each session id an 8-byte counter
  followed by the clientid. Nothing but the session id is checked by
  SEQUENCE or BIND_CONN_TO_SESSION (SP4_NONE, as the Linux client uses
  it), so any peer able to reach an NFS server could name another
  client's session and use its opens, locks and slots: with `sec=sys`,
  any pod; under Kerberos, any principal allowed to connect. A clientid
  is now 64 random bits (nonzero, checked against the clients in memory,
  persisted ones included), and a session id 64 random bits followed by
  the clientid, checked against the live sessions.

### Added

- **Only the nodes a volume is attached to: `FLINT_NFS_ATTACHED_NODES_ONLY`,
  chart `nfs.kerberos.attachedNodesOnly`** (2026-10-15). An RWX volume's
  server served every node whose machine key it accepted. Now it keeps
  the set of nodes its PersistentVolume is attached to (its
  VolumeAttachments, watched, with the nodes' hostnames) and, by
  Kerberos machine principal: only those nodes make NFS clients and
  sessions (EXCHANGE_ID, CREATE_SESSION: NFS4ERR_ACCESS otherwise);
  using a session (SEQUENCE, BIND_CONN_TO_SESSION) needs its client to be
  an attached node's, and a machine principal riding it to be one too,
  while users ride attached nodes' sessions; a detached node's sessions
  fail at its next call (NFS4ERR_BADSESSION). Until the first list, every
  node is refused. Every RWX mount must then be Kerberos (AUTH_SYS has
  no node identity). The server pods get a service account reading
  VolumeAttachments and Nodes. kind: the control plane, with a valid
  machine key but no attachment, cannot mount the volume.

- **`root_squash`: `FLINT_NFS_ROOT_SQUASH`, chart `nfs.rootSquash`**
  (2026-10-15), as knfsd's. uid 0 from any client and any flavor (an
  AUTH_SYS root, or a Kerberos machine principal mapped to 0) becomes the
  anonymous identity (`nfs.kerberos.anonIdentity`, default nobody), and
  gid 0 is replaced and dropped from everyone's groups. Off by default.

- **Kerberos callers are their principal's unix identity:
  `FLINT_NFS_GSS_IDMAP`** (2026-10-15). An RPCSEC_GSS call carried no
  uid, so it was not permission-checked, and what it created was the
  server's. Rules `<principal pattern>=<uid>:<gid>[:<groups>]` (first
  match wins) now make it a uid, gid and groups that authz checks and
  creates stamp. That is an authenticated identity, where an AUTH_SYS uid
  is a claim. A principal no rule names is `FLINT_NFS_GSS_ANON`
  (default nobody, 65534:65534), never unchecked. Chart:
  `nfs.kerberos.idmap` (user rules), `machineIdentity` (`host/*`,
  `nfs/*`, default `0:0`), `anonIdentity`, and `nfs.enforcePermissions`
  for every NFS server. Principals in `idmap` are allowed to connect by
  default. kind: bob, mapped to 2000:2000, owns what he creates and is
  denied root's 0600 file.

- **Which Kerberos principals may connect: `FLINT_NFS_GSS_PRINCIPALS`**
  (2026-10-15). Kerberos calls carry no uid, so any principal of the
  realm with a ticket for the NFS server had the whole volume. A comma
  list of patterns (`host/*@REALM`, `*` within one component, the realm
  always spelled out) now decides who may establish an RPCSEC_GSS
  context; anyone else's INIT fails and is logged. A malformed list
  refuses everyone. Chart `nfs.kerberos.allowedPrincipals` defaults to
  the nodes' machine principals (`host/*@<realm>`, `nfs/*@<realm>`).
  kind: alice's real ticket, uid 1000 on a node, is refused while root
  on the node reads the volume.

- **Kerberos for RWX NFS volumes, with keys from krb5-operator**
  (2026-10-15). Chart `nfs.kerberos`: one server principal
  (`nfs/flint-nfs.<ns>.svc.<clusterDomain>`, a KerberosPrincipal) whose
  keytab every NFS server pod mounts (`KRB5_KTNAME`), node keys
  (KerberosNodeKeytab: `host/` and `nfs/<node>` into `/etc/krb5.keytab`,
  with the realm's krb5.conf), a `flint-krb5` StorageClass
  (`mountOptions: sec=krb5i`), and an optional `FLINT_NFS_MIN_SEC` floor
  (`minSec`). Before a `sec=krb5*` mount the node plugin maps the volume's
  ClusterIP to the server name in the node's `/etc/hosts`: rpc.gssd names
  the server from the mount address through the node's resolver, which
  knows no cluster DNS (measured against nfs-utils 2.6.4: by IP or by a
  cluster name the mount fails; with the entry it works). CI runs a kind
  suite (`KRB5=1 kind-nfs-only.sh`): sec=krb5i RWX on two nodes, sys
  refused by the floor. `docs/nfs-kerberos.md`.

- **pNFS: a data server reachable over RPC-over-RDMA** (2026-10-12). A
  DS endpoint spelt `rdma://host:port` goes out in GETDEVICEINFO with
  netid `rdma` (RFC 8166/8267) while the MDS connection stays TCP; a bare
  `host:port` stays `tcp`, and an unknown scheme is an error, never a
  fall back to TCP. The netid is per address, so `DeviceAddr4` loses its
  device-wide field. The F68b reachability dial is TCP and skips `rdma://`
  endpoints with a warning. `prototypes/rpcrdma-ds` gains its M2 data
  path (SEQUENCE/PUTFH/READ/WRITE/COMMIT, payloads by RDMA Write and
  Read), checked live against the kernel client (`tests/rdma/rdma-drill.sh`).
- **A head-to-head CSI benchmark harness and its first results**
  (2026-10-07/08). `bench/` runs one fio matrix (`matrix.tsv`) against
  any driver on one cluster, with CPU, SPDK reactor and ENA counters
  recorded per test, raw-disk and network ceilings first, and a report
  with run-to-run ranges; `phase2.sh` installs Mayastor, Longhorn v2 and
  Rook-Ceph in turn and wipes the disks between them. Phase 1 on three
  i4i.2xlarge nodes found **F74**: on every volume with two or more
  replicas, the epoch snapshots cut every five minutes make the next
  write to each 1 MiB cluster a serialized copy, so 4K random writes run
  at ~570 IOPS against ~110,000 on one replica. Root cause confirmed by
  A/B; the decision is to keep the epochs and make the copy cheap
  (smaller clusters, parallel copies, a longer interval), recorded in
  `spdk-csi-driver/docs/f74-epoch-snapshots-collapse-replicated-writes.md`.
  Reviewing its reaping found **F75**: the catch-up revert leaves a stale
  replica's pre-failure epochs under live names, pinned by an ignored
  test (`revert_reaps_the_stale_replicas_epochs_newer_than_its_base`)
  until fixed. Neither is fixed in this entry.

### Changed

- **lean: a large object now uploads 8 parts at a time, as configured**
  (2026-10-17). `uploadInflightMb` (`FLINT_SYNC_UPLOAD_INFLIGHT_MB`)
  defaults to **512**, up from 256. The bound counts 64 MiB parts, so 256
  let only 4 of `uploadPartParallelism`'s 8 parts upload at once.
  - **Speed:** on EC2 the 8-part, 256 MiB setting ran as fast as 4 parts
    (320–348 MiB/s); at 512 it ran 537–638 MiB/s
    (`forge/e2e/partpar/README.md`, measured with forge's syncer on the
    same store code).
  - **Memory:** a publish of a large object now peaks at about 530 MiB,
    up from about 280 MiB.
  - **Worker limit:** the worker's 1Gi limit still holds. The syncer never
    holds upload and checkout bytes at the same time, so the peak is
    whichever of the two windows is larger, not their sum.
  - **To keep the old peak:** set `uploadInflightMb: 256`.

- **forge: a large pack uploads its parts 8 at a time** (2026-10-17).
  A pack over 64 MiB is a multipart upload, and the syncer sent its parts
  one at a time, about 89 MiB/s whatever the node. It now sends 8 at once
  under a 512 MiB bound on the bytes they hold:
  - **6.1–7.1× faster** on EC2 i4i.xlarge and i4i.4xlarge (537–638 MiB/s);
  - **528 MiB peak memory** while such a pack uploads, against 79 MiB before.

  `FLINT_FORGE_UPLOAD_PART_PARALLELISM` (8; 1 = the old serial upload) and
  `FLINT_FORGE_UPLOAD_INFLIGHT_MB` (512) set them. The bound counts 64 MiB
  parts, so raise it with the width (16 parts needs 1024), or the bound
  caps the width. Measurement: `forge/e2e/partpar/README.md`.

- **krb5 1.0.0** (2026-10-16), the Kerberos acceptor's crate, up from
  0.12.1. Its API is settled for 1.0: the raw crypto modules are private
  and its errors and option structs are `#[non_exhaustive]`. The NFS
  server uses none of what changed, so nothing else moves.

- **NFS Kerberos: the acceptor is the `krb5` crate (0.2)** (2026-10-13).
  `nfs/kerberos.rs` and `nfs/krb/` moved to the standalone `krb5` crate;
  `FLINT_NFS_KRB5_CLOCK_SKEW_SECS` is still read here and passed to the
  acceptor. 0.2 fixes the AP-REP's `cusec` DER encoding (the leading zero
  octet was dropped whenever the top bit was set, so about one
  mutual-auth handshake in 30 failed with `KRB_AP_ERR_MUT_FAIL`, in the
  in-tree acceptor too). Drops the `aes`, `pbkdf2`, `sha1` and `cbc`
  dependencies.
- **F74 write fix, changes 1 and 2: replicated random writes ~97x
  faster** (2026-10-08). New lvstores use 128 KiB clusters instead of
  1 MiB, with `num_md_pages_per_cluster_ratio` lowered to 13 so the
  metadata region (and unclean-shutdown replay) stays at one page per
  MiB (`minimal_disk_service.rs`); an lvstore keeps the cluster size it
  was created with. The spdk-tgt image gains
  `blob-parallel-cluster-alloc.patch`: a blobstore channel runs up to 32
  copy-on-write cluster allocations at once instead of one, and an op on
  a cluster being allocated waits for it (blob_ut 520/520, four new
  tests, mutation-checked). On EC2 (3 x i4i.2xlarge, r3, 300 s epochs)
  the test images took 4K random writes from 572 to 55,374 IOPS, mixed
  70/30 from 7,966 to 119,161, QD1 write p50 from 2,671 to 473 us and
  1 MiB sequential writes from 320 to 518 MiB/s; the baseline is from a
  different cluster and the same-cluster control is still to run. **Not
  yet released:** the chart still pins flint-driver 1.58.0 and spdk-tgt
  1.7.0, and the fix must first pass a correctness gate (fio verify
  across epoch cuts with a replica scrub, spdk-tgt killed with copies in
  flight, catch-up and hot rejoin at 128 KiB clusters).
- **Benchmark Phase 2 results and harness fixes** (2026-10-08).
  Mayastor 4.6.2 and Longhorn 1.13.0 (v2) at r1 and r3 plus the F74 arm,
  in `bench/results/2026-10-08-ec2-phase2/`; Rook-Ceph, the Mayastor
  repeat, the epoch-interval arm and a replica-locality pass (Mayastor
  pool labels, Longhorn `strict-local`) are scripted but not yet run.
  The harness now prunes images between drivers and runs its samplers
  at node-critical priority (8 GiB roots hit DiskPressure),
  `report.py` skips truncated samples instead of crashing, and
  `FIO_NODE` pins with a nodeSelector so WaitForFirstConsumer volumes
  bind.

### Fixed

- **The lean guide no longer says the `files/` prefix is a plain tree**
  (2026-10-19; `docs/flint-lean-for-agent-fleets.{md,html,pdf}`). Since
  immutable object handles shipped in 1.57.0, every write lands at a fresh
  `files/<path>@<flush>` key and the manifest says which version is the
  tree. The guide's verify section still showed a bare `files/notes.txt`
  and said the prefix "is the workspace", and its closing table said all
  front ends "share one bucket format and are mutually convertible". A
  plain S3 tool or a passthrough mount pointed at a lean prefix sees every
  version under its own key, not the tree. The guide now says so, and
  says to move a workspace to another front end by mounting it in a pod
  and copying the tree out.
- **lean: a UI edit that committed is never answered as failed** (2026-10-17;
  found by auditing the LeanP1 model's mutants against the tests, MN2). When
  a delete, save or rename's manifest CAS landed but its response was lost,
  the SDK's retry met the object its first attempt wrote and answered 412;
  the edit was judged again against its own result and refused
  (`NoSuchFile` for a delete or a rename, `FileChanged` naming its own
  version for a save). Nothing was lost --
  the document held the edit -- but the UI was told it failed. The edit now
  recognises its own document after a 412 and answers committed
  (`manifest::commit_edit`).

- **pNFS volumes never detached from a node without SPDK** (2026-10-16).
  NodeUnstageVolume read the PV by the volume handle, but a pNFS handle
  carries the shard pin (`<pv>~m<shard>`) and the PV's name does not, so
  every read 404'd and the volume took the block path: the SPDK teardown
  failed (no `spdk.sock` on an nfs-only node) and kubelet retried
  NodeUnstage forever. The volume stayed in the node's `volumesInUse`, and
  the attach/detach controller never detached it, so the VolumeAttachment
  outlived its last pod, every time. A shard-pinned handle is now
  classified as pNFS directly (as ControllerUnpublish and DeleteVolume
  already did), and the PV reads strip the pin. And a PV the API cannot
  read is no longer taken for "not pNFS" (which sent the volume to the
  SPDK teardown): NodeUnstage answers UNAVAILABLE and kubelet retries; only
  a PV that does not exist reads as not pNFS. The same holds for the
  access-mode lookup before it: when the API could not read the PV (not
  when the PV is gone), NodeUnstage fell back to sniffing the staging path,
  which reads every shared RWX/ROX consumer as block, and the block path's
  SPDK teardown is the one that detached live raid legs and deleted the
  NFS server's backing export (2026-06-12, 2026-07-03). It now retries
  instead; a deleted PV still takes the fallback. Found by the pNFS
  Kerberos Phase 2 kind step, whose revocation rides on the detach.
- **A created file's owner, as the client first sees it** (2026-10-15).
  OPEN(create) and CREATE stamp the caller's uid and gid with a chown, but
  did not bump the change counter, which is what invalidates the stat
  cache. So the lstat cached at create time (owned by the server, uid
  65532 in the pod) stayed valid, and the GETATTR in the same compound
  reported the server as the owner. Clients cache that reply: for AUTH_SYS
  and Kerberos creates alike, a new file looked like the server's for up
  to `actimeo`. Under Kerberos the client's sticky-directory rule
  (`fs.protected_regular`) then refused the creator's own open with
  EACCES. Found by the kind suite, reproduced against a real kernel client
  with the server as 65532; both stamps now bump.

- **lean: the publish ack names a declared file the UI replaced by a rename**
  (2026-10-15, `lean/FINDINGS.md` L-137; found by the rows 15-17 proof). If
  the UI deleted a file the agent had just published and renamed another
  file onto its path, the next honour answered `ok`: the carrier checked
  only that the path was still cited. It now keeps the checksum each
  carried upload published and names the path in `dropped` when the
  document cites other bytes there.
- **lean: the publish ack no longer says `ok` for bytes a later barrier
  lost track of** (2026-10-14, `lean/FINDINGS.md` L-133 to L-136; found
  while modelling the ack in `LeanP1.tla`, SAFETY rows 15-17). An agent's
  publish is answered by the barrier that honours it, and the H10 carrier
  journals what the carrying barriers published so the answer survives a
  restart or a failed ack write. Four ways that record went wrong are
  fixed: a second touch minted a new record id and orphaned the first
  touch's carrier (L-133); the drain's ack was written with one clock and
  re-written with another, disagreeing with the bucket in between
  (L-134); a gateway boundary request read during a barrier was carried
  by nobody (L-135); and a path the agent deleted, then re-created and
  published, stayed a "delete" in the carrier (L-136). In each case a
  peer's or the UI's delete of the agent's published file before the
  honour was answered `ok` for a seq that does not hold it; it is now
  `partial`, naming the path. Each fix has a test that fails without it.
- **lean: a live holder is no longer deposed during a long commit
  section** (2026-10-14, review M3, `lean/FINDINGS.md` L-132). Nothing
  renewed the writers' lease between the claim and the handoff, so a
  commit whose verify, retries, collection or rescope fetch ran past the
  takeover threshold (~60 s) was deposed by a waiting writer, and two
  such writers could depose each other on every floor tick without
  either publishing. The syncer now renews once the lease has stood
  still for half the threshold, judged by its own monotonic clock, at
  each step of the section and between delete batches; a writer deposed
  after its commit deletes nothing more. Availability only: the fence
  before the commit already kept a deposed writer from publishing.
- **flint-forge: a restore takes the packs its snapshot names off the
  retained list** (2026-10-05). A pack can be both named and retained: a
  syncer folds and retains it, history is rewound, and a re-push
  reproduces it by name on a successor whose snapshot names it again.
  When the first syncer later restored, the pack stayed on its retained
  list, and its next batch, which names the snapshot's packs less what
  retention holds, dropped it from the snapshot together with the only
  copy of objects a ref still needed. A successor's restore would then
  refuse the repository, and retention and the sweep removed the pack.
  The restore now drops every named pack from retention and saves the
  list, the rule `ForgeSyncRewind` added in the model on 2026-09-28.
  Test-first: `a_restore_takes_a_pack_the_snapshot_names_off_the_retained_list`
  failed at both the retained list and the next batch's snapshot before
  the fix.

### Documentation

- **lean: expiring conflict copies with a bucket lifecycle rule, and
  AN5's bound** (2026-10-19). The lean guide gains "Conflict copies": what
  `.flint/lean/conflicts/` holds, why nothing in lean collects it, and a
  read-merge-write recipe for a per-workspace expiration rule (one rule
  per bucket, whatever the number of clusters). SAFETY.md states the
  assumption and restates AN5: with a rule of N days, a version whose
  only account is its conflict copy is accounted for N days after the
  conflict. No code changed.
- **Kerberos and pNFS, and where Kerberos has been tested**
  (2026-10-16). `docs/nfs-kerberos.md` gains a "pNFS" section. The MDS
  shares the RWX server's RPC and GSS layer, so the floor, allowlist,
  idmap and SP4_MACH_CRED need only configuration there; the chart sets
  none of it today. The data servers do no RPC authentication: they
  ignore the credential and the stateid, and the trust boundary is the
  network (`pnfs.networkPolicy`, off by default). The MDS-DS gRPC control
  path is plain TCP with a shared Bearer token. The section ends with
  the work list. A new "Tested on" section says Kerberos has run only on
  kind (Debian-based nodes) and an Ubuntu 24.04 Lima VM, and what is
  expected to differ under SELinux (krb5-operator renames the keytab
  into place, so it is likely labeled `etc_t`), gssproxy and non-systemd
  hosts. Docs only, nothing new was run.

## [1.58.0] - 2026-10-05

A hardening release for the S3 CSI driver and its broker, after a gap
analysis of the passthrough design. The broker's two replicas could
refuse a credential refresh (the registration now rides in the exchange,
and the table forgets stale entries); a read-write grant on the `sts`
backend was as wide as its role (now bounded to its prefix, checked
against MinIO's and AWS's evaluators); the operator now lists which
`identity.mode` values and endpoint hosts a CR may use (`ambient` — the
node's own identity — is out of the default list, so a cluster using it
must add it); the plugin's per-volume state is private; the exchange is
bounded before the API server is asked; `workers.maxPerNode` holds under
a burst; and lean's `SAFETY.md` says what shipped. `flint-s3-csi` takes a
minor chart bump for its new values; every other chart a patch bump for
appVersion 1.58.0.

### Fixed

- **flint-s3-csi: the plugin's per-volume directory and state are private**
  (2026-10-05, `s3csi/SECURITY.md` §4.16). `state.json` carries the
  volume's door nonce and was written under the umask in a directory made
  under the umask; the design had said 0700 since 2026-09-04. The volume
  and shared-class directories are now 0700 and `state.json` and the kept
  pod token are born 0600, a stale tmp from a crash removed rather than
  renamed over (as the worker's launch record and the credential files
  already were).
- **flint-s3-csi, flint-s3-worker: the launch record never Debug-prints a
  value** (2026-10-05). `Launch` derived `Debug` while its env can hold
  the static arm's keys; both crates now print env keys only, and the
  worker's redacts its args as its start-up line does.
- **flint-s3-csi: two broker replicas can no longer refuse a refresh**
  (2026-10-05, `s3csi/SECURITY.md` §4.13). The broker keeps publish
  registrations in memory, per replica; the chart runs two; the plugin's
  refresh was two requests — register, then exchange — that a Service
  balances per connection, so the exchange could reach the replica that
  never saw the register, which refused "no live publish registration",
  a 4xx the refresh path reads as a revocation and answers by removing
  the pod's key for a republish period. Every rig had pinned one replica.
  The plugin's exchange now carries its registration in the same request
  (`Registration` form field under the plugin's own bearer); the broker
  accepts it under the node principal and inserts it; one it cannot
  accept is a 503 the plugin keeps its key through. `identity.mode
  webIdentity`, whose exchange is the worker's own SDK's, is refused on a
  broker above one replica (`/v1/status` now reports `replicas`, from
  `FLINT_S3B_REPLICAS`). Kind S37 (two replicas, eight tenants refreshing
  on every republish for 300 s): the published 1.57.1 refuses and removes
  keys; this tree does not — `s3csi/e2e/results/2026-10-05-registry-and-write-policy/`.

### Changed

- **flint-s3-csi: the operator lists the identity modes and the endpoint
  hosts a CR may use** (2026-10-05, `s3csi/SECURITY.md` §4.15, P13). A
  FlintPassthroughMount or FlintLeanWorkspace author chose `identity.mode`
  and `spec.endpoint` with no operator say; `ambient` is the worker's own
  AWS chain — on EC2 the node's instance role, read-write to whatever it
  reaches. `node.identityModes` (`FLINT_S3CSI_IDENTITY_MODES`, default
  `broker webIdentity static stsSecret`) now lists what a CR may select,
  and `node.endpointAllow` (`FLINT_S3CSI_ENDPOINT_ALLOW`; hosts or
  `*.suffix`; empty = any, the default) the hosts a mount may be sent to.
  Both are judged at publish before any worker exists; the refusal names
  the knob. **A cluster whose CRs use `identity.mode: ambient` must add
  `ambient` to `node.identityModes`** — the kind rig does. Kind S38
  exercises both refusals and both control arms.
- **flint-s3-broker: the registration table forgets stale entries, and the
  exchange is bounded before the API server is asked** (2026-10-05,
  `s3csi/SECURITY.md` §4.16). A registration not renewed within
  `broker.registrationTtlSecs` (`FLINT_S3B_REGISTRATION_TTL_SECS`; default
  twice `maxLifetimeSecs`, never under 7200 s) is no longer live on that
  replica — the plugin's exchange renews its own on every refresh, and
  `identity.mode webIdentity` re-registers on every token rotation and at
  least every 1800 s — so a `deregister` that reached the other replica
  leaves nothing behind. `POST /` refuses a token that is not JWT-shaped
  without a TokenReview, caps reviews in flight
  (`broker.maxInflightReviews`, `FLINT_S3B_MAX_INFLIGHT_REVIEWS`, default
  64; 503 past it, which the plugin treats as an outage and keeps its key
  through) and request bodies (64 KiB). `/v1/status` reports
  `registrationTtlSecs` and `maxInflightReviews`, and counts live
  registrations only.
- **flint-s3-broker: a read-write grant on the `sts` backend is bounded to
  its CR's bucket and prefix** (2026-10-05, `s3csi/SECURITY.md` §4.14).
  Only read grants carried a session policy; a write grant carried none,
  so its authority was the whole role's and `keyPrefix` bounded writes
  only on the client's side of the wire. `write_session_policy` is the
  read policy with the clients' writes added (PutObject, DeleteObject,
  DeleteObjectVersion, AbortMultipartUpload, ListMultipartUploadParts on
  the prefix; the same prefix-conditioned listing), none of the lean
  operator's bucket verbs. The per-user access design's D14 is
  superseded and says why. `/v1/status` gains `writeEnforcement`
  (`sessionPolicy` | `restDoor` | `none`). Checked against MinIO's
  evaluator by `lean/e2e/access/write-grant-minio.sh`: a writer syncer
  runs whole on the exact policy, a 20 MiB file included, and the keys
  cannot touch another prefix or do the operator's verbs.

- **flint-s3-worker: a lean worker's launch record is written 0600**
  (2026-10-05, `s3csi/SECURITY.md` §4.6). `comm/launch.json` carries the
  syncer's environment, static store keys included, and was written with
  `fs::write` under the umask — world-readable in the worker's comm dir.
  It is now created at 0600 (a stale tmp from a crash is removed first, so
  it cannot carry a wider mode into the rename), as the plugin's own
  credential files are.
- **docs: lean's `SAFETY.md` says what shipped** (2026-10-05). §3.2 still said
  the LeanP1 gate had not passed and the model had no scope; it passed
  49/49 on 2026-10-04 with scope, rescope, a reader and a failed fetch
  modelled, and says which HOLDS verdicts are tlc-rs alone. The open list
  marks immutable handles shipped (1.57.0) and H5's compose path done,
  and adds a TLC confirmation of one large verdict and a three-syncer
  world — LeanP1 has two syncers plus the gateway's UI verbs, which commit
  but neither hold, consume nor sweep. `COVERAGE.md` regenerated.

- **flint-s3-csi: `workers.maxPerNode` holds under a burst of pods**
  (2026-10-04, `s3csi/SECURITY.md` §4.8). The ceiling counted the node's
  live workers and then created one, with nothing spanning the two
  across volumes, so pods publishing at once each passed the count: on
  kind, six pods with room for one put nine workers on a node capped at
  seven, and three of them mounted. The count and the create are now one
  step under a node-wide lock (held only when a ceiling is set, released
  once the worker exists); the same burst peaks at seven and mounts one.

### Added

- **flint-s3-csi: the write policy against AWS itself; kind leg S38**
  (2026-10-05). `s3csi/e2e/aws-write-grant.sh` is the write-grant MinIO
  drill run where the evaluator is AWS's: AssumeRole on a bucket-wide
  role with the exact `write_session_policy`, then a writer syncer whole
  on the narrowed keys, another prefix out of reach, the mount-s3 action
  set in and out of the prefix, the operator's bucket verbs denied, each
  denial with its control on the unnarrowed keys, and the policy's
  PackedPolicySize recorded. AWS STS accepted the policy at 25 % of the
  packed-size cap and the drill passed 22/0; with PutObject removed it
  failed 16/8 at the writer's first PUT, AWS naming the session policy in
  its denial. S38 installs the
  chart's default `node.identityModes` and an `endpointAllow` that does
  not name the rig's store, and shows both refusals by name before any
  worker exists, then both CRs proceeding once the lists admit them.
  Results: `s3csi/e2e/results/2026-10-05-hardening/`.
- **flint-s3-csi: kind leg S37 and the write-grant MinIO drill**
  (2026-10-05). S37 installs two broker replicas, publishes eight
  tenants whose 120 s keys refresh on every republish, reads for 300 s,
  and asserts zero `no live publish registration` refusals in either
  replica's log, zero `CredentialRefreshFailed`, every door's expiration
  moved, and that BOTH replicas issued (else it says it observed no
  split opportunity). `lean/e2e/access/write-grant-minio.sh` is the read
  drill's twin for `write_session_policy`.
- **flint-s3-csi: two legs for promises that had none** (2026-10-04). S35
  tries the credential door from outside its worker — loopback only in
  the worker's netns, refused from a sibling pod and from the node at the
  worker's IP, while inside a token-less request is refused and the token
  is served. S36 publishes six pods at once into a ceiling with room for
  one. The worker test now asserts the worker shares none of the node's
  network, pid or ipc namespaces, and the ceiling's arithmetic has a unit
  test. Results: `s3csi/e2e/results/2026-10-04-kind-s35-s36/`.

## [1.57.1] - 2026-10-03

A patch release for passthrough and two lean fixes. A shared s3csi
mounter that was busy, not dead, was replaced under its members; an
API-server blip during a refresh cost a pod its credential; `stsSecret`
took a reused generation with other keys as unchanged. Beside them,
lean's ack names every conflict across a rotation, an idle lean tick
reads the manifest pointer once, and a lite wake survives clock skew.
Every chart takes a patch bump (appVersion 1.57.1); no chart template
or CRD changed.

### Added

- **flint-s3-csi: what passthrough guarantees about credentials, written
  down and checked** (2026-10-03). `s3csi/SECURITY.md` is the claims
  matrix: twelve promises (no credential in a tenant container; a mount
  only for a pod the CR names, re-checked by the broker; read-only below
  the bind; the `stsSecret` rules; what a refused refresh takes away and
  the revocation window per mode; the privileged part; isolation on a
  node; sharing; logging; the ceiling; the static arm), each with its
  enforcer, its unit tests, its rig legs and the newest run — and a
  "not claimed" list from reading the code: the broker link is plain
  http by default and nothing pins a CA (earlier notes said "CA-pinned";
  corrected), the TokenReview binding is conditional on the extras it
  gets, a TokenReview transport error reads as a refusal and removes the
  key, `stsSecret` judges "unchanged" on generation and expiration only,
  the SA token and the state nonce persist on node disk. Two things
  come with it: the credential timing budget is now one unit test
  (`the_credential_timing_budget_agrees`: the broker arm refreshes no
  later than the mounter's one ask plus a republish period —
  `MOUNTER_ASKS_SECS_BEFORE_EXPIRY`, `REPUBLISH_MAX_SECS` — and the sts
  note says the same lead in both places it states it; the old 270 and a
  stale "four minutes" each fail it); and kind leg S34, the shared
  mounter's liveness probe under load (four readers through a shaped
  link, a fifth member joining mid-read: the join must not replace the
  live mounter, and the node's own statfs must show the load reached
  the probe). Run on kind the same day
  (`s3csi/e2e/results/2026-10-03-kind-s31-s34/`): S31 24/24, with its
  new step 6 (a reused generation with other keys is refused, the door
  unmoved); S34 FAILS at its calibrated defaults — with 24 readers
  (more than Mountpoint's 16 FUSE threads) statfs took up to 3.97 s,
  the join replaced the live shared mounter and all 24 readers got
  ENOTCONN — fixed the same day (below). Two rig bugs the
  first run found are fixed: step 6 re-offered the refused generation 5
  instead of generation 4, and S34 read the veth peer from the node's
  sysfs instead of the pod's netns, so it never shaped the link.

### Changed

- **The agent-fleets guide and every test rig take MinIO from
  Chainguard's image** (2026-10-03). MinIO's own images no longer pull
  anonymously (Docker Hub denies `minio/minio` and `minio/mc`; quay.io
  answers 401), so the guide's in-cluster store, the lean, forge, s3csi
  multi-cluster, lima and `tests/regression` rigs now use
  `cgr.dev/chainguard/minio` and `cgr.dev/chainguard/minio-client`, the
  same server and client. It runs as non-root: `/data` must be a volume
  (an emptyDir, or `--tmpfs /data` under `docker run`); without one it
  stops at startup with "Rename across devices not allowed". The guide
  already mounted one. The lean e2e suites can also run against RustFS
  (`lean/e2e/rustfs.yaml`) and say which store answered.

### Fixed

- **lean: an idle tick reads the manifest pointer once** (2026-10-03).
  On a workspace that has never published, every floor tick asked for
  the pointer three times and then HEADed the legacy key, all 404s:
  six requests where three answer it. The consume now hands the pointer
  it read to the document load and tells the no-change path what it
  found. A consume whose pointer had moved also stops reading it twice.
  A published workspace's idle tick stays the inbox and the pointer.

- **flint-s3-csi: a busy shared mounter is no longer replaced as if it
  were dead** (2026-10-03, `s3csi/SECURITY.md` §4.12). A pod joining a
  shared read-only class checked the class's mounter with a 3 s statfs
  and replaced it on ANY failure — deleting its worker and leaving every
  current member on a dead mount (`Transport endpoint is not connected`)
  mid-read. statfs is a FUSE request, and when every one of mount-s3's
  16 FUSE threads is parked on a slow read it queues: on kind, 24
  readers over a 10mbit link took it to 20 s, and the join replaced a
  mounter that was serving all 24. Now death needs evidence — ENOTCONN,
  no mount, or the worker not Running — and a join that meets silence
  answers `Unavailable`, so kubelet retries it once the mounter answers.
  The republish check says `MounterUnresponsive` for silence and keeps
  `MounterDead` for death, whose text promises ENOTCONN. A mount-s3 that
  hangs without dying now blocks new members of its class until its
  worker goes, instead of being replaced. Kind leg S34 covers both arms
  (`s3csi/e2e/results/2026-10-03-kind-probe-fix/`: 61/0).

- **flint-s3-broker: an API server that did not answer a TokenReview no
  longer reads as a refusal** (2026-10-03, `s3csi/SECURITY.md` §4.5). A
  transport error, a timeout, a 5xx, or a 401/403/429 on the broker's
  own request came back 400 `InvalidIdentityToken`, which the plugin
  sorts as final and answers by removing the pod's key file — so a
  kube-apiserver blip during a refresh cost a tenant its credential.
  Such a review is now 503 `ServiceUnavailable`, which the plugin keeps
  a still-valid key through; only the API server's verdict on the token
  is 400. The node principal's review on register answers 503 the same
  way instead of 403.

- **flint-s3-csi `stsSecret`: the installed generation re-offered with
  its expiration but OTHER keys is refused, not passed as unchanged**
  (2026-10-03, §4.4). "Unchanged" was judged on generation and
  expiration alone, so a controller that reused a generation with new
  keys had them neither installed nor refused. The state keeps a
  SHA-256 fingerprint of the installed key tuple (no key material) and
  the refusal says to mint under the next generation; a state written
  before the fingerprint existed is judged as before until its next
  install. Kind leg S31 gains the case (step 6; not run).

- **flint-s3-csi: a credential file is created at its mode, never
  chmod'ed after** (2026-10-03, §4.6). `write_files` wrote the tmp file
  under the umask and set 0600 afterwards; the gap was a readable key.
  Now `create_new` at the mode, and a leftover tmp from an interrupted
  write is replaced rather than inherited.

- **lean: a publish or sync ack no longer names too few conflicts, or
  none, when the conflict log rotates under it; and a touch whose fold
  failed is no longer lost to the next touch** (2026-10-03, review
  findings ack-7 and ack-10). The ack listed the records its operation
  produced by counting the log before and after. A second rotation drops
  the older generation whole, so an operation that produced as many
  records as that generation held was acked with no conflicts, and one
  that produced more lost the difference. The count now includes the
  dropped records, so it never goes down. Separately, a touch whose fold
  into the pending record failed mid-run (a transient write error) waited
  in staging until a restart, and the next touch's rename overwrote it,
  so the agent waiting on its nonce never got an ack. The stranded touch
  is now folded first, on every poll.

- **docs: four passthrough passages said what the code does not**
  (2026-10-03, found writing `s3csi/SECURITY.md`): the sts note's
  "CA-pinned client" (there is no pinning; plain http by default); the
  sharing design's §5 paragraph that had a refused member's refresh
  REMOVE the shared key (it stays, as §10 and the code say); the CSI
  design's §4.4 static row (the keys go to mount-s3's environment, not
  a profile file) and §3.6 uid order (the pod's attribute wins over the
  CR, as built).

- **docs: the `stsSecret` note told the controller's author to rotate four
  minutes before expiry; it is seven** (2026-10-03). The note's timing
  section and 1.57.0's changelog already said seven (the mounter asks for
  a replacement 300 s before expiry, and the republish that installs it
  can be 90 s away); the checklist in §8 still carried the earlier four.

- **flint-lite: a wake request from a writer whose clock runs a few
  seconds slow is no longer ignored, and the NFS proxy no longer leaves
  stale wake stamps** (2026-10-02). 1.57.0 counts a `requested-at` only
  when it is no older than the share's last idle transition, which
  compares the writer's clock with the operator's: a one-shot request
  (`kubectl annotate`, one `/wake` call) made just after a park by a
  clock 3 s slow was ignored. A request up to 5 s older now counts. The
  proxy no longer stamps a share that is already `Active`, which is
  where the stale stamps came from. Also: a `wake-intent` is dropped by
  every idle transition except a wake, so a warm or cold hint cannot
  reach a later boot; and the hub-gateway reads a share's pending wake
  by the operator's rule rather than the key's presence.

## [1.57.0] - 2026-10-02

flint-lite gets the NFS proxy: many hubs behind one port, idle by
default, hibernated shares parked as their CR alone, and a wake that
reaches the user in seconds. Beside it, the s3csi `stsSecret` mode and
the placed block cache, lean's immutable object handles, forge's sweep
and snapshot fixes, and the system suites on Chainsaw.

### Added

- **flint-lite: the NFS proxy — many hubs behind one port** (2026-09-27 →
  10-02, `docs/plans/flint-lite-nfs-proxy-design.md`). `flint-nfs-proxy`
  terminates NFSv4.1 sessions and routes each COMPOUND to the hub named by
  the instance id every hub filehandle already carries, so hubs stay one
  per share and the external surface is one LoadBalancer on 2049. Opt in
  with the operator chart's `nfsProxy.enabled`. The hubs gain two
  off-by-default switches the proxy turns on: a per-volume fsid
  (`FLINT_NFS_FSID_FROM_VOLUME`) and a stateid tag
  (`FLINT_NFS_STATEID_TAG`, assigned once per share as
  `status.stateidTag` by its own field manager) so filehandle-less
  TEST_STATEID/FREE_STATEID route. The proxy keeps each backend client's
  lease alive while its downstream client's is, re-attaches after a hub
  restart, carries a client reboot through as a new verifier, passes only
  `RECALLABLE_STATE_REVOKED` downstream (0x08/0x10/0x20 cost a client its
  locks on every other hub), and wakes a parked share by stamping
  `chert.us/requested-at`. Behind the proxy, shares idle by default
  (`nfsProxy.idleDefaults`: suspend 3600 s, hibernate 86400 s with a
  bucket; `spec.idle: {}` opts out), hibernation requires no client
  holding state (hub `nfs.liveStateHolders`, read after a full lease of
  uptime), and a hibernated share is parked as its CR alone. Real-kernel
  drills: step 3 14/14, step 4 kind 14/14, step 5 kind 19/19, revocation
  7/7. 20,000 hibernated shares parked in 905 s with the operator at
  ~19 KiB/share and the proxy at ~16 KiB/share. On AWS (i4i.xlarge, real
  flint-spdk) a flint-csi-node roll under 8 live fsync'd writers lost
  nothing; through the proxy, cross-node stat throughput is ~72% of
  direct and sequential I/O equal. Multi-volume hubs: decided, not built.
- **nfs-proxy: RPC-with-TLS mTLS, Istio ambient policy, and the client-node
  identity agent** (2026-09-29). With `nfsProxy.tls`, a connection must
  open with the RFC 9289 AUTH_TLS probe, a client certificate chained to
  `clientCa` is required, the certificate's URI SANs are the identity
  (`clients:` rules), and sessions and client ids are bound to it. The
  files reload every `reloadSecs`. `nfsProxy.istio` renders the proxy's
  capture bypass, STRICT PeerAuthentication and an L4 AuthorizationPolicy
  per hub namespace, HBONE in the hub NetworkPolicy, and an optional
  Gateway API TCPRoute (Istio 1.31 needs Gateway API ≥ v1.6). The new
  `flint-nfs-client` chart runs `flint-nfs-client-identity` on every
  client node: it keeps `/etc/flint/nfs-tls` equal to a cert-manager
  Secret, installs only a pair that validates, and reports kernel ≥ 6.5
  and tlshd readiness. Drills: mTLS 19/19 (the pre-2b proxy 13/19), Istio
  17/17, client identity 22/22.
- **flint-lite: hub requests drop to 20m / 100Mi** (2026-10-02), in the
  operator's render defaults and the standalone chart alike. Measured idle
  at ~65–103 MiB RSS and ~5 m CPU; 100m reserved 20× the use. Requests
  only, still no limit. The operator's own memory limit goes 512Mi → 1Gi.
- **CSI: the kind SPDK rig can use a real disk** (2026-10-02). Chart
  `kindMode.virtualDisk.device` (`%NODE%` names the node) opens a whole
  block device through uring and loads its lvstore on restart;
  `kindMode.interruptMode: false` for NVMe-oF TCP (SPDK's interrupt mode
  is PCIe-only, so every TCP attach failed with EOPNOTSUPP).

- **flint-s3-csi: `identity.mode: stsSecret`, a hard worker ceiling, and
  a `MounterDead` that repeats** (2026-10-02,
  `docs/plans/passthrough-sts-secret-mode.md`; the node half of what
  awc-docs PR #136 asks of an S3 FUSE node, assuming AWC adopts this
  driver). `stsSecret`: the pod's `nodePublishSecretRef` carries an
  EXPIRING credential plus a `generation` and an optional envelope
  (`namespace`, `serviceAccount`, `mount`); it is served over the worker's
  door like the broker's keys (nothing sensitive in mount-s3's env, which
  `static` cannot say) and on every republish a higher generation with at
  least 120 s left replaces `creds.json` in place — no remount, the same
  mount-s3 PID. A lower generation, the same generation with other
  contents, a near-dead candidate, an envelope naming another pod or a
  key outside the schema is refused and said once as `CredentialRefused`;
  an install is `CredentialReplaced`. The schema is PROVISIONAL until
  #136's envelope settles. `workers.maxPerNode` (`FLINT_S3CSI_MAX_WORKERS_PER_NODE`,
  off by default): counted at the API before every worker create; over
  it `ResourceExhausted` + `WorkerCapacity`. `MounterDead` now fires on
  every republish while the mounter is dead, not on the transition only.
  `spec.sharing.readOnly` is refused with `stsSecret` as with `static`.
  The republish match is exhaustive over the mode — `static` sat under a
  wildcard and was the one arm that never refreshed. The candidate probe
  the #136 reviewer asked for is DEFERRED: it belongs in the receiver
  that writes the Secret, or in the worker pod, not in the plugin (§6).
  The worker's door now logs one line per fetch with the expiration it
  served: until now nothing observed the MOUNTER re-reading a
  replacement — P8's oracle sampled the file the plugin wrote, which
  under a same-key backend cannot tell a re-fetch from none. S31 waits
  for that fetch. Kind (box): S31 21/21, S32 3/3, S33 6/6, S24 23/23
  (`s3csi/e2e/results/2026-10-02-kind-sts-secret/`). REAL bucket, REAL
  15-minute STS sessions (`s3csi/e2e/aws-sts-secret.sh` R1, 13/13): a
  rotated pod read every 5 s for 32 min across three session expiries
  with zero errors; an unrotated pod under the same CR failed 1 s after
  its session expired and never recovered; mount-s3 fetched each new
  generation from the door ~298 s before its predecessor expired, once —
  the CRT asks at T−300 s and takes what is there, so a controller must
  offer the next generation seven minutes before expiry (the note's
  rule, corrected from four). Torn down and verified.

- **flint-s3-csi: the placed block cache measured on an instance store —
  half the penalty, not none** (2026-10-01, step 4 of the sharing design's
  §11; `s3csi/e2e/results/2026-10-01-ec2-step4/`). On trove `s3a`
  (i4i.large, the 435.9 GiB instance store mounted on every node by the
  drill standing in for the platform, real S3) M1 ran three arms: no
  cache, the 768 MiB cache on the scratch emptyDir, the same CR with the
  cache placed through `workers.cacheHostPath`. The emptyDir control
  reproduced campaign 3 to the second (6 GiB: 49 s cold and warm against
  13–15 s uncached, `CacheOnRootDisk` on every pod). Placed, the same set
  took **23 s — twice as fast as the root disk and still 1.7× slower than
  no cache**, no note, 772 MiB on the device, the root empty after each
  worker. `dd` on the node says why: the i4i.large's one instance-store
  slice writes 263–299 MiB/s and reads 335–390, the gp3 root 139 and 125,
  and the node reads S3 uncached at 410–470 MiB/s — the device is slower
  than S3 both ways, and 6 GiB at its write rate is 23 s. §11's "on NVMe,
  always" is withdrawn: a placed cache is cheaper to miss, not free, by
  the device's write bandwidth, which the operator measures; the sizing
  rule — a cache for a working set that fits — stands placed or not, and
  the values text, the CRD, `MountSpec`'s doc and the plugin's comment now
  say so. The 512 MiB set's 2× warm win is the page cache on either disk.
  M2 with the cache placed: one shared mounter under four readers of 6 GiB
  went from 97 s (emptyDir) to 60 s; the same mounter with no cache at
  all — the control the first pass lacked — did it in 43 s with the worker
  peaking at 597 MiB against 1029–1034 with a cache, so for a set larger
  than the cache the cache costs 1.4× placed and 2.3× on the emptyDir
  under concurrent readers too, and those 1 GiB peaks were the cache's
  page charge. S24 + S30 on the same real nodes: **52 ok, 0 bad**, S30's
  note firing by the devices for a root on the node's own disk. Drill:
  `aws-measure.sh` mounts the
  instance store (found by model, never by `/dev` name) and gains the
  `placed` arms, a no-cache shared control, `RUN_M1`/`M2_ARMS` knobs and
  a note column counted after the reads; `run-legs.sh SUITE=…` runs
  another suite's legs; `measure-tenants.yaml` names `big-shared-nocache`.
- **s3csi drill: P8's rotation oracle counts expirations, not keys**
  (2026-10-01). The soak rewritten after campaign 3 counted distinct
  `AccessKeyId`s in the soak worker's `creds.json`; the rig's broker runs
  `backend=static`, which hands out ONE key set with a synthetic
  per-exchange `Expiration` (`broker.rs`), so the count read 1 by
  construction on its first real run (360 reads / 1829 s, zero errors,
  broker issued 14 → 273) and the leg said BAD of a product that had
  rotated. The sampler now records the expiration beside the key, the
  oracle is ≥10 distinct expirations — fresh from every exchange on every
  backend — and the key count is a note. Re-run on s3a: **3 ok, 0 bad** —
  360 reads over 1829 s with zero errors, 25 distinct expirations over one
  static key, broker issued 15 → 189.
- **flint-s3-csi: the plugin says where a block cache landed —
  `CacheOnRootDisk`** (2026-10-01, step 3 of the sharing design's §11).
  At every publish that runs with a cache the plugin logs `block cache
  device`: the cache directory's device as `major:minor` beside the kubelet
  root's. When the two are the same disk the tenant pod gets a Normal event
  `CacheOnRootDisk` naming the CR, the cache size and where it sits — on
  the scratch emptyDir that is always (it lives under the kubelet root, the
  node's root disk), and the note says to size the cache for a set that
  fits or place it with `workers.cacheHostPath`; on a placement it fires
  only when the operator pointed the knob at a directory on the node's own
  disk rather than a faster device, and says so with the directory. A note,
  not a refusal: the operator who reads it knows what M1 says (6 GiB
  through 768 MiB on a gp3 root: 48 s, against 10 s uncached). Once per
  publish, never on a republish; a shared class's members each get it.
  S24's control (an emptyDir cache) asserts the note and S24's main arm its
  absence; S30 follows the devices — on kind the placed root shares the
  node's `/var`, so the note fires and names the directory, and on an
  instance store it must be absent. Run on kind 2026-10-01 with S24: 52 ok,
  0 bad (`s3csi/e2e/results/2026-10-01-kind-s24-s30/legs-S24-S30-step3.log`).

- **flint-s3-csi: `workers.cacheHostPath` places the block cache on a device
  of the operator's choosing** (2026-09-30, step 2 of the sharing design's
  §11). Set to a directory mounted on every node — the instance store, e.g.
  `/mnt/nvme/flint-s3-cache` — and every worker that runs with a cache gets
  a PRIVATE subdirectory of it, `<root>/<worker-name>`, made 0700 for the
  worker's uid by the plugin before the pod and removed after the mounter's
  own exit (F72's order), as a hostPath at `/tmp` in place of the `scratch`
  emptyDir. The mounter's argv is unchanged (`--cache /tmp`), so the class
  key does not depend on where the cache lives; a hostPath has no
  `sizeLimit`, so `--max-cache-size` is the bound. With the cache placed, a
  sharing CR that names no `spec.cache` gets one of `workers.cacheSizeMib`
  (default 4096) there — the default step 1 withdrew from the emptyDir,
  back where the disk under it is the operator's, chosen and measured by
  them (`MountSpec::with_placed_default_cache`; step 4 below found an
  i4i.large's instance store SLOWER than S3, so "at least as fast" is the
  operator's to check, and the cache is for a set that fits placed or
  not); unplaced, nothing gets a cache it did not ask for. The plugin mounts the root as a hostPath of
  type Directory — a node without the device FAILS the plugin pod loudly
  (`hostPath type check failed`) instead of kubelet creating the directory
  on the root disk and the cache landing where §11 says it must not — and
  refuses to start if the path is not a directory; the chart refuses a
  relative path or a zero size at render time; the workers' admission
  policy admits a hostPath under the root as the only other prefix besides
  the plugin's volumes directory. A directory left by a worker of the same
  name (its plugin died between the pod's delete and the removal) is
  emptied before the next create, and at startup the plugin removes
  `s3w-*` directories under the root that no record names, leaving
  anything else there alone. Both records (`VolumeState`, `SharedMount`)
  carry `cacheDir`; older records load with none. Kind leg S30 (the
  placement, both per-pod controls, the removal, the leftover, the sweep,
  the loud failure, the render-time refusals) run on kind 2026-10-01 with
  S24: 46 ok, 0 bad (`s3csi/e2e/results/2026-10-01-kind-s24-s30/`).
  Mounting the device is the platform's job, not the chart's (on trove
  nodes, `nvme1n1`).

- **flint-s3-csi: the mounter's memory target follows the worker's limit;
  a shared mounter gets its own resources; the worker images are pulled
  before the first mount** (2026-09-30, the passthrough design review's
  findings 1 and 3). The plugin now passes mount-s3 `--memory-target` at two
  thirds of `workers.resources.limits.memory` (682 MiB at the chart's 1Gi;
  `passthrough::mounter::memory_target_mib`). Left alone, Mountpoint 1.24
  targets 95% of the cgroup limit — "not a guaranteed limit", by its own help
  text — which at 1Gi leaves ~50 MiB for its heap, cache index and TLS
  buffers, and an OOM-killed mounter is a dead mount for its tenant, or under
  `spec.sharing.readOnly` for every member of the class. The binary refuses a
  target below 512 MiB, so the chart refuses a limit below 512Mi at render
  time (`flint-s3-csi.quantityMiB`); a CR naming its own `--memory-target` in
  `mountOptions` keeps it. `workers.sharedResources`
  (FLINT_S3CSI_SHARED_WORKER_RESOURCES) sizes a shared read-only mounter apart
  from per-pod workers — one limit and one prefetch budget serve every member
  — and defaults to `workers.resources`. `workers.prepull` adds init
  containers to the node DaemonSet that pull the passthrough worker image
  (and, opt-in, the lean one) before the plugin registers: the first mount on
  a fresh node used to pay for the pull inside NodePublishVolume, 45 s per
  attempt under kubelet's growing backoff. The init containers run the
  worker's `await-release` verb with a zero budget, which exits 0 at once in
  every image that carries the preStop hook, so no image needs rebuilding for
  it. The values.yaml claim that mount-s3 "sizes its prefetch against machine
  RAM, not the cgroup" was true of older releases and false for the pinned
  1.24.0; corrected. Kind-rig legs S25-S29 (`s3csi/e2e/run-s3csi.sh`) pin
  each of the five fixes; run on the box 2026-09-30, 77 ok over two runs
  (`s3csi/e2e/results/2026-09-30-kind-box-review-fixes/`), with S23/S24 as
  regression. The drill gained `chart_up` (one --set list for setup and
  the legs), `fx_doc` (one fixture document), `worker_argv`, and a
  `plugin_log` that strips the plugin's ANSI colour.

- **flint-passthrough: one mounter per node for a CR's read-only consumers
  (`spec.sharing.readOnly`)** (2026-09-29, opt-in, off by default; design of
  record `docs/plans/passthrough-read-only-mount-sharing.md`). Every pod used
  to get its own mount-s3 worker, FUSE mount, block cache and connection pool
  — N readers of one dataset on one node fetched it N times. With the knob,
  pods whose effective access is read (the CR's `readOnly`, an SA in
  `readOnlyServiceAccounts`, or the pod's own `readOnly: true`) with the same
  effective uid/gid share one worker per node; each pod's volume is a bind of
  its FUSE source, and the mounter comes down when the LAST member leaves.
  Members keep their own registration, nonce and token and exchange their own
  credential into the shared worker (the freshest key wins), so the broker
  still logs one registration and one exchange per pod; the door token stays
  the creator's. Only a credential that is a function of the CR alone may be
  shared: ambient, or the broker on an `sts` or `static` backend (read from
  `/v1/status`); a `rest` backend, an unreadable broker, a read-write consumer
  and `identity.mode static` each keep a mounter per pod, with the reason
  logged (`static` with the knob is refused by the CR validation). A CR edited
  under running members is a NEW class for new members (the argv is in the
  key). The trade is on the CRD field: one mounter's death strands every
  member; one memory limit and prefetch budget serve them all; and a member's
  grant cannot be revoked on its own before its pod exits, since every member
  holds identical authority. What sharing buys is the block cache and the
  connection pool, not the kernel page cache: mount-s3 1.24.0 never sets
  `FOPEN_KEEP_CACHE`, so the kernel drops a file's pages at every open and a
  shared mount's page cache serves only concurrent readers. Kind-rig legs
  S23/S24 written, NOT RUN. The worker pod carries `chert.us/shared-mount`
  (the class, readable); its volume-id annotation is the class hash. A
  sharing CR that names no `spec.cache` got the block cache by default —
  three quarters of `workers.scratchSize` (768 MiB at the chart's 1Gi) —
  for one day; measured on EC2 on 2026-09-30, that default is a 5×
  regression on the disk it lands on, and it is withdrawn (Changed, below).

- **pNFS MDS / lite hub: the export's `access:` list is enforced** (2026-09-29,
  `nfs::export_access`, F70's second follow-on). Every config carried
  `access: [{network: 0.0.0.0/0, permissions: rw}]` and the server read none
  of it. Now each entry is a CIDR (or bare address) with `ro` or `rw`; the
  most specific network containing a client's address decides (a tie goes to
  the first listed); `permissions: ro` makes that client's connections
  read-only (`NFS4ERR_ROFS` to every mutating op, no write bits from ACCESS —
  exactly the export-wide `ro`), and a client outside EVERY listed network is
  refused at PUTROOTFH/PUTFH with `NFS4ERR_ACCESS` (its mount fails with
  EACCES; session ops are still served). An empty or absent list restricts
  nothing; a `/0` network matches every peer of either IP family, so the
  shipped catch-all keeps serving IPv6 pods. Decided once per connection from
  the accepted peer address, in the connection handler both servers share,
  for AUTH_SYS and RPCSEC_GSS alike. A bad entry refuses startup naming the
  export and the entry. Checked: the decision table; the config reader; the
  dispatcher through the per-connection entry point; an MDS built from a real
  YAML config; and the wiring over a real loopback TCP connection through the
  production handler (127.0.0.1 refused against `10.0.0.0/8`, served against
  `127.0.0.0/8`; a `127.0.0.1/32 ro` entry answers ROFS to REMOVE). NOT run
  on a cluster. See `docs/f70-rox-export-is-not-enforced-server-side.md`.
- **CSI node: a reader-only access mode mounts `ro`** (2026-09-29).
  `NodePublishVolume` used to read only kubelet's `readonly` bit, which comes
  from the pod spec; it now also reads the volume capability's access mode
  (`MULTI_NODE_READER_ONLY`, `SINGLE_NODE_READER_ONLY` — modes the CSI spec
  says can only be published read-only), so a `ReadOnlyMany` PV whose pod
  forgot `readOnly: true` still mounts `ro` and `open(2)` for write fails on
  the client with EROFS (`mount_opts::publish_is_read_only`, tested). The
  server enforces ROX regardless (F70); this is the client's half. It also
  means `rox-multi-pod` step 07 can no longer observe the server fence through
  a CSI mount — a direct-mount leg is needed for that (not written).
- **Charts: `pnfs.server.readOnly` (flint-csi-driver-chart) and `readOnly`
  (flint-lite-chart)** (2026-09-29) render `options: [ro, sync,
  no_subtree_check]` and `permissions: ro` into the server config instead of
  the hard-coded `rw`; rendered both ways with `helm template`. The lite
  chart's config is in `checksum/config`, so flipping rolls the hub; the pNFS
  chart has no config checksum, so the MDS pods must be restarted (said in
  `values.yaml`). The DS template's export block is unchanged: the DS never
  reads its `exports`.
- **FlintShare `spec.readOnly`: a read-only hub from the CR** (2026-09-28,
  CRD schema version 7). The lite operator renders `options: [ro, sync,
  no_subtree_check]` (and `permissions: ro`) for the export, which the
  server's `ExportConfig::read_only()` reads at boot, so the hub answers
  `NFS4ERR_ROFS` to every mutating op whatever a client mounted with; false
  and absent render the shipped `rw` shape unchanged. The export line is
  part of the rollout checksum, so flipping the field rolls the hub (a knob
  that does not roll the hub does nothing until an unrelated restart).
  Checked: the render for true/false/absent parsed back through the
  server's reader; the checksum moves on the toggle and not between false
  and absent; the shipped `crds/flintshares.yaml` is now pinned to the
  generator at `cargo test` time too (`the_shipped_crd_is_what_this_binary_would_install`,
  seen failing on the stale file first), not only at the release gate.
  NOT run on a cluster. Docs: `docs/flint-lite-operator.md` "Read-only
  shares".
- **pNFS MDS / lite hub: `ro` in an export's `options` makes the export
  read-only** (2026-09-28, F70's follow-on). `ExportConfig.options` was carried
  in every config (`[rw, sync, no_subtree_check]`) and read nowhere.
  `ExportConfig::read_only()` now reads it exports(5)-style — `ro` ⇒ read-only,
  `rw` or neither ⇒ read-write, other knfsd options ignored as before — and
  `MetadataServer::new` hands the answer to `CompoundDispatcher::with_read_only`,
  so every mutating op answers `NFS4ERR_ROFS` (see F70 under Fixed). An export
  naming both `ro` and `rw` refuses to start, like standalone+dataServers.
  Checked: the reader's table; a standalone MDS built from a real YAML config
  with `[ro, sync, no_subtree_check]` refuses REMOVE and the file stays, while
  the shipped `[rw, sync, no_subtree_check]` shape performs it; `[ro, rw]` does
  not construct. Nothing renders `ro` yet: the chart's MDS template and the lite
  operator hard-code `rw`, so a read-only hub still needs a knob.

- **lean: immutable object handles — the store type, the syncer's commit
  section and the gateway's verbs (H6's structural fix, tranches 1, 3 and 4
  of `docs/plans/flint-lean-immutable-objects-design.md`; NOT the drills).**
  Every write lands at a HANDLE nobody else writes (`files/<path>@<flush>`),
  the manifest cites handles, and a handle a landed document stopped citing
  is collected unconditionally in one batch (`ObjectStore::delete_many`:
  `DeleteObjects` on S3, one request per thousand keys) — no HEAD, no
  If-Match, no fence, no collector that gives way. The upload's 412/404
  arms, the park, adopt-own by flush id, `hitl_may_overwrite`, the
  HEAD-guarded delete, the collector-off leak, the rename by copy and the
  tracked-orphan sweep are gone with the slot. In their place: the commit
  re-reads its own uploads and withholds what a peer's orphan sweep took
  (R4, the sweep runs inside the commit section when due); the commit
  surfaces, by a server-side copy and a record, what it publishes over and
  never integrated (R7); a citation repair cites the baseline's handle and
  is void when the document cites it at another path this install keeps
  (R2); a rename takes the source's pending entry with the citation it
  moves, and a removal one writer refused still moves the named version
  out of another tree that holds it clean at the source — one handle, one
  name (L-117: the model's rename world and then the new core model,
  `lean/formal/LeanCore.tla`, on the code after it was built); a citation
  repair yields to a later UI write the document already cites (L-118, the
  rename world's eighth run); a refused rename's destination stays PENDING
  in the cell until its source leaves, instead of being dropped as gone
  when its adopter commits first (L-119, the tenth run: the rule is in
  both models, gated by `PendingAdoptionStays` with its mutation world and
  reachability probe in each); a
  gateway entry is judged against the citation the gateway saw
  (live, superseded, or a preserved conflict; class 5); a rename is a
  citation move (R6); an outside writer's object at the bare path is
  copied to a handle and tracked (R5); the checkout re-resolves the pointer
  when a handle it was fetching was collected under a moved pointer; the
  gateway judges the caller's precondition again at the cell's CAS (L-48).
  A parked path keeps its citation — nothing of that barrier lands there,
  its declared delete included — and the scan gives an agent's re-created
  file precedence over the removal that named the file it replaced; both
  were already true of the code, and the core model's two-path world found
  that deleting either one cites ONE handle at BOTH names (the new test
  `a_rename_whose_parked_source_keeps_its_citation_does_not_cite_one_handle_twice`
  pins it, and fails with exactly that message when the line is removed).
  The syncer battery is 244 green and the gateway's 56; twenty-five
  same-key tests are retired and the design doc's §3.1 names what stands in
  each place. Uncommitted; the live drill on the three stores is next.
- **lean formal: the core model, the refinement, and the protocol on one
  page.** `lean/formal/LeanCore.tla` is the handles protocol as it ships,
  once, with no arms — the objects and the rules, one action each — with
  invariants written over state (every citation names a live handle; one
  handle is never cited under two names; an acknowledged handle that is
  gone is accounted for by something in the state that names it), each rule
  a constant whose mutation world violates the invariant it holds up — the
  shipped world, ten mutations and four reachability probes, all in the
  gate since 2026-09-20. `lean/formal/LeanRefine.tla` maps the history
  model's shipped worlds onto it and TLC checks the refinement (the queue
  and probe worlds are in the gate). Its
  first run found two rules the code lacked (L-117's final form) and the
  consume-dirty sentinel the model had never carried. `lean/PROTOCOL.md` is
  the page written from it. `SAFETY.md` §3.1 now says, per promise, what is
  certified on the shipped shape, what the core states, and what nothing
  checks; three gated-lane invariants are retired (H9) and the
  no-resurrection claim is an action property instead of a tautology.
- **lean formal: the immutable-object-handles design, modelled before its
  code.** `docs/plans/flint-lean-immutable-objects-design.md` is the
  structural fix for review finding H6 (a multi-writer checkout that adopts a
  peer's mid-barrier uploads path by path): every write lands at a handle
  nobody else writes, the manifest cites handles, and a handle a landed
  document cites is never overwritten. `LeanSubtree.tla` gained the
  `ImmutableObjects` arm (with `RetirePerPath`, `SweepSparesTracked`,
  `SweepUnderLease`, `CommitSurfacesForeign`): the slot is frozen,
  `versions[p]` is the set of live handles, and `UploadIO`/`HitlWriteIO`/
  `HitlRenameIO`/`VerifyUploads`/`GCCollect`/`SweepOrphan` replace the
  shipped same-key arms. Twenty-one gate runs (EXPECT 162): the design's
  rules each refuted by a mutation, six known-bad shapes of the classes it
  retires (F1/L-10, F2/L-11, F8/L-16, H1/L-105, C2/L-104, finding 10/H6) run
  under handles and holding, five probes. The arm corrected the design four
  times before any code (the orphan rule, the retirement of an integrated UI
  write, a rename onto an in-flight create, and the commit surfacing what it
  publishes over — the slot's 412 arm, taken at the CAS, found by the
  HitlOverAny world at depth 18) and withdrew one of its own refutations: the
  first per-path-retirement trace had the collector reading the seed
  generation's NUMBER as one handle at every path; a handle is a name, and
  the refutation now goes through the rename it was written about —
  `lean/formal/README.md` "Immutable object handles".
  Not the code's shape: IMPL is unchanged, and the shipped claim is the other
  141 runs. Fetch-by-bare-path is relaxed everywhere by decision, one
  realisation (fresh keys) is to be built.
- **lean formal: the 2026-09-19 review's final pipeline** — gate 141/141
  green on the fixed module, trace validation ok, and the census control arm
  identical to the 2026-09-18 baseline on all seven shipped-shape worlds
  (`lean/formal/results/2026-09-19-review-final/`). Its first attempt caught
  a view-soundness gap in the same evening's H4 arm: `gh.removalOverreach`
  was read by an invariant but dropped from `StrictGh`; the census self-test
  refused the gate, the field is now kept, and the two removal worlds re-ran
  under the sound view with unchanged counts.

### Changed

- **flint-lite: a wake reaches the user in seconds** (2026-10-02). From
  hibernate ~6–7 s, down from ~27 s; from suspend ~3 s, down from ~13 s.
  Hub startup and readiness probes check every second (`startupProbe`
  `failureThreshold` is now `startupFailureThreshold × 10` at
  `periodSeconds: 1`, the same 10-minute budget), and the proxy holds a
  compound for a waking hub (`nfsProxy.wakeHoldSecs`, default 20) instead
  of answering NFS4ERR_DELAY at once.
- **flint-lite-operator: noderoll is removed** (2026-10-02). It restarted a
  hub after its node's spdk-tgt restarted, for a v1.14-era driver; a real
  flint-csi-node roll now costs a ~5 s fsync stall and loses nothing, and
  noderoll could never fire on the real chart (it read containerStatuses;
  spdk-tgt is a native sidecar). The chart's `restartOnTgtRestart` is gone.
- **flint-lite-operator: its own watch backoff** (2026-10-02). kube's
  Controller pauses every watch behind one backoff; at 10,000 shares an
  apiserver restart left the operator deaf for ~4 minutes. It now backs
  off from 100 ms to a 5 s cap: every re-list by +29 s. Watch errors log
  their whole error chain.
- **Every system suite is Chainsaw, and the nfs-only suite gates CI**
  (2026-10-02, `tests/system/`). kuttl is gone. The conversion found tests
  that could not fail — `$patch: delete` deleted nothing on kuttl ≥ 0.15,
  `--ignore-not-found` "asserted" absence, rwo-pvc-migration's reader
  could land on the writer's node — and fixed them. The
  `system-chainsaw` workflow builds the driver as published and runs the
  nfs-only suite on a 3-node kind cluster (4/4). The SPDK suites ran on
  real nodes (i4i.large): standard 8/8, clean-shutdown, replica-rebuild,
  nfs-only 4/4 (`tests/system/results/2026-10-02-aws-spdk/`).
- **release.sh refuses a chart whose image, as published, lacks a binary
  the chart execs** (2026-09-30). The recipe grep said only that the NEXT
  build would carry it. `flint-nfs-client` is now published (scope `all`).
- `formal-lean.yml` is no longer a CI workflow; the lean model gate runs
  on the box.

- **forge: a batch names the packs its accepted pushes NEED, read off
  git; the per-push pack records are gone** (2026-10-02, the "needed
  packs" simplification of 2026-09-26, modelled as `ForgeSyncNeeded` and
  `ForgeSyncRewind`). `pre-receive` used to write each push's quarantine
  pack names best effort, and a lost record fell back to naming the whole
  directory — refused pushes' residue included, pinned for good by strict
  coverage (and once, batch-wide, named neither: review 2026-09-23). Now
  `batch::needed_packs` walks the objects the accepted tips reach and the
  snapshot's refs do not, and names the packs holding them: the unnamed
  packs first, then the named ones, a pack retention holds last (so a
  re-push after a rewind never re-names what a fold superseded). An
  object in no pack FAILS the batch: before, a tip whose objects were
  loose was told ok with nothing uploaded. `FLINT_FORGE_NAME_ACCEPTED_SET`
  stays as the control (off: name the directory). Tests:
  `a_refused_pushs_residue_is_never_named_beside_an_accepted_push`,
  `an_accepted_tip_in_no_pack_fails_the_batch` (both fail as shipped),
  `a_re_push_the_roll_up_already_holds_names_no_retained_pack`; each
  guard mutated, its test fails.

- **flint-s3-csi: the broker arm refreshes at 420 s before expiry, not
  270** (2026-10-02, `BROKER_REFRESH_SECS` in `s3csi/node.rs`). Measured
  against real STS sessions: mount-s3's credential provider asks the
  worker's door again exactly 300 s before the key it holds expires, once,
  and takes what is there; it asks again only once that key has expired,
  then on every request. At 270 the plugin wrote the new key AFTER that
  ask, so the mounter learned of it only at the old key's expiry, on the
  first request after it — zero errors in P8, no margin. At 420 the new
  key is in `creds.json` before the ask (the republish that writes it can
  be ~90 s away). Lifetimes of 420 s or less refresh every republish, as
  before. P8 to be re-run with the door log as its oracle.

- **flint-s3-csi: a sharing CR that names no `spec.cache` gets NO block
  cache** (2026-09-30, step 1 of the sharing design's §11). The default the
  2026-09-29 sharing knob added — three quarters of `workers.scratchSize`,
  768 MiB at the chart's 1Gi, applied at publish — was measured on EC2 the
  next day AS DEPLOYED: the worker's `scratch` emptyDir sits on the node's
  root volume, a gp3 at 125 MiB/s on trove's i4i.large nodes and on EKS
  managed node groups alike, and Mountpoint writes every fetched block to
  the cache directory on the read path. A 6 GiB set read through the 768 MiB
  cache took 48 s cold AND warm where no cache took 10 s — 6 GiB at
  125 MiB/s, to the second — because a scan larger than the cache evicts
  all of itself and pays the disk again; the 512 MiB set that fit warmed
  2.5× faster (`s3csi/e2e/results/2026-09-30-ec2-campaign-3/`, M1). A
  default that is a 5× regression for every working set larger than it, on
  the platforms this driver targets, is withdrawn: the plugin defaults
  nothing (`MountSpec::with_default_cache` and `default_shared_cache_mib`
  removed), logs `sharing: no block cache` at a shared publish that named
  none, and a CR asks with `cache: { enabled: true, maxSizeMib: N }` for a
  set that fits in N — the CRD's `cache` and `sharing` descriptions, the
  values text and the design (§10, §11) say so and say why. The class key's
  shape is unchanged: the argv carries the cache flags when a CR names
  them. S24 now asserts the shared mounter's argv carries no `--cache` and
  its `/tmp` holds no cache directory after the reads, and as its control
  recreates shared-c's class against the CR with a 256 MiB cache named and
  checks the flags and a populated cache directory (kind 2026-10-01: 46 ok
  with S30, `s3csi/e2e/results/2026-10-01-kind-s24-s30/`). The M2
  fixtures name the 768 MiB cache they were measured with. Placing the cache
  on a device faster than S3 (`workers.cacheHostPath`, §11 steps 2–4) is
  the follow-up; until then the truthful default is off.

- **flint-s3-csi: worker requests drop to 10m/64Mi, and a worker kubelet
  cannot admit is named** (2026-09-30, finding 2). The plugin places a worker
  with `spec.nodeName` set, so the scheduler reserves no room for it and
  kubelet admits it against the node's allocatable; on a full node the worker
  went `Failed` (OutOfmemory, OutOfcpu, OutOfpods), the publish answered
  FailedPrecondition, cleanup deleted it, and kubelet retried the same thing
  for the life of the tenant pod — which, already bound to the node, is never
  rescheduled. The refusal now raises a `WorkerNotAdmitted` Warning on the
  tenant naming the node, the reason, the worker's requests and what frees
  it (`worker::admission_refused`, `S3Node::worker_refused`, lean included);
  requests are what admission checks, and mount-s3 idles well under 64Mi, so
  they are small and the limit does the bounding. values.yaml and NOTES.txt
  say that one worker per mounted pod counts against the node's `maxPods`.

- **The s3csi kind rig runs RustFS** (2026-09-29, `s3csi/e2e/rig.yaml`).
  MinIO's public images went away that day — quay.io answers 401 to everyone,
  Docker Hub's `minio/*` is denied, dl.min.io is 410 — so the rig's store is
  `rustfs/rustfs` behind the Service still named `minio` (every fixture
  addresses `minio.flint-system.svc:9000`), and `mc` comes from Chainguard's
  `minio-client:latest-dev`. The lean rigs still name `minio/minio` and are
  broken the same way; not touched here. `run-legs.sh` runs a chosen subset
  of the drill's legs against a rig `setup` built. S23 (F72) shapes the
  worker's egress in the pod's own netns — the first cut resolved the pid by
  grepping crictl's JSON, took `"pid": 1`, and shaped the kind NODE instead —
  and refuses to run unshaped, because unshaped it cannot fail.

- **An export's `access:` list is no longer decorative** (2026-09-29). A
  client outside every listed network used to get read-write access; it is
  now refused (`NFS4ERR_ACCESS` at PUTROOTFH/PUTFH), and a `permissions: ro`
  network is now read-only. Every shipped config (both charts, the lite
  operator, the lima fixtures) renders `0.0.0.0/0 rw`, which changes nothing
  for any peer of either IP family; a hand-written list such as the example
  config's `10.0.0.0/8 rw` now means what it says. `permissions` must be `ro`
  or `rw` and `network` a CIDR or address, or the server refuses to start.

### Fixed

- **flint-lite-operator: a wake request left over from the previous wake
  no longer aborts the next hibernation, wakes a parked share right after
  it parks, or keeps a hibernated share's disk forever** (2026-10-02). The
  proxy re-asks every 5 s while a hub starts, so a request can land after
  the operator honoured the wake; read as presence, it did all three. The
  operator ignores a request older than the share's last idle transition.
- **flint-lite-operator: a live share's apply no longer re-triggers
  itself** (2026-10-02). Each apply stamped `render-verified-at` with the
  current time, so every live share reconciled about every 2 s and the
  apiserver saw ~180 req/s at any fleet size. The stamp now advances only
  when stale: 20 live + 200 parked, 177 → 4.8 req/s, operator CPU
  151 m → 0 m.
- **nfs-proxy: expired downstream clients are reaped on a 1 s timer, not
  per compound** (2026-10-01). The per-compound scan walked every lease,
  i.e. every client node, on every operation: 5.5% of the proxy's CPU
  with one client, 0.01% after.
- **nfs-only: emptyDir-backed volumes are served again, and an RWO one can
  detach** (2026-10-02). F30's volume marker refused every emptyDir
  volume (the server exited 57 at first boot); the controller now passes
  `--fresh-backing` for that backend only and the server stamps a wholly
  empty export. NodeUnstage of an RWO emptyDir volume ran the SPDK
  teardown on a node with no SPDK, failed forever, and the pod could not
  move nodes (Multi-Attach); it now unmounts only.
- **lite: a client that replaces a file it holds open had its writes land
  in the replaced inode** (2026-09-18). `write()` and `fsync()` returned
  success and the file at the path stayed empty. The fd cache is keyed on
  the inode the path names now, and REMOVE and RENAME evict.
- **lite: a stateid for one file could read and write another**
  (2026-09-18). READ and WRITE now refuse a stateid whose file is not the
  current filehandle's, as knfsd's `nfs4_check_fh` does. SETATTR, LOCK
  and LOCKU are not covered yet.
- **nfs: a lock stateid is freeable after its last unlock, and an open
  survives a restart whole** (2026-09-27). FREE_STATEID answered
  LOCKS_HELD for every lock stateid, so every unmount's DESTROY_CLIENTID
  was CLIENTID_BUSY; after a restart no restored open could be CLOSEd,
  upgraded or downgraded, or enforced share-deny.
- **nfs: `cp -a` from one flint mount to another no longer fails with EIO**
  (2026-09-29, D3). The server advertised FATTR4_ACL and refused to set it;
  ACL, and MAXFILESIZE, are no longer advertised, and RAWDEV is answered.
- **nfs: a LOOKUPP result carries LOOKUPP's opcode** (2026-09-28). It
  carried LOOKUP's, which the Linux client refuses to decode.
- **CSI: disk discovery never takes a disk the host is using** (F73,
  2026-09-26). An O_EXCL probe skips any disk the host holds; kind mode
  turns discovery off.

- **forge: a deposed holder's sweep deleted a pack its successor had just
  named** (2026-10-02, lesser finding 5 of the 2026-09-23 review, found by
  flint-27, modelled in `formal/pending/forge-sweep-window`). The orphan
  sweep and the ledger sweep read the snapshot once per pass, then per key
  HEAD and later DELETE. A holder deposed in between still deleted the
  key, while its successor had accepted a retried push, whose pack has the
  same content-derived name, re-uploaded it and named it: the snapshot
  then named a pack the bucket no longer held. A per-delete snapshot
  re-check does not close it (`ForgeSyncSweepWindowRetryRechecks` still
  fails); only the lease holder deleting does. Both sweeps now renew the
  lease before every DELETE: a deposed holder is fenced, a live one
  restarts every challenger's count. Tests
  `a_deposed_sweepers_delete_never_takes_a_pack_its_successor_named` and
  `a_deposed_ledger_sweep_never_takes_a_pack_its_successor_named`, each
  failing as shipped.

- **s3csi drill: legs S14, S20 and S21 restated for the per-barrier publish
  fence; S24, S25 and S27 read the plugin and the node they run on; S23
  gets `tc` and an else branch; S17 reports an inconclusive run as such;
  `setup` waits out a terminating namespace**
  (2026-09-30). The first full single-suite run on a real cluster since the
  per-barrier fence (b50c2faf, 2026-09-13) — trove `s3a`, 3 × i4i.large,
  RustFS in-cluster — came back 223 ok, 17 bad, none of it the product: S14
  and S20 froze a holder and applied a second pod, the lifetime lease's
  shape, and under a fence held only inside a commit section they observed
  an inert cell (the 09-17 kind run had already recorded S14 as UNKNOWN);
  S21 asserted a lease renewal between barriers; S24/S25 asserted plugin-log
  lines written by a pod the DaemonSet had since rolled away. S14 now
  stages each claim verdict by writing the cell (`lcell_stage`) and
  observes it through one triggered publish (`lpublish`) — released: on
  sight, no rotation; held by a stranger: 63 s and a rotation; reserved for
  a stranger: 22 s, no rotation; held by this pod's previous container:
  released at the restart. S20 stages the exited syncer with SIGTERM, sees
  it relaunched by a republish, then deletes the tenant against a fence the
  rig keeps live: the drain stands, kubelet kills the worker at the derived
  grace, and the tree — an ext4 image under `workers.quota=true` — is
  preserved with the uncited file inside. Re-run of the touched legs 100 ok
  / 1 bad (the image read, then fixed); the full suite on the fixed drill
  258 ok / 4 bad, all rig: S17's timing window closes on a fast cluster
  (now INCONCLUSIVE, S17f pins it), S23 found no `tc` on Amazon Linux
  2023 (installed where dnf is; a missing writer is a BAD, not a silent
  skip), S27 started its worker from the node's image cache (the node's
  reference is dropped first, by name). Re-run of S23 and S27: 18 ok / 0 bad
  (`s3csi/e2e/results/2026-09-30-ec2-campaign-3/`).

- **flint-s3-csi: a worker still coming up at the publish deadline is kept
  for the retry, not deleted** (2026-09-30, finding 3). `NodePublishVolume`
  waits 45 s for the worker to run; at the deadline it cleaned up — deleting
  the Pending pod — and answered Unavailable, so kubelet's retry created it
  again and waited again, under a backoff growing toward two minutes, while
  containerd's pull carried on regardless. The volume now goes to phase
  `worker-pending` and the retry resumes from the top, where `worker::ensure`
  adopts the live namesake (`PublishedAction::ResumeWorker`); a shared class
  whose create never reached its launch is resumed the same way rather than
  replaced (`worker::alive`). A pending worker found at plugin startup is
  cleaned up as before, and a never-Running worker skips the F72 quiesce
  wait it has no mounter for.

- **flint-s3-csi: a sharing CR no longer degrades silently to a mounter per
  pod** (2026-09-30, finding 4). When the broker's `/v1/status` could not be
  read at publish, `sharing_decision` answered "own mounter" with a log line,
  and the pod kept that mounter — no shared cache, no shared connection pool
  — for its whole life. An unreadable broker is now `Sharing::Retry`: the
  publish answers Unavailable and kubelet retries (the credential exchange
  would have failed on the same outage anyway). The cases that genuinely
  cannot share (a `rest` backend, an unknown one) raise a `SharingUnavailable`
  Warning on the tenant pod naming why; a read-write consumer keeping its own
  mounter is expected and raises nothing.

- **flint-s3-csi: a refused refresh on a shared member no longer removes the
  class's credential** (2026-09-30, finding 5). A refusal (the SA dropped from
  `consumers`) removed `creds.json` from the worker's comm dir so the door
  answers 503 and the client fails at expiry — right for a mounter of the
  pod's own, wrong for a shared class, whose one file serves every member:
  the innocent members' mount-s3, refreshing inside the window before the
  next member's republish re-minted the key (up to ~90 s), got a 503 and an
  EIO, while the refused pod — bound to the same superblock — read on
  regardless. The file now stays when the volume is shared
  (`revocation_removes_the_key`); the `CredentialRefreshFailed` event says the
  class's credential stays and the pod keeps reading until it exits, which
  is what the CRD field already documents.

- **lean: a rescope narrow unlinked a file the agent wrote after the
  uncite** (2026-10-02, L-131, found by the model once scope and rescope
  were added to `LeanP1.tla`). The narrow uncites the paths it drops, then
  unlinks them; the dirtiness checks ran before the uncite, the unlink
  checked nothing. An agent writing a dropped path in between — a race in
  a live call, and a window held open by a crash between the two halves
  until the next barrier replays the intent — lost the write with no
  record. The intent now records what the uncite drops
  (`ScopeIntent::held`), and the unlink takes a file only while its bytes
  are still those; otherwise it is kept (`rescope-kept-agent-write`) and
  the next barrier publishes it as the agent's add.
  (`a_narrow_never_unlinks_bytes_the_agent_wrote_after_the_uncite`,
  `a_replay_never_unlinks_what_the_agent_wrote_while_the_syncer_was_down`.)
- **lean: a `sync` with no document deleted the tree's clean files; a
  sync or a reader left paths owed forever; a rescope widen overwrote the
  agent's unpublished work** (2026-09-29, the review of `sync.rs`,
  `reader.rs` and rescope against the consume; `lean/FINDINGS.md`
  L-127–L-130, each pinned by a test that fails as shipped).
  - L-127: `sync` read a missing document (no pointer, no manifest) as an
    empty one and deleted every clean file the baseline held — for a
    wiped or re-pointed prefix, the last copy. It now refuses when the
    tree holds anything; the consume already took nothing.
  - L-128: a path `sync` could not fetch or write was recorded as taken
    (the cheap path's `derived_etag` set), so it waited for the next
    commit. It now leaves it owed, as the consume's `left` does; a write
    failure is `sync-write-failed (will retry)`, and only a path that can
    never be materialised is `sync-refused-containment`.
  - L-129: a reader re-synced only when the pointer or the cell moved; it
    now also re-syncs while its baseline says something is owed.
  - L-130: a rescope WIDEN re-fetched the document's version over a file
    the agent had made at a newly admitted path. It now keeps the file
    (uncited, `rescope-kept-local-unpublished`); the next barrier
    publishes it and the merge preserves the version it replaces.
- **`spec.cache` never produced a working mount** (2026-09-29, found on the
  kind rig the first time a cached passthrough mount was published —
  through the sharing default). The plugin handed mount-s3
  `--cache /tmp/mountpoint-cache`; mount-s3 creates its own
  `mountpoint-cache-<id>` under the directory it is given and does not
  create that directory's parents, so every cached mount died at start with
  "creation of cache sub-directory failed: No such file or directory". The
  cache is now the scratch root, `/tmp`, which the worker's emptyDir is.
- **The passthrough CRD-agreement test had silently stopped running**
  (2026-09-29, `passthrough/spec.rs`). When `spec.cache` was added, its test
  was inserted between the CRD test's `#[test]` attribute and the CRD test's
  function, so the attribute landed on the cache test twice
  (`duplicate_macro_attributes`, a warning) and
  `the_crd_and_the_struct_agree_on_every_field` became a plain function that
  nothing called ("never used", another warning). The one test that stops
  the hand-written CRD and the struct from drifting ran for nobody from that
  commit on; the CRD happened to agree. The attribute is back on the right
  function, and it runs again with `sharing` on both sides.
- **F72: passthrough unpublish cut a deferred upload** (2026-09-29,
  `spdk-csi-driver/docs/f72-passthrough-teardown-kills-the-mounter-before-quiescing-it.md`).
  Mountpoint completes a file's upload inside `close()` only when the closing
  process is the one that opened it; when a parent opened the output and a
  child wrote it and closed last (Java `ProcessBuilder.redirectOutput`, Python
  `Popen(stdout=f)` with the parent's handle closed first, Node `spawn` with an
  fd), the upload completes inside FUSE RELEASE, asynchronously, after the
  container is gone. Unpublish then detached the source — which is survivable:
  mount-s3 joins the thread still completing the upload before it exits — and
  in the same breath wrote the released marker and deleted the worker, whose
  SIGTERM makes mount-s3 return without joining anything: the object never
  appeared and an incomplete multipart upload stayed in the bucket. Now the
  plugin detaches the source and WAITS, bounded by `workers.quiesceSecs`
  (default 30, `FLINT_S3CSI_QUIESCE_SECS`, 0 disables), for the worker to exit
  on its own, and only then disarms the hook and deletes the pod; at the
  ceiling the old order applies and the log says so. Verified against the
  pinned mount-s3 1.24.0 source (`fs.rs` flush/release, `fuse/session.rs`
  join). MEASURED on the kind rig 2026-09-30 (S23): NOT REACHABLE AS
  DEPLOYED — every FUSE request from a tenant carries pid 0, because the
  tenant's processes are outside the mounter's pid namespace (the plugin
  runs without hostPID), Mountpoint reads 0 == 0 as the opener, and every
  close completes the upload inside FLUSH; a child-written 48 MiB file took
  the whole shaped 12 s at close and landed whole under the OLD order too.
  The window opens only where the mounter can see the tenant's pids
  (`hostPID` on the plugin, or a shared pid namespace). The fix stays, at
  ~2 s per unpublish; S23 is a regression check of the order, not a
  falsifier of data loss.

- **F70: a ReadOnlyMany export is now read-only at the SERVER** (2026-09-28).
  The CSI controller has always told the NFS server pod `--read-only` for a
  ROX volume, and the server carried it into `NfsConfig.read_only` and read
  it nowhere: the export was read-write for every client that did not mount
  `ro`, and the only `ro` came from kubelet's `readonly` bit in the pod
  spec. A pod without `readOnly: true`, a hand mount against the Service, or
  a client in another cluster wrote through a ROX volume. Now
  `CompoundDispatcher::with_read_only` (set from the config in
  `NfsServer::new`) answers `NFS4ERR_ROFS` at the top of dispatch — before
  any handler, stateid or filesystem call — to WRITE, COMMIT, SETATTR,
  CREATE, REMOVE, RENAME, LINK, an OPEN that asks for write access or would
  create, a write-type LOCK, ALLOCATE, DEALLOCATE, COPY, CLONE, a read-write
  LAYOUTGET and LAYOUTCOMMIT; the refused op ends the COMPOUND. Every read
  and every release (CLOSE, OPEN_DOWNGRADE, LOCKU, FREE_STATEID, DELEGRETURN,
  LAYOUTRETURN) still passes, and ACCESS never grants MODIFY/EXTEND/DELETE,
  as knfsd answers on an `ro` export. Checked: the refusal list with null
  stateids and an untouched tree; the same ops on a read-write dispatcher
  never answer ROFS (the control); reads, a read lock and the releases on
  the read-only export; the COMPOUND-level status through the session path;
  and the production wiring on a server built the way `main` builds one,
  both arms; positive controls — the server passing `false` instead of its
  config fails only the wiring test, and dropping the OPEN(write) refusal
  fails only the refusal test. NOT yet run: `rox-multi-pod` steps 07/08 on a cluster (the
  kind tier on the build box cannot run that suite). The MDS's
  `ExportConfig.options` is still unread, so lite/pNFS exports cannot be
  declared read-only yet. Docs:
  `spdk-csi-driver/docs/f70-rox-export-is-not-enforced-server-side.md`.
- **spdk-tgt + hot rejoin: a lapsed quiesce lease can no longer be
  re-acquired by the "renew"** (2026-09-27). `bdev_raid_quiesce` (the
  carried raid patch) acquired or renewed with the same call and answered
  `true` either way, so a hot-rejoin window that outlived its 10 s lease
  (three AER waits of up to 3 s each, plus the cut, the clone and the ns
  swap) had guest writes resume on the survivors, then "renewed" into a
  FRESH lease, and the `skip_rebuild` add passed the target's held-lease
  check against a base missing every write since the lapse — the silent
  divergence the single window exists to prevent. Never seen: drills
  measured 150 ms windows, and the unit fake had no lease state. The
  target now issues a `lease_id` on acquire; a quiesce that names one is
  renew-only (`-ENOENT` lapsed, `-ESTALE` a successor is held), the
  `skip_rebuild` add and the release refuse a lease that is not the
  caller's, and both callers name their lease on the renew, the add and
  the release: `hot_rejoin.rs` (both windows) and the pNFS block export's
  rebuild window (`block_export.rs`, whose clock guard stays as an early
  abort). Bare calls keep today's behaviour (Python CLI, an old
  `spdk-tgt` image — the callers then run the old protocol and warn
  once). Both patch variants carry it:
  `spdk-csi-driver/raid-skip-rebuild.patch` (v26.05, shipped) and
  `docs/spdk-2609-upgrade/raid-skip-rebuild-2609.patch`. Shipped as
  `dilipdalton/spdk-tgt:1.7.0` (built by `scripts/release.sh images`,
  digest `sha256:f87c0517…`); the chart pins it. `1.6.x` targets still
  work: the callers run the old protocol against them and warn once.
  - Checked: both images built from the patched recipes; inside each, a
    lease that lapsed is refused on renew with no fresh lease armed, a
    wrong id is refused on renew, add and release, the right id admits
    with no rebuild process. SPDK unit suites (raid, raid1, lvol, blob,
    bdev, nvmf) unchanged and green on v26.09. `cargo test --lib
    hot_rejoin`: 71 passed; the five new tests FAIL when the renew stops
    naming its lease and pass when restored. pNFS block export: the
    window test now pins the id on renew, add and release, and a lapsed
    lease is refused at the renew with the leg left stale.

- **forge: a snapshot CAS cannot be written without a lease renewal**
  (2026-09-27). "Renew before the CAS" was an obligation each of the three
  call sites had to remember, and two forgot it (the fold, `FoldNoRenew`;
  the at-rest reclaim, review 2026-09-23). `lease::renew` now returns a
  `Renewed` token that only it can make, and `snapshot::cas` consumes one,
  so a CAS without a renewal does not compile. The takeover rotation writes
  through the module-private path: the claim it follows is its check
  against the cell. No new request on any path: every site already renewed.
  - Checked: constructing the token outside `lease.rs`, and calling
    `Renewed::for_test()` outside a test build, both fail to compile.
  - Tests: lib 179 (1 ignored), file_api 12, push_chain 12. The first full
    run had one known flake in each of file_api and push_chain; both passed
    alone twice and in a full rerun.
- **forge LFS: the upload URL's binding is enforced by MinIO and RustFS**
  (2026-09-27). The fix (b36c677b) signs the object's sha256 checksum and
  `If-None-Match: *` into the presigned PUT. Until now nobody had checked
  that a real server enforces them.
  - The new ignored live test `crates/flint-store/tests/presign_live.rs`
    presigns through `S3Store::presign_put` and redeems the URL with curl,
    as git-lfs does.
  - On MinIO RELEASE.2026-09-22 and RustFS (2026-09-16), all four misuses
    were refused and nothing was stored under them:
    - a second redemption: 412;
    - other bytes: 400 (`XAmzContentChecksumMismatch` / `BadDigest`);
    - either signed header dropped: 400 or 403.
  - Control: with the pre-fix presign put back, every misuse landed on both
    servers and the wrong bytes were stored.
  - A refusal counts only if the server judged it: the first run counted
    404 `NoSuchBucket` as enforcement.
  - Log: `forge/e2e/results/lfs-presign-live-2026-09-27.log`. Not run
    against S3 or Ozone.
- **forge formal: the gate now checks the rules that ship** (2026-09-27).
  The five rules `ForgeConfig::default` turns on (NameAcceptedSet,
  ReclaimAtRestore, ReclaimBySet, ReclaimUnlinks, RestoreLosesQueue) were
  OFF in every gated ForgeSync world, and the shipped combination had been
  one hand run. All 24 gated worlds are rebased onto them
  (`formal/WORLDS-ForgeSyncShipped.tsv`, written before the run).
  - `ForgeSync.tla` gains the code's per-push fallback: a lost hook record
    names the directory for that push (4af0f309). `ForgetPushPack` is now
    that loss going unnoticed. Without the fallback, the directory listing
    was unreachable in the model and live in the code. That is why
    `ReclaimWhileServing` went green on 2026-09-23 under the accepted set:
    at tiny bounds it fires again.
  - The first smoke found a model infidelity. `AcceptedListing` added the
    push's pack unconditionally; the code adds a recorded pack only if the
    listing (which leaves out retained packs) has it. Corrected
    (md5 1c201e9d).
  - The two flags stay as test-only controls: five measurement tests pin
    them off to reproduce the unfixed residue. Neither is settable from
    config.
  - The runs are queued on the box.

- **lean: a UI rename after a restart could publish the file under neither
  name** (L-124, 2026-09-24). After a restart between a writer's CAS and its
  step 7, the merge uses the document that writer installed as its base, but
  the check for whether that merge applies a declared delete used the older
  persisted base. A UI rename of a path the install had changed then held
  the destination back as pending while the merge removed the source: the
  next document cited the file at neither name and its object was collected,
  until the writer re-uploaded its own copy barriers later. Both now use one
  merge base.
- **lean: a `sync` could let an older peer change revert a newer one for
  every writer** (L-123, 2026-09-23). A writer's merge queues a peer's
  change in its writer-local queue; `sync` reads the manifest and the inbox
  but never that queue. When the peer published again and this writer's
  `sync` fetched the newer version, the next consume still adopted the
  queued older one wherever its handle had not yet been collected, and the
  next barrier published it — the manifest went back a version and the
  peer's newer write was undone in every tree, with no record. Where the
  older handle was already collected, the same consume instead reported the
  superseded bytes as `consume-object-missing`. `sync` now prunes the queue,
  and the intent journal's carried changes, wherever it moved a path's merge
  base to a different version, saved before the baseline. No existing model
  invariant saw the revert; `Inv_ConsumeNeverRegresses` does.
- **lean: a citation repair could put one handle under two names** (L-122,
  found by the model 2026-09-22: `Inv_OneName` at depth 18, 68,272,476
  distinct). R2 asks whether this install still keeps the handle at some
  other path, and `void_stale_repairs` answered "no" for any path in the
  barrier's DECLARED delete set. But `manifest::merge` only APPLIES a delete
  where theirs is unchanged against the merge base — delete/modify resolves
  conservative, theirs wins. So a delete the commit was about to have
  OUTRANKED still took its path out of the "keeps it" set, the repair at a
  rename's destination went ahead, and the document cited one handle at both
  names — which is exactly what the rename's atomicity claim forbids. Now
  `void_stale_repairs` takes the merge base and a declared delete only
  removes the citation where the merge would apply it. The same
  declared-vs-applied confusion has now been found in all three conjuncts of
  the model's corresponding rule, on three separate days.

- **lean: the UI could not turn a published file into a directory** (review
  2026-09-18, M5's gateway half). The human deletes `build` and writes
  `build/log.txt` — the correct order — and both land in the cell. The consume
  takes entries BEFORE removals, so the write arrived while the file was still
  there, containment refused it, and the entry was dropped with only a
  pod-local record: the acked write was lost and no barrier ever retried it.
  An entry blocked by a path the cell is already removing is now DEFERRED
  rather than dropped — it stays in the cell and is materialised at the next
  barrier, once the removal pass has taken the file away. A removal the tree
  REFUSED is not about to clear the way, so an entry under one is still
  recorded and dropped rather than left pending forever.

- **lean: a published file replaced by a directory left a document no
  workspace could hold** (review 2026-09-18, M5's agent-side twin). The scan
  saw `a` absent and `a/x` new; the two-scan guard withholds a FIRST absence,
  so the barrier published the upload and not the delete, and the installed
  document cited both `a` and `a/x` — a fresh checkout would have had to
  create a directory where its own manifest says a file goes. The commit now
  judges the merged document's final shape and withholds THIS barrier's side
  of any path/prefix clash (`upload-withheld-path-clash`, with a conflict
  record); the path stays dirty and publishes at the next barrier, by which
  time the withheld absence is confirmed and its citation gone. Both
  directions — file→directory and directory→file — and the convergence of
  each are pinned by tests.

- **lean, forge, csi: a multipart upload re-opened its file BY PATH, once per
  part, so a directory swapped for a symlink published bytes from outside the
  workspace** (review 2026-09-18, H5's residual; `lean/FINDINGS.md` L-115).
  The whole-PUT path was fixed on 2026-09-19 by opening the file through a
  walk that follows no link at any depth and taking the stamps, the size and
  the bytes from that one descriptor. Above `whole_put_max` the syncer then
  handed the store a PATH (`ComposeSpec::local_path`) and the store opened it
  again for every part, with `O_NOFOLLOW` guarding the LAST COMPONENT ONLY —
  the same window, reopened between the syncer's open and the store's read,
  and wider, because it spans every part of a large upload. `ComposeSpec` no
  longer carries a path: `local_path: &Path` became
  `local: Option<Arc<File>>`, both backends read their parts with
  `read_exact_at` on the caller's descriptor, and a `Local` part with no
  descriptor is refused before any part moves. Callers updated: lean's
  `upload_compose`, forge's pack push (`packio`), the CSI tier's flush.
  `ObjectStore::delete_many` is now filed as a write in the read-only store,
  which its own census caught.

- **lean: a gateway PUT to a name ending `.flint-sync-tmp` was acked and then
  collected** (review 2026-09-18, C1; `lean/FINDINGS.md` L-103). The walk
  skips that suffix at every depth (the consume's own temp sibling), and the
  gateway accepted it: the consume materialised the file, no scan could see
  it, the citation repair cited it as a first absence, and the next barrier
  classified it a delete and collected the object — acked bytes gone with
  only a trace line, no race needed. The gateway now refuses the name
  (`bad-path`), and a citation or inbox entry carrying it is surfaced with a
  `consume-refused-containment` record and never materialised. `AGENTS.md`
  names the reserved suffix.
- **lean: a holder deposed after its pointer CAS landed still ran its
  deletes, and could take an etag the successor had just re-cited** (C2;
  L-104). The commit section read the cell before the CAS and then every 200
  deletes, and S3's DeleteObject carries no epoch; a stall past the 60 s
  deposal threshold inside step 6 — a GC pause, a partition — left the
  successor's citation dangling and the straggler's release answering Ok.
  The collector now renews before a delete whenever its last cell WRITE is
  older than `renew_within_secs` (20 s; a deposal needs the token still for
  60 s), which fences; the every-200 renewal and its store-clock freshness
  test (`lease-4`) are gone with it. The model's `GCDelete` was atomically
  fenced and judged "still referenced" against the live manifest, so no
  world could see it: `GCFencePerDelete` and the writer's own installed
  document are the arms, `LeanBarrierLeaseStragglerGC` finds the loss in 17
  steps and its control holds. What remains is a stall between the renew
  and the DELETE it licenses (`lean/SAFETY.md` §4.13).
- **lean: on a store without a conditional DELETE (MinIO, Ozone) a peer's
  published delete was resurrected, and two writers flapped the path
  forever** (H1; L-105). The collector gives way on such a store and leaves
  the retired object at the key; the other writer's consume found an object
  there and called its queued tombstone superseded — the L-1 rule looked at
  the key, not at what the delete retired — so its baseline kept the path,
  its merge base did not, the path became a citation-repair candidate and
  its next commit re-cited the deleted generation. A tombstone now carries
  the etag the merge base cited (`ForeignChange.retired`), and only a
  DIFFERENT object at the key supersedes it; the retired generation itself
  is what the tombstone is about, and it applies. The model gained
  `TombstoneNamesRetired`, the state-anchored `Inv_NoDeleteResurrected` (a
  published, uncontested delete stays published until a write of the path),
  and the world that fails without the fix in 18 steps. `SAFETY.md` §2 no
  longer calls the leak only "a cost".
- **lean: the untracked sweep's inbox entry outlived the citation it was
  judged against, and a published delete came back through it** (H1b;
  L-106; found by the model the same evening, once `Inv_NoDeleteResurrected`
  reached the sweep's world). The sweep (finding 10) tracks an object at a
  cited key whose etag the manifest does not cite — a live writer's upload
  still in flight qualifies once its grace elapses, and a long step 3 is
  enough. The uploader then commits that very generation, the entry stays
  (the window clear removes only what a barrier CONSUMED), the uploader's
  agent deletes the file and the delete is published; the other writer's
  consume then adopted the entry — or had adopted it while it was still
  pending — and its citation repair re-cited the deleted generation on every
  tree. Three rules now: the entry carries the citation the sweep judged the
  object against (`InboxEntry::cited`) and a consume drops it once that
  citation has moved; an adoption made while the entry stood is provisional
  (`BaselineEntry::judged`) and its repair is withheld once the citation
  moves, with the path queued as a tombstone where the manifest now cites
  nothing; and a leaked object — one the manifest does not cite and no
  surviving entry names — supersedes no tombstone, so the delete reaches the
  tree (before this, a leaked generation the tree had never integrated kept
  a clean stale copy there forever, which no invariant saw: `Inv_TreesConverged`
  is new). Each rule has the test that fails with it reverted; the model
  has `OrphanEntryCited`, `LeakSupersedesNothing`, the four-barrier orphan
  worlds and their probes.
- **lean: the merge base lagged the pointer CAS across a container restart,
  and a repair re-cited a generation a peer had knowingly deleted** (H1c;
  L-107). The merge base was rewritten at step 7, after the CAS and the GC;
  a restart in that window left it a generation behind the document the
  workspace had installed, so an entry that install had cited read as a
  repair still owed, and after a peer's knowing delete of it (a
  collector-off store leaves the object) the repair re-cited it. The
  document's tombstone (next entry) closes it; a base-at-CAS arm written
  for this route was dropped as redundant once the tombstone was in — its
  known-bad world would not go red.
- **lean: a UI write adopted while still pending, cited by another writer
  and then knowingly deleted by it, was re-cited by the adopter's repair**
  (H1e, and H1d where the citer restarted before its window clear so the
  entry outlived the citation; L-108). The adopter's merge saw "baseline ≠
  merge base, object at the key" — the very view a delete that merely
  RACED the write leaves, where modify rightly wins — and nothing in the
  bucket told the two apart. The manifest now carries, per published
  delete, the etag it retired (`LeanManifest::tombstones`, inline in the
  single-object layout and one content-addressed object beside the chunks
  in the chunked one, named by the pointer and kept by the chunk reaper),
  until the path is cited again or 10,000 generations pass; a citation
  repair whose generation the tombstone names is void, and the path is
  queued as a tombstone for the tree. `ManifestTombstones` in the model;
  the world that fails without it, three tests that fail without the
  check.
- **lean: a queued deletion superseded by a re-cite settled without
  restoring the merge base, and when the path was deleted again before the
  install a clean copy of the retired generation stayed in the tree
  forever** (H1f; L-109; found by the model in the four-barrier orphan
  world once every other arm was on — the evening's one route that is not
  a resurrection, and the new `Inv_TreesConverged` is what saw it). The
  pull a superseded tombstone defers to is the next install's diff from
  the merge base, and the base had moved past the path when the deletion
  was queued; a second delete before that install left nothing to diff,
  the copy stayed uncited and was a citation-repair candidate at every
  barrier, so the barrier's skip-on-no-diff never fired either.
  Superseding a deletion now restores the merge base to the generation
  the delete retired (`ForeignChange.retired`); the next install queues
  the deletion again, or the upsert if the re-cite still stands.
  `SupersedeRestoresBase` in the model, the world that fails without it
  in 30 steps, its probe, and the test that fails with the one line
  reverted. The restore also showed `Inv_TreesConverged` a blind spot: with
  it in, the shipped leak rule flaps (the deletion is queued again at every
  install and superseded again) instead of settling, and "a queued deletion
  is pending work" excused that; the exception now holds only for a
  deletion the next consume would apply. And the restore closes H1's
  resurrection half on its own (an honest base leaves no repair to ride),
  as the tombstone does, so H1's known-bad world turns all four rules off
  and the collector-off leak worlds pin what each still carries, one arm
  apart: the retired-etag rule and the restore each close the resurrection
  alone; only the leak rule converges the tree (`LeakFlaps`, the restore
  alone, flaps forever; `LeakSkippedGeneration` shows the retired-etag rule
  cannot recognise a leak of a generation the tree never installed).
  The crash world at `OrphanTrack = TRUE` (`lean/SAFETY.md` §4.4's open
  half) then ran on the box to depth 25 and 149M distinct states without
  violating `Inv_HITLTracked`, and stopped there on `Inv_AckImpliesCited`:
  an ok ack written by a restarted incarnation, honoured by a pull-only
  install of a peer's later delete — open as H10 in the review record.
- **lean: an `ok` ack could name a document without the declared bytes**
  (H10; L-110; the crash world at `OrphanTrack = TRUE`). The ack read the
  barrier that honoured the pending, not always the one that carried it —
  after a restart past step 7, an ack write that failed, or an honor that
  failed before the floor's cadence barrier published the declaration. A
  peer's delete of a declared path in between was merged by that later
  barrier and queued for this tree, and `ok` said the declared point was in
  the seq. Each carrying install now journals the paths it published with
  its CAS (`IntentJournal::carrier`), and the ack is `partial`, naming a
  carried path whose deletion waits in the queue. A barrier that begins
  with a publish declaration standing is a declared barrier (it confirms
  first absences) and is stamped `sentinel-deferred`. `AGENTS.md` names the
  case. Model: `AckFromCarrier`; a first cut that named the first carrying
  install was refuted on `Inv_AckBoundaryCoherent`.
- **lean: a deposed holder's manifest CAS could land** (H2; L-111). The
  commit read the cell once, before its HEAD fan-out and window, then
  loaded and CASed with no fence; a holder deposed in between loaded its
  successor's rotated document and installed on top of it. The cell is now
  read after each manifest load, before the CAS. A restarted container that
  releases a cell held under its id at an epoch it never recorded (an
  acquire that died before its takeover rotation) rotates first, and the
  rotation retries S3's 409. Model: `FenceAfterLoad`,
  `LeanBarrierLeaseStragglerLoadsSuccessor`.
- **lean: S3's 409 on the inbox cell failed a UI write whose object had
  landed** (H3; L-112): the entry of the earlier acked write it replaced was
  then dropped as superseded. Every CAS loop on the cell retries a 409 as a
  lost race. **And a late append no longer replaces the entry of a newer
  write to the same path** (M7; L-113): the untracked sweep's append after a
  UI write had replaced its orphan left the UI's write tracked by nothing;
  the object at the key now decides which entry stays.
- **lean: a declared delete or rename could remove a version nobody asked
  about** (H4; L-114): a UI re-upload after the delete, an agent write
  published in between, a rename's source changed after the copy. A
  removal now carries the version the gateway resolved (`Removal::etag`)
  and removes only that one; a newer version refuses it
  (`removal-refused-superseded`). Model: `RemovalNamesGen`,
  `Inv_RemovalNamesItsVersion`.
- **lean (security): a directory on an upload's path swapped for a symlink
  published a file outside the workspace** (H5; L-115) — `/proc/self/environ`
  included. Upload reads open through a walk that follows no link at any
  depth and take everything from one descriptor. The multipart compose
  path still hands `flint-store` a path (open; a short read bounds it to
  targets at least one part long).
- **lean: the consume and `sync` could overwrite an agent write made
  during their own write, or record one made just after it as clean** (H7;
  L-116). The licence to overwrite is re-checked with the temp written,
  immediately before the rename, and the baseline records the fstat of what
  was written. `sync` judged dirt by one scan at its start, so its window
  was the whole run; a write since then is now `sync-dirty`, and a remote
  delete never removes it.
- **lean formal: the gate is 141 runs** (136 + H10's three, H2's and H4's
  known-bad worlds). IMPL carries `AckFromCarrier`, `RemovalNamesGen` and
  `FenceAfterLoad`; the census control arm (seven worlds) reproduces its
  state counts.
- **lean formal: the gate is 136 runs** (117 + the nineteen of 2026-09-18),
  and the claim doc says which promises are certified on the shipped shape
  and which enforcers it names are checked by no run (`lean/SAFETY.md`
  §4.11-12, review 2026-09-18 H8/H9). Two runs the killed local gate never
  reached were red on the Linux box: the tombstone-over-UI-write mutation
  and a trace control turned the tombstone key rule off while IMPL carried
  the retired-etag rule, which assumes it; both now turn it off together.

## [1.56.0] - 2026-09-17

Every shipped image moves to a Chainguard base, and the two fixes beside
it are the kind a base migration does not usually carry.

### Changed

- **lean: the merge decides each delete ONCE, and says what it decided (P5
  stage A, 2026-09-24).** `manifest::merge` returns a `Merged` with every
  declared delete's `DeleteOutcome` (applied, outranked, parked), decided by
  `manifest::delete_outcome`. The repair rule used to re-derive "does this
  delete apply" beside the merge, against a different base, which was M5 and
  L-124. It now asks `delete_outcome` with the base the barrier hands to both
  it and the merge. No behaviour changes. The `merge` trace event names the
  deletes theirs outranked (`outranked`).
- **lean formal: the code's traces are checked against `LeanCore.tla`**
  (`lean/formal/trace/trace-check-core.sh`: `TraceCore.tla`, `ndjson2core.py`,
  `mutate_core.py`, and the current code's traces in `traces-core/`).
  - All 5 conformance traces are behaviours of the core, and the core's
    invariants and no-silent-revert hold along every one.
  - Each install is checked for the deletes the merge outranked and the
    versions R7 surfaced.
  - All 11 one-fact mutations are rejected.
  - Turning R7 off in the model rejects the trace that exercises it.
  - Breaking R7 in the code (the inverted `integrated` guard) leaves all 5
    conformance tests green, but the trace check rejects the regenerated
    trace at that install.
  - Five scenarios were added the same day: UI delete (applied, and refused
    as dirty), UI rename, an orphan sweep of a superseded UI write, and a
    pending adoption behind a superseded removal (L-119 without a fault). The
    syncer now traces each removal decision (`removal`: applied, refused,
    declined or deferred, and whether the tree unlinked) and names the
    handles the orphan sweep took (`keys`).
  - The check's tally is 10 traces accepted, 16 mutations rejected and 5
    controls rejected (R7, CollectorSparesCited, RepairRespectsMoves,
    AnsweredRecordsApply, PendingAdoptionStays).
  - Five more scenarios close the coverage gap, one per rule no trace
    exercised:
    - a repair that yields to a later UI write (RepairYieldsToLaterUI);
    - a commit that withholds an upload a peer's sweep took
      (CommitVerifiesUploads);
    - R7 across a rename, where the tree held the moved version at the
      source (ForeignPerPath);
    - a rename of a pending UI write, plain and onto a dirty destination
      (RenameMovesEntry).
    The first three run one writer's barrier inside another's, from the
    hooked store's `after_put`. The `upload` trace event now carries the
    handle `key`, so the converter can place a peer's sweep of an upload
    whose event the code emits only after the whole batch.
  - Adoptions are now compared as <<path, handle>> pairs. As bare handles,
    the RenameMovesEntry control was ACCEPTED: adopting the moved write at
    both names looked the same as adopting it at one.
  - Tally: 15 traces accepted, 16 mutations rejected, 10 controls rejected
    (41/41). Only SweepUnderLease and SweepSparesNamed have no control; they
    only restrict the model, so no trace can show they are needed.
  - The refused-delete scenario found L-125, fixed the same day (below).
- **lean: the consume's cheap path is now the SCAN TRIGGER; `behind` is
  gone.**
  - Why: both of the day's convergence gaps (a skipped dirty path, a
    withheld upload) were one rule missed at a skip site. The rule was that
    every place that leaves a change untaken must set `behind`, and it lived
    at six places in three files. Only three things can make a path newly
    owed:
    - the document moved;
    - this tree's own commit merged someone else's change;
    - a path the agent was working on went clean again.
    The first two are one pointer comparison; the third is a stat of the
    paths the last derive skipped.
  - `Baseline::behind` is replaced by `derived_etag` (the document the last
    full consume derived against; none after a failure) and `skipped` (the
    paths it left as the agent's work).
    - Only the consume writes them, and a whole-tree `sync`, which records
      them as a consume would.
    - The commit advances `derived_etag` only when its CAS replaced exactly
      that document. The installed one is then it plus this tree's own
      changes, so a busy agent's publishes stay cheap.
    - The ticker's "waiting" is now "the pointer is not the derived
      document".
  - Removed: the three `behind` marks in the barrier (including the
    parked-path line added earlier the same day), `sync`'s three, `owes()`,
    `MergeOnto::gone`, and the model's `MergeMarksOwed` / `MergeOwes`.
  - Tests: three new ones, and every new condition is mutation-checked
    against a named test (M1–M6, M8).
    - `a_busy_agents_idle_tick_after_its_own_publish_is_the_pointer_alone`
    - `a_skipped_path_this_barrier_publishes_leaves_the_next_tick_cheap`
    - `a_path_a_sync_declined_as_dirty_arrives_when_the_agent_reverts`
    - One condition (an empty-workspace shortcut) changed nothing when
      broken, and was removed.
    - Syncer 267, gateway 24/31/5, clippy unchanged at 20.
  - The model: `CheapPath(s)` is `derived = seq /\ (RecheckSkipped => every
    skipped path is still dirty)`. `Install` sets `adv` (guarded by
    `CommitAdvanceGuarded`), and `Finish` advances `derived` only on `adv`.
    - Controls: `LeanP1OwedUnmarked` (`RecheckSkipped = FALSE`) and the new
      `LeanP1AdvanceUnguarded`. Both violate `Inv_ShortcutSound` at tiny
      bounds, and `LeanP1Holds` holds there (4,974,734 distinct).
    - The trace check passes 41/41. Its control is now
      `control-advance-unguarded`.
    - LeanP1.tla md5 3f6af642. Gate rerun d, 30 worlds.
  - Performance: no change. The bench (`tests_bench.rs`, in-memory store,
    3 paired reps per arm, `behind` against scan, the box, 2026-09-26) has
    the same request count in every leg of both arms: idle 2 GETs, a
    publish 54–55 (200k) and 226–227 (1M), checkout one GET per file.
    Times are within the noise: 200k idle 0.9 s both, publish 1.8–2.3 s
    both; 1M idle 4.9–5.0 s both, arrival 7.3–18.2 s against 9.0–17.7 s,
    busy publishes 9.6–23.2 s against 9.5–20.6 s. The idle tick after
    three busy publishes stays on the cheap path in both (2 GETs, 5.0 s at
    1M). Logs: `lean/e2e/perf/results-2026-09-25-barrier-bench/scantrigger/`.
- **lean: a withheld upload that theirs changed now marks the syncer
  behind (found by `MCLeanP1Like`, `Inv_ShortcutSound`, 22 states).**
  - The defect: when verify withholds an upload (its handle is swept before
    the commit), the path is parked, and the merge leaves parked paths out
    of `foreign`. If theirs had changed the path and the agent then backed
    out (deleted its new file, or reverted its edit), theirs was owed, but
    `behind` stayed clear and the cheap path skipped it until someone else
    committed. This is the same class as the dirty-skip gap: a convergence
    gap, not data loss.
  - Fix, in `barrier.rs` step 7: a parked path whose citation in the
    installed document differs from the baseline sets `behind`.
  - Test-first: two tests fail on the old code, and each arm of the new
    line is mutation-checked against its own test.
    - `a_peers_version_behind_a_withheld_upload_arrives_when_the_agent_drops_its_file`
    - `a_peers_version_behind_a_withheld_edit_arrives_when_the_agent_reverts`
    - The first draft of the test passed on the old code, because a side
      commit in the fixture set `behind` for an unrelated path. The fixture
      now re-publishes identical bytes, and asserts that.
  - The model: `MergeOwes` also counts a withheld (`gone`) path theirs
    changed. The model md5 is now e9f47335. The tiny world holds
    (267,189 distinct), as does `LeanP1Holds` at tiny bounds (4,775,250).
    The trace check still passes 41/41
    (`summary-parked-marks-behind.txt`).
  - `MCLeanP1Like.tla`/`.cfg`: LeanP1 cut down to LeanCore's shape (no
    reader loads, the retire age off, no copies, `seq` <= 3) through a state
    constraint, to compare against `LeanCoreHoldsSmall`'s 49,030,962
    distinct states. Gate rerun c runs it first.
  - Result: `MCLeanP1Like` HOLDS with 25,744,473 distinct states, depth 34,
    in 7 min 3 s (`results/2026-09-25-leanp1-gate/MCLeanP1Like.out`).
    That is 0.53x `LeanCoreHoldsSmall`'s 49,030,962 at the same bounds.
    Caveat: the old model enforced `MaxSeq` as a guard, and this one uses
    a state constraint.
- **lean: a commit's file/directory clash check was quadratic in the
  workspace (found by the barrier benchmark).**
  - Every committing barrier compared every cited path against every other
    one, looking for `p/` under `p` (the 2026-09-18 review's M5 twin, never
    committed).
    - At 200k paths a one-file publish took about 80 s. The code at HEAD,
      which lacks the check, took about 3 s.
    - At 20k it cost 0.45 s, which is why no test noticed.
  - `barrier::path_clashes` now does a range lookup on the sorted map: all
    keys under `p/` are one contiguous run, O(N log N). At 60k paths a
    one-file publish went from about 10.8 s to 0.64 s.
  - Two tests:
    - `the_clash_check_answers_as_the_every_pair_scan_did` compares the new
      check with the old one on every subset of a name set, including
      `a-b` and `a.txt`, which sort between `a` and `a/`. It catches a
      next-key-only check, which the two directory tests let through.
    - `the_clash_check_is_not_quadratic_in_the_document`: 30k paths
      under a 5 s bound. The every-pair scan takes 45 s.
  - Bench: `lean/syncer/src/tests_bench.rs` (`#[ignore]`), run on the
    box against the in-memory store, HEAD against the working tree. Logs
    are in `lean/e2e/perf/results-2026-09-25-barrier-bench/`.
    - An apparent 2x checkout slowdown at 200k was the bench itself. The
      two trees share a disk, checkout ends in syncfs(2), and the new
      arm's 3 s seed publish left the whole seed tree unflushed for
      checkout to pay for.
    - The bench now flushes after the seed publish (`seed_flush_ms`).
      That flush takes 25–33 s in the new arm and about 35 ms in the old.
    - Once flushed, checkout is faster in the new arm: 21.6–30.3 s against
      33.2–39.6 s (`flushed/`).
- **lean: a consume that skips an agent's dirty path now marks the syncer
  behind (found by the LeanP1 gate, `Inv_ShortcutSound`, 9 states).**
  - The defect: a consume skipped a path the agent had dirtied, took the
    pointer, and left `behind` clear. If the agent then backed out (a
    revert, or deleting a new file it never published), the peer's version
    was owed again, but the cheap path derived nothing until someone else
    committed. It was a convergence gap, not a safety one: the peer's
    version stayed in S3.
  - Three places in `consume_owed` now set `left`: a dirty path whose
    bytes differ from the document, a delete kept for a dirty path, and a
    write that lost to the agent (H7's `Ok(None)`).
  - Test-first: three new tests fail on the old code, and each fix line is
    mutation-checked against its own test:
    - `a_peers_file_skipped_under_an_agents_new_one_arrives_when_the_agent_drops_it`
    - `a_peers_delete_skipped_under_an_agents_edit_lands_when_the_agent_reverts`
    - `a_peers_version_whose_write_lost_to_the_agent_arrives_when_the_agent_reverts`
  - The model: `LeanP1.tla`'s `Consume` sets `behind` when a diverged path
    is left untaken, the rule `Sync` already had. It is gated on
    `MergeMarksOwed`, so `LeanP1OwedUnmarked` stays the control. The model
    md5 is now 16780139. The trace check still passes 41/41
    (`results/2026-09-25-tracecore-on-leanp1/summary-consume-marks-behind.txt`),
    and the counterexample is kept under `results/2026-09-25-leanp1-gate/`.
  - Cleanup in the same pass: removed the dead `InboxEntry` type, and
    rewrote the source comments that still described the inbox, the window
    or the citation repair.
  - Dead code removed. Each item was checked by finding every read and write
    of it in both crates:
    - `BaselineEntry::judged`: nine writes, all `None`, and no reads.
    - The consume-dirty sentinel guard (`size != u64::MAX`): nothing
      has written the sentinel since P1-lite.
    - `VerbError::NoRemoval` (404 `no-removal`): its verb,
      `withdraw_removal`, is gone.
    - `BarrierReport::outranked`: since M3 a delete always leaves the
      document, and only uploads are parked.
  - The collector's still-cited-delete branch is KEPT but renamed. If it
    ever fires, it reports the path as `parked`, which the ack already
    treats as not carried, and traces it as `still-cited`. Deleting it
    would rest on a "by construction" argument.
  - The adopted-and-integrated branch (`observed`) is NOT dead: a file
    touched without changing, then re-uploaded by a restarted barrier,
    reaches it. Only its comment changed.
- **lean gateway docs: an editor autosaves to a draft, never with a
  commit.** Every commit moves the pointer that all syncers and readers
  check, and costs about four writes. So `put_file` and `promote_draft` are
  for when the person saves (`lean/gateway/README.md`). The simplification
  plan's 1 Hz autosave measurement leg is dropped.
- **lean docs: the step-5 shape (P2, P1-lite, M3, M1, M8) written into
  the documents that describe the protocol as it ships.**
  - `lean/PROTOCOL.md` is rewritten from `LeanP1.tla`: objects, rules and
    invariants, with the world that pins each rule. The inbox entries,
    the queue, `instBase` and repairs are gone.
  - `lean/SAFETY.md`:
    - The §1 rows now name the step-5 enforcers.
    - Two new S2 rows: the retire-age reader and the gateway's CRC
      refusal.
    - A new S3 row for M3.
    - A new §3.2 for the shipped shape. It says the LeanP1 gate has not
      passed.
    - §3.1 is marked as the pre-step-5 record.
    - The evidence table has the TraceCore 41/41 result and today's
      battery counts.
  - `lean/formal/README.md` has a LeanP1 section, placed first.
  - `docs/flint-lean-architecture.html`: the gateway panels and the
    overview no longer describe the inbox, declared removals or the
    barrier window. The scope column now says the baseline narrows with
    the held set.
  - `lean/gateway/README.md`:
    - One barrier, not two, for a tree to take a UI change.
    - M3 and the retire age are described.
    - 502 `corrupt` is in the wire table.
  - `docs/flint-lean-for-agent-fleets.html`: `partial` no longer blames
    an outranked delete, and the bucket listing shows handles and
    `retired/`.
  - `docs/plans/flint-lean-scoped-read-design.md` and
    `flint-lean-delete-rename-design.md` are annotated where step 5
    superseded them. C2 is retired; the test is now
    `a_narrow_owes_nothing_it_dropped`; a scoped tree no longer receives
    out-of-scope peer changes or promotes.
- **lean: the retire age G, the gateway's read door, and the dead journal
  fields (step 5, slice 5: M1, M8, M6).**
  - M1, the retire age:
    - Every commit, by a writer or the gateway, now writes a retire log.
      It is one immutable object under `retired/` naming the handles the
      commit stopped citing and the chunks (and tombstones object) its
      pointer stopped referencing.
    - A retired handle or chunk is collected only once its retirement is
      `retire_grace_secs` old (default 600, `FLINT_SYNC_RETIRE_GRACE_SECS`,
      0 = at once). Until then the orphan sweep and the chunk reaper spare
      it. They used to judge by write age, which for a long-lived file or
      chunk is long past the save that superseded it.
    - A writer's commit section reaps handles from due logs, sparing any
      handle still cited, then drops the logs. Logs are cached locally, so
      each is read once.
    - The single-object layout keeps a superseded generation until its
      successor is G old.
    - A commit that crashes before writing its log falls back to the
      write-age rule. The syncer-facing `cas_manifest` verb also logs
      nothing.
    - Cost: every replaced version is kept for G.
  - M8, the read door:
    - The gateway caches the manifest by pointer etag, and a server shares
      one cache per workspace. A warm read is now the pointer plus the
      object, where every read used to load the whole manifest.
    - Reads verify the bytes against the citation's CRC. A mismatch is a
      new 502 `corrupt` error, and the bytes are not served.
  - M6: the journal's `keys`, `recent_uuids` and `declared_deletes` are
    gone, along with a vestigial AdoptOwn test that pinned nothing.
  - Tests:
    - New and failing on the old code: `a_replaced_handle_outlives_its_retirement_by_the_retire_age`,
      `a_superseded_chunk_outlives_…`, `a_superseded_generation_outlives_…`.
    - `a_retire_log_naming_a_cited_handle_deletes_nothing` was added when
      its line survived mutation.
    - Two gateway read tests.
    - Mutation checks: all 9 retire-age mutants and all 4 read-door
      mutants are killed.
    - Syncer 257 green. Gateway: battery 24, verbs 31, doctests 5.
  - Model: `LeanP1.tla` gains the retire age as state (`RetUpdate`, `Age`,
    `Reap`) and a reader ghost with `Inv_ReaderFetches`. With
    `RetireAge = FALSE`, TLC shows a reader losing a handle. The trace check
    reads reap events: 41/41 (15 traces, 19 mutations, 7 controls). The
    28-world gate is running on the box.
  - Box: the LeanSubtree and LeanCore runs (the patch gate, r54, core gate
    B) were stopped as invalid, and every TLC checkpoint directory was
    deleted, about 600 GB.
- **lean: P1-lite — the baseline is the merge base, and what the tree is
  owed is derived, not queued (step 5, slice 4).**
  - Removed: the separate merge base (`inst_base`), the writer-local queue
    (`foreign-queue.json`), and the journal's `installed_etag`,
    `installed_foreign` and `installed_parked`. Also removed: L-126's
    parked-base overlay and the sync's L-123 prune. Neither has anything
    left to guard: there is no merge base to move past a parked path, and
    no stored change that a newer one can overtake.
  - The consume derives each barrier's owed set from the current document.
    A path is owed where the document differs from the baseline, the tree
    is clean, and the tree holds the path or its scope covers it. A dirty
    path is the agent's work: it publishes, and the merge records what it
    publishes over.
  - Content convergence: a dirty path whose bytes already are the
    document's moves the baseline without republishing. With no journal,
    this is what recovers a restart between the CAS and step 7.
  - M3, the user's rule for deletes: an agent's delete over a version theirs
    published since the baseline applies at once, and theirs is preserved
    and recorded (`commit-deleted-over-theirs`). Before, the delete was
    outranked for a barrier and the ack was `partial`; now the ack is `ok`.
  - `Baseline::behind` marks a merge that saw a change the tree has not
    taken, so the next consume derives even if the pointer has not moved.
    The news ticker reads it. The H10 ack reads `Carrier::uncited`, which
    each barrier computes from the document in hand.
  - Behaviour changes:
    - A scoped tree no longer receives a peer's change, or a promoted
      draft, outside its scope. Before, the queue carried both in, and a
      test pinned the widening.
    - An idle tick still costs two GETs: the consume hands the pointer it
      read to the fast path.
  - Tests:
    - New: `an_agents_delete_over_a_peers_newer_version_lands_and_preserves_theirs`,
      `a_scoped_tree_never_receives_a_peers_change_outside_its_scope`,
      `a_restart_after_the_cas_converges_on_its_own_upload_without_republishing`,
      `a_pull_only_barrier_leaves_a_change_it_saw_owed`, and a sync
      positive control whose two arms differ only in the scope record.
    - The first two failed on the old code. The other two were added when
      their lines (convergence, the pull-only flag) survived mutation, and
      each fails with its line removed. Ten mutants in all, each killed.
    - About 25 queue-era tests are rewritten. Where a peer's change used
      to wait in the queue, the fixture lands it inside the barrier through
      the `before-scan` test window. That window is the one gap P1-lite
      leaves.
  - Syncer 253 green. Gateway: battery 24, verbs 29, doctests 5.
  - Model: `lean/formal/LeanP1.tla` is the shipped P1-lite shape. It
    includes the consume's cheap path as state, with `Inv_ShortcutSound`,
    and a mutation world for each rule. The trace check now targets it:
    40/40 (15 traces, 19 mutations, 6 controls). The new scenario
    `ui_save_lands_inside_a_barrier` is the only one that exercises the
    mark a merge leaves when it sees an untaken change. The 26-world gate is
    queued on the box. The LeanP2 gate was cancelled before it ran, because
    LeanP2 no longer describes the code.
- **lean formal: the trace check now targets the P2 code (`LeanP2.tla`).**
  - After slice 3 no code trace could be a `LeanCore` behaviour: there, a UI
    write never moves the document. `LeanP2.tla` is LeanCore's writer loop
    without the cell, plus the P2 sandbox's gateway, restart, sync and
    re-upload copies. It follows the code where the sandbox did not: a save
    is judged against the version it read, and the gateway deletes nothing
    (the orphan sweep does).
  - 38/38: 14 traces accepted, 18 mutations and 6 controls rejected. The
    LeanCore version and its last run (44/44) are archived in
    `lean/formal/results/2026-09-25-tracecore-on-leancore/`.
  - The re-basing found three gaps:
    - The delete-override record's control was ACCEPTED: P2 removed the
      scenario's route to it. The new scenario
      `agent_edit_over_a_ui_delete` takes the user's rule's route, and the
      control rejects again.
    - The runner checked only the mutations generated before a missing
      anchor. In the first run it silently skipped 9 of 17. A generator
      failure now fails the run.
    - `CollectorSparesCited` is no longer exercised by any trace.
  - The harness logs the seed's keys and the seq of each gateway commit;
    both are now checked.
  - `LeanP2`'s own gate (23 worlds: the claims, one mutation per rule,
    probes) is queued on the box. Syncer 249 green.
- **lean: the syncer's inbox machinery is gone — P2, step 5, slice 3.**
  - With every UI verb committing (slices 1 and 2), nothing reaches a
    writer through the cell any more. Removed:
    - the syncer's cell overlay, the entry judge, the removal pass, the
      window open/clear, citation repairs and their voiding, and the
      L-125 step-7 loop;
    - the gateway's `open_window`, `clear_window`, `drop_inbox` and their
      routes, and `VerbError::WindowOpen` / `Fenced`, which nothing
      produced any more.
  - The cell keeps only the standing boundary and sync requests. The
    writers' own queue (merge → queue → consume) is unchanged.
  - A read no longer fetches the cell: one object fetch, pinned by
    `a_read_costs_one_object_fetch_and_no_cell_fetch`.
  - A writer that loses the manifest CAS now backs off (10 ms doubling,
    jittered, twelve attempts). UI commits make contention the writers' to
    absorb (G1).
  - Checkout no longer adopts bytes that no manifest cites when a handle was
    overwritten from outside. It refuses (M4: that arm was a repair source).
  - The ingress sweep commits through `manifest::commit_edit`.
  - New tests pin the surviving behaviour on the queue path: backoff, rename
    over a dirty source, rename onto a taken destination, a failed unlink of
    a queued deletion, the overwritten-handle refusal, and a verb request
    retrying a 409 on the cell.
  - Model: `ProbeDeleteOverridden`, a reachability probe for the
    delete-override record's arm (no invariant judges the record; the trace
    control pins the code).
  - Syncer 248 green. Gateway: verbs 29, battery 24, doctests 5.
- **lean gateway: a UI delete and a rename COMMIT — P2, step 5, slice 2.**
  - What changed:
    - `remove_file(s)` is one manifest CAS. The path is no longer cited,
      and its tombstone names what was deleted.
    - `rename_file(s)` is one CAS that moves the citation: the destination
      names the source's handle, and no bytes move.
    - Both are refused whole before anything changes, re-judged at every
      CAS attempt, and never wait on the writers.
    - Every UI edit now goes through one routine (`commit_edit`), which
      keeps tombstones to the writers' window (`TOMBSTONE_KEEP_SEQS`).
    - Removed: `withdraw_removal` with its route (`DELETE /removals/…`),
      `with_window_wait`, and the window admission. Nothing is pending any
      more.
  - Tests: the gateway tests are rewritten, and every slice-2 line is
    mutation-checked. Gateway: verbs 29, battery 24, doctests 5.
- **lean: a writer that publishes over a DELETE it never integrated
  records it** (`commit-recreated-deleted`). This is the user's rule of
  2026-09-24: a UI delete over a path the agent is editing lands, and the
  agent's edit comes back with a record.
  - `manifest::merge` reports `recreated`, and the barrier records each one,
    naming the deleted version (theirs' tombstone, else the base).
  - Tests: the pin `my_edit_meeting_a_peers_delete_recreates_the_path` now
    demands the record and failed before the fix; a pure `merge` test pins
    which version is named.
  - Model: `LeanCore` gains `CommitRecordsDeleteOverride`, with TraceCore's
    install check and a trace control (core trace check 44/44).
  - Syncer 275 green.
- **lean gateway: a UI save COMMITS — P2, simplification step 5, slice 1.**
  - What changed:
    - `put_file` PUTs a fresh handle, then CASes the manifest itself and
      acknowledges after the CAS. There is no inbox entry and no syncer
      in the path.
    - It never waits on the writers' lease or their commit window (G1): a
      writer mid-commit loses its CAS and re-merges instead (G2).
    - The caller's precondition is judged again at every CAS attempt, so a
      version a writer published after the read is refused
      (`FileChanged`), never overwritten unseen.
    - `promote_draft` commits through the same routine. The draft's
      metadata now records the body's CRC, because a server-side copy is
      not attested by every backend.
    - A mirror (a sole-writer workspace) refuses UI writes (`ReadOnly`).
    - A save that keeps losing its CAS answers `ConcurrentWrite`
      (retryable).
    - The inbox-append path (`track_expecting`) is deleted.
  - Tests: the gateway tests that pinned the old design are rewritten to
    P2's guarantees.
    - A refused save never destroys what the workspace cites.
    - A caller that goes away after the PUT leaves the citation untouched.
    - A promote is cited at once.
    - A failed consume write is still retried, now through the queue.
    - The out-of-scope promote still widens a scoped tree. That is by
      design (D4): barrier consume materialises every peer change.
  - The new commit path is pinned by 4 new tests, and every line of it is
    mutation-checked. Gateway: verbs 28, battery 24, doctests 5, all green.
  - Open, for the user:
    - A UI write's AUTHOR is no longer recorded. It lived in the inbox entry
      only, and a manifest entry has no author.
    - A writer's commit gives up after 4 lost merges, so heavy saving can
      fail writer barriers. That is G2, to be measured.
  - Delete and rename still go through the cell (slice 2).
- **lean: a withheld upload re-published the next barrier no longer silently replaces a
  UI write the writer never integrated (L-126).**
  - The cause: an upload a peer's sweep took is withheld and its path parked,
    but the merge base still moved to the installed document, which cites
    theirs there. The next re-upload then saw theirs as unchanged, and R7
    never looked.
  - The fix: a parked path keeps the merge base it had (or none). This
    applies at step 7, and in `merge_base`'s journal route through a new
    `IntentJournal::installed_parked`.
  - Tests: 5 new tests, each failing unfixed, with every fix line
    mutation-checked. Syncer 274 green.
  - Model: `LeanCore` gains `ParkedKeepsMergeBase`, with a holds world and a
    known-bad world at one path and three barriers (every earlier core world
    had two).
  - Traces: a new conformance scenario (`withheld_republished_over_a_ui_save`)
    and its trace control. The core trace check is 43/43.
  - This is the interim fix. P2 + P1-lite, where the merge base IS the
    baseline, remove the class.
- **lean: a UI delete one writer refused no longer removes that writer's newer
  work through a peer (L-125).** A writer that applies a declared removal (an
  answered record) whose delete the merge outranks now drops the named version
  from its baseline at step 7. The newer version then arrives as a clean
  adoption, not as an "absence" read as dirty and then deleted. An agent's own
  outranked delete is unchanged (mine wins, theirs preserved). LeanCore models
  it as `OutrankedRemovalLeavesBaseline`; the LeanSubtree half is staged in
  `lean/formal/pending/`.

- **Every shipped runtime image now builds on Chainguard.** The two
  operator images take `cgr.dev/chainguard/static`, the rest `wolfi-base`,
  each pinned by index digest through `ARG BASE_IMAGE`.
  `scripts/refresh-chainguard-bases.sh` rolls the pins and is deliberately
  not wired into the release gate. `docker scout`, amd64, C/H/M/L:
  passthrough-mounter and s3-worker 3/13/10/49 to 0/0/0/0; s3-csi
  0/0/13/2 to 0/0/0/0 — base packages only, not the Rust dependencies.
- **The mkfs defaults are pinned back to what node kernels accept.**
  Wolfi's are NEWER than the kernels flint runs on: mke2fs.conf enables
  `orphan_file` and `metadata_csum_seed`, and xfsprogs 7.1.1 enables
  `nrext64`, `exchange` and `parent`, which want 5.19, 6.10 and 6.12. A
  volume formatted with those and mounted on an older node is not slow,
  it is refused. ext4 gets a `features =` rewrite; XFS gets a
  `/usr/local/bin/mkfs.xfs` wrapper passing
  `-c options=/etc/flint/mkfs.xfs.conf`, which works only because the
  callers exec mkfs BY NAME. Measured on an i4i.large's real NVMe against
  a bypass control: via the wrapper `…INOBTCNT,BIGTIME`; bypassing it
  `…BIGTIME,NREXT64,EXCHANGE,PARENT`. Residual: xfsprogs 7.1.1 no longer
  sets ATTR2 where Ubuntu's 6.6.0 does — xattrs still store and read back,
  so it is a flag difference, not a behaviour one, and nothing has yet
  mounted on a kernel older than 5.18.
- **All seven charts take `global.imageRegistry`**, and `release.sh` reads
  chart image names through `values_image_name()`.
- `flint-passthrough-mounter` takes mount-s3 1.24.0 from AWS's release
  tarball rather than the .deb, with a per-arch sha256 pinned so a version
  bump that forgets the checksums fails the build. The binary is
  byte-identical to the .deb's.

### Fixed

- **lite: a client that stayed mounted accumulated a file descriptor
  every two SQLite transactions, for as long as it stayed.** READ and
  WRITE looked the fd cache up by the PRESENTING STATEID alone and opened
  a fresh descriptor on a miss, so a 4000-transaction soak left 8003
  descriptors open on ONE file — and a build with the 2026-09-16
  lease/laundromat fix surgically removed matched it to within 0.03%,
  because that fix addresses the client that LEAVES. knfsd, same kernel
  client and same workload, held 2. `adopt_open_fd` reuses the `Arc<File>`
  the cache entry already carries, which is knfsd's `nf_ref` for free.
  Measured: with it 17 to 19 descriptors over 4000 transactions, without
  it 17 to 8021. Adoption is keyed on the inode the path names RIGHT NOW,
  because the first cut keyed on the PATH and a delete-then-recreate at
  the same name sent 1500 of 1500 transactions into the deleted inode.
- **A guard that a comment about the bug could satisfy.** The pnfs
  file-capability test read the whole Dockerfile for `libcap2-bin`, so it
  passed on `Dockerfile.pnfs.prebuilt` purely because that file's
  narrative comment about the original defect contains the words. It now
  strips comments and accepts either ecosystem's package.


### Fixed

- **lite: the hub never expired a client that went away, so it never gave
  its file descriptors back — and then the watchdog killed it for a disk
  fault that never happened.** `courtesy_release_expired()` reaps every
  expired client, but its only production caller was the top of every
  COMPOUND, so expiry was entirely TRAFFIC-DRIVEN. Its own comment said
  so: "it is the other cluster's traffic that releases this cluster's
  locks." That cannot reap the case that matters — a volume whose only
  client unmounted, died or partitioned sends nothing, so nothing ever
  expires it, its open state is never retired, and the descriptors
  cached under that state are held for the life of the process.
  - *Measured* on two EC2 hosts with separate kernel NFS clients: **2.04
    descriptors leaked per sqlite transaction**, single client. At the
    inherited `RLIMIT_NOFILE` of 1024 every operation then returned
    EMFILE — including the F33 watchdog's own backing-store probe, which
    it diagnosed as an unresponsive store and **killed the server**
    (`fencing (F33) stale_secs=99 … exit_code=59`) on a perfectly
    healthy local ext4 export.
  - *The control that made it a defect rather than a guess:* knfsd's
    `/proc/fs/nfsd/filecache` over the same workload reads
    **acquisitions 660, releases 659, total inodes 0** — a reference NFS
    server returns to zero. flint held 122 and never gave them back.
  - **The cure is the laundromat**: traffic-independent lease expiry on
    a 30s timer (`pnfs/mds/server.rs`). knfsd has exactly this; flint had
    every other link in the chain and not the timer. Verified: 16
    baseline → 139 after 60 txns → **17 at +120s after unmount** (a 90s
    lease plus at most one sweep).
  - A `fd_release` hook on `StateIdManager`, fired from `remove_master`
    — the common tail of both close paths, so a removal path added later
    inherits it rather than silently leaking. `delegation.rs` already had
    this hook for the delegation half of the same bug; this is the
    open-stateid half, which is the one the lease sweep owns.
  - `FdCache` is now **bounded with LRU reaping** (`FLINT_FD_CACHE_MAX`,
    default `min(RLIMIT_NOFILE/2, 16384)`) — containment for any leak not
    yet found. The module's own sibling had said for months that it "has
    neither a capacity bound nor an LRU". Safe to evict: byte-range locks
    live in flint's in-memory table, not as kernel fcntl locks, so
    dropping a descriptor releases no lock.
  - `raise_fd_limit()` at startup, soft → hard. The drill host's hard
    limit was **1,048,576** while the server sat at the inherited 1,024.
  - **EMFILE is no longer fatal.** `fence.rs` treats it as INCONCLUSIVE
    — it says we have no descriptor to probe WITH, which is not evidence
    about the disk — and `io_error_to_nfs4` answers `NFS4ERR_DELAY`,
    which kernel clients retry silently. knfsd returns `nfserr_jukebox`;
    NFS-Ganesha denies above `FD_Limit_Percent`; neither self-terminates.
  - *Why conformance never caught it:* pynfs and pjdfstest test protocol
    correctness. No conformance suite asserts "the descriptor count
    returns to baseline after CLOSE" — that is a resource-lifecycle
    property, invisible to them by construction. The scale is wrong too:
    ~500 sustained transactions are needed to reach 1024, and the only
    sqlite the tree ever ran was `tier-drill.sh:245` — one process, two
    rows.
  - **Follow-up, not done here** (`results/2026-09-16-sqlite-concurrency/`):
    knfsd does not notify a side cache at all — the file lives INSIDE the
    state object (`nfs4_file->fi_fds[]`, refcounted), so dropping state
    drops the reference automatically. flint keys a side cache by
    stateid, which stays correct only while every removal path remembers
    to announce itself; that is how this bug happened *twice*. Making the
    state own the `Arc<File>` would retire both hooks and the bug class.

### Added

- **lite: a SQLite *concurrency* drill** (`tests/lima/pnfs/sqlite-\
  concurrency-drill.sh`). flint-lite's pitch names sqlite three times and
  the operator mandates `hard` mounts *because* "agents run git and
  sqlite", but the only sqlite the tree ever ran was one process
  inserting two rows. The drill runs two writers from **two separate
  kernel NFS clients** — two processes on one client prove nothing, since
  the client kernel can arbitrate fcntl locally and never emit a LOCK —
  with a local-ext4 control that hard-stops the run, a **knfsd control**
  that decides whether a failure is flint's or NFS's, the same-client
  trap recorded rather than assumed, and a WAL probe.
  - *First result:* concurrent multi-client sqlite writes fail on a stock
    Linux kernel NFS server too (`disk I/O error`, 228/400 rows), so this
    is NFS, not flint. `PRAGMA integrity_check` returned `ok` in **every**
    arm — transactions fail, the database is not corrupted. And
    `journal_mode=WAL` is **accepted** over the mount, which is the
    dangerous answer: WAL needs a coherent `-shm` mapping that does not
    exist across hosts.

- **lean formal: `Inv_HITLTracked` judged supersession by DESTRUCTION,
  and destruction is not what retires a write.** Its only test for
  "legitimately superseded" was `objects[p] # gen` — the object at that
  key is no longer these bytes. A writer retires an acked UI write by
  recognising the bytes and taking the path out of its boundary; whether
  the store can then carry the delete out is the store's business, not
  the protocol's. So on a store with no conditional DELETE, where the
  collector gives way and destroys nothing (`conformance.rs`), a write a
  published delete had properly retired read as untracked forever.
  Retirement now follows the collector's DECISION.
  - A second arm: bytes sitting at a key the manifest still cites now
    count as tracked. That is exactly the untracked sweep's condition —
    it tracks an object at a CITED key whose etag the manifest does not
    cite — and what a fresh checkout's S3-wins arm adopts. Gated on
    `OrphanTrack`, because a world with no sweep has no recovery to
    credit.
  - The delete branch's `MaxSameBytes` gate was deliberately KEPT: after
    a real delete the invariant's first clause already covers the pair,
    so widening a sticky excuse nothing needs would have been a
    relaxation for free.
  - *Re-run on the known-bad worlds, per the rule that an oracle
    relaxation is trusted only after it is:* all three mutations that
    require this invariant to fail still find it violated
    (`LeanEarlyInboxDropLosesHitl`, `LeanEarlyInboxDropLosesRename`,
    `LeanBarrierLeaseQueueTombstoneOverHitl`).
  - `LeanBarrierLeaseCollectorOff` now carries all ten invariants
    exhaustively (19,526,764 states, 6,802,540 distinct), so the
    collector-give-way design no longer has a recorded exception, and
    `LeanBarrierLeaseCollectorOffHitlTracked` — which existed only to pin
    this invariant's own overreach — is deleted. Gate `EXPECT` 118 → 117.

### Added

- **lean formal: the gate journals every green run, and `GATE_RESUME=1`
  replays them.** The 117 runs take the better part of an hour, and on a
  memory-constrained laptop the OS killed the gate three times out of
  four — at runs 109, 62 and 89 — each kill costing the whole hour and
  proving nothing. A skip is sound only if nothing that decides the run
  has changed, so the journal is keyed on a fingerprint of `check.sh` and
  every `.tla` module, and each entry additionally carries its own cfg's
  hash; any edit to any of them throws the journal away. Journal WRITES
  are unconditional (a killed run has to leave something to stand on);
  reads require `GATE_RESUME=1`, so the default behaviour and output are
  unchanged. A resumed gate says so on its last lines rather than
  reporting "117/117 green" as if it had just done the work.

- **lean: the garbage collector's `outranked` branch is traced.** Every
  other outcome of the collector's loop says what it did — absent,
  deleted, replaced-absent, skipped, and now leaked. The one that
  resolves a delete foreign-wins (`installed.entries.contains_key`) took
  its `continue` in silence, so a trace could not tell "this barrier
  resolved the delete as outranked" from "this barrier never looked at
  the path". Not a correctness defect; it made that branch unverifiable.
  - *Found by:* replaying `churn/p47.txt` from the 2026-09-15 storm
    against the TLA+ model, which owes a GC step for every path in its
    delete set and had no event to take one with (W4 phase 2, R3-S2;
    `lean/formal/results/2026-09-15-p47/`).
  - The model needed no change: `GCDelete`'s skip arm already covers
    "the new manifest still references it", and the replay already maps
    any non-`deleted` result to "objects unchanged".

### Added

- **lean: the syncer asks the store whether it enforces conditional
  writes, and acts on the answer** (`lean/syncer/src/conformance.rs`).
  Every guarantee the protocol makes rests on a conditional write being
  REFUSED when its condition does not hold, and a store that accepts the
  header and ignores it answers identically to one that enforces it.
  This was an assumption in `lean/SAFETY.md` §2 and a verb an operator
  could remember to run; it is now a gate the binary runs before its
  first verb, cached in the state dir per store identity (~10 requests
  once per workspace).
  - *Conditional PUT not enforced* → the workspace is REFUSED
    (`EXIT_REFUSED`). The manifest CAS, the publish fence and every
    upload are conditional writes; the degraded mode is
    last-writer-wins wearing arbitration's clothes.
  - *`If-Match` on DELETE not enforced* → the WORKSPACE still runs and
    publishes; the file collector gives way. An object a delete retires
    is left in the bucket and counted on the barrier line (`leaked=`),
    with one warning per barrier rather than one record per path — a
    leak is the store's standing condition, not a per-path
    disagreement, and a record per path would rotate the conflict log
    past the entries that name where preserved UI bytes went. This is
    not caution: the model
    refutes the collector's unconditional variant
    (`LeanBarrierLeaseGCUnconditional`), so on such a store the shipped
    binary WAS that mutation — it could delete the version another
    writer's commit was about to cite. Leaked objects are cited by no
    manifest, so no checkout serves them and the untracked sweep passes
    over them: storage growth, which is a cost, in place of another
    writer's bytes, which is a loss.
  - Apache Ozone 2.2.x is exactly the second case (HDDS-14907, finding
    L-27), which is why it degrades rather than being refused outright.
    So is **MinIO** (measured on RELEASE.2025-09-07: it enforces
    `If-Match` on GET and `If-None-Match` on PUT, and ignores
    `If-Match` on DELETE), which backs most of the e2e rig — so those
    legs had been running the refuted collector, and now leak instead.
    `lean/e2e/run-chaos.sh`'s two-scan leg judges the CITATION rather
    than the object, and asserts the give-way where the store has one.
  - *Pinned by:*
    `a_store_that_ignores_if_match_on_delete_leaks_the_object_instead_of_collecting_it`,
    whose control arm requires the enforced store to actually collect.

## [1.55.0] - 2026-09-15

### Fixed

- **lean: a writer could keep a stale copy of a file for good after its
  re-citation of a UI write was withheld (since 1.52.0).**
  - *How:* a writer that consumed a UI write re-cites it at its next
    commit. The commit re-reads that citation under the fence. If another
    writer replaced the object in between (that writer had edited the path,
    preserved the UI bytes and published its own version), the citation was
    withheld and the path PARKED. Parking kept the replacing version out of
    this writer's queue while its merge base moved past it. The tree held
    the UI bytes, and the scan saw them as clean, so nothing ever fixed it.
    No bytes were lost: the UI write was preserved. But one tree disagreed
    with the manifest and every other writer.
  - *The fix:* a withheld re-citation of bytes the tree already holds is no
    longer parked. The merge queues the manifest's version and the next
    consume installs it. A withheld upload of the writer's own edit still
    parks and publishes next barrier.
  - *Found by:* the multi-node storm drill's first leg on real S3
    (2026-09-15, S0: six writers and a UI on 30 shared files, one writer
    diverged on one path).
  - *Pinned by:* `a_repair_citation_withheld_at_the_commit_still_receives_the_version_that_replaced_it`;
    the control patch `f15-repair-withheld-parks` fails it.
- **lean: a UI write that re-created a path another writer had deleted
  could be lost from the workspace (since 1.52.0).**
  - *How:* the writer-local queue carries a peer's deletion to this
    writer's tree, and the consume applied the queued deletion after the
    inbox's entries, over whatever they had just adopted. The file went,
    the window clear dropped the write's inbox entry, and the acked bytes
    stayed at their key, cited by no manifest and tracked by nothing: no
    agent's tree and no fresh checkout would ever show them.
  - *The fix:* a queued deletion now applies only while the key is absent.
    A key holding an object means a newer write superseded the deletion.
    That is the rule the queue's upserts already followed; the cost is one
    HEAD per queued deletion of a file still on disk.
  - *Found by:* the formal model, the first time it modelled the queue
    (`LeanBarrierLeaseQueueTombstoneOverHitl`, `Inv_HITLTracked`,
    19 steps). No drill had reached it.
  - *Pinned by:* `a_ui_write_over_a_peers_delete_survives_the_queued_tombstone`,
    which fails on 1.54.0 with the write cited by nothing, in no inbox and
    in no tree.
- **lean: a writer lost between an upload and its commit no longer leaves
  the trees and the bucket disagreeing (finding 10).**
  - *The problem:* the lost writer's bytes stayed at a cited key, cited by
    nothing and tracked by nothing. A fresh checkout read them, while a
    live writer that never touched the path again kept the cited version.
    Only a new writer's checkout healed it.
  - *The fix:* a writer now sweeps for such an object every
    `FLINT_SYNC_UNTRACKED_SWEEP_SECS` (default 3600, 0 = off; one LIST of
    the files prefix per sweep). An object untracked past the gateway's
    600 s grace goes into the inbox, the way a UI write is tracked. The
    next consume adopts it where the path is clean and preserves it beside
    the agent's edit where it is not, and the next commit cites it.
  - *Checked first in the formal model,* tracking at any time, even while
    a live writer's upload is in flight: every invariant holds
    (`LeanBarrierLeaseOrphanTracked`), and without the sweep a quiet
    workspace keeps the bytes (`LeanBarrierLeaseOrphanDiverges`).
  - *Pinned by:*
    - `a_writer_killed_after_its_upload_does_not_leave_the_trees_diverged`,
      no longer ignored;
    - `the_floor_sweeps_for_untracked_uploads_only_past_the_grace_and_when_due`.

    Removing the inbox append, the grace or the floor hook each fails one
    of them.
- **flint-lean chart: the install notes' example workspace could not be
  mounted.** It set `endpoint: http://s3-proxy…` and `credentialsSecretRef`,
  a field nothing reads under CSI delivery (it named the webhook-era
  syncer Secret), and had no `uid` or `consumers`, which a mount requires.
  The notes now show `region`, `uid`, `gid` and `consumers`, and the CRD
  says the field is not read.
- **docs: `docs/flint-lean-for-agent-fleets.md` described the retired
  webhook shape** (a label, an injected sidecar, a namespace Secret, chart
  0.3.0). Rewritten for CSI delivery and run end to end against the
  published `flint-lean` 0.11.0 and `flint-s3-csi` 0.3.0 on kind: install,
  credentials, a workspace, a pod, read-only agents (the refusal, EROFS,
  `readEnforcement: cooperative` on a static broker), publish, the bucket
  layout, teardown. The HTML and PDF are regenerated from it.

### Known limitations

- **lean on Ozone 2.2.x: one writer per workspace.** Ozone 2.2.1 ignores
  `If-Match` on `DeleteObject` (HDDS-14907, fix version 2.3.0), so a
  second writer's garbage collector can delete the first writer's upload.
  S3 enforces it. The syncer does not refuse the configuration yet.
- **lean gateway: a UI write can wait up to the window deadline (180 s)**
  behind a barrier that died mid-window.
- **lean: conflict copies under `.flint/lean/conflicts/` are never
  collected.** Every concurrent overwrite keeps both versions, by design;
  a 300-second drill leg with six writers and a UI over 30 shared paths
  left 4,985 of them. A bucket lifecycle rule on that prefix is the
  answer for a workload that contended that hard.
- **lean formal model:** the gate's standing red is gone — the sentinel
  world on the code's shape (`LeanBarrierLeaseSentinelImpl1`, one path)
  holds exhaustively with the refined `Inv_AckBoundaryCoherent`, as do a
  three-writer world and the unguarded fast path. Two worlds are open:
  the two-path sentinel world does not fit a laptop, and the crash world
  (`LeanBarrierLeaseSentinelImplCrash1`) violates `Inv_HITLTracked` in 19
  states at a point the code recovers from — the invariant does not
  credit a checkout's adoption of an object newer than its citation. Both
  branches of that recovery are pinned by tests.

## [1.54.0] - 2026-09-14

### Added

- **lean: read access per agent pod.** A lean volume mounted with the
  pod's standard `csi.readOnly: true` is now bound read-only into the
  tenant (it was bound read-write whatever the pod asked — finding S1 of
  `docs/plans/flint-lean-per-user-access-design.md`), and its syncer runs
  with `FLINT_SYNC_ACCESS=read`: no fence, no barrier, no inbox consume,
  no garbage collection. Each floor tick reads the inbox and the manifest
  pointer — two GETs, as an idle writer — and runs a whole-tree `sync`
  when either moved, so the reader's tree follows other writers and UI
  writes. A `.flint/publish` touch is answered `refused-read-only`;
  `capabilities.json` carries `access` and a reader advertises
  `["sync", "remote-seq"]`; `.flint/AGENTS.md` has a "Read access"
  section. Access is per pod: one workspace carries read-write and
  read-only agents at once, and a reader never delays a writer. Pinned by
  seven battery tests (a writer and a reader on one workspace with every
  request a reader sends checked against the read verbs; an idle tick of
  exactly two GETs; the refusal; the drain; the refused one-shot verbs;
  the marker) and nine mutations, each failing the test meant for it.
  The credential that makes the bucket enforce it is the next entry.

- **s3-csi: read-only consumers, and a credential that cannot write.**
  Both mount CRDs (`FlintLeanWorkspace`, `FlintPassthroughMount`) gain
  `spec.consumers.readOnlyServiceAccounts`: an SA listed there mounts
  read-only and never wider. On a `FlintLeanWorkspace` its pod's csi
  volume must say `readOnly: true`, or the mount is refused with that fix
  named: the live drill measured that the container runtime remounts a
  volume with the pod's own `rw`, so no plugin bind can make a lean tree
  read-only for a pod that asked for read-write (see Fixed). On a
  `FlintPassthroughMount` `readOnly: false` is narrowed, because
  mount-s3's filesystem is itself read-only. The most specific entry decides, and at equal specificity the
  narrower: a name beats `"*"`, and the read-only list beats the read-write
  one. The plugin decides one access per publish — the CR's lists
  narrowed by `csi.readOnly` — and the bind, mount-s3's `--read-only`, the
  syncer's mode and the broker registration all follow it (a passthrough
  CR's own `readOnly` narrows it too). The broker narrows the
  registration by the CR again at every exchange and mints a read grant
  as a credential that cannot write, where the backend can express one:
  `sts` attaches a session policy of `GetObject`/`GetObjectVersion` on the
  CR's prefix and `ListBucket`/
  `ListBucketVersions` conditioned on it (a session policy only narrows the
  role); `rest` sends `"access"` and `"onBehalfOf"` and the door scopes;
  `static` hands out `broker.static.readSecretRef`'s keys, and without
  one hands out the one key and says `readEnforcement: cooperative` on
  `/v1/status`. A read-write grant keeps the role's own scope, as before.
  `issued` and `registered` lines carry `access`, `enforcement` and
  `on_behalf_of`, from a new pod-authored, audit-only volume attribute
  `chert.us/on-behalf-of`. The lean operator reports `AccessIsolation`:
  `False/Cooperative` under `identity.mode` `static` or `ambient`, and
  `Unknown/DecidedByBroker` under the broker, whose backend it cannot see.
  Checked live against MinIO RELEASE.2025-09-07 by
  `lean/e2e/access/read-grant-minio.sh` (13/13, twice): a read-only syncer
  runs, checks out and follows a writer's edit, add and delete on keys
  narrowed by the broker's exact policy; those keys are denied PUT and
  DELETE under the prefix and GET and LIST of another prefix, while the
  parent user's are not; and a READ-WRITE syncer on them fails its barrier
  with `403 AccessDenied` and leaves the manifest pointer unchanged. With
  `s3:PutObject` added to the policy, or its prefix bound removed, the
  same script fails. Twelve unit mutations each fail their test. The same
  mechanisms on real nodes and AWS are the next entry; Ceph RGW is not run.

- **flint-store 0.1.3: `S3Store::with_credentials(bucket, endpoint, region,
  access_key_id, secret_access_key)`** — an S3 store from an explicit key
  pair and endpoint, addressed path-style, for test rigs and integrations
  against MinIO, Ozone's S3 gateway or localstack. It reads nothing from
  the environment (no credential chain, `AWS_REGION`, `AWS_ENDPOINT_URL`
  or profile) and is not async. Every client the store holds — requests,
  the raw read path, presigning — signs with the given key in the given
  region; the tests address the endpoint by NAME, because the SDK's S3
  endpoint rules go path-style on their own for an IP literal and both
  path-style mutations passed against `127.0.0.1`. An ignored live test
  (`FLINT_STORE_TEST_S3_*`) round-trips conditional writes; it passed
  against MinIO RELEASE.2025-09-07, and failed with
  `403 SignatureDoesNotMatch` when the environment held the right key and
  the argument a wrong one.
- **flint-lean-gateway 0.4.1: `connect_with_credentials`**, the same
  constructor returning the `Arc<dyn ObjectStore>` a `Workspace` takes.
- **The access drill on a local kind rig** (`s3csi/e2e/local-access.sh`,
  53 ok). The broker's `sts` backend against a real OIDC STS: MinIO trusting
  the cluster's own service-account issuer, with `sts-tap.py` logging the
  policy on the wire. The reader's held keys cannot write, the writer's can,
  and mount-s3 reads under the policy without `GetObjectAttributes`.
  gVisor: a write then an immediate publish under runsc is cited in full
  (F7, 1000 files); a runsc reader gets EROFS; the gofer serving its
  `/workspace` mounts it read-only; the UDS door is refused under runsc
  and reachable under runc. The lean operator's `AccessIsolation` for each
  identity mode, and its transition. Run on arm64 (kind) and on amd64 EC2
  nodes (AL2023, containerd 2.2), 53 ok on each; runsc on systrap (i4i.large
  exposes no `/dev/kvm`).
- **flint-store 0.1.4: `ReadOnly`; flint-lean-gateway 0.5.0:
  `Workspace::read_only`** (per-user access design §4.6, phase E).
  `ReadOnly::new(Arc<S>)` wraps any `ObjectStore`. Its 15 write methods
  answer `StoreError::Auth("read-only store: <verb> <key>")` and send
  nothing; a presigned PUT and `bootstrap` count as writes. Its reads,
  including the trait's defaulted ones (`get_range_segments`,
  `get_version`, `lifecycle_rules` and the rest), go to the inner store,
  so an S3 store keeps its own overrides. `Workspace::read_only(store,
  prefix)` builds a workspace on that wrapper. The 6 reading verbs answer
  as on `new`. The 15 writing verbs, the syncer-facing four included,
  answer the new `VerbError::ReadOnly` (403 `read-only`, not retryable)
  before any request, and `is_read_only()` reports which kind a
  workspace is. Because `store()` is public, the wrapper is what refuses
  a write sent around the verbs. The credential is still the
  enforcement: build a read-only workspace on a client that cannot
  write. The HTTP router is unchanged. Pinned by a store test that calls
  every trait method through a double recording each call by name, by a
  census filing every trait method and every public verb, by the
  gateway's refusal, bypass and read tests, and by a control in which
  every writer writes on `Workspace::new`. Six mutations each fail their
  test. **Semver:** flint-store's change is additive (0.1.4). The
  gateway's is breaking (0.5.0): `VerbError` is not `#[non_exhaustive]`,
  so an exhaustive `match` on it stops compiling. The gateway's
  `flint-store` requirement must move to 0.1.4 when both are published.
- **s3-csi: the access drill on real nodes** (`s3csi/e2e/aws-access.sh`,
  `aws-access-iam.sh`, `sts-shim.py`; design §10.6). One all-spot EC2
  cluster, a real bucket, and three broker arms:
  - `sts`, answered by a stand-in that forwards the broker's session
    policy verbatim to AWS STS `AssumeRole` on a bucket-wide role;
  - `static` with a read key;
  - `static` without one.

  Mixed readers and writers run on a loop-image lean tree, on a
  plain-directory one, and on passthrough. The drill judges the host's
  copy of every tenant bind and the container's, each pod's `issued`
  line, the stand-in's own record of which exchanges carried a policy,
  and AWS's answer to the keys each pod actually holds. Three runs:
  - Run 1 found the defects below.
  - Run 3, on the fixed image, passed 90 of 90 judged checks, and arms
    B and C passed 16 of 16. A spot reclaim voided one leg, which
    passed in runs 1 and 2.
  - The policy AWS received was byte-identical to the unit test's.
  - Readers' keys were denied PUT, DELETE and other prefixes.
  - A writer narrowed while running got a read key at its next refresh
    and published nothing more.

### Changed

- **Crates: flint-store 0.1.4, flint-lean 0.7.0, flint-lean-gateway 0.5.0.**
  flint-lean is breaking: `LeanConfig.access`, `BarrierReport.outranked`
  and `Capabilities.access` are new public fields, beside the new `Access`
  type and `reader` module. flint-lean-gateway is breaking: a new
  `VerbError::ReadOnly` variant, and it re-exports `LeanConfig`. flint-store
  adds `ReadOnly` and `MemoryStore::inject_compose_swept`. Publish in that
  order: each requires the one before.
- **s3-csi: a lean tree is a plain directory by default; `sizeLimitGib` is
  enforced only with `workers.quota: true`.**
  - **Why:** the loop-mounted ext4 image that enforced the ceiling costs
    speed. On an i4i.large, n=5 (`docs/plans/flint-lean-loop-image-perf-2026-09-15.md`):
    - buffered sequential writes: 0.57x a plain directory on local NVMe,
      0.54x inside a tenant pod on the EBS root;
    - 4 KiB writes with an fsync each (git's and databases' shape):
      0.44–0.87x on every disk. Direct I/O on the loop device recovered the
      buffered path but not this one.
  - **And space:** the image never returned space the tenant freed. A
    bench's write-and-delete cycles drove an 8 GiB root disk into
    kubelet's eviction threshold.
  - **The cost of the default:** nothing enforces the declared ceiling. A
    runaway tree can fill the node's root disk, and kubelet's
    ephemeral-storage accounting does not count it.
  - **Opting back in:** the chart comment and the `sizeLimitGib` field say
    all of this. `run-s3csi.sh setup` sets `workers.quota=true`, since its
    S18 tests the ceiling.
  - **Verified:** on EC2 the default published the tenant's tree as the
    root XFS directory, and `workers.quota=true` still gives `/dev/loop0`.

### Fixed

- **flint-forge chart: the checked-in `FlintRepo` CRD lacked `spec.packs`**
  since 1.48.0 (`baf11c7b`). The operator applies its compiled-in CRD at
  start, so only a fresh install was affected, until the operator came up.
  Regenerated with `crdgen forge`. `scripts/release.sh` never compared
  forge's CRD, and its lean comparison skipped silently when `crdgen`
  failed; one check now covers the share, lean and forge CRDs and refuses
  on a stale or missing file and on a `crdgen` failure (each case run).
- **s3-csi broker: a read grant's session policy named
  `s3:GetObjectAttributes`**, which nothing flint runs calls and which Ceph
  RGW Squid's policy parser does not know; RGW refuses a policy with an
  unknown action whole, so every `sts` read grant would have been refused
  there (read from RGW's source, not run). The policy is now `GetObject`,
  `GetObjectVersion`, `ListBucket` and `ListBucketVersions`.
- **s3-csi: a read-only lean bind was read-write on the host.** The plugin
  bound the tree into the tenant's target and then remounted the target
  read-only. The plugin's `/var/lib/kubelet` is a Bidirectional mount, and
  propagation carries mount events, not a later flag change on one
  instance: the plugin saw `ro`, the host copy kubelet hands the container
  stayed `rw` (found on EC2, kernel 6.18, by the access drill's host-side
  check). A read-only target is now bound FROM a staging bind that is
  already read-only, so every propagated copy is born `ro`; the stage sits
  in the volume directory and is unmounted straight away, and every
  removal path unmounts it too. Measured on the node before the change: the
  old shape left the host copy writable, the staged one refused the write,
  and util-linux's one-call `mount --bind -o ro` behaved like the old one.
  A pod that asked `readOnly: true` was read-only in its container anyway,
  through kubelet; the host copy matters for anything that reads the host
  path, such as a gVisor gofer (not measured).
- **flint-s3-broker logged its static secret access key.** The start-up
  line printed the whole backend configuration at INFO, including
  `FLINT_S3B_STATIC_SECRET_ACCESS_KEY`, in every broker pod's log since the
  broker shipped (`fcac038f`, v1.45.0). The backend's `Debug` is written by
  hand: a key id shows its first four characters, secrets and session
  tokens print `<redacted>`, and a `rest` door's extra headers print their
  names only. A test prints the configuration with every secret field set
  and fails if any value appears (mutation-checked).
- **lean: a publish ack said `ok` for a boundary that did not carry the
  agent's change.** Two routes, both answered `partial` now, with the
  path in `report.dropped`. (1) The agent deleted a file another writer
  had changed and the change had not reached its tree: the merge keeps
  the other writer's version (delete/modify resolves foreign-wins) and
  the delete publishes at the next boundary, but the ack named a seq that
  still cited the file. Found by the formal model — the exhaustive run of
  the sentinel world under the barrier lease, past the depth-19 stop that
  had hidden it (`Inv_AckImpliesCited`, depth 20). (2) An upload that
  published nothing (a large file that drifted mid-transfer, or whose
  assembly was swept) was not counted either. **The drain had the same
  hole, with worse consequences:** it attested a boundary missing such a
  file, and an attested drain lets the node remove the tree that held the
  only copy. It now refuses, and the binary's retry publishes the path.
  Four syncer tests (two writers for the delete; a new
  `MemoryStore::inject_compose_swept` for the upload), each failing on the
  old code, and five mutations, each failing the test meant for it.

### Known limitations

- **s3-csi: `sizeLimitGib` is advisory unless a node runs with
  `workers.quota: true`.** The default tree is a plain directory on the
  node's root filesystem. kubelet's ephemeral-storage accounting does not
  count it, so a runaway tree can fill the node's disk. With the quota on,
  a block the app frees stays allocated in the loop image until the volume
  goes.
- **s3-csi broker: a `static` backend without `broker.static.readSecretRef`
  serves readers `cooperative`.** The mount and the syncer keep the pod
  read-only; its key could write. `/v1/status` says so.
- **lean gateway binary: no read-only door.** `Workspace::read_only` is in
  the crate; the HTTP gateway serves writers only.
- **gVisor: the UDS door is unreachable from a runsc tenant** (the socket
  is visible, the connect is refused). The file protocol works. Read
  access under gVisor was run on systrap only; i4i.large exposes no
  `/dev/kvm`.
- **Not yet run: read grants on Ceph RGW** (the `GetObjectAttributes`
  change comes from reading RGW's policy parser) **and AWS STS against a
  public OIDC issuer** (the drills used a SigV4 stand-in on AWS and MinIO's
  own STS).
- **lean on Ozone 2.2.x: one writer per workspace.** Ozone 2.2.1 ignores
  `If-Match` on `DeleteObject` (HDDS-14907, fix version 2.3.0), so a
  second writer's garbage collector can delete the first writer's upload.
  S3 enforces it. The syncer does not refuse the configuration yet.
- **lean: a writer lost for good between an upload and its commit** leaves
  an uncited object the trees and a fresh checkout disagree about until a
  writer rewrites the path. No acknowledged write is lost.
- **lean gateway: a UI write can wait up to the window deadline (180 s)**
  behind a barrier that died mid-window.
- **lean formal model:** `LeanBarrierLeaseSentinel` still violates
  `Inv_AckBoundaryCoherent` at depth 19 (the invariant's refinement is
  open), and with that invariant removed the same world violates
  `Inv_AckImpliesCited` at depth 20 — the ok ack over a delete another
  writer's edit outranked, which the syncer now answers `partial`; the model
  does not yet mirror that fix. The model also still has no empty-install
  rule (every install advances the manifest seq). (TLC runs of 2026-09-14.)

## [1.53.0] - 2026-09-14

### Added

- **lean: a contention drill for several writers on one workspace.**
  `lean/e2e/writers-live/contention.sh` runs N `flint-sync run` writers on
  one host against one prefix, each driven by the drill's agent, and
  judges the run with a fresh checkout every writer's tree must match plus
  a HEAD of every citation; `contention_analyze.py` reads the event traces
  (claim wait, the hold and its parts, handoff latency, cell occupancy, ack
  latency and timeouts, lost handoffs, deposals, idle requests). The
  commit section's tail is now traced (`window_clear`, `sweep`,
  `handed_off`). 19 runs on real S3 measured this release against v1.52.0
  and found the two fixes below; the table is §10.3 of
  `docs/plans/flint-lean-writer-lease-and-gated-assessment.md`.
- **docs: the lean protocol poster** (`docs/architecture/lean-protocol/`) —
  several writers on one workspace as a strongly consistent shared log with
  eventually consistent working copies, drawn in time: a swimlane sequence
  with the fence holds and the lag bands, one writer's tick as a state
  machine, why the log is strong and why a copy is eventual, and the systems
  in the same class. The book of posters is seven pages; the lean data-flow
  poster no longer calls the syncer the only writer.

### Changed

- **lean: a pull-only boundary no longer queues for the publish fence.**
  A barrier that found the manifest moved while it had nothing of its
  own to upload, delete, consume, remove or re-cite still claimed the
  cell, opened and cleared the window HITL writers wait on, and handed
  the cell on — to install nothing, since its merge could add nothing.
  In the writers drill 65 of 191 claims were such barriers. It now takes
  the other writers' changes into its local queue and their manifest as
  its merge base without the fence: one such boundary costs 4 GETs where
  it cost 18 requests (4 of them to the cell, 2 inbox writes), and it
  never waits behind a publishing writer. A merge that would add
  something (a mirror flag to restamp) still goes through the commit
  section. Pinned by `a_pull_only_boundary_takes_no_fence_and_writes_nothing`
  (fails with the arm disabled) and
  `a_pull_only_boundary_inside_a_peers_commit_section_converges`, which
  runs the pull between a peer's manifest CAS and its GC delete — the
  interleaving the fence used to rule out.
- **lean: the waiter at the head of the fence queue polls every 200 ms.**
  The holder's handoff reserves the cell for the queue head, and in the
  writers drill (1 s polls) the released cell stood idle a median 614 ms
  before that waiter claimed it — on top of a 973 ms median hold, with
  the rest of the queue behind it; with the pull-only claims, that put
  the cell near saturation and the claim wait at 7.2 s p50. Only the head
  polls faster (`lease::CLAIM_POLL_HEAD_MS`); deadness is still judged on
  observations spaced 10 s apart, so the deposal thresholds do not move.
  `only_the_queue_head_is_told_to_poll_fast` pins which waiter it is.
  Measured live with the two fixes below (§10.2-10.3 of
  `docs/plans/flint-lean-writer-lease-and-gated-assessment.md`).
- **lean: the chunk reaper no longer HEADs every chunk it will keep, inside
  the fence.** A contention drill (six writers on one workspace, 5 s floor,
  real S3) traced 700-920 ms of a 1.0-1.3 s commit hold to `sweep_chunks`,
  which dated every unreferenced chunk with a HEAD, one at a time, while
  holding the fence — and every publish supersedes chunks that then sit in
  the hour-long grace, so the cost grew with the last hour's publishes. A
  chunk the listing already shows inside the grace is now kept without a
  HEAD (a rewrite only makes an object younger, so the listing bounds the
  HEAD's age from above); every deletion still rests on a HEAD taken at
  delete time. The hold fell to 0.40 s and the median claim wait to zero.
  `the_chunk_reaper_does_not_head_what_the_listing_shows_inside_the_grace`.
- **lean: a fence handoff that races the queue no longer leaves the cell
  held.** Every waiter's enqueue moves the cell's token, so a holder's
  handoff can 412 twice in a row, and S3 answers a racing conditional write
  with 409 ConditionalRequestConflict; `release` read the second 412 as
  "deposed" and the 409 as a failure and returned with the cell still held.
  The same drill lost 0-6 handoffs a run in every build, v1.52.0 included,
  and once a stranded cell had no next claim from its writer the queue
  waited out the 60 s deposal. The handoff now retries while a fresh read
  still names this holder at this epoch: 0 of 696 handoffs lost, no
  deposal, no ack past the agents' 15 s timeout in 679.
  `a_handoff_that_races_the_queue_still_hands_the_cell_on`.
- **flint-store 0.1.2: the shared-prefix report says one prefix belongs to
  one product.** The warning a forge repository or a lean workspace logs
  when it finds the other product's lease cell under its own prefix said
  "one prefix has exactly one writer", false for a lean workspace since
  v1.52.0, whose writers take turns at one cell. What it detects, and what
  nothing enforces, is two products on one prefix; the wording now says so.
  flint-lean 0.6.0 and flint-lean-gateway 0.4.0 depend on it.

### Known limitations

- **lean on Ozone 2.2.x: one writer per workspace.** Ozone 2.2.1 ignores
  `If-Match` on `DeleteObject` (HDDS-14907, fix version 2.3.0), so a
  second writer's garbage collector can delete the first writer's upload.
  S3 enforces it. The syncer does not refuse the configuration yet.
- **lean: a writer lost for good between an upload and its commit** leaves
  an uncited object the trees and a fresh checkout disagree about until a
  writer rewrites the path. No acknowledged write is lost.
- **lean gateway: a UI write can wait up to the window deadline (180 s)**
  behind a barrier that died mid-window.
- **lean formal model:** `LeanBarrierLeaseSentinel` still violates
  `Inv_AckBoundaryCoherent` at depth 19 (the invariant's refinement is
  open), and the model has no empty-install rule, so this release's
  pull-only boundary and handoff retry are covered by tests and the drill,
  not by the model.

## [1.52.0] - 2026-09-14

### Added

- **lean: a protocol event trace and per-kind request counters, so a
  multi-writer run that goes wrong can be reconstructed afterwards.**
  `FLINT_SYNC_EVENT_TRACE=1` (`spec.eventTrace: true` on the CR, stamped
  into the worker env; off by default) makes the syncer write one JSON
  object per protocol step to stderr — consume and tombstone actions,
  the scan, each upload's outcome and etag, every claim verdict with the
  cell it saw, observed-citation re-reads, the merge, the manifest CAS,
  each guarded delete, the local queue, fences, acks, syncs, and
  `barrier_end` with the barrier's cumulative requests. Every line starts
  `{"ts_ms":…,"mono_ms":…,"holder":…,"ev":…`, so a parser can pick them
  out of the prose logs without a schema negotiation. `flint-store`
  gains `RequestCounter` and `ObjectStore::request_counts` (get, head,
  put, copy, delete, list, multipart), counted by the S3 store at each
  request site and mapped from the in-memory store's op counts. For
  drills only, `FLINT_SYNC_DRILL_HOLD_GC_SECS` holds a barrier once
  between its GC HEAD and its conditional DELETE, the two-request window
  the first two-writer finding lived in.
- **lean: `flint-sync manifest`** prints the resolved manifest and a HEAD
  of every citation as one JSON line (`seq`, `pointer_etag`, `entries`,
  `heads`). Read-only — no lease, no state lock, no tree — so it answers
  while a syncer runs; one HEAD per entry, meant for drills and for an
  operator asking whether every citation resolves.

### Changed

- **lean: the publish fence is held per BARRIER, with a FIFO ticket —
  several writers share one workspace and none waits for another's
  lifetime.** The lease used to be claimed before checkout and held for
  the pod's life, and a live holder was never deposed, so a second
  writer on the same workspace sat in `ContainerCreating` until the
  first pod ended. Now a barrier runs its consume, scan and uploads with
  no lease at all (every PUT is guarded by the object's own etag), claims
  the cell only for its commit section — merge, manifest CAS, guarded
  deletes, baseline — and hands it to the queue head when done, keeping
  its echo on the released cell. A claimant that finds the cell held or
  reserved for someone else queues once and polls every second; a holder
  that stops moving for 60 s inside its commit section is deposed with
  the rotation as before, a reservation quiet for 20 s is skipped, and a
  wait past 150 s fails that barrier for the next floor to retry (its
  uploads stand and are adopted by `flush_uuid`). The cell gains
  `waiters` and `handoff`; `flint-store` gains `epoch_enqueue` and
  `epoch_handoff` (the plain `epoch_release` is unchanged for the tier
  hub). Nothing renews a lease between barriers, and nothing replaces the
  renewal with a liveness object: the fence judges a holder dead from its
  own cell, and agents read `.flint/remote.seq` locally. The operator's
  `SyncerObserved` names the binary that ran the last boundary (the echo
  the released cell keeps). The gateway's `wait_cited` no longer refuses
  at once when no syncer holds the lease — an idle workspace holds none,
  and the bucket cannot tell a dead syncer from an idle one — and answers
  202 `citation-pending` when the caller's timeout passes. An idle writer
  never claims, so the renewal is no longer its credential probe: the
  floor tick records and clears `authPausedSinceUnix`.
  **A fence is a retry, not a death:** a holder deposed mid-commit
  abandons that barrier (nothing installed, the pending sentinel stands)
  and its next barrier claims again — so `refused-fenced` acks, the
  `fenced` marker state, `gauges.state` and `flint_lean_fenced` are gone,
  `capabilities.json`'s `state` is always `live`, and a syncer never
  exits on a fence. `checkout`, `sync`, `status` and `ctl` never claim;
  `rescope` still holds the fence for its run; the one-shot `barrier`
  claims inside like the loop's. `.flint/AGENTS.md` gains a paragraph on
  sharing a workspace (disjoint files merge; a same-file edit is
  last-boundary-wins with the loser preserved and recorded on both
  sides); its model's rule 4 no longer says "one writer", and it says
  that other writers' changes reach the tree at the next boundary or two
  rather than waiting for a `sync`. Local falsifiers L1–L8 are unit tests (two writers publish at
  once, disjoint edits cross, a same-path edit is preserved, the ticket
  hands the cell to the queue head, a dead handoff is skipped, a dead
  holder mid-commit is deposed and its CAS fenced, readers never write
  the cell, an idle boundary costs no cell request and a publishing one
  costs four); `lean/e2e/run-writers.sh` is the cluster form, written and
  not yet run; run-chaos.sh's C2/C3 are re-derived and not yet run.
  Design: `docs/plans/flint-lean-writer-lease-and-gated-assessment.md`
  §4, §10.
- **lean: two writers on one workspace no longer delete, strand or miss
  each other's changes.** The per-barrier fence above made uploads
  lease-free, and the model tranche written for it, plus the tests
  written to check that tranche against the code, found six places where
  a second LIVE writer broke rules one writer had kept. Each is now a
  failing test before its fix and mutation-checked after:
  (1) the garbage collector HEADed an object, recognized its etag and
  deleted it unconditionally, so the other writer's upload of the same
  path landing between the two was deleted and then cited — the delete
  now carries `If-Match` on the recognized etag (`flint-store` gains
  `ObjectStore::delete_if_match`, whose default REFUSES rather than
  falling back, S3 sends `If-Match` on `DeleteObject`, and
  `probe::probe_conditional_delete` with its negative control;
  `flint-sync probe-conditional` runs it after the PUT leg. S3 enforces
  it. **Ozone 2.2.1 does not** — a `DELETE` with a wrong `If-Match` answers
  204 and deletes (conditional DeleteObject is HDDS-14907, fix version
  2.3.0, unreleased) — so on Ozone 2.2.x run ONE writer per workspace: a
  second writer's collector can delete the first writer's upload there,
  and nothing in the syncer refuses the configuration yet); (2) an upload that found its bytes
  already at the key cited that etag with no lease held, and the other
  writer's collector could remove it first — observed citations (adopts,
  citation repairs) are re-read inside the commit section and withheld
  when gone (`adopt-withheld`, `status: "partial"`, the path publishes
  next boundary); (3) `sync` advanced its merge base to the manifest for
  a path whose remote truth came from an older inbox entry, skipping a
  change the tree never received — the base is kept for such paths;
  (4) a writer's merge queued the other writer's changes as
  `merge-preserved` entries in the SHARED inbox, where the other
  writer's consume found its own bytes and dropped them, so the writer
  that needed them never converged — they now sit in a writer-local
  queue (`foreign-queue.json`), written before the baseline; (5) a
  peer's DELETE never reached the other writer's tree — the same queue
  carries deletions, and consume removes a clean copy and keeps a
  modified one with a `consume-foreign-delete-vs-dirty` record; (6) two
  idle writers traded empty manifest generations (and fence claims)
  every tick — a barrier whose merge adds nothing installs nothing.
  Still open: a writer that supersedes the other writer's not-yet-cited
  upload leaves that writer citing a generation the key no longer holds
  until the superseding writer commits (no bytes lost); and a writer lost
  for good between an upload and its commit (pod replaced, node gone)
  leaves an uncited object that the manifest, a fresh checkout and the
  live trees disagree about until some writer rewrites the path (a
  container restart or a relaunched worker does not produce it). The formal model
  gains `SyncKeepsHiddenBase` with a green control
  (`LeanBarrierLeaseSyncOverlayHolds`); the writer-local queue and the
  empty-install rule are convergence properties it does not yet model.
  Design record: `docs/plans/flint-lean-writer-lease-and-gated-assessment.md`
  §10.1.
- **lean gateway: a UI write no longer overwrites a writer's upload that
  its commit has not cited yet.** Found by the formal gate on the fixes
  above (`Inv_HITLDurable`, two writers with sentinels): uploads hold no
  lease, so nothing kept the gateway off a key while a writer uploaded
  it, and the gateway's PUT was conditional on the key's CURRENT etag —
  that upload. Another writer then consumed and cited the UI's write and
  dropped its inbox entry, and the uploading writer's commit re-cited its
  own generation over it: the UI's acked write was uncited, untracked
  and preserved nowhere, and the manifest cited bytes the key no longer
  held. `put_file` and `promote_draft` now overwrite only a version the
  workspace tracks — the manifest's citation, or one an inbox entry
  names — and answer anything else with the retryable
  `concurrent-write` (409), before any precondition is judged; the UI
  retries and overwrites the version that commit cites. An untracked
  object older than 600 s (`UNTRACKED_GRACE_SECS`) may still be
  overwritten, so a UI write over a crashed writer's orphan upload
  answers 409 for up to ten minutes. The rule is
  `flint_lean::inbox::hitl_may_overwrite`; a syncer repro and a gateway
  test fail without it, and the model gains `HitlOverwritesTrackedOnly`
  with its mutation `LeanBarrierLeaseHitlOverUncited`. The grace carries
  no safety of its own: with the commit-section re-read below, a UI write
  that overwrites ANY object is still never lost
  (`LeanBarrierLeaseHitlOverAnyVerified`).
- **lean: an upload whose base a peer's garbage collector removed no
  longer wedges the writer on S3.** Found by the writers drill's host leg
  H2 on real S3: after a commit rightly withheld an adopted citation whose
  object a peer had collected, every later barrier of that writer failed
  with `put_whole: 404 NoSuchKey`, and it published nothing again. The
  upload is conditional on the base's etag, and S3 answers If-Match on a
  key that no longer exists with 404 NoSuchKey — Ozone 2.2.1 answers 412,
  and so did the in-memory double. The syncer's "a vanished base is a
  create" rule (the 2026-09-12 review's inbox-5 fix) sat behind the 412
  arm, so it was green in tests and never ran on S3. The 404 now takes
  the same rule on the whole-object PUT and on the compose path, and a 404
  on the knowing supersede parks for the next barrier. `MemoryStore`
  answers S3's 404 by default and Ozone's 412 behind
  `with_if_match_missing_as_412`; the vanished-base test runs against both
  answers and both upload paths, each arm mutation-checked.
- **lean gateway: a UI write refused after its PUT no longer destroys the
  version it would have replaced.** Found by the writers drill's leg A2
  (six writers and a UI on real S3), twice in five minutes: `put_file`
  PUTs the object, then appends the inbox entry that tracks it, and the
  append refused (409 `barrier-window-open`) when a barrier's window
  opened between the admission check and the append. The PUT had already
  replaced a version the workspace tracked — once another writer's acked,
  cited upload, once the UI's own earlier acked write still in the inbox —
  and nothing preserved it: the syncers found the key moved and dropped
  their queued install as superseded, and the refused write was told it
  was not acked. The append now waits for the window to close (a live
  barrier's is one commit section; a dead one's ends at its deadline) and
  runs as its own task, so a client that disconnects mid-wait cannot
  cancel it between the PUT and the append. `promote_draft` takes the
  same path. Three tests in `lean/gateway/tests/verbs.rs` pin it: the two
  tracked shapes, and a caller that goes away after the PUT; a hook store
  opens the window the moment the PUT lands, so the order is never a
  timer's. Restoring the refusal fails all three; appending in the
  caller's future fails the third. The model's `HitlWrite` is one atomic
  step, which is why the gate could not see it. Still open: a request can
  now wait up to the window deadline (180 s) behind a barrier that died
  mid-window.
- **lean: a writer's upload of bytes identical to a version another writer
  just deleted is no longer collected and then cited.** Found by the
  writers drill's leg A3 (churn on real S3) as a manifest citing an object
  that was gone, so a fresh checkout refused the workspace. An S3
  whole-PUT etag is the MD5 of the bytes: a same-content rewrite re-uploads
  to the same etag, so the deleting writer's garbage collection, which
  deletes only the etag it integrated, matched the new upload and deleted
  it, and the rewriting writer's commit then cited it. The commit section
  now re-reads every citation it adds — its own uploads as well as adopted
  and repaired ones — and withholds any that is gone or replaced: the ack
  is `partial`, the conflict record `upload-withheld`, and the next
  boundary publishes the path again. One HEAD per uploaded path, fanned
  out, inside the fence. Pinned by
  `a_peer_upload_of_identical_bytes_before_the_gc_delete_is_not_deleted`,
  which fails with the re-read limited to adopted citations. The formal
  model now lets identical bytes share a version, and found a second
  route the same re-read closes: a peer's upload of new bytes lands
  If-Match the unchanged etag over the rewrite and is committed, and the
  rewriting writer's commit then cited its own version over the peer's —
  the peer's committed edit left uncited. Pinned by
  `a_peer_put_over_an_identical_bytes_upload_is_not_cited_as_the_old_version`
  and the `LeanBarrierLeaseSameBytes*` runs in `lean/formal/`.
- **lean: a peer's change reaches the tree after a restart inside the
  commit, and `remote.seq` no longer reports it integrated early.** Two
  convergence defects of the writer-local foreign queue, each a failing
  test first and mutation-checked after; neither lost bytes in the bucket.
  (1) A barrier queues the other writers' changes its merge carried into
  the manifest at step 7, after the manifest CAS; a restart between the
  two left the merge base at the installed document (the single-writer
  crash rule), where those changes read as already integrated, so the
  tree never received them — an edit or a delete another writer made
  stayed missing from this tree for good, and a later local edit of the
  path would have superseded it. They are now journalled in `intent.json`
  with the installed etag, in the same write, and the next consume
  re-queues whatever step 7 did not take
  (`a_restart_between_the_cas_and_step_7_still_delivers_a_peers_change`
  and `…_delete`, which take the restart at the barrier's own GC delete).
  This is the 2026-09-12 review's deferred barrier-7 item, which needed a
  second manifest writer to reach. (2) The same step moved
  `integrated_seq` in `.flint/remote.seq` to the installed seq while the
  queued changes waited for the next consume, so for up to one floor the
  ticker said "no news" about a tree that lacked them — and the contract
  tells an agent to `sync` before starting on a path the ticker says has
  news. `integrated_seq` now holds while anything waits
  (`remote_seq_reports_news_while_a_peers_change_waits_in_the_queue`).
  Found by the formal model's sentinel world at depth 19
  (`Inv_AckBoundaryCoherent`), whose invariant still needs the matching
  one-directional refinement: `LeanBarrierLeaseSentinel` stays the gate's
  one known red.
- **lean: `uploadPartParallelism` defaults to 8, behind a new upload
  bytes-in-flight bound `uploadInflightMb` (default 256).** v1.51.0
  shipped the 8-wide per-object upload as an opt-in, measured at 3.6–4.2x
  on checkpoint-shaped trees, because nothing bounded what it held: every
  part and every whole body is read WHOLE into memory before its PUT, and
  only counts bounded the window, so peak upload RSS was
  `min(large objects, fanout) x parts x part_size` — a product of three
  numbers nobody sets together, 16 GiB at 8 wide. The store now carries a
  byte gate (`flint_store::gate::ByteGate`: FIFO, so a large request at
  the head is not starved, and a request above the whole budget clamps to
  it so an object bigger than the window still uploads — alone). Every
  local part of a multipart compose is charged from before its read until
  its `UploadPart` returns, and the syncer charges every whole body it
  reads for `put_whole` to the same gate. Measured on the loopback fake
  S3 (4 x 256 MiB, parts 8 wide, fresh fake per leg): peak RSS 280–311
  MiB bounded at 256 (n=4) against 1042–1049 MiB unbounded (n=6) — the
  4 x 4 x 64 MiB the arithmetic predicts — at identical bytes and 46
  requests per publish either way; the old serial-parts default peaked at
  278–279 MiB (n=3). `FLINT_SYNC_UPLOAD_INFLIGHT_MB` on the binary (0 =
  no bound), `spec.uploadInflightMb` on the CR, stamped into the worker
  env; a CR naming its own `uploadPartParallelism` is unaffected. The
  in-memory store composes parts `part_parallelism`-wide through the same
  gate, so the double can fail the way the real store would, and the perf
  fake (`lean/e2e/perf/fakes3`) now speaks multipart and validates the
  full-object CRC-64/NVME at `CompleteMultipartUpload`.

### Removed

- **lean: gated mode, and the mode axis with it.** `boundaryMode` was
  three names for two behaviours — the code never had a cadence branch,
  only "gated or not" — and gated's one benefit to a reader (seeing only
  the points the agent declared) cost a second syncer's worth of code, a
  versioning conformance bar, a version reaper, an operator recovery
  step after every pod replacement, and the two HIGH findings of the
  2026-09-12 protocol review. Versioning is not a first-class concept in
  lean, so the whole of it goes: the staging lane, the citation lane,
  the reaper, `recover-staged`, `probe-versions`, the pinned reader rule
  in checkout, sync and the gateway (with the `dangling-citation` and
  `uncited-bytes` refusals only a pinned manifest could raise), the
  per-entry `version_id` in the manifest (~40 bytes per entry nothing
  read), and the CRD knobs `boundaryMode`, `visibilityLagBoundSecs`,
  `quiesceBoundSecs`, `stagedBacklogCapObjects`, `stagedBacklogCapBytes`
  and `noncurrentRetentionDays` with the operator's versioning probe,
  lifecycle-rule provisioning and stranded-work event. Status columns
  `MODE`, `LAG` and `STAGED` are gone; `BoundaryModeAccepted` is now
  `SpecAccepted` and `BoundaryModeActive` is `SyncerObserved`, which
  names the binary, protocol and last boundary the lease echo carries.
  The one mode is what `hybrid` always was: a fused barrier at every
  floor tick and at every publish touch. `capabilities.json` and
  `gauges.json` drop `boundary_mode`; `/metrics` drops the six gated
  series; the contract in `.flint/AGENTS.md` drops its gated section.
  Nothing under defaults changes, and no deployment carried a gated
  workspace (`docs/plans/flint-lean-writer-lease-and-gated-assessment.md`
  §9). The formal gate drops its 23 gated configurations; the `verbs`
  and `boundary` kind drills drop their gated legs.

### Known limitations

- **lean on Ozone 2.2.x: one writer per workspace.** Ozone 2.2.1 ignores
  `If-Match` on `DeleteObject` (HDDS-14907, fix version 2.3.0), so a
  second writer's garbage collector can delete the first writer's upload.
  S3 enforces it. The syncer does not refuse the configuration yet.
- **lean: a writer lost for good between an upload and its commit** (pod
  replaced, node gone) leaves an uncited object: the manifest, a fresh
  checkout and the live trees disagree about that path until some writer
  rewrites it. No acknowledged write is lost. Pinned by an ignored test.
- **lean: a writer that supersedes another writer's not-yet-cited upload**
  leaves that writer's commit citing a generation the key no longer holds
  until the superseding writer commits (the bytes are preserved).
- **lean gateway: a UI write can wait up to the window deadline (180 s)**
  behind a barrier that died mid-window before it answers.
- **lean formal gate:** `LeanBarrierLeaseSentinel` still violates
  `Inv_AckBoundaryCoherent` at depth 19. The code defect its trace exposed
  is fixed in this release (`remote.seq`); the invariant's one-directional
  refinement is not.

## [1.51.0] - 2026-09-13

### Added

- **lean: the protocol review — one CRITICAL, seven HIGH and eight
  MEDIUM defects fixed before the agent contract ships
  (`docs/plans/flint-lean-protocol-review-2026-09-12.md`).** Five
  adversarial reviews of the syncer's protocol against the contract in
  `.flint/AGENTS.md` — every sentence of which is a promise to an agent
  with no other API — each reproduced first by a test that fails at
  `33abb284`, then fixed, then mutation-checked. The commit point (the
  manifest CAS) held; the edges around it did not:
  - *The manifest cited the scanned size while the upload carried the
    file as it stood at read time* (CRITICAL). A file that grew during a
    cadence tick — a checkpoint being streamed — was cited short, and
    every fresh checkout of that entry over 16 MiB failed its CRC fold:
    the successor pod exited 1 in a loop with the bytes intact in the
    bucket. The manifest now cites the uploaded length. Live-tested on
    runcu (§Live in the review).
  - *One invalid `sync` scope stopped every boundary for the life of the
    workspace.* The scope refusal added on 2026-09-03 returned an error
    the sentinel loop retried every tick: never acked, never retired,
    and returned ahead of the publish honor AND the cadence barrier. An
    invalid request is now the agent's error — a new ack status
    `refused-scope` with a `reason`, retired at once — and both ticks
    continue past a non-fence honor error. A scoped touch coalesced with
    an unscoped one is honoured as the whole tree (it was silently
    narrowed); an oversize scope is refused (its tail was silently
    dropped).
  - *A same-size rewrite inside the scan's second was invisible forever*
    — the make/rsync trap, with no timestamp preservation needed. mtime
    is compared to the nanosecond; baselines written before this compare
    at seconds until each entry is next rewritten, so an upgrade
    re-uploads nothing.
  - *A path parked on a foreign version never un-parked*: every later
    ack said `ok` with `parked: n`, and the drain attested success so
    the node removed the tree with the agent's only copy. A 412 against
    a foreign version is now the consume-dirty rule at upload time — the
    foreign bytes are preserved (`upload-412-preserved`), the agent's
    version is published over them; only a failed preserve still parks,
    and then the ack is `partial` with the path in `report.dropped` and
    the drain refuses to attest. A crashed compose of a > 64 MiB file
    parked the same way because the compose 412 recognizer ignored the
    crash journal; and a 412 whose object had vanished failed the whole
    barrier forever — now a create.
  - *The consume overwrote an agent write that landed during its fetch*
    (a network round trip between the dirty stat and the rename), with
    no record: the stat is repeated after the fetch, and a write in the
    window takes the dirty path.
  - *A file swapped for a symlink between the scan and the upload
    published the link's target* — a file outside the workspace, the
    syncer's own `/proc/self/environ` included. Every upload read is
    now `O_NOFOLLOW` with a regular-file check; a swapped path is
    refused, recorded (`upload-refused-not-regular`) and deferred.
  - *Gated mode*: a consume-dirty inbox entry was never dropped after the
    citation that superseded it and was consumed a second time over the
    agent's published edit; a withheld tombstone survived a file's
    same-stat return and the GC deleted its object. Both fixed.
  - *Lease edges*: a fence whose local settle failed (ENOSPC on `.flint/`)
    replaced the fence with the settle's error and left a leaseless
    syncer running behind a `live` marker; adopting a lost-renew token
    wrote nothing, so a waiting challenger could count a live holder
    dead; a lost acquire response (or a rotation that failed after the
    acquire) skipped the takeover rotation because self-recognition was
    keyed on `holder_id` alone; a raw touch during a restarted claimant's
    wait was never consumed or refused and the predecessor's `live`
    marker stood. All four fixed.
  - Also: `.flint-sync/` is refused by containment as `.flint/` is (a
    planted citation could be materialised into the state directory);
    a crash-orphaned `*.flint-sync-tmp` is never scanned; a fenced marker
    carries a `reason`; publish acks carry `report.conflicts`; the
    operator's stale-upload sweep no longer aborts uploads whose
    `Initiated` the store omits.
  - The contract (`.flint/AGENTS.md`) is corrected where the code
    disagreed with it: `sentinel-deferred` and `drain`, the verbs in
    `cadence` mode, `conflicts.jsonl` rotation, empty lists omitted, the
    mtime rule's clock, fresh nonces, the gated lane applying the inbox
    every tick, `stage-412-parked`, and the two new statuses.
  - Deferred with reasons in the review: a crash between the manifest
    CAS and the window clear against a second manifest writer
    (barrier-7), the legacy-manifest migration fence (mixed-version
    rollouts only), a node clock behind the store's, and two LOW
    bookkeeping edges.
  `flint-lean` 0.3.0 → 0.4.0; `flint-lean-gateway` 0.2.2 → 0.2.3 (its
  `flint-lean` requirement was still `^0.2.0` — unsatisfiable since the
  0.3.0 bump — and is now `^0.4.0`).

- **lean: the default read window is 128 MiB in flight, down from 512 —
  the deployed lean worker was OOM-killed checking out 1 GiB objects.**
  The deployed-door drill found it: the worker for a 6 × 1 GiB tree
  died `OOMKilled` at its checkout, three times over. The plugin-wide
  worker limit is 1Gi (`node.workers.resources`, shared with mount-s3)
  and the syncer's checkout peaked at 1105 MiB RSS with 512 MiB in
  flight at fan-out 32; the host arms of every previous drill ran with
  no cgroup and never saw it. Measured on the same node (`VmHWM`): at
  128 MiB the same checkout peaks at 403–437 MiB (n=3) in the same wall
  time (24.9–25.7 s against 24.1–25.0 s), `mixed` 229 vs 298 MiB at
  equal time, `small` 72 MiB — the window past 128 buys nothing on the
  NIC. The default moves to 128 in the CRD (`fetchInflightMb`), the
  binary (`FLINT_SYNC_FETCH_INFLIGHT_MB`) and the config; a CR that
  names its own value is unaffected.

- **lean/passthrough: the four doors re-measured on real S3, as host
  engines AND as deployed
  (`lean/e2e/perf/results/door-drill-2026-09-12.md`).** i4i.large,
  us-west-1, one node, n=3, every cell a range, every arm behind a
  guard that fails the run (and did, twice, on the rig itself). Host
  engine: lean checkout 24.1–25.0 s on 6 × 1 GiB (2.9x faster than
  2026-09-10), 5.3–5.9 s on 20,000 × 8 KiB (3x), 19.6–19.9 s on the
  checkpoint tree; lean publish 18.3 s / 19.5–20.4 s / 50.5–58.6 s (the
  last is the serial-parts case that `uploadPartParallelism: 8` takes to
  13.8–14.4 s). Passthrough as deployed matches its host engine to
  within a second on every shape. Lean as deployed publishes at the
  engine's speed (19.0–19.4 s / 20.8–22.6 s / 50.8–50.9 s) but checks
  out a many-GiB tree at roughly a third of it (118–206 s on `big`,
  92–115 s on `mixed`): the worker's own checkout, measured by its own
  timestamps, writing into a loop-mounted ext4 image from inside a 1Gi
  cgroup at ~100 MB/s where the node's NVMe takes 309 — the plugin's
  tree substrate, not the syncer, and a follow-up. Also found on the
  way: ambient identity is dead behind cilium (the broker is the path),
  the region gap and the OOM above, and a rig that printed "done" on a
  failure — every one recorded in the results document. The agent-fleets
  guide's cost table now carries these numbers, host beside deployed.

- **lean: the agent contract is a file the syncer writes into the mount
  — `.flint/AGENTS.md`.** flint-lean has no client library and no API: an
  agent interacts with a workspace entirely through files (`.flint/publish`,
  `.flint/sync`, `.flint/capabilities.json`, `.flint/remote.seq`, and the
  `.flint-sync/` records). Nothing told the agent that. The syncer now
  writes the whole contract — the local-copy/boundary model, the two
  verbs with their exact ack shapes and the two ack-matching rules, the
  foreign-change and conflict rules, the mtime-granularity change-detection
  trap, and a do/do-not list — into `.flint/AGENTS.md` beside the
  capability marker, at checkout and on every capabilities write, so it
  always describes the running syncer (an old syncer writes none; a
  fenced one still says so in its marker). The text is the crate's
  `AGENTS.md`, embedded with `include_str!` and exported as
  `control::AGENT_GUIDE_TEXT`; a test (`agent_guide_names_every_advertised_verb`)
  fails the build if the guide ever stops naming an advertised verb or
  the marker's protocol number, and asserts a barrier never publishes it.
  `flint-lean` 0.2.0 → 0.3.0.

- **lean: `uploadPartParallelism` — the parts of one large object can
  upload concurrently on publish (opt-in, default 1).** A publish's
  critical path on the checkpoint shape (one 4 GiB object beside two
  thousand small files) was the single object's multipart upload, whose
  parts went up one at a time: measured on runcu (i4i.large, same node,
  same bucket) a lean publish of that tree took 50.5–51.7 s where
  `aws s3 cp` took 16.9–17.1 s. `FLINT_SYNC_UPLOAD_PART_PARALLELISM`
  already existed in the syncer but nothing set it: the FlintLeanWorkspace
  spec gains `uploadPartParallelism` (default 1) and the node plugin
  stamps it into the worker's fixed env list. At 8 the same publish took
  13.9–14.4 s (3.6x, faster than the CLI); 16 was no better — the NIC is
  saturated at 8. The default is NOT raised: an upload part is held whole
  in RAM and the upload window has no bytes-in-flight bound, so the
  worst case is `min(large objects, fanout) × parallelism × 64 MiB` —
  16 GiB at 8 across 32 large objects. Raise it only with pod-memory
  headroom; the default bump waits on an upload byte-bound
  (`lean/e2e/perf/results/door-drill-2026-09-12.md` §4a).

- **lean: a workspace can name its bucket's region — `spec.region` on
  FlintLeanWorkspace.** The lean worker took its `AWS_REGION` from one
  node-wide plugin setting (`FLINT_S3CSI_REGION`, chart `node.region`,
  default `us-east-1`); a passthrough mount has named its own region
  since its first release, a workspace could not. The deployed-door drill
  found it: a us-west-1 bucket under a us-east-1 plugin, and every lean
  worker crash-looped on its first request (`get_whole: 301
  PermanentRedirect`) while the passthrough mounts beside it ran. The
  spec gains `region` (optional), the launch list carries it as
  `FLINT_SYNC_REGION`, and the node plugin's credential step prefers it
  to the node default (`creds::effective_region`); a static-identity
  Secret's own `AWS_REGION` still wins over both. Unset, nothing changes.

- **lean: delete and rename from outside the pod — declared removals
  (`docs/plans/flint-lean-delete-rename-design.md`, phases B, C, D).**
  A UI could create and overwrite files through the gateway but not
  delete or rename them: nothing in the inbox could say "gone", and a
  caller that deleted the object itself would wedge every checkout. The
  inbox cell gains a `removals` FIELD — a `Removal {path, author,
  requested_unix, moved_to?, refused?}` per path, never a tombstone
  entry — and the barrier gains one pass after the consume: a declared
  removal of a clean path is unlinked, confirmed by lstat, and goes
  STRAIGHT into the delete set, skipping the two-scan guard (a
  declaration is not an absence inferred by a walk), so a rename's
  destination entry and source removal ride ONE manifest generation. A
  removal of a locally-dirty path applies nothing and is REFUSED with
  the reason written back to the cell, attributed to who asked, and is
  never retried. Performed removals leave the cell with the window
  clear, after the manifest CAS, so a listing hides the path for
  exactly as long as the manifest cites it; the intent journal carries
  `declared_deletes` across a crash. `flint-lean-gateway`:
  `remove_file(s)`, `rename_file(s)` (server-side copy, then one CAS
  with both halves; refuses `DestinationExists`, overwrites only its
  own orphan), `withdraw_removal`, `Snapshot::listing()`; on the wire
  `DELETE /files/{path}`, `POST /rename`, `DELETE /removals/{path}`,
  and `/status` counts pending and refused removals. Seven syncer
  tests with three mutation controls (two-scan routing, the dirty
  check, the journal), four API tests, three wire legs including the
  one-predicate path table the design asks for. Phase E: the formal
  model (`lean/formal/LeanSubtree.tla`) gains the removal cell, the
  declared pass in its consume, `HitlRemove`/`HitlRename`, and three
  invariants — a performed rename never shows the moved bytes under
  both names, never leaves neither, and every acked write stays
  tracked — with nine new runs (two strict, four mutations, three
  probes). Modelling it found two places the model was weaker than
  the code (its two-scan rule was inverted, and a consumed path got
  no two-scan protection), both corrected, and one place the code
  was wrong (the early inbox drop, under Fixed).

- **lean: the gateway is a crate — `flint-lean-gateway` on crates.io.**
  A backend that serves lean workspaces to a UI no longer runs a
  `flint-lean-gateway` process and speaks HTTP to it: it depends on the
  crate and calls the verbs in-process. `Workspace::new(store, prefix)`
  is one workspace — an `Arc` and a config, so a thousand cost nothing
  to hold — and its methods are exactly the gateway's verbs: `put_file`
  / `get_file` with the same If-Match discipline, `snapshot`, `status`,
  `request_boundary` / `request_sync`, the five draft verbs, and the
  epoch-validated syncer-facing verbs. `VerbError` is typed and carries
  the status and `error` code the gateway answers with (`status()`,
  `code()`, `retry_after_secs()`, `current_etag()`), so a frontend
  written against the gateway keeps working when the backend moves
  in-process. Two additions the wire never had: `with_window_wait` lets
  a HITL write wait out an open barrier window instead of seeing the
  409, and `wait_cited` waits for the manifest to cite a write (202
  `citation-pending` at once when no syncer holds the lease). The
  binary `flint-lean-gateway` is now `main` around this crate's router,
  built from `lean/gateway` (`stage-prebuilt.sh`, the operator image
  recipe and the e2e build hints point there); `flint-lean` is the
  protocol and the syncer, with warp behind an `http` feature for
  `flint-sync`'s `/metrics` only. The 29 gateway and draft tests moved
  with the code into the crate's `battery.rs`; the API has its own
  eleven-test suite on the in-memory store. `flint-store` and
  `flint-lean` are published alongside it, because crates.io does not
  take path dependencies. The backend talks to the BUCKET, never to a
  syncer: it can run on another cluster, or none, with nothing but
  credentials for the prefixes it serves.

- **docs: an ACID poster — passthrough vs lean, side by side
  (`docs/architecture/acid/`, the sixth page of
  `flint-dataflow-posters.pdf`).** Both doors put whole objects in a
  bucket, so the question a reader asks after the passthrough and lean
  posters is what each one actually promises about a write. The page
  asks the four questions — atomic, consistent, isolated, durable — of
  each door in one matrix, draws the two write paths above it (a file
  becomes an object at `close()`; N objects become a boundary at ONE
  CAS), and names the tie and the two things neither gives.
  Passthrough keeps one ledger, the bucket, and inherits S3's
  guarantees exactly; lean keeps two, the objects and the manifest that
  cites them, and every property it adds is paid for with a recovery
  point on the agent's writes. Drawn with the posters' own kit and its
  seven gates; the checker was shown to fail on a deliberately
  collided copy before the clean run was trusted.

### Fixed

- **lean gateway (`flint-lean-gateway` 0.2.1): an overwrite of a cited
  file read 409 `moved` until the syncer re-cited it.** `get_file`
  preferred the manifest citation over the tracked inbox entry and then
  read guarded on the cited etag, so a browser's overwrite of any file
  older than one barrier was unreadable through the crate and the
  gateway — by every reader, the writer included — for up to a barrier,
  and forever in a workspace no syncer runs on. The listing and the
  sync verb already overlaid the inbox on the citation; the read door
  now does the same, and yields to the citation only for an entry the
  bucket has outrun (the syncer published over it and cited the newer
  bytes; entries leave the cell only after that CAS). One API test with
  both mutations as controls; the battery leg that documented the 409
  now asserts the bytes.

- **lean: a consumed HITL write could be orphaned by a pod replacement
  during the upload phase.** The barrier dropped consumed inbox entries
  at the window-open CAS, "durably in the baseline" — true of a
  container restart, false of a pod replacement, whose emptyDir takes
  the baseline with it. A spot reclamation between that CAS and the
  manifest CAS left a write that was acked, consumed and never cited
  with nothing in the bucket tracking it: the object an orphan, every
  successor checkout blind to it. Consumed entries now leave the cell
  with the window clear, after the manifest cites them (the gated lane
  drops them at its citation), and a successor that finds them
  re-consumes idempotently. Found while modelling the rename, where
  the same window could cite out the source while the destination was
  lost. Test: `a_consumed_hitl_write_survives_pod_replacement_before_the_cas`;
  the old rule as its mutation.

### Changed

- **lean gateway (`flint-lean-gateway` 0.2.2): the read door's overlay
  costs nothing on the common read.** 0.2.1 fetched the inbox cell on
  every `get_file`. Now a cited path is read guarded on its citation
  first; when that succeeds the cited bytes are current and no tracked
  write can be newer, so the cell is never fetched — two requests, as
  before the overlay. Only the precondition failure, which is the
  overwritten case, fetches the cell. Pinned-reads workspaces keep the
  cell-first order, because a versioned read succeeds after an
  overwrite too and cannot tell. A counting store pins the request
  count on each leg; the 0.2.1 order is its mutation.

- **lean: the small-file read ceiling was one thread, then one lock.**
  `checkout` of 20,000 x 8 KiB plateaued at ~3,300 files/s from fanout
  128 to 512 because every fetch future was polled by ONE
  `buffer_unordered` task on the main thread — the per-request SDK work
  ran on one core whatever `fanout` said. The fan-out is now driven by
  `fetchDrivers` tasks (default 0 = the syncer's cores, at most 8;
  `FLINT_SYNC_FETCH_DRIVERS`), each over its own slice of the tree. That
  alone made it WORSE: flint-sync is a static musl binary and musl's
  malloc holds one process-wide lock, so six drivers burned 3x the CPU
  per file. `flint-lean` now defaults to mimalloc (`fastalloc`, the
  hub's 2026-08-29 feature by the same name; `--no-default-features
  --features s3` is the control arm). i4i.xlarge against real S3, n=3:
  3,277-3,481 -> 6,188-6,521 files/s at fanout 256 on less CPU per
  file, and fanout 256 beats 128 for the first time. The ceiling after
  that is S3's per-prefix rate on a fresh bucket.
  `lean/e2e/perf/results/fanout-ceiling-2026-09-12.md`.

- **lean: four syscalls per materialised file that bought nothing.**
  The temp name was unlinked before every exclusive create (20,006
  `unlinkat` on a 20,000-file checkout, every one ENOENT, each taking
  the parent's write lock), `create_dir_all` ran on a parent the
  containment walk had just created, and each file was `stat`ed six
  times. Now `O_EXCL` first with the unlink only on `EEXIST`, the parent
  recreated only on `ENOENT` (and never for state/control writes), the
  walk's own `lstat` reused for the resume check, and the write's
  `fstat` returned instead of a post-rename `stat`: 22.2 -> 18.6
  syscalls per file, 29,761-31,201 -> 32,206-33,003 files/s on the
  6-vCPU rig. The refusal rules are unchanged and the retry legs are
  pinned by a test that fails with either arm deleted.

- **docs: the lean poster, deck and architecture document say SYNCER,
  and describe the gateway as it is.** The lean data-flow poster names
  the component the syncer (the binary is `flint-sync`), draws
  `flint-lean-gateway` as a door AND a crate a backend calls
  in-process, lists the verbs it has now (drafts, `DELETE /files`,
  `POST /rename` as declared removals), states that a UI's write is
  readable at once through the read door, that every fetch is verified
  against the manifest's CRC-64 with ranged GETs and parallel parts
  above 8 MiB, and restates the file-count wall now that the manifest
  is chunked. The deck (`docs/architecture/diagrams.py` and its
  renditions) drops the last "sidecar" for lean's component;
  `docs/flint-lean-architecture.html` and its PDF are brought to HEAD
  (delivery by the CSI node driver, the gateway crate, declared
  removals, drafts, scoped checkout, the chunked manifest, CRC-64,
  ranged and parallel transfer, the read path that no longer takes the
  writer's lease); the agent-fleets guide's current-shape prose says
  syncer. Every PDF was re-rendered and inspected page by page for
  clipping and overlap.

### Fixed

- **lean: a fresh fetch is verified against the manifest's CRC-64.**
  Checkout compared bytes to the manifest only on the RESUME path, so a
  fresh fetch whose body was wrong under the cited etag — bit-rot, a
  broken gateway, a cache serving the wrong object — was written,
  cited in the baseline, and read by the agent as the file. S3 returns
  a checksum header the SDK validates; a backend that returns none
  (Ozone carries no CRC-64) validates nothing. Now the whole-object arm
  hashes the body before the write and the ranged arm folds each
  range's CRC in offset order before the rename; a mismatch refuses the
  checkout with nothing written. Only cited bytes are checked against
  the manifest — the S3-wins adoption arm adopts bytes the manifest's
  CRC does not describe. Three mutation controls, each failing exactly
  one test. Cost within noise on the rig.

- **lean: the manifest's CRC-64 is mandatory and computed by the client
  that moved the bytes — never copied from a backend header.** The
  three citation repairs (the barrier's, the gated lane's,
  `recover-staged`) took the CRC from a HEAD, which Ozone never returns
  and a HITL uploader may not have sent, so on Ozone the manifest could
  not carry a CRC for any adopted file and the check above was empty
  exactly where the backend attests nothing. Now `LeanEntry.crc64_b64`
  is required; the baseline records the CRC of what each consume, sync
  or checkout wrote and the repairs cite that (a HEAD's value is a
  cross-check that refuses loudly on disagreement); `recover-staged`,
  which has no baseline, hashes the version it re-cites when the
  backend attests nothing; and the inbox entry carries the writer's CRC
  (the gateway hashes the request body). With it, a consume and a sync
  apply verify fetched bytes before writing them, and sync's
  phantom-conflict identity check works on a backend with no checksum
  header. Pinned on an Ozone-shaped double that attests nothing
  (`AttestsNoChecksum`); six mutation controls, each failing exactly
  the test that pins it — the gated lane's repair had NO test before
  (citing a wrong CRC there passed the whole battery). Manifests
  written before this change do not load; lean is not yet adopted, so
  there is no migration.

- **lean: a raw HTTP read path, `FLINT_SYNC_RAW_READS` / CRD
  `rawReads`.** Every GET and HEAD can go through `flint-store`'s
  `rawread.rs` — pooled HTTP/1.1 keep-alive, SigV4 by hand with the
  SDK's own cached credential chain, the SDK's timeouts, retry budget
  and error table reproduced — instead of the SDK's per-request
  machinery, which the loopback rig measured at ~165 µs of CPU per
  8 KiB object against ~50 µs for a bare client. Writes stay on the SDK.
  Integrity does not depend on the client: every reader verifies each
  fetch against the manifest's CRC-64. Off by default; ten tests
  against an in-process server with six mutation controls; measured on
  the loopback rig and on real S3
  (`lean/e2e/perf/results/raw-read-path-2026-09-12.md`).
  Loopback, 20k × 8 KiB: 1.5-1.7x the files/s at 76-98 µs of process
  CPU per file against the SDK path's 130-161. Real S3 with TLS on a
  4-vCPU node: equal at fanout 128 (latency-bound), +15-25% at 256,
  +42-56% at 512 (11.8-12.2k files/s vs 7.8-8.3k) at 244-274 µs/file
  vs 385-429; the ranged big-file arm is unchanged. Byte-identical
  trees on both rigs. The cluster found the one defect the tests
  could not: the SDK's bare credential chain is IMDS on EC2 and was
  asked per request; a single-flight cache fixed it.

- **lean: `flint-sync probe-conditional` and `probe-versions`.** The
  two `flint-store` conformance probes that only the hub could run are
  verbs now, beside `probe-copy`: a store that ignores `If-Match` turns
  every manifest CAS into last-writer-wins silently, and the verb is
  how a deployment against a new backend finds out before it matters.
  Probed against Apache Ozone 2.2.1 the same day
  (`lean/e2e/perf/results/ozone-probe-2026-09-12.md`): conditional
  PUT/GET enforced, no versioning, no checksum validated or returned
  (a wrong CRC32 is accepted), both copy arms refuse; the lean flow —
  publish, fresh checkout, foreign overwrite, sync, HITL through the
  gateway — runs end to end with the manifest CRC carrying integrity.

- **lean: a parent-directory race was a silent hole.** With fetches
  running in parallel, two siblings race to create the same missing
  parent; the loser's `EEXIST` was reported as a containment REFUSAL,
  the checkout completed ("19999 materialized, 0 present"), and one
  file was missing with only a conflict record to say so. 5 of 12 runs.
  `resolve_contained` now re-stats on `EEXIST`: a directory is fine, a
  symlink that appeared in the window is refused exactly as one the
  stat found. Pinned by
  `siblings_racing_to_create_one_parent_do_not_refuse_each_other`.

## [1.50.0] - 2026-09-12

### Added

- **lean: a checkout can be SCOPED to part of the workspace.**
  `FLINT_SYNC_CHECKOUT_SCOPE` takes a comma list, and `checkout`
  materialises only the citations it admits — 3 files of 2001 on the
  drill, 22x faster than the whole tree. The admission filter in
  `checkout` is the WHOLE safety argument: a path this checkout never
  materialised is never cited, so `classify` can never read it as
  absent and the barrier can never DELETE its object. No scope filter
  is needed in the barrier, the sync or the delete sites, and four
  copies of a rule are four places for it to drift. Two constraints a
  reader must know before using it. The scope matches path
  **components**, not string prefixes — `f-00` does not admit
  `f-0001.txt` — so a flat directory of many files cannot be split by
  it. And `inst_base` stays the WHOLE manifest: narrowing it would make
  every unadmitted citation read as foreign, queue into the inbox, and
  land in the tree at the next barrier, which is a scoped checkout that
  downloads everything one barrier later. Design of record:
  `docs/plans/flint-lean-scoped-read-design.md`.
- **lean: `rescope` narrows or widens a live workspace's held set.**
  `flint-sync rescope inputs docs/spec.md`, or `rescope --all` for the
  whole tree — spelled out, because a bare `rescope` meaning
  "everything" would silently refetch a deliberately-scoped workspace's
  entire manifest by accident. A narrow is an **unwatch**, never an
  absence: the drop set is RECORDED in a replayable intent rather than
  re-derived, because re-deriving from the baseline loses the set the
  moment the uncite lands and re-deriving from the tree cannot tell a
  leftover from a file the agent created. A path with unpublished
  changes is refused at the door and KEPT on replay — two postures,
  deliberately, because a replay must converge and a door need not.
  Machine-checked in TLA+: `Inv_NarrowNeverDeletes` and
  `Inv_NarrowNeverRecites` both catch a deliberately-wrong narrow
  before they pass a right one.
- **lean: drafts — a durable edit that is NOT published.** An edit
  lands under `LEAN_DIR` rather than in the tree, which IS the safety
  argument: the scan cannot see it, so no barrier can publish it. The
  base etag is RECORDED, not enforced, and the resume view marks a
  draft whose base has moved.
- **lean: a large object materialises as PARALLEL RANGES.** Off by
  default (`FLINT_SYNC_RANGE_GET_MIN_MB`), and the report counts how
  many objects actually took the path — on a cluster nothing else can
  tell "ranging did not help" from "ranging did not run", and a
  threshold that never fires reads exactly like an optimisation that
  does not work.
- **lean gateway: conditional writes.** The HITL door took any `PUT`;
  two browsers that each read v1 and then wrote both got `200` and the
  second silently won — and because the gateway appends an inbox entry,
  the loser's bytes were not even recoverable from a manifest. It now
  answers forge's taxonomy, so the three doors are one shape: `428` for
  an overwrite naming no version, `412` (with the current etag on the
  response) for a stale one, `400` for `If-Match` together with
  `If-None-Match: *`. Creating stays unconditioned.
- **store: a cross-key server-side copy, and `flint-sync probe-copy` to
  verify a bucket supports it.** The probe takes NO lease and touches
  no tree, so it runs against a workspace with a live syncer — a probe
  that had to depose one to answer "does this bucket support X?" would
  be unusable on exactly the workspaces anyone wants the answer for.
- **docs: a data-flow poster per front end**, plus a fifth that is a
  use case rather than a front end, bound as one book. Every SVG is
  generated by `diagrams.py`; `pdfinfo` is the spill oracle.

### Changed

- **BREAKING (lite file API): a write that replaces content, and every
  `DELETE` of a file, must now carry `If-Match`.** An unconditioned
  `PUT` over a path that already exists, or an unconditioned `DELETE` of
  a file, is refused with **`428 Precondition Required`**. Creating is
  unchanged and still needs no header — `428` is for replacing a file,
  never for writing a path that is not there — and an absent path on
  `DELETE` stays a plain `404`. Without this, two callers that each read
  v1 and then `PUT` both succeed and the second silently wins; the
  server cannot tell that apart from an intentional overwrite, so it
  refuses to guess. This matches flint-forge's file API, which already
  answers `PreconditionRequired` for the same shape, and the two
  surfaces are meant to be one shape. `MOVE` is deliberately exempt on
  both sides: `PUT` and `DELETE` destroy content, a rename does not.

  **Describe it to callers as detection, never as exclusion.** `If-Match`
  becomes a `VERIFY` inside the mutating NFS compound, but a COMPOUND is
  not atomic: two writers can both pass their VERIFY before either lands
  its RENAME. Measured on eight writers appending to one file, 200
  writes, the unconditioned control loses 168-174 every time and
  `If-Match` loses 32-66 idle and 90-102 under CPU load — a 5x
  improvement falling to under 2x, never a guarantee.

  **Migrating.** Read the `etag` from a listing entry or a download and
  send it back. For single-writer tooling replacing its own artefact,
  `If-Match: *` means "whatever is there now, but it must exist" — it
  satisfies the mandate without naming a version, so it re-admits the
  lost update and must never be sent on a user's behalf. "Create or
  replace, I do not care which" is now two requests: `PUT`
  unconditioned, and on `428` re-issue under `If-Match: *`. There is
  deliberately no single header for it, because one would be
  indistinguishable from the blind overwrite.
- **lean: `checkout` no longer takes the publish lease.** The epoch cell
  at `<prefix>/.flint/lean/epoch` arbitrates who may INSTALL a manifest.
  A checkout installs nothing, and was standing in that queue anyway.
  What the claim bought was a deadlock wearing mutual exclusion's
  clothes: the claim loop supersedes a foreign holder only after six
  observations in which its token has not advanced, and a live holder
  renews, so its token always advances. A checkout that met a running
  publisher waited for it; a publisher that met a checkout waited for
  the checkout — forge's export has carried a timeout for exactly this
  since it shipped. Worse, on a quiet cell the wait does not end in a
  wait: it ends in a READER DEPOSING A LIVE PUBLISHER, sixty seconds
  in. Mid-read safety was never the lease's job and has not changed —
  every fetch carries the cited etag as `If-Match`. Measured on
  i4i.2xlarge over 20,000 8 KiB files: four syncers reading disjoint
  subtrees of one prefix run **2.1x** faster than one with the claim
  gone, and **0.41x** — slower than a single syncer — with it.
  `barrier`, `sync`, `rescope` and `recover-staged` still claim.
  `rescope` writes nothing to the bucket either, but it rewrites the
  held set and leaves a replayable intent behind, so it stays fenced
  until someone has walked that crash matrix with two of them running.
  One window opens that was unreachable before: a publisher landing a
  new generation mid-checkout. The refusal waiting in it accused a
  stranger of writing the bucket; the reader now re-reads the pointer
  before that error leaves, and a seq that has advanced names the
  publisher and says to re-run.
- **lean: `FLINT_SYNC_FANOUT` now defaults to 128** (was 32), and
  uploads get their own `FLINT_SYNC_UPLOAD_FANOUT`, which keeps 32.
  Small-file checkout is bound by objects in flight, not by bytes — an
  8 KiB entry charges the 1-permit minimum out of 512, so the byte
  budget never binds and fanout alone sets the rate. 32 to 128 is 2.5x
  (1,277 to 3,204 files/s); 256 and 512 are no better. The large
  workloads were measured BEFORE this landed rather than after: on big
  and mixed it is inert, and peak RSS is flat, because a 1 GiB entry
  takes the ranged arm and charges 64 permits, capping objects in
  flight at 8 regardless of fanout. Uploads are split off because they
  are bounded ONLY by fanout — there is no byte gate on that side, so
  the raise would have been a straight 4x on bodies held in memory —
  and because the barrier's lease fence lands only between chunks of
  `fanout * 16`, so it would also have widened the unfenced window from
  512 files to 2048.

### Fixed

- **The mandate above shipped without its callers, and two drills broke
  on a clean run.** `two-doors-kind.sh` leg 5 and `agent-workload-drill.sh`
  both sent an unconditioned `DELETE` of a file they had just proven was
  there, so both now meet `428`. The `two-doors` failure is the
  instructive one: its assertion reported *"deleted over REST but still
  visible on the mount"* — a message that blames cross-door coherence
  for a file that was never deleted at all. A refusal that arrives where
  no caller expects one gets attributed to whatever the assertion
  happens to be about.
- **Seeding a fixed path stopped being idempotent, which broke re-runs
  rather than first runs.** `MODE=cluster` drills reuse the caller's real
  bucket, and a fresh hub hydrates the previous run's objects back under
  the same keys — so the second run's seed is no longer a create. The
  seeds in `agent-fleet-doc-drill.sh` (host-side and in the in-cluster
  seeder) and `hub-lifecycle-drill.sh` now fall back to `If-Match: *` on
  `428`. `agent-workload-drill.sh`'s seed retry loop had the sharper
  version of the same bug: `428` was not in its success set, so a retry
  after a partial success could only ever answer `428` again — burning
  all 36 attempts and reporting a seed failure for a seed that had
  landed.
- **`docs/flint-lite-for-agent-fleets.md` still taught the old contract**
  — an unconditioned `PUT` as *the* way to write, with `If-Match`
  introduced afterwards as an optional upgrade that buys you `412`
  instead of a silent loss. A reader following it literally would write
  once and get an undocumented `428` on their next deploy. The guide now
  separates create from replace, shows the refusal, tabulates
  428/412/409/404, and states what `If-Match: *` costs.
  `docs/flint-lite-operator.md` and `docs/flint-hub-gateway.md` marked
  the header optional in the same bracket notation as `Range`; both now
  say required. The guide also says WHICH RELEASE, because published is
  not current: the mandate is newer than every shipped tag, so
  `flint-pnfs:1.49.0` and earlier still accept the unconditioned
  overwrite. `MODE=cluster` installs the published image on purpose and
  defaults to 1.35.0, so L5b names `HUBIMG` in its failure rather than
  sending a reader after a regression that is really a pin.
- **`agent-fleet-doc-drill.sh` gained L5b**, which asserts the mandate
  the guide now documents: a blind replace and a blind delete are `428`,
  the same requests under `If-Match: *` succeed, and the path is `404`
  afterwards. The **create is the control arm** — "refuses the
  overwrite" is also what a server refusing *every* unconditioned write
  looks like, and that server would make the guide's first example
  wrong.
- **lean: an UNREADABLE path was published as a deletion, and the object
  deleted.** `confirm_absences` is the oracle that promotes a first
  absence to a published deletion, and a published deletion removes the
  citation AND issues the object `DELETE`. It asked
  `symlink_metadata(..).is_err()`, so `EACCES` on a parent directory,
  `EIO`, `EMFILE` and `ELOOP` all read as "the agent deleted it". The
  walk asks the SAME syscall and fails closed. Two call sites of one
  syscall had opposite error policies, and the one that can destroy data
  was the one guessing — with no second tick to catch it on a declared
  boundary.
- **lean: a full disk lost a foreign write, and a typo'd scope became
  the whole tree.** Both are a failing path returning something LEGAL
  instead of an error. A write failure while consuming an inbox entry
  was recorded as a *containment refusal* and the entry dropped — so
  whoever read the conflict record went looking for a planted symlink
  that was never there, while the foreign bytes stayed in the bucket and
  the workspace never took them. And `Scope::new` silently drops entries
  that are malformed, too long, or past the cap, so three bad paths
  normalised to an EMPTY scope — which reads everywhere as "no
  restriction", i.e. maximum privilege from a typo. An all-rejected
  scope is now refused.
- **lean: every fetched byte was copied an extra time, and every write
  froze the fan-out.** `get_range` ended in `AggregatedBytes::into_bytes`,
  which for any multi-frame body — i.e. always — takes the general
  branch: one full-size allocation and one full-size copy per range on
  top of the frames the SDK already holds. And the ranged arm drained
  its fan-out on ONE task and called blocking `pwrite` inline, so
  writing one range stalled the FETCH of every other range in flight.
  Real S3 on i4i.large: 477-500 to **654-676 MiB/s (+37%)**. Against an
  in-memory S3 serving 5.5 GiB/s: 887-890 to 1304-1310, with cost per
  byte FALLING 1.86 to 1.42 CPU-s/GiB — faster AND cheaper, which is
  what distinguishes removing work from redistributing it. The tuning
  knobs stop mattering: shipped defaults now equal hand-tuned, where
  before it was 391 vs ~700. The whole-object arm had the same inline
  write and it is fixed too, which is where every small file goes.
- **lean: the publish read every file TWICE**, and a large object was
  ONE stream in both directions. Together with the read-path work above
  the publish drill measured **1.55-1.63x**.
- **lean: the conflict log was an unbounded append that a hot path
  parses WHOLE.** Nothing truncated it, and `load_conflicts` reads and
  parses the entire file twice per sync honor, again per status read and
  per scrape — so the cost of a standing condition landed on the READ
  path, growing forever. It rotates at 1 MiB, and the rotated generation
  is read FIRST: `honor_sync` counts the log before a sync and skips
  that many after, so a rotation that SHORTENED the list would make it
  skip past the records the sync just produced and ack "no conflicts".
- **lean operator: a parse failure was reported as "an older syncer".**
  The holder's observed-state echo was read with
  `serde_json::from_str(e).ok()`, and `.ok()` maps a parse FAILURE onto
  `None` — which reports as "the lease holder writes no echo, a syncer
  older than the boundary-verbs protocol". A malformed or
  schema-skewed echo, exactly what a version skew produces, surfaced as
  a benign old binary. Present-but-unparseable and absent are now
  distinct, and `LeaseEcho`'s undefaulted fields gained `#[serde(default)]`
  so a merely INCOMPLETE echo parses rather than vanishing. Three env
  vars left behind by the v1.45.0 webhook removal
  (`FLINT_LEAN_SIDECAR_IMAGE`, `FLINT_LEAN_WEBHOOK_SERVICE`,
  `FLINT_LEAN_WEBHOOK_NAMESPACE`) are gone: a leftover that READS AS
  OPERATIVE is worse than no setting, because the next reader changes it
  and waits for an effect that cannot come.
- **lean: the PodMonitor has selected nothing since v1.45.0.** It
  selects `chert.us/lean-workspace`, a label the TENANT put on its own
  pod to opt into webhook injection; delivery moved to the node plugin
  and the label went with the webhook. A selector matching zero pods is
  indistinguishable from a fleet with no workspaces running, so nothing
  said so.
- **lite (tier): an evicted file whose name went stale read as ZERO
  BYTES, forever.** A reconciler row's only handle on its file is the
  recorded name, and that name goes stale in two ways that are not the
  inode dying — a hard-linked pair losing the name the row was written
  under, and a `RENAME` that lands before the process dies with its
  event undrained.
- **lite + forge (X24): a wake stamp read as PRESENCE woke every parked
  server one pass after it parked.** `chert.us/requested-at` was asked
  two different questions in one function — "how old is it?" while
  running, "is the key there?" once down — with nothing bridging the
  readings but an invariant that forge does not have. So one pass after
  ANY real suspend, presence read a stamp older than the threshold (being
  older is exactly what let it suspend) as a standing wake request, and
  every repository woke itself forever, rebuilding its emptyDir and
  paying a full restore once per threshold. The door had the mirror bug
  and the two CANCELLED, which is why nothing looked wrong. Drilled
  9/1 broken, 17/0 fixed on forge and 13/0 on lite — and lite's flap
  ERASES ITS OWN EVIDENCE, so only a transition COUNT can see it.
- **pNFS: a `GETDEVICEINFO` that answered with nonsense.**
  `endpoint_to_uaddr` correctly returns `Err` for a host that cannot
  become the IPv4 octets an RFC 5665 universal address requires — and
  its one production caller threw the `Err` away, encoding `host:port`
  where a universal address belongs. The IPv6 `host:port` joiner that
  RFC 3986 §3.2.2 asks for is now wired up rather than shipped unused:
  `2001:db8::1:2049` is ambiguous, not merely ugly.
- **forge: a push at a standby said "os error 2".** The hook socket was
  created only after the claim and the restore, so a push landing on a
  server that was not the writer met `ECONNREFUSED` and the client was
  told "No such file or directory" — true, and naming nothing an
  operator can act on. The listener comes up early and names the posture
  that refused it.
- **lite: the published guide told readers to install an operator four
  releases old.**
- **s3.csi drill: the residency check was cluster-wide.** S16 drains ONE
  node and then asserted no worker pod remained anywhere. On kind those
  are the same number — the rig has one node, so the query and the claim
  agreed by accident. On a real cluster it reported residue for a worker
  pinned to its own tenant's node, which is the product working. Both
  counts are scoped to the drained node now.


## [1.49.0] - 2026-09-09

**NO NEW CODE. This is the release that puts the code into the images.**
Every image except `flint-pnfs` and the three forge images had not been
rebuilt since **1.45.0**, so three releases' worth of change existed on
`main` and in nothing anyone could pull. 1.48.0 made that worse rather
than better: it shipped the tier reader-hang fix in `flint-pnfs:1.48.0`
and bumped the `flint-lite` chart, and left the **flint-lite-OPERATOR**
chart at appVersion 1.45.0 — where `--hub-image=dilipdalton/flint-pnfs:1.45.0`
is the default handed to **every FlintShare in the fleet**. The
standalone chart got the fix; the operator-managed fleet did not.

Published multi-arch (amd64 + arm64) at `1.49.0`: `flint-driver`,
`flint-pnfs`, `flint-lite-operator` (+ its `flint-lean-operator` alias),
`flint-sync`, `flint-passthrough-mounter`, `flint-s3-csi`,
`flint-s3-worker`, `flint-s3-worker-lean`. Charts: `flint-csi-driver`
1.49.0, `flint-lite` 0.4.15, `flint-lite-operator` 0.3.0, `flint-lean`
0.7.0, `flint-s3-csi` 0.2.0, `flint-passthrough` 0.3.0 — all appVersion
`1.49.0`. **The forge chart and its three images are NOT republished**:
they went out at 1.48.0 from this same tree and are current, and
re-tagging identical bits is the thing this repo already records as a
defect.

### Fixed — the fleet default pointed at the image with the reader hang

- `flint-lite-operator-chart` renders `--hub-image` from its appVersion,
  so a FlintShare that does not pin `spec.image` got `flint-pnfs:1.45.0`.
  That image conflates a definitive 404 with a transient one and retries
  forever, so a deleted object, an expired lifecycle rule or a moved
  prefix wedged every reader of that file for the life of the mount. The
  fix shipped in `flint-pnfs:1.48.0` and reached only the standalone
  chart. **A release that bumps one chart's appVersion must be checked
  against every OTHER chart that renders the same image.**

### Fixed — s3.csi.chert.us: a refusal that existed only on main

- `identity.mode: webIdentity` on a passthrough mount is refused — the
  mounter has no web-identity provider, and it is the CLIENT, not the
  transport or the ARN. Landed in `c34e2e4e` and, until now, was in no
  published image: `flint-s3-csi:1.45.0` predates it and would happily
  accept a configuration that cannot work.
- Also reaching the image for the first time: a mounter's last words now
  reach the tenant (`5ea5657e`, the fourteen-leg EC2 spot suite).

### Fixed — flint-s3-worker-lean embedded a stale flint-sync

- `Dockerfile.s3worker-lean` is `FROM ${SYNC_IMAGE}`, defaulting to
  `flint-sync:1.45.0`. The worker's own payload was current
  (`crates/flint-s3-worker` has no commits since 1.45.0) and the image
  was still shipping a sync binary four releases old. `publish-images.sh`
  names the release's own bases, so 1.49.0's worker-lean is FROM
  `flint-sync:1.49.0`.

### Fixed — flint-sync and the lean/lite operator images, four releases behind

- `flint-sync:1.45.0` predates `2a213b01` (the lease heartbeat could not
  beat while the server worked, and a killed push left its multipart
  parts billed) and three other `lean/sidecar` commits. The SAME binary
  at current code was already shipping inside `flint-forge-syncer:1.48.0`
  — so the code was published and the standalone image was not, which is
  the shape that makes "is it published?" unanswerable without an audit.
- `flint-lite-operator:1.45.0` likewise `COPY`s `flint-hub-gateway`,
  which has ~31 commits of change that were current inside
  `flint-forge-operator:1.48.0` and stale here.

### How the gap was found, and what would have caught it earlier

- Asked directly: "are all changes published?" Answered by diffing each
  image's SOURCE TREE against the tag of its newest published version,
  not by reading the changelog. `spdk-csi-driver/src` had 28 commits
  since v1.45.0, `lean/sidecar` 4, `forge/syncer` 60.
- **`release.sh check` cannot see this.** It asks whether the tag a chart
  NAMES exists on the Hub — and `flint-driver:1.45.0` exists, so a chart
  frozen at 1.45.0 passes forever while its source moves underneath. The
  check is "is the reference resolvable", never "is the reference
  current". A staleness gate belongs beside it.


## [1.48.0] - 2026-09-09

Two front ends move, and only two. **flint forge** gets the pack-residue
work (a refused push's dead objects no longer pin live packs) and
**flint lite** gets a reader-hang fix found by the first drill ever to
point the S3 tier at real AWS S3. Published: `flint-forge-operator`,
`flint-forge-git`, `flint-forge-syncer` and `flint-pnfs` at `1.48.0`,
multi-arch (amd64 + arm64); charts `flint-forge` 0.5.0 and `flint-lite`
0.4.14, both appVersion `1.48.0`.

The lite chart's appVersion moves 1.45.0 -> 1.48.0 **because the reader
hang is in the image, not the chart**. Nothing else republishes: the
CSI, lean, passthrough, lite-operator and s3-csi charts stay where they
are, and a release that quietly re-pushed three unrelated charts at
their existing versions is already recorded here as a defect (1.39.0).

### Added — flint forge: dead objects stop pinning live packs (directions 5 and 4)

- **The residue was 58% of named bytes on runcl, and 81% on content
  that deltifies.** A push that forge correctly REFUSES still leaves its
  objects behind: git migrates the pack out of quarantine when
  `pre-receive` passes, which is *before* `proc-receive` carries forge's
  verdict, and `receive.unpackLimit = 1` makes every push a pack. Those
  dead objects then pin live packs forever, because supersede is strict
  object coverage — a later pack must hold *every* object of the one it
  replaces, and it never holds the dead ones. The cap makes it
  permanent at any repository size.
- **Direction 5, the reducer (`nameAcceptedSet`).** The `pre-receive`
  hook records the push's packs from `$GIT_QUARANTINE_PATH`; the batch
  then names `(belief.packs \ retained) ∪ {accepted pushes' packs} ∪
  {the pack the server built}`, instead of naming whatever it finds in a
  directory git owns. The durable set becomes DECIDED rather than
  DERIVED — which is what `fold::commit` already did.
- **Direction 4, the collector (`reclaimAtRest`).** At restore, in the
  window after the repository is rebuilt and before it is served, any
  named pack whose every reachable object another kept pack also holds
  is dropped from the set and **unlinked** — never merely un-named, or
  the next listing would name it again. The window is encoded as an
  `AtRest` witness the function demands, not as a comment. A belt
  assertion over the final kept set refuses the whole reclaim if any
  reachable object would be stranded, and the CAS lands before any
  unlink.
- **Both default ON**, with `spec.packs` to opt out per repository —
  `{nameAcceptedSet: false}` and `{reclaimAtRest: false}`. The block
  renders in BOTH directions, because a block that only rendered `true`
  could turn a rule on and never off once the syncer's own default
  moved. `syncerEnv` still wins over both, being applied last.
- **Measured on the wire, two arms differing only in the rules:** 3
  packs / 38,830 B named with them off, 1 pack / 10,162 B with them on,
  zero redundant packs left, and both arms serving identical refs
  (name + tree + depth — commit OIDs carry timestamps and cannot be
  compared across arms). Live on two all-spot AWS clusters against real
  S3: 14/0 twice, plus a hard drill at **33/0** covering 8-way
  concurrency, mixed pushes, `--atomic`, and the collector's
  convergence (23 → 20 → 20 → 20 packs).
- **The two rules overlap**, and that is worth saying plainly: with the
  reducer on there is almost nothing left for the collector to find. The
  collector's remaining job is residue the reducer cannot prevent — a
  MIXED push, where accepted and refused refs share one pack, is the
  reducer's ceiling.
- **The collector runs on the WAKE path, and what that costs is now
  measured on Linux** (`forge/e2e/results/d4-wake-cost-20260909-linux.log`,
  and `-local.log` for darwin):

      time ~= 2 + 0.5 x packs + 0.0063 x objects   (ms)

  At `fold_max_packs: 64` a repository pays ~32 ms for the packs and
  ~6.3 us per reachable object, on every start and every wake from
  idle, **whether or not there is anything to collect**. Refs are free
  (flat to 2,049 — `reachable_from` is one `rev-list --stdin`). So a
  100k-object repository pays ~0.6 s and a **1M-object one ~6 s**,
  against the ~7 s wake measured on runci. Both defaults stay ON —
  turning the only collector off would leave the mixed-push residue
  growing with nothing to bound it — but a large repository should
  expect that, and `spec.packs.reclaimAtRest: false` is the opt-out.
  The follow-up is a CADENCE (skip the walk if one ran recently, the
  marker living in the snapshot because the repository directory does
  not survive a wake), which bounds the amortised cost without giving
  up the collection.
- **The 1M figure is an EXTRAPOLATION**, 30x beyond the largest rung
  measured (32,896 objects), and the per-object slope drifts upward
  across the ladder (5.2 -> 6.5 us), so a straight line is optimistic
  rather than conservative. Nothing has been measured over a long
  duration either; the drills are minutes long.

### Fixed — flint lite: an object the bucket does not hold hung every reader forever

- **Found by the first drill ever to point the S3 tier at real S3.**
  Every tier drill in the tree — `tier-drill`, `tier-chaos`,
  `tier-scale`, the L3 chart e2e — runs against MinIO, and
  `tier-drill.sh` hardcodes it ("aws CLI pinned to the drill's MinIO —
  never the ambient AWS world"). Deliberate, and its side effect was
  that the backend the product is named for had never been under it.
- **The symptom:** delete one file's backing object, read it back, and
  the read never returns. The hub saw the 404 and retried it —
  `adopt HEAD: not found: head: 404 NotFound — retrying in 30s`, attempt
  9 and climbing — while the client parked on `NFS4ERR_DELAY` and the
  kernel retried that silently. A deleted object, an expired lifecycle
  rule, or a migration that moved the prefix wedged every reader of that
  file for the life of the mount.
- **The cause is a conflation.** A chunk fetch routes both
  `PreconditionFailed` (the etag moved — someone republished) and
  `NotFound` into the foreign-overwrite adopt, because both mean "what
  you remembered is not what is there". `NotFound` has a second reading
  the adopt cannot act on — there is no object at all — and the HEAD
  inside the adopt is what separates them. It threw that away into a
  `format!`; the demand lane has no attempt ceiling by design, because a
  slow store must not cost a reader its data, so a definitive 404
  retried forever.
- **`Verdict::Gone`**, on the principle the code already stated for the
  other impossible case: `Blocked` exists because "DELAY would be a
  promise the volume cannot keep", and an object that is not in the
  bucket is the same kind of promise. Readers get `NFS4ERR_IO`.
- **Ten call sites, not one.** Every content lane spelled the
  verdict-to-error mapping itself — an `if let Blocked(_)` for NOSPC
  falling through to an unconditional `WouldBlock` for DELAY — a shape
  that silently absorbs any arm added later. `Gone` went straight
  through all ten into exactly the DELAY the hang was made of. They are
  exhaustive matches against one `evicted_error()` now, so a future arm
  is a compile error at one site rather than a hang at ten.
- Verified on the wire on the same cluster: the file whose object was
  deleted returns an error instead of hanging, the file whose object is
  intact still hydrates byte-identically, and the hub reports
  `ABANDONED after 1 attempt(s)`.
- **Known limit, deliberate:** the absence record is not re-evaluated
  per request — re-deciding would put a HEAD on the read path to re-ask
  a question only an operator can change. An object restored from a
  version is picked up by a hub restart, or by the file being rewritten
  or removed.

### Verified — flint lite: the S3 tier against real AWS S3, for the first time

- Conditional-write conformance **verified against AWS**, and it gates
  startup: the hub refuses to boot on a store that does not enforce
  `If-Match`, which is what keeps the epoch lease and 412 arbitration
  from silently degrading to last-writer-wins.
- Flush to bucket at full size with the manifest riding the barrier;
  restart under a live mount re-claims the epoch by self-recognition
  with no takeover wait and rereads byte-identically; and **DR from the
  bucket alone** — PVC destroyed, chart reinstalled — restores the
  namespace and hydrates on read, byte-identical.
- **The RPO, measured:** `fsync` returns on the PVC, *not* the bucket. A
  file written once and left alone reached S3 in **20 s**
  (`tickSecs` 10 + `quiesceSecs` 10); a continuously written file is
  capped by `flushFloorSecs` 60. The floor is economics — the design's
  own gate priced uncapped per-`fsync` PUTs at $6,480/mo.
- Artefact: `tests/lima/lite-tier-real-s3-runco-20260909.txt`.

### Fixed — release tooling: the forge scope of `stage-prebuilt.sh` had never once succeeded

- Under `set -euo pipefail` it died mute inside a `$(...)` at a pin
  check reading a binary the forge scope does not build. **Failure and
  success were indistinguishable by their effects**, because it died
  *before* the refusal path that exists to `rm -rf` the staging tree —
  so it exited 1 having left a complete and correct tree behind. The
  same `grep`-returns-1 bug one step in made the `✗ WRONG BUILD` branch
  unreachable: the check that catches a fresh timestamp on a stale
  checkout could report agreement but never disagreement. Fixed by
  gating the check to the scopes that stage the binary, refusing
  explicitly by name when an input is missing, and `|| true` on the
  pipeline that may legitimately match nothing.


### Verified — flint lite: the compliance number every release has quoted was taken with the S3 tier OFF

- **`FLINT_TIER_CAPTURE` appeared in no rig, no script and no make
  target** — only in the source that reads it and the plan that named
  the arm on 2026-08-28. So every pjdfstest number this repo has
  recorded ran with `capture::enabled()` false: LINK was never refused
  and no object was ever written, and **flint-lite IS the tier**. Those
  numbers are the floor for the shipped posture, not a measurement of
  it.
- **With the tier on: 727 flint-only assertions vs 614 with it off**
  (an assertion that fails on flint and PASSES on knfsd; the knfsd
  control was 108 in every run). All 113 are the LINK refusal and its
  cascade, in eight files — verified by diffing the two runs assertion
  by assertion, not by comparing area totals, which invited exactly the
  wrong reading. S3 cannot encode a hard link, so the hub advertises
  `LINK_SUPPORT=false` and refuses LINK rather than promising a link it
  cannot keep.
- **What that costs an application, measured against a knfsd control:**
  `tar -x` on any archive containing a hard link fails mid-extract
  (rc=2), with no fallback and no flag; `cp -a` rc=1; `rsync -aH`
  rc=23. `cp -r`, `rsync -a` and `git clone` are fine — git falls back
  to copying. **No tool falls back on its own**: forcing `link(2)` to
  fail with EPERM, then EOPNOTSUPP, then the 524 flint's
  `NFS4ERR_NOTSUPP` actually produces, gives identical failures every
  time. The status code changes the message, nothing else.
- **`FLINT_NFS_ENFORCE_PERMISSIONS` still resolves to `warn` when
  unset** — evaluate, log, deny nothing — and that is where 255 of the
  614 come from: flint permitting an operation it owes EACCES or EPERM.
  Setting it to `1` takes the shipped posture from 727 to **370**, and
  the risk side is measured rather than assumed: **0 assertions newly
  fail**, 374 stop failing, and knfsd-only stays at 106. The default
  stays `warn` in this release — a hub that starts refusing writes is
  an outage for anyone unknowingly relying on its absence — but the
  blast radius against a POSIX suite is now known to be zero.
- Artefacts: `tests/lima/armc-pjdfstest-tier-20260909.txt` and
  `tests/lima/pnfs/pjdfstest-delta.py`, which identifies an assertion by
  (file, prove's number), VOIDs on a control that parsed to nothing, and
  prints what it cannot attribute in full.

## [1.47.0] - 2026-09-08

Cut for the first entry below, which is a data-integrity fix. Anyone
running 1.46.0 should move to this release: the `flint-forge-syncer`
image published at `1.46.0` predates the fix, and under concurrent
`refs/for` pushes it can write a bucket it will later refuse to restore
from.

### Fixed — flint forge: a batch could publish a ref whose parent reached no pack

- **A repository could become unrecoverable from S3 while intact on
  disk.** Found by the F14 drill on a live cluster (runcj): after ~500
  push attempts from 4 concurrent agents plus `refs/for` proposals, the
  syncer CrashLooped with exit 78, its deliberate refusal code —
  `broken link from commit 12ea8ff2… to commit 453b2836…; missing
  commit 453b2836…`. Every restart refused again, which is correct:
  forge detected the broken chain rather than serving a corrupt
  repository, and **no client was served bad data**. But the repository
  could not be rebuilt from the bucket.
- **Two defects, and the second is why the first became durable.**
  `judge_merge` takes its base from the *effective* ref map, which
  earlier commands in the same batch have already moved — so a second
  merge's base is the first merge's tip, a commit that exists at that
  moment only as a loose object the very same call is meant to pack.
  `excludes` was `merge_bases + snap.refs`, so `pack-objects` was handed
  `M ^M` and dropped M from its own pack. Separately,
  `update-ref --stdin` refuses two updates to one ref, and it refuses at
  **step 6** — after the pack was built, uploaded, and the snapshot CAS
  landed at step 5. So a batch that git will reject gets **published
  first**, and errors afterwards.
- **Fixed by excluding only what the bucket provably holds** — the
  snapshot's own refs, which a CAS names only when it uploaded them or a
  prior CAS did. A base equal to one of those, the ordinary case, is
  still excluded through it, so the pack stays small exactly when that
  is safe. And by **coalescing to one transaction entry per ref**,
  keeping the first entry's `old_oid` and the last entry's `new_oid`.
  Coalescing rather than refusing the later proposals, because the
  merges are already chained — the last tip contains every earlier one —
  so every agent's work lands, which is what `refs/for` under
  concurrency is for.
- Concurrency makes this ordinary rather than exotic: **four agents
  proposing `refs/for/main` at once arrive in one batch.**
- The regression test reproduces the cluster's exact message — two
  merges in one batch, a cold restore from the bucket alone, and
  `fsck --connectivity-only`, the same oracle the real syncer runs on
  every start. The single-merge test beside it cannot see this, because
  with one merge the only base *is* the snapshot's ref and is durable.
- Also fixes a doctest failing since it was written: an indented block
  in `server_created`'s doc comment is a doctest, and rustdoc was trying
  to compile a git error message as Rust.

### Added — flint forge: the third door, `/repo/<ns>/<name>/files` beside git on one port

- **One listener, one port, two route tables.** v1.46.0 shipped the
  syncer's half of the REST file API; this is the routing, the identity
  and the wake. Rows 1-8 of `decide_for` are shared with the git door
  and a test asserts they agree on every one; row 9 is not.
- **The wake was missing rather than merely absent.** The idle ladder
  parks a quiet repository at replicas 0 and only a door arms
  `chert.us/requested-at`, so an HTTP read of a slept repository reached
  a headless name with no EndpointSlice behind it while a `git fetch`
  for the same repository came straight back. One backend, two answers,
  depending on which client asked.
- **A healthy repository used to answer `503` forever.**
  `Door::FileApi` switches on an `ApiEndpointPublished` condition the
  *lite* operator writes, and a `FlintRepo` hardcodes
  `conditions: None`. It is now `501` when `spec.fileApi.enabled` is
  unset — nothing about waiting fixes that — and `503` only when the
  flag is on and the status write has not landed.
- Two absences found by writing the branch above them: `status.refused`
  was read nowhere, so every refused repository was answered "this share
  is Failed — see its conditions", pointing at a field the forge
  operator hardcodes to `None`; and `token_version` was left at `0`
  while the deriver's contract is that the first version is 1.
- Refusals above row 9 now say **"repository"** to a repository door. A
  message saying "share" to someone holding a repository URL sends them
  looking for a FlintShare that does not exist.
- `--git-only` deliberately does **not** imply `--repo-files`. Written
  the other way first, which would have made the chart's own
  `repoFiles.enabled: false` a lie — an operator who turned the file
  door off would have got it anyway, onto tenant data.
- `spec.fileApi.tokenSecret` and this door are alternatives, and the
  door says so by name rather than 401-ing every request.

### Added — flint forge: a person at the door — an issuer-minted JWT as the principal

- **The door accepts a JWT an external issuer minted, verifies it
  offline against that issuer's keys, and uses its `sub` — an actual
  person — as the principal.** Off entirely unless `--jwt-issuer` is
  set, so an install that does not configure it behaves exactly as
  before.
- **Branch patterns become per-person.** `agent/alice/*` now bounds
  Alice's branches, which is the limitation the architecture document
  records as unfixable while every principal is a ServiceAccount many
  pods share.
- **No CRD change.** `jwt:user:<sub>` is a prefixed entry in the
  existing `serviceAccounts` array: one matcher arm, no schema edit,
  nothing pruned, and no blast radius to lean, passthrough, the broker
  or the CSI node plugin, which all deserialize the same `Consumers`.
  Unprefixed keeps meaning a ServiceAccount and `*` keeps meaning both.
- **Keys are cached; verdicts never are.** `CachingReviewer` exists to
  spare the apiserver a round trip; a signature check has no round trip
  to spare. A verdict cache would buy nothing and would cost the one
  bound that matters — with revocation out of scope, `exp` is the only
  thing that ends a session, and a cached verdict honours it up to a TTL
  late.
- **The verifier is chosen from an unverified `iss`, and there is no
  fallback.** That is safe because the choice only *selects* a verifier
  and every verifier still checks signature, issuer and audience itself
  — a forged `iss` routes a token to something that refuses it. A
  fallback is what would make it unsafe, so an unrecognised issuer goes
  to TokenReview, which fails closed. The door **refuses to start** when
  the cluster's ServiceAccount issuer equals the configured one, reading
  the cluster's issuer from its own mounted token rather than asking an
  operator to look it up.
- `Vouched::{Kubernetes, Issuer}` is an explicit discriminator on
  `Identity` rather than optional fields. Both directions are
  load-bearing: a person whose `sub` is `agent-runner` must not match a
  bare ServiceAccount entry, and a pod must not match a `jwt:user:` one
  however its username reads.
- An algorithm allowlist, because `alg` comes from the token — an HS256
  token is refused rather than verified with a public key as its secret.
  A door-side lifetime ceiling, because issuers default to lifetimes
  measured in months. A refetch floor on the key set, so a stream of
  unknown-`kid` tokens cannot become a denial-of-service against the
  issuer, delivered by the door.
- `aud` is supported and optional, enforced when `--jwt-audience` is set
  and **warned about at start-up when it is not**.
- 151 unit tests behind it and a 12/12 mutation matrix. The router's
  oracle is a **counter**, not a status code: a broken router still
  refuses, so a test asserting 401 passes with the routing inverted,
  deleted, or replaced by a coin flip. Adding a fallback killed exactly
  one test out of 151, which is why both directions are pinned.

### Fixed — flint forge: an unreachable verifier is not a bad credential

- `CachingReviewer` decided what was safe to cache by reading the
  error's text — `Err(e) => !e.starts_with("TokenReview:")`. Right for
  exactly one reviewer; a second one's transport failure does not begin
  with that prefix and **would have been cached as though the credential
  had been judged**, holding the door shut for the whole TTL after the
  dependency recovered. That is the shape of a deploy of that
  dependency. Latent while `KubeReviewer` was alone, live the moment a
  second verifier landed beside it.
- The question the cache asks is not "what went wrong" but "whose fault
  is it", so that is now the type. `ReviewError::Refused` is a
  judgement about the credential and is cached on purpose — an agent
  with a dead token retries in a loop, and an uncached refusal turns
  that loop into load. `ReviewError::Unreachable` says nothing about the
  credential and is never cached.
- **Both doors stop answering `401` for a verifier they could not
  reach.** A git credential helper told its credential was rejected may
  *discard* it, so an apiserver blip became a re-authentication for
  every agent that hit it. Unreachable is now `503` with a `Retry-After`
  and no challenge; a genuine refusal still challenges.
- The test that named this behaviour **already existed and was vacuous
  for the case it named** — it constructed the string
  `"TokenReview: connection refused"`, which is precisely what the
  `starts_with` guess looked for. It pinned the convention, not the
  property.

### Added — flint forge: `ConsumersSound`, so the operator says what `spec.consumers` authorizes

- With an issuer configured, `serviceAccounts: ["*"]` no longer means
  "any pod in this cluster holding a token for the door's audience". It
  means that **and** "any person that issuer will vouch for" — not a
  pod, not in the cluster. `aud` cannot narrow it when the issuer mints
  only a topology-wide audience. Nothing in the CR said so.
- **Four findings, security before breakage**: `PrincipalsUnenforced`
  (people can reach this repository and no NetworkPolicy is rendered —
  the syncer takes `X-Remote-User` on trust, so forging it stops buying
  the coarse rights shared by every pod on a ServiceAccount and starts
  buying one named person's); `WildcardAdmitsPeople`;
  `PrincipalsWithNoIssuer` (the mirror, and a *silent breakage* rather
  than an exposure — nothing can verify these entries, so every person
  named is refused and nothing anywhere logs why); and
  `EntryMatchesNobody`.
- **It refuses nothing**, and that is the decision. `Failed` takes a
  repository to zero replicas, so a wrong opinion here would cost a
  working repository its service. One `ConsumersSound` condition plus a
  log line; a door with no issuer is reported on nothing at all, so an
  ordinary forge deployment carries no standing condition.
- **The operator is told, not guessing.** The chart renders this
  operator and the door from one values file, so `door.jwt.issuer` is
  passed as `FLINT_FORGE_DOOR_JWT_ISSUER`. The audit is exact rather
  than inferring an issuer from the shape of the list — a bare `*` names
  no person, is indistinguishable by shape from an ordinary list, and is
  precisely the case that needs reporting.
- One condition type rather than four, and `lastTransitionTime` is
  carried forward while the status holds — restamping it would make it a
  clock, and this reconcile runs every 5 to 300 seconds.
- The prefix comes from the matcher: `consumer_allows`' own
  `JWT_USER_PREFIX` is imported rather than spelled again.
- No CRD change (`status.conditions` was already in the schema and
  unused), no chart values change.

### Added — formal: server-built commits and ancestry (`ForgeMergeChain.tla`)

- **`ForgeSync.tla` could not have caught the defect above**, and the
  reason is specific: `merge`, `commit_tree`, `refs/for` and
  `server_created` appear zero times in it, so it has no server-built
  commits; `holds[q]` maps a pack to a set of pushes, so a commit is an
  atomic token with no parent and "the tip is present, its parent is
  not" is not expressible. Its `Restore` refuses only when the tip is in
  no named pack, while the syncer runs `fsck --connectivity-only` over
  the whole reachable graph — **so `ForgeSync` would call the corrupt
  bucket restorable.** A comment at the predicate now says so, so
  `Inv_NoUnrestorable` is not cited as covering this class.
- The new module adds that dimension and nothing else — server-built
  commits, the base each was built on, the pack a batch writes, and a
  restore predicate that is **reachability** rather than tip-presence.
  Deliberately separate and small: `ForgeSync` is 1,300 lines about
  leases, folds and stragglers, and this question is orthogonal.
- Three runs wired into the gate (237 → 240). The strict run's action
  coverage shows `BatchTwoMerges` firing 4 times, so it is not passing
  vacuously; the two mutation runs restore each defect and TLC must find
  the invariant that defect is *about* — named individually rather than
  as one combined `Inv`, because a combined one lets a mutation "find
  the loss" by breaking something else entirely.

### Added — flint forge: three drills on real clusters, and a control with teeth

- **F13, the third door (runci): 25 passed, 0 failed.** A `git clone`
  and a REST list at the same authority, asserted as a byte-identical
  authority component. A forged `X-Remote-User` overridden by the door —
  the leg F12 structurally could not run. Four concurrent writers on one
  file with one `If-Match`: 1× 2xx, 3× 409/412. **A repository reaped to
  replicas 0 and woken by a plain HTTP read in 7 s**, with a fresh pod
  UID and the annotation armed by the door.
- **What a browser save costs, which nobody had:** 199 saves of ~45
  typed bytes, 180 ms apart — **2,790 bytes in S3 per save, 62× the
  bytes typed, and ~4 objects** (804 for 199 saves). That is the fixed
  cost of a commit and it does not shrink for a smaller edit, which
  makes per-keystroke autosave the wrong shape for a browser app and
  human-paced saving unremarkable. Pre-compaction.
- **F14, N agents editing one file (runck): 22 passed, 0 failed.**
  Nothing here can deadlock — no client holds anything another waits on
  — so the failure mode is *starvation*, measured as a distribution of
  attempts per agent and never as a wall-clock number.
  **`refs/for` removes the race, not the disagreement**: with disjoint
  content all 20 edits landed on the first attempt with 0 refusals and
  19 server-built merges, where the same work by rebase-retry took 30
  refusals and a worst case of 16 attempts; on one contested file 5
  landed and all 15 refusals were deterministic content conflicts naming
  the path. Arm C is a positive control on **data loss** and fails if it
  does not lose work — `-X ours` during a rebase discards the agent's
  own edit and then reports success.
- **F15, a person at the door (runck): 20 passed, 0 failed.** The
  repository does not list `agent-runner`, and that absence is the whole
  drill: every other forge drill authenticates with the pod's own
  ServiceAccount token, so if that worked here the JWT would be
  decoration — P2 asserts the pod token is refused. The credential
  helper emits the JWT as the Basic **password**, which is the design's
  claim that no protocol change is needed, tried here for the first
  time.
- **What the verified identity does and does not govern, corrected on
  the wire.** A commit a *client* makes is authored by that client's git
  config and arrives inside a pack; forge cannot rewrite it without
  invalidating the pack, and does not try. The verified identity governs
  **authorization**, and authors the commits the **server** creates — a
  `refs/for` merge, or a file-API write. P3 sets `user.name`/
  `user.email` to someone else and asserts both halves. P4 has alice
  push `agent/alice/x` (must succeed) and `agent/bob/x` (must be
  refused), so the per-person pattern is doing work rather than
  admitting everything. P5 requires a valid signature with a 30-day
  lifetime — the shape of Knox's 120-day default — to be refused, with a
  10-minute token accepted as the control. P6 reads `status.conditions`
  and requires `ConsumersSound=False` naming `WildcardAdmitsPeople`,
  with a control repository that stays `True`.
- **A corrupt-bucket control, because a leg that only ever sees healthy
  buckets cannot be trusted to notice an unhealthy one.** F14's
  restorability oracle would have passed every run before 2026-09-08,
  including the one whose bucket was already corrupt. It now requires no
  syncer restart through any arm, then deletes the pod and requires a
  **fresh** one to rebuild from S3 alone, with the UID compared so
  "still Ready" cannot be the old process that never reread the bucket.
  `f14-corrupt-control.sh` replays a preserved corrupt prefix and
  requires the refusal, through exactly the path that oracle uses —
  4 passed, 0 failed against the fixed build.

### Known — flint forge

- **JWT phase 2 is blocked upstream.** Groups arrive from Knox as an
  unsigned header rather than as claims, so binding them would mean
  trusting a relay; and revocation would make forge depend on a Knox
  runtime call. Both are deferred, which removes two problem classes
  rather than postponing them. The consequence with teeth: **`exp` is
  the only thing that ends a session**, and it is now a person's rights
  rather than a shared robot's.
- **The audience is topology-wide, not forge-specific.** Knox can set an
  `aud` but only as a static topology-wide value, and this deployment
  leaves it unset — so any service in the same topology can replay a
  user's token against forge as that user, bounded by `spec.consumers`
  and with no second line while revocation is deferred. The fix is a
  dedicated Knox topology, which is a deployment decision and not a code
  one. This is what `ConsumersSound` exists to make visible.

### Fixed — docs: the agent-fleet guide pinned a chart version it does not ship

- `docs/flint-lite-for-agent-fleets.{md,html,pdf}` said
  `flint-lite-operator` `0.2.12` in its table row and in **the helm
  install line a reader copy-pastes**, while the chart has been `0.2.13`
  since v1.45.0 — the same commit bumped the chart and updated only the
  guide's footer. A reader following it would install the wrong
  operator. The `guide_pins` test caught it and had been red for four
  days.

## [1.46.0] - 2026-09-08

### Added — flint forge: a REST file API, so a browser can edit what agents push

- **Six verbs with flint lite's shape**, served by the syncer on its own
  port: `GET /files`, `GET|PUT|DELETE /files/content`,
  `POST /files/move`, and `POST /files/folder` answering `501`. Lite's
  shape rather than GitHub's for one reason that survives scrutiny — an
  application already speaking it for lite-backed projects makes the
  backing module a routing decision instead of a second integration.
  Both shapes lose the same verb anyway: git has no empty directories,
  and GitHub's API has no create-folder either.
- **Still exactly one writer.** A mutation reaches the serving loop on a
  channel and is executed by the ordinary batch; the handler builds
  objects and never moves a ref. Writes are planned INSIDE the loop,
  which is single-threaded over `&mut Syncer` and the only thing that
  moves these refs — so a tree planned there cannot go stale before the
  CAS, and ref contention stops being the common case with many writers.
  A burst of saves becomes one ref movement carrying one commit per
  person, so authorship survives and the burst still costs one CAS.
- **Identity split the way git already splits it.** The principal is
  `X-Remote-User`, which the door sets from a verified TokenReview and
  the policy judges; the author is `X-Flint-Author`, which the
  application supplies for the end user it authenticated.
- **A directory rename costs no content.** Measured, both arms through
  `pack_new_objects`: renaming a directory holding a 1 MiB file uploads
  **226 bytes**; editing that same file uploads **1,049,173**. S3 has no
  rename — a move there is COPY + DELETE billed by the byte, and a folder
  rename is that for every object under it.
- `spec.fileApi` renders the listener, its Service port, its
  environment, and a `status.apiEndpoint`. Off by default. Its own port,
  never the status one: the syncer serves an unauthenticated `/status`
  there, and admitting the door to it would delete an explicit test.

### Fixed — flint forge: a ref the server builds must have its objects packed

- **The bucket could hold a ref whose commit was in no pack.** A pushed
  ref's objects arrive inside a pack `index-pack` already wrote; a ref
  the SERVER builds has nothing on disk but loose objects, and only
  packs are uploaded. The next restore then refuses to start with
  `cannot update ref … trying to write ref with nonexistent object`.
  The merge path was already safe because it registers its commits
  explicitly; `PushRequest.server_created` is how everything else says
  the same thing. **Found by a cluster drill, not by the suite — nothing
  local restores.**
- `is_zero("")` is false by design, so an empty base reached
  `pack-objects` as a bare `^` and it exited `fatal: bad revision '^'`.
- ...which came back to the caller as **403 policy-refused**, because an
  unrecognised batch error was classified as a policy refusal. A git
  failure is the server's, not the caller's, and is a 500 now.

### Fixed — release tooling: a forge scope, and the gate `tag_exists` cannot be

- **`release.sh` had no `forge` scope**, so there was no tooling path to
  release the forge chart and the only way to do it was by hand.
- **`Chart.yaml` and `values.yaml` disagreed about which tag the chart
  pulls** (`-forge.4` vs `-forge.6`). A gate modelled only on lean's
  would NOT have caught it: both tags were on Docker Hub, so
  `tag_exists` passes on whichever it is pointed at while the chart
  pulls the other. The two are now compared to each other.


### Fixed — flint forge: the pack cap plans a fold instead of rewriting the repository

- **A count condition was buying a rewrite unbounded in bytes.** The
  base gate read `base_allowed && (cadence_open || tiers.len() >= cap)`,
  and `Plan::Base`'s inputs are `all_names()` — every pack there is. So
  tiny packs reaching the 64-pack cap bought a full rewrite of the large
  ones, and because the cap overrode the cadence, it repeated. Measured
  on `runcg`: the arm carrying the shipped floor re-uploaded the WHOLE
  repository during every tiny-push leg — 385.4, 769.8 and 1153.9 MiB
  against repositories of 384, 768 and 1152 MiB, 1x/2x/3x to within
  0.2%, three times running. The arm without the floor, with eight times
  the folds (187 against 24), did it once in three.
- **The cap now forces a fold, and admits a rebuild only when no fold
  could reduce the count** (fewer than two tiers survive the exemption
  filter) — which is precisely when the packs the exemption holds back
  really are the reason the count is high.
- **Deleting the cap arm outright is the wrong fix**, and the suite
  already said so: four packs over the exemption with a closed cadence
  can fold nothing, so with no rebuild admitted the count grows with
  nothing able to reduce it. Replaying the wire shape through the real
  planner with the cadence shut: peak tiers 650 -> 677 -> 747 -> 947 at
  3/30/100/300 pairs, +1 per pair and not converging, against 711 flat
  for the change as made.
- Two supporting edits the tests refuse to go without: `forced` reads
  the pre-exemption count (without it nothing is planned at all and the
  result is worse than before), and a forced fold's half is clamped to
  at least two inputs (a one-input fold is a no-op that re-plans
  forever). All four mutations — restoring the cap arm, deleting it,
  reverting `forced`, dropping the clamp — fail the suite.
- Replaying 3/300 pairs of the wire shape with the cadence opening as
  `base_rebuild_min_secs` would: 2.00x -> 1.00x and 5.19x -> 4.83x. The
  win is concentrated in short bursts against a long cadence, which is
  the agent workload. **Not yet measured on the wire.**

### Added — flint forge: `syncerEnv`, so a rendered tuning knob can be set

- The operator rendered the syncer's whole environment and exposed none
  of the knobs the binary documents (`FLINT_FORGE_FOLD_MIN_MIB`,
  `_FOLD_FACTOR`, `_BASE_REBUILD_MIN_SECS`, ...), so a repository could
  not be tuned and an A/B arm could not differ by one variable.
  `FlintRepoSpec.syncerEnv` is applied last, after every derived
  variable, and can override them.

### Measured — flint forge: the compaction ladder on a cluster (M6, runcg)

- Every figure behind the tiers' byte work came from replaying a bucket
  listing; this is the first cluster measurement. Two arms on one
  bucket, one image and one node, differing by ONE environment variable.
- **The ladder holds.** P9, 48 x 8 MiB: amplification 1.67-1.83x with
  the floor against 2.90-4.33x without, non-overlapping across three
  pairs, and the simulator's prediction for the floored arm — 1.67x —
  measured 1.67x twice.
- **The floor's tiny-push claim does not.** On repositories that never
  see the large pushes, the arms are 2.57-3.12 against 2.94-3.66
  KiB/push: before/after straddles 1.0 at 0.94-1.42x with the ranges
  overlapping, which is the pre-registered falsifier verbatim. The
  predicted 5.65x -> 3.08x was simulator-only. What the floor does buy
  on tiny pushes is 3x fewer folds at the same bytes — an operation
  saving, and it is claimed as one.

### Verified — flint forge: acknowledged survives the idle reap (M7, runcg)

- A repository reaped for inactivity (`replicas: 0`, the pod destroyed
  with its `emptyDir` cache), woken by a git request, and every commit
  acknowledged before the reap checked by CONTENT from a clone into an
  empty directory. Green on 20 checks: the reap observed with
  `replicas=0` AND no pod after 68 s; the successor a different pod UID
  with `foldsCommitted` falling 1 -> 0; the door holding the request and
  answering `ls-remote` in 6 s; HEAD equal to the last ack; all 70
  commits byte-for-byte; and the negative control — a policy-refused ref
  absent, a never-pushed commit unresolvable.

### Fixed — flint forge: the fold simulator had no pack cap in its base gate

- `foldsim.py` modelled the base rule with cadence and waiver only, no
  `tiers.len() >= cap` term, so it could not express the rebuild the cap
  admits. On the state M6 measured, the planner answers `base` over
  every pack and the model answered `fold`. It was not merely silent:
  the old gate gives the same answer as the planner does AFTER this
  wave's fix, so the model agreed with a forge that did not exist yet.
  That is why its tiny-push prediction transferred to the wire as
  nothing at all.
- `base_cap_mode` now selects the gate ('none' — the old one, kept only
  to reproduce figures published before this; 'cap' — as shipped before
  the fix; 'eligible' — as shipped now), pinned by `foldsim.py
  selfcheck` and mutation-checked. The tiers design's S13.3 table is
  marked: every number in it was produced without the cap term.


### Fixed — flint forge: `git push --atomic` is honoured instead of silently ignored

- **forge accepted the `atomic` capability and did not keep its
  contract.** `receive.procReceiveRefs = refs/` puts every ref through
  `proc-receive`, which is exactly the set git EXCLUDES from its own
  atomic ref transaction — so git does not keep the promise for forge.
  And `hook.rs` parsed the client capability list for `push-options`
  only, dropping `atomic` on the floor: `grep -i atomic` across the
  syncer found nothing but `AtomicU64`. A two-ref `--atomic` push with
  one bad ref landed the good one, durably, into the snapshot.
- **The contract is now kept where nothing else can keep it.** One
  refused command in an atomic push refuses the whole push: the batch
  rolls back that push's accepted updates, its merge tips and its
  effective-ref view, and every command reports `ng` naming the one
  that failed. Per-command refusal remains the default for ordinary
  pushes, which is a deliberate design choice — the bug was accepting
  a capability that contradicts it.
- **The test for this was vacuous and is replaced.** `gitqual` pushed
  `--atomic` with a non-fast-forward and no `--force`, which the client
  rejects locally against the advertisement — git aborted with "atomic
  push failed for ref refs/heads/main" and never contacted the server,
  so the leg passed against a server with no atomicity whatsoever. It
  now uses `--force` so the client sends it and the SERVER refuses, and
  it carries a negative oracle: git's local-abort message must not
  appear.

### Fixed — flint forge: a CAS that landed is no longer reported to the client as a failure

- **S3 answers a contended conditional write with 409
  `ConditionalRequestConflict`, and that answer is indeterminate**: it
  does not say whether the write landed, and a lost response to a PUT
  that did land is indistinguishable from it. `batch.rs` matched only
  `PreconditionFailed` and sent everything else to a generic `Err`,
  which `run_batch`'s contract turns into `ng` for EVERY push in the
  batch — as many as `batch_max` clients told their push was refused
  while the snapshot naming it is already durable.
- **The batch path now re-reads once and adopts only a snapshot it can
  prove is its own** (our seq, our epoch, our writer id), which is the
  discipline `fold::commit` has always had and the batch path did not.
  A 412 remains the one answer that says the write did not land, and it
  is still the fence.
- The oracle in the test is the CLIENT'S REPORT, not the bucket: the
  bucket is durable either way, which is precisely what made the wrong
  answer invisible. `MemoryStore::inject_put_lands_then_fails` models
  the case no other injector did — the object IS stored and the
  response is an error — narrowed to one key, since a batch uploads its
  packs before the snapshot CAS.

### Changed — flint forge: a warm standby keeps chasing the log through the quiet window

- **A follower deliberately went cold over the sixty seconds that
  decide its own takeover.** `server.rs` warmed only while
  `quiet_polls == 0`, so the moment the holder's token went quiet —
  `QUIET_POLLS x heartbeat_secs`, 6 x 10 s by default — the standby
  stopped following and arrived at its claim with stale packs. The
  guard's stated reason is a COLD follower pulling 40 GiB seconds
  before it claims, and that reason is sound; it just does not apply to
  a follower that is one entry behind.
- **`follow::warm_tail` (`Reach::TailOnly`) is the narrow version:**
  log entries only, never the snapshot, and under a byte budget
  (`TAIL_BUDGET_BYTES`, 64 MiB — `packio`'s own line between a push and
  a lot of bytes), because `warm` is awaited on the claim loop and
  every byte it fetches is a byte the claim waits for. The first entry
  is always taken, or a follower sitting behind one large push could
  never move again. A cold follower — no position, a gap, a version it
  does not speak, or the resync timer — declines and stays where it is.
- Measured baseline this targets: warm claim-to-serving 222 ms against
  861 ms cold, restore 232 ms against 845 ms, 0 files against 430 MiB
  (`forge/e2e/results/c7-prewarm-2026-09-06.log`). The 60 s of quiet
  polls is untouched — that is a knob traded against false takeover,
  not a defect.

### Fixed — flint forge: a fold that loses objects is refused, and the refusal says why

- **A fold produced a pack that did not hold everything its inputs
  held, and the commit unnamed them anyway** (cluster runcd,
  2026-09-07, `forge/e2e/results/walgit-rematch2-2026-09-07.log`). The
  snapshot then named 55 refs but only 3 packs, and 13 of those refs
  needed commits that lived only in packs it had stopped naming. The
  batch log — X15's own artefact — traced it exactly: those packs were
  `packs_added` at seq 77 and `packs_removed` at seq 127, and the
  rolled-up pack's index does not contain the missing objects. The
  refs pointed past them, the next cold restore could not prove the
  repository, and the syncer refused to serve and crash-looped. **No
  data was lost** — every missing object was still in the bucket in its
  original pack — but the repository was unservable until a human
  intervened, and the model audit below shows how close this came to
  being unrecoverable.
- **Root cause, found in the code and confirmed by the batch log's own
  arithmetic.** A batch names every pack in the DIRECTORY (`next.packs
  = local_packs`, step 5), and git migrates a push's pack out of
  quarantine as soon as `pre-receive` passes — before `proc-receive`
  runs. So a push queued behind the running batch has its pack named
  one batch BEFORE its ref moves. On runcd, batch 77 named 29 packs and
  moved 19 refs; batch 78 moved 13 refs and named 2. A base rebuild
  planned in that gap took those packs as inputs, its `pack-objects
  --all` could not see commits no ref had reached, and its commit at
  seq 127 unnamed the only packs that held them. The thirteen missing
  commits were exactly the thirteen refs batch 78 moved.
- **A base rebuild's commit no longer supersedes an input pack that
  holds anything which became reachable after the rebuild read its
  refs.** The task records the tips it packed from; the commit computes
  what arrived since (`rev-list <now> ^<then>`, small) and keeps every
  input pack holding any of it named for a later fold. A rewind's
  dropped tip is reachable neither then nor now, so it is still
  collected. Reproduced deterministically in the crate — a commit
  packed into the directory with no ref, another pusher's batch naming
  the directory, the base planned between, the queued push landing
  before the commit — and mutation-checked: with the old behaviour the
  test fails exactly as the cluster did.
- **`fold::run_task` now establishes coverage instead of assuming it**,
  before it uploads, so a bad roll-up costs no bytes. The two kinds are
  contracted differently and conflating them rejects legitimate work: a
  **tier fold** (`pack-objects --stdin-packs`) must hold every object
  its inputs hold; a **base rebuild** (`--all`) may drop objects — that
  is what makes it a collection, and a rewind makes it happen — but may
  never drop a **reachable** one. Both are checked from the pack
  INDEXES, never the packs.
- **The refusal now names the fault.** `git fsck` writes what is wrong
  to **stdout** (`missing commit …`, `broken link from …`) and puts only
  chatter on stderr (`notice: HEAD points to an unborn branch`).
  Reporting stderr alone made runcd's refusal blame an unborn HEAD while
  thirteen commits were missing; an operator would have chased the
  notice. Dangling objects are dropped from the message as noise.
- **`ForgeSync.tla` asked the right question and assumed away the
  answer.** It models pack CONTENTS (`holds`) and carries exactly the
  violated property (`Inv_LandedPackComplete`, `Inv_AckedIsDurable` over
  `HeldByNamedComplete`) — but `FoldPlan` *defined* the roll-up to hold
  `UNION {holds[q] : q \in S}`. "A fold loses nothing" was an axiom, so
  no run could reach the failure. The fold may now drop an object, the
  commit is guarded by `FoldCovers`, and a refused fold is abandoned the
  way the real task errors out. New mutation `FoldNoCoverageCheck`
  (`formal/ForgeSyncFoldNoCoverage.cfg`) reproduces runcd: it violates
  `Inv_AckedIsDurable` in 4 s. **Fourth time on this project that the
  abstraction, not the code, was the bug.**

### Changed — flint forge: refs are packed on the derived tick

- **forge never repacked its refs.** It sets `gc.auto=0` and never ran
  `pack-refs`, so every ref it ever accepted stayed a loose file for the
  life of the repository — 8,015 of them, 31.8 MB, on the cluster.
  `receive-pack` walks all of them on EVERY push: once for the v0
  advertisement, once for the connectivity check, and once more through
  the quarantine's alternate. `gc.auto` would never have rescued it —
  that counts loose OBJECTS, not refs.
- **`pack-refs --all` now runs on the derived-files timer**, off the
  acknowledgement path. Measured on a scratch repository at 8,002 refs,
  a lone one-ref push costs **683 ms loose against 121 ms packed** warm,
  and **1041 against 275 ms** cold. The advertisement's wire bytes are
  identical either way (543,143 B), so this is filesystem cost and
  nothing a client can see; no ref changes value.
- Two levers were measured and rejected: `transfer.hideRefs` makes
  hidden refs unpushable (create, update and force-with-lease all fail)
  and buys 5%; bitmaps make no difference. **Protocol v2 does not cover
  push** — upstream `receive-pack` falls back to v0 — so there is no
  ref-prefix filter available on the push side.

### Changed — flint forge: the dumb protocol's files leave the push path, and partial clone works

- **Measured what the rate leg saw** (X19,
  `forge/e2e/refscale/`, results
  `forge/e2e/results/refscale-2026-09-06.log`). The A/B on runcc
  watched both arms fall from 17.4 to 9.7 pushes a second over three
  minutes while the branch count grew ~900/min, and the suspect was
  the snapshot's ref map. A lone push that moves ONE ref does cost 240
  ms at 0 refs and 1,824 ms at 8,000 — **but the control refuted the
  obvious reading**: the identical push to a plain bare repository
  with the same refs and no forge costs 79 → 1,147 ms, so 63 % of the
  growth is `receive-pack` advertising every ref to the client, and no
  git server escapes that. Reading forge's column alone would have
  charged forge for git's own advertisement.

- **What forge did own was three quarters dumb protocol.** Of the four
  O(refs) costs a batch paid, three were `update-server-info` over
  every ref (220 ms at 8,000), `info/refs` uploaded whole (511 KB) and
  `objects/info/packs` — a view nothing on the serving path reads, since
  the smart protocol answers from the local repository and the syncer
  from the snapshot. They are on a timer now:
  `FLINT_FORGE_DERIVED_EVERY_SECS`, default 60, with 0 restoring the
  per-batch behaviour and standing as the rig's control arm. The first
  batch after a start still publishes them, the serving loop's tick
  keeps them fresh once pushes stop, and a clean drain flushes them
  once more — the moment a server leaves is exactly when what the
  bucket carries stops being refreshed by anything. Forge's share of a
  push at 8,000 refs: 677 → 385 ms. The fixed per-push request count:
  4 → **2** for every batch but one a minute (3 with the batch log).

- **`upload-pack` silently ignored `--filter`** (X23):
  `uploadpack.allowFilter` was never set, so a client asking for a
  blobless clone got the whole repository and a warning nobody reads.
  Now set in `init_bare`.

### Added — flint forge: a git qualification suite, and a second implementation

- **`forge/e2e/gitqual/`** — the reference client against forge over
  real HTTP through `flint-forge-gitcgi`, not the file transport the
  other local drills use. There is no published conformance suite for
  a git *server*; what there is, is the reference implementation. 38
  legs across the protocol's surface, deliberately including the
  corners forge had never been asked about: shallow clone and
  `--unshallow`, partial clone, fetch by object id, `push --atomic`,
  `--force-with-lease` (both directions), mirror clone, protocol v0
  against v2, annotated and lightweight tags, `--prune`, and ref names
  with slashes, 180 characters and UTF-8. Three outcomes, and the
  third is the point: PASS, FAIL, and KNOWN for a gap forge never
  claimed to fill, so it is written down rather than found by a user.
  It found X23 above — and only after the leg was hardened, because
  its first draft asserted that the filtered clone SUCCEEDED and
  passed while the filter was being ignored.

- **A second implementation** (`forge/e2e/gitqual/gogit/`). Stock git
  proves forge speaks what git speaks; it cannot prove forge speaks
  the protocol rather than git's habits, because a server that
  depended on the exact order the reference client sends things would
  pass every leg above. A small [go-git](https://github.com/go-git/go-git)
  program clones, commits, pushes and reads its own push back off the
  advertisement, and stock git then reads go-git's branch. When the Go
  toolchain or the module cache is absent the leg says it did not run
  rather than counting itself.

### Added — flint forge, the wake: a batch log beside the snapshot, and a challenger that warms before it claims

- **The batch log** (X15's second half, `forge/syncer/src/log.rs`).
  Every snapshot CAS now also puts one small immutable object at
  `git/log/<seq>.json` naming what it changed: the refs that moved
  (the empty oid for a delete), the packs that appeared with the file
  names beside each, and the packs that left. The snapshot is still
  the truth and it is still whole — which is exactly why a reader that
  wanted to know what MOVED had to download the entire ref map and
  diff it. Three rules keep the log a hint rather than a second source
  of truth: it is written AFTER its CAS (the other order would let a
  fenced batch leave an entry for a push that never landed); a
  follower advances only along a contiguous chain, so a hole — the
  crash window between a CAS and its put, or an entry the pruner
  reached — sends it back to the snapshot; and nothing in the log is a
  reference, so the sweep's reference set is unchanged. An idle
  follower's poll is one 404 on `<seq + 1>` rather than a whole ref
  map. It costs a batch exactly one PUT and no latency: the fixed
  per-push cost is 4 requests with the log off and 5 with it on
  (`the_batch_log_costs_exactly_one_put_per_batch` pins both arms),
  and the put rides beside the derived files rather than after them.
  Bounded by count — `FLINT_FORGE_LOG_MAX_ENTRIES`, default 512,
  pruned inside the sweep — and 0 turns it off entirely and is the
  control arm. `flint-forge-syncer --log-list [<n>]` reads it back
  without a lease.

- **A challenger that warms while it waits** (X14's cheap half,
  `forge/syncer/src/follow.rs`). A server WAITING for another's lease
  now brings the repository down and proves it while it waits, then
  follows the log for what lands after; when the holder leaves, its
  restore fetches nothing. It warms only while the holder's token
  still moves (`quiet_polls == 0`) — a challenger about to take over a
  dead server must race, not download — and the warm pass takes no
  lease, writes nothing to the bucket and never sets the cell a CAS
  would use. `FLINT_FORGE_PREWARM=0` is the old behaviour;
  `FLINT_FORGE_PREWARM_RESYNC_SECS` (300) is how often it reads the
  snapshot rather than the log, because a log poll cannot distinguish
  "nothing happened" from "the entry was never written".

- **The proof is incremental on a warm disk.** `fsck
  --connectivity-only` walks every object the refs reach and ran at
  every start-up, including the container restart whose `emptyDir`
  still held the repository it proved seconds earlier. A restore now
  records what it proved — the snapshot, the pack FILES on disk, the
  tips walked — and the next one walks only `rev-list --objects <new
  tips> --not <proved tips>`. It lapses the moment a file the last
  proof walked is gone, which is the only event that can make it
  unsound: a fold does NOT lapse it while the fold's inputs are
  retained on disk, and does the moment retention drops them (the
  first draft of that test asserted the opposite and the code was
  right). `restore()` now returns a `RestoreReport` — seq, packs
  named, files and bytes fetched, the proof's kind, elapsed — which is
  what the tests and the drill assert on.

- Measured against a real S3 API, two arms of one binary
  (`forge/e2e/composition/c7-prewarm.sh`, results
  `forge/e2e/results/c7-prewarm-2026-09-06.log`): 386 MB of packs,
  24,024 objects, a holder and a challenger on separate disks, and one
  more push after the challenger was already warm. The control
  (`PREWARM=0 LOG_MAX_ENTRIES=0`) fetched 21 files and 430.0 MiB and
  proved the whole repository; the warmed successor fetched 0 and
  proved nothing new, restore 845 → 232 ms, claim-to-serving 861 → 222
  ms, and it crossed the missed push through one log entry rather than
  the snapshot. Both successors were cloned from and checked — the
  holder's tip, the blob's bytes, `fsck` in the clone — because fast
  must not be allowed to mean empty. What the rig cannot decide is the
  whole wall-clock wake: 430 MiB moves at loopback speed, so the
  transfer is 0.6 s against a 1 s claim poll, and the number that
  decides it is the cluster's.

### Changed — flint forge, the bytes: the ladder starts at a floor, big packs wait for the base, the cadence is the base's age

- **Three rules in the fold planner**, chosen by replaying the
  re-match's own push sequence through a simulator of the planner
  (`docs/plans/forge-compaction-tiers-design.md` §13): a tier fold
  under `FLINT_FORGE_FOLD_MIN_MIB` waits, the default now 256 rather
  than 0, so a byte is rewritten log2(top ÷ 256 MiB) times rather than
  log2(top ÷ push); a tier pack that alone meets the base rule (at or
  above `BASE_TIER_PERCENT` of the base) is never a fold input and the
  base rebuild takes it once, where the ladder rewrote ten 1 GiB
  pushes as folds of 2.3, 4.3, 6.7, 2.0 and 3.1 GiB and then rebuilt
  the base over them; and the base-rebuild cadence is the base pack's
  age by the store's clock, read from the LIST at restore rather than
  kept in process memory (the pod P5 restarted rebuilt a 12 GiB base
  the moment it restored), and yields to the pack cap so what the
  exemption holds back cannot pile up — the disk check never yields.
  The cap's forced fold of a perfect progression takes the smallest
  half by count, never every tier. Simulated on the run's sequence:
  72 → ≈ 32 GB with the hour's rebuild included (4.4× → 1.95×); on the
  design's steady shapes 5.8× → 4.9×, 6.8× → 3.0× (a fresh
  repository), 7.6× → 5.2× (the agent fleet); the price is up to 64
  small packs waiting under the floor. Factor 4, a waived cadence and
  a 512 MiB floor were rejected on the same simulation. Tests: the
  planner's properties and, on the rig, the cadence read from the
  store on a fresh incarnation with its control, and a batch running
  beside a fold's upload (the store double gained a PUT delay for it):
  the batch names its own pack, never the scratch, and the fold then
  commits on the batch's snapshot. The local repack rig
  at 256 MiB / 100 pushes: tiers-blob 7.8× → 4.9× and tiers-source
  32× → 10.7×, both inside the design's pre-registered ceilings that
  the first build missed. **On the wire (runcb, both arms in one
  cluster, 8.96 GB of content each): 36.16 GB uploaded → 15.14 GB,
  4.03× → 1.69×**; the five 1 GiB pushes 2.16× → 1.18× and the 300
  8 MiB pushes 7.16× → 3.74×; the worst push in the ladder 5.60 →
  0.75 s; the solo 1 GiB clone 19.8 → 15.3 s and the cold start 53 →
  47 s, so nothing was paid on the read side. The bucket's timeline is
  the mechanism: folds of 7,522 and 4,808 MiB before, a largest fold of
  576 MiB after, with every 1 GiB pack left for the base rebuild.
  Forge's whole-run amplification is now below walgit's 2.4×; on the
  8 MiB ladder alone it is 3.74× against walgit's 1.75×.

### Added — flint forge, a force-push is recoverable for a week (X15)

- **Undo points.** Forge kept one live state: the snapshot replaced in
  place, versioning off, no reflog that survives a restart, and a base
  rebuild that drops what nothing reaches — so a force-push or a branch
  delete was unrecoverable at the storage layer once the sweep took the
  packs. It was the one leg of the walgit comparison forge lost
  outright. A batch that would make a state unreachable now writes an
  immutable copy of the snapshot it is about to replace, at
  `git/undo/<seq>.json`, BEFORE its CAS, and both sweeps — the LIST
  sweep and the fold's ledger sweep — treat the packs a copy names as
  referenced. Past `FLINT_FORGE_UNDO_WINDOW_SECS` (7 days) the copy is
  deleted, and only on the pass after do its packs become ordinary
  orphans, so a window never opens where the packs are free and the
  record of why they mattered is gone.
- **Only a destructive push pays.** A fast-forward leaves the old tip
  an ancestor of the new one, so nothing becomes unreachable and
  nothing is written: an ordinary push's fixed cost is unchanged, and
  the copy is one small object on a force-push or a delete. A branch
  create writes nothing either. `FLINT_FORGE_UNDO_WINDOW_SECS=0` turns
  the feature off and makes existing copies ordinary orphans.
- **Reading them.** `flint-forge-syncer --undo-list [<ref>]` lists the
  recoverable states newest first, or, given a ref, only the points
  whose value for it differs from the live snapshot — the question an
  operator actually has. It is a separate read-only process: no lease,
  no writes, safe to run beside the serving one. Putting a state back
  is deliberately not automatic. The comparison rig's P11 leg now
  checks forge's answer from the bucket alone: the point holds the
  pre-force tip and every pack it names is still there. Tests cover the
  recovery end to end (a fresh repository built from the point's packs
  and refs has the pre-force tip whole and passes fsck), that a
  fast-forward and a create write nothing, and that a point expires
  before its packs.

### Fixed — flint forge, a base rebuild that changes nothing still marks the base

- **A reproduced base rebuild neither marked the base nor stamped the
  cadence.** When the rebuild's pack is the one the snapshot already
  names — the reachable set is exactly one push pack — `fold::commit`
  returned early, correctly spending no CAS and no upload, but also
  skipping `set_base_marker` and `last_base_rebuild_unix`. The planner
  then sees no base and proposes a rebuild at every opportunity. Found
  on runcc's rate leg, where it re-uploaded about 200 MB inside each of
  two one-minute windows and, in the other arm, wrote an extra 128 MiB
  base ten seconds after the first. The reproduced path now marks and
  stamps; the test's control is the unmarked, unstamped state.

### Measured — flint forge, the push rate under the compaction floor (runcc)

- **The 256 MiB floor costs no push rate.** Both arms in one cluster,
  three repetitions of 32 pushers × 60 s of tiny commits: 17.4/16.2,
  11.7, 9.7 pushes/s without the floor against 15.4, 12.2, 9.3 with it,
  crossing over at the second repetition, with requests per push level.
  What both arms do is halve over three minutes, and the cause is not
  compaction: each repetition leaves about 900 new branches and every
  push rewrites the snapshot's ref map. That is a ref-scale item, not a
  tiers one. The cap fired as designed, at 66–82 tier packs, and the
  arm with the floor folded once per 185 pushes against once per 21.

### Fixed — flint forge, a fold's commit revalidates the lease

- **The fold's commit was the one CAS on the loop that never renewed.**
  Every batch renews at its step 3 — a conditional write on the lease
  cell that a deposed holder fails — and `fold::commit` did not, so a
  holder deposed WHILE ITS RESTORE RAN, whose restore then read the
  successor's rotated snapshot, could land a fold CAS after the
  successor was serving: the roll-up is benign, but the commit retains
  its inputs and the ledger sweep then deletes from the bucket packs
  the true holder still names. Found by extending `ForgeSync.tla` with
  compaction tiers (the third defect a model has found here; strict run
  green at 14.7 M distinct states, depth 57), fixed with one renewal
  per fold commit — never per push — and kept by the mutation
  `FoldNoRenew` and a rig test whose control is the heir's own commit
  landing. The same run refuted the design's claim that the sweep's age
  could be abstracted away: the grace is an axiom of the module now
  (`GraceOutlivesUpload`, lean's rule that it must outlive the longest
  upload), with `RacyGrace` as its required-fail mutation. Two further
  mutations the design predicted, `FoldCommitMidBatch` and
  `SweepDuringFold`, cannot lose anything and are recorded as
  documented non-runs with the reasons.

### Changed — flint forge, the git container is one process

- **`flint-forge-gitcgi` replaces nginx + fcgiwrap** (option A3 of
  `docs/plans/flint-forge-simplification-2026-09-05.md`; design
  decision 15.1 reversed for the runner). A 382-line hyper runner
  execs `git http-backend` per request with the CGI environment taken
  from the request, streams both directions as they arrive, parses the
  CGI `Status:` line, kills the child when the client goes, answers
  503 past a declared ceiling (`FLINT_FORGE_GIT_CONCURRENCY`, 64) and
  relays `/info/lfs/objects/{batch,verify}` to the syncer's listener.
  It sets no timeout of its own: the door's inactivity bound is the one
  cut. What it removes is the class the runbx drill kept finding
  members of — fcgiwrap holding `receive-pack`'s keepalives until the
  push was over (a 40 GiB push cut 311 s into its hook wait), nginx's
  `client_body_timeout` and `send_timeout` defaulting to 60 s beside
  backend bounds of an hour, and `FCGIWRAP_CHILDREN=4` queueing the
  fifth request in silence. `docker/forge/nginx.conf` and
  `entrypoint.sh` are gone; `Dockerfile.forge-git`'s entrypoint is the
  runner and the build asserts `git-http-backend` is present. Four
  integration tests run the runner against real git over real HTTP,
  the keepalive oracle among them: six `remote:` lines written a second
  apart must arrive a second apart. Cluster acceptance — the party
  table's legs and the gap probe through the door — is owed.

### Fixed — flint forge, the takeover rotation had two gaps, found by a model

- **`formal/ForgeSync.tla`** — the push path at store-request
  granularity beside the lease's progress-gated renewer (its sensor
  kept distinct from real movement), a challenger, a successor's
  claim/rotation/sweep/restore, git's `.idx`-last quarantine migration
  and a client that can hang up; eight runs in `scripts/check-tla.sh`
  (strict, liveness, five mutations, one required-fail probe). Its
  first two strict runs refuted the module against the code:
  - **X11** — a takeover of a repository nobody had published skipped
    the snapshot rotation ("the first CAS's If-None-Match is the
    fence"): a straggler mid-batch on the old epoch could land its
    create after the successor served, and the successor's own first
    CAS was what 412'd. The rotation now creates the empty snapshot.
  - **X12** — a successor that died between its takeover CAS and its
    rotation restarted through self-recognition, which skipped the
    rotation ("our own previous process died with its writes"); the
    straggler from the epoch before still held a valid If-Match. Every
    claim but a released cell's now rotates.

  Both fixed with tests that fail against the old code. The liveness
  run's first two executions refuted the module itself — a queued push
  left "sent" by a clean release, and a `NoSuchUpload` exit drawn from
  the crash budget — fixed in the model; no code change.

### Fixed — flint forge, a pack was listed before its index

- **X1** — `local_packs` listed every `pack-*.pack`. git migrates a
  push's quarantine as `.keep`, `.pack`, `.rev`, `.idx` (`tmp-objdir.c`,
  confirmed in v2.43.0), so a batch running beside a concurrent push
  could upload and name a pack whose index never followed (a pack the
  snapshot already names is skipped for good), and a restore of that
  snapshot refused to install refs into objects git cannot see: exit
  78, unrecoverable. The listing now requires the `.idx`; the test
  stages the mid-migration state and fails against the old listing.
- **`receive.keepAlive` pinned at 5 s** in the syncer's receive config,
  so the sideband packet that carries an 8-minute hook wait past every
  party does not rest on git's default.

### Changed — flint forge, one pass over a pack, and one image tag

- **D4** — `ComposeSpec::crc64` is `Option<u64>`; `None` asks the
  store to accumulate the full-object CRC-64/NVME from the parts as it
  reads them, each part hashed on a blocking thread beside its PUT. The
  syncer's pre-pass over the pack is gone: reading a 40 GiB pack to
  hash it took ~70 s on runbx before the first part existed, and in its
  first shape ticked no progress. Proven against a real bucket: 4
  parts, S3's checksum equal to the file's. A `BaseCopy` part with no
  claimed checksum is refused before any part moves.
- **D1** — the hooks are the syncer binary under the hook names
  (`flint_forge::hook`; the git image symlinks both to the staged
  syncer), so the hook and the syncer it talks to are one build and the
  socket protocol between the two containers cannot drift between two
  tags. The chart derives both server images from one `server.tag`;
  the operator warns when the two references it was handed carry
  different tags (X10). Verified on the wire, run 6 of the scale drill.

### Added — flint forge, the confirmation campaign on runbx

- **Runs 1–6 of `forge/e2e/scale/`**, in its README: a 40 GiB push
  acknowledged in 1113 s (641 parts, the hook wait over 8 minutes), the
  40 GiB restore in 139 s at 297 MiB/s, the seize arm closed against a
  real challenger, told-ok ⇒ durable 40/40, the push-side renewal on
  an unblinking sampler. **Rig defect four:** `aws s3api head-object`
  hung 64 s on the CLI's own timeouts and the sampler read the token it
  had seen at its start as 66 s of a quiet renewer — a blind spot is
  not silence. The sampler now fails a call at 5 s and marks the sample
  `blind`, counts silence only across contiguous observations, reports
  the longest blind spot beside it, and a blind spot longer than the
  bound is inconclusive rather than a pass or a fail.


### Fixed — flint forge, the chart could not install itself

- **`helm install ./flint-forge-chart --set door.deploy=true` failed for
  everyone.** The chart's `door.yaml` passes `--git-only`;
  `values.yaml` pinned `1.46.0-forge.1`; and that is the one published
  tag whose `flint-hub-gateway` predates the `--git` → `--git-only`
  rename. The door crashlooped on `error: unexpected argument
  '--git-only' found`, `helm --wait` timed out with "timed out waiting
  for the condition" and named nothing. The chart's template moved
  forward with the source and the image tag it pins did not, so the
  chart was internally inconsistent — **found by installing it, which
  nothing did.**
- **The tag is five revisions behind.** `1.46.0-forge.6` has been
  published since 2026-09-05; the chart pinned `forge.1` from
  2026-09-04, which predates the restore fan-out (`7557d3c1`), the
  restore that held every pack twice (`827c5f90`), the lease renewer
  and orphan-MPU sweep (`2a213b01`) and the S3 transfer fixes
  (`62775105`). This is the second instance of the tag-provenance drift
  already recorded as open, and the first to be caught by a leg rather
  than by hand.

### Added — flint forge, a drill on the PUBLISHED artifact

- **`forge/e2e/published/`** — the path a user takes, which no other
  forge drill takes. Every existing leg runs `drill-<sha7>` images
  built from the checkout, deliberately and correctly; twelve
  falsifiers are green against those. A user gets whatever tag
  `values.yaml` names, pulled from Docker Hub, and until now that
  artifact had never been drilled at all. This leg overrides no image:
  it installs the chart as shipped, forces a real pull, and asks the
  release to clone, push durably, move a protected branch, lose its pod
  and serve a clone restored from S3 alone.
- **A tag bump is the whole fix**, established rather than assumed:
  `OVERRIDE_TAG=1.46.0-forge.6` runs every leg against a named tag, and
  turns P1 PENDING while it does, because a run that was TOLD its
  images is not evidence about which images the chart chooses.
  `values.yaml` now pins `1.46.0-forge.6` on the strength of it.
- **The leg's own first green depended on the cluster it ran on**, and
  finding that is worth more than the finding it was reporting. The
  `FlintRepo` CRD ships in the chart's `crds/`, so it does not exist
  until helm has installed; the rig was applied BEFORE helm with its
  output discarded, so the repository's apply failed silently. On a
  cluster where an earlier run had installed the chart the CRD was
  still present — **`helm uninstall` does not remove a CRD, and
  deleting namespaces cannot, because CRDs are cluster-scoped** — so it
  passed. On a genuinely fresh cluster there was no repository at all
  and the leg blamed the product. The rig is applied twice now, the
  second apply's status is checked, and the CRD is asserted as a
  precondition of P4 so a rig failure can never be reported as a
  product failure.
- **Two traps, each of which produced a confident wrong answer first.**
  `docker run <image> <binary> --flags` does not run `<binary>` — those
  become args to the image's ENTRYPOINT, here the operator, which fails
  on kubeconfig before parsing a flag; read as "the flag is accepted",
  it exonerated a broken image across two tags until the pod's own log
  contradicted it. And the registry-digest check first ran immediately
  after `helm --wait`, found two operator digests and called them "all
  images": the syncer and git images live in the repository's
  namespace, whose pod does not exist until the operator has
  reconciled. It now runs after the repository is Ready, across both
  namespaces, and requires all three images to have appeared rather
  than judging whatever turned up.

### Added — flint forge, `git propose`

- **A protected branch moves only by a push to `refs/for/<target>`**,
  which is Gerrit's plumbing by way of Gitea's AGit flow and which
  nobody — a person or a model writing git commands — emits from
  memory. The refusal already names the remedy, but git prints it as
  `! [remote rejected]` on a non-zero exit, and a harness that treats
  that as fatal without surfacing stderr hides the one sentence that
  says what to do instead. The forge-git image now carries
  `git-propose` on `PATH`, which git's own subcommand dispatch turns
  into `git propose` — no alias, no config, and it works in a clone
  made before the image existed. It is a convenience and never an
  authority: it pushes the same refspec by hand, and the merge is
  authorised on the server, twice, from the rendered policy.
- `docs/flint-forge-for-agents.md` now leads with the fact that **none
  of this is required to use forge**: a repository with no `branches`
  block is stock git, and `refs/for` is the price of protecting a
  branch, not of using the product.

### Fixed — flint forge, a doc comment describing a defect that was fixed

- **`export::ExportConfig::timeout_secs`** still explained itself in
  terms of the pre-`2a213b01` world, where the heartbeat was a timer
  arm of the serving loop's `select!` and a blocked export therefore
  stopped renewing the lease — a 300 s default timeout against a 60 s
  takeover threshold. The renewer has been its own task since, and it
  beats through an export because `Phase::Serving` is not a phase that
  must progress. What a blocked export costs today is pushes, bounded
  by the timeout and then by `backoff_secs`. The comment would have
  sent the next reader chasing a bug that no longer exists.

### Added — flint forge, the repack amplification, measured

- **`forge/e2e/repack/`** — how many bytes reach S3 per byte pushed.
  `maybe_repack` uploads every pack the snapshot does not name, and
  after `repack -a -d -b` that is one pack containing the whole
  repository, so **every 24 pushes a repository re-uploads all of
  itself**. Measured end to end against the shipped binary: **67x**
  steady-state amplification on a source-shaped repository (a 3.6 MiB
  re-upload for 2 KiB of content) and **3.4x** on a blob-shaped one
  (146 MiB for 2 MiB). The ratio misleads in both directions; the
  absolute statement is that a repack costs the repository, which the
  scale drill timed at 262 s for 10 GiB on real S3.
- **A control with the repack put out of reach** returns no spike at
  all, which is what makes the two numbers above attributable to the
  repack rather than to git. Its 5.1x floor is git rewriting the tree
  of the directory each push touches — present in both arms, and not
  something a repack policy could remove.
- **What `--geometric` would cost instead**, measured with pure git on
  the same repositories: 0.0 MiB against the full repack's 3.1 MiB
  (source) and 12.0 MiB against 156.1 MiB (blob). Two conditions found
  by measuring: geometric REFUSES on a repository with
  `pack.writeBitmaps` on, and `--write-midx` leaves a MUTABLE
  `multi-pack-index` at a fixed key in a directory whose every rule
  assumes immutable content-named objects. Recorded in the design, not
  built.
- **The probe's own first version reported a false win.** It sent
  git's fatal to `/dev/null` and read the command not running as
  "geometric rewrites 0.0 MiB". It now fails the leg instead — and the
  progression turned out to be over object counts rather than bytes,
  which is why both repository shapes are measured.

### Fixed — flint forge, the lease went quiet while the server worked

- **The heartbeat is its own task** (`lease::spawn_renewer`), running
  from the claim, so a restore, a batch and an export all beat through.
  It was a timer arm of the serving loop's `select!`, which could not
  fire while that loop was inside any of them: the scale drill measured
  the token silent for **125 s during a 10 GiB push and 141 s during
  the restore**, against a 60 s takeover threshold. A live pod,
  mid-work, could lose its repository to a challenger — design §5's
  window, on the wire.
- **The renewer is gated on PROGRESS, not on a timer.** While a phase
  that must move is reported, it renews only if the operation's byte
  counter advanced since the last renewal, so a wedged restore or
  upload lets the token go quiet and a challenger take over. An
  unconditional renewer would have traded "a live pod loses its
  repository" for "a dead one keeps it forever", which is the case the
  quiet polls exist for. `ComposeSpec` carries the counter, so the
  store's part loop reports through it.
- The lease and the fence now live in one `Hold`, shared with the loop
  through a watch channel: the renewer being deposed IS the loop's
  exit, from whatever it was awaiting. `/status` reports the renewer's
  last renewal and the progress counter.
- **Measured under injected latency** (`forge/e2e/latency/` P3a-c):
  through an 8.8 s restore the token rotates 7 times, longest silence
  1.2 s, against **0 rotations and 7.0 s of silence** on the pre-fix
  binary; through an 18.3 s multipart push, 10 rotations against
  **11.7 s of silence**; and a restore stalled mid-flight goes quiet
  and resumes, where the pre-fix binary never rotates at all.

### Fixed — flint forge, an interrupted push left its parts billed

- **`sweep::abort_orphaned_uploads`**, after the claim and between
  batches. A push killed inside its multipart upload left parts no
  `Complete` would ever claim, billed as storage until a hand abort —
  the scale drill measured **384 MiB from one interrupted 2 GiB push**.
  Forge had no sweep; lean and the tier have had one since A9. There is
  no grace because there need not be: at both moments nothing of this
  process's own is in flight, so anything pending is a predecessor's or
  a deposed straggler's. Hygiene, not a gate — a listing the credential
  cannot make is logged and retried, never a crash loop.
- **P4 takes both samples**, pending after the kill and zero after the
  restart, with the kill placed inside the upload by observing
  `list-multipart-uploads` rather than a guessed sleep: a sweep
  inferred from a zero is not observed. On the pre-fix binary the parts
  survive every restart.

### Fixed — flint forge, the restore ran in series twice over

- **The restore now fans out across files and chunks together**
  (`packio::fetch_all`): one bounded set of ranged GETs, `fanout` ×
  `FETCH_CHUNK` in flight, all-or-nothing, every temporary renamed only
  after every chunk of every file has landed. Before this the ranged
  fetch (`827c5f90`) ran its chunks one at a time and the restore ran
  its files one at a time — at the design's 10 GB envelope, 1,280 round
  trips in a single stream, at every pod start. Measured with injected
  latency: a 33-file restore costs **14.3 round trips** at fanout 4
  against **38.6** serial (2.3 s vs 4.9 s at RTT 100 ms). The price is
  memory: ~20 MiB per chunk in flight, so the restore's flat floor is
  43 MiB at fanout 1 and 104 MiB at the default 4 (the large-repo leg,
  160 MiB pack), still independent of the pack.
- **`ForgeConfig::fanout` is now read.** It was declared at 16,
  documented as bounding "pack uploads and restore fetches", and used by
  nothing: the batch had a hard-coded 4 and the restore had no bound at
  all. It now bounds both, defaults to 4 (the RAM-motivated value the
  batch already used), and is `FLINT_FORGE_FANOUT` on the syncer.
- **Sibling temporaries no longer collide.** The fetch's temporary was
  `dest.with_extension("part")`, which maps `pack-X.pack` and
  `pack-X.idx` to the SAME `pack-X.part`. Harmless while files were
  fetched in series; a corrupted index the moment two siblings were in
  flight together. The temporary is now the destination name with
  `.part` appended.
- **The memory double counts get_range calls in flight** and can delay
  every one of them, so a fan-out's bound is testable from both sides:
  the new tests read a peak of exactly 1, 2 and 4 for fanouts 1, 2 and 4,
  and a failed chunk in one sibling lands none of the set.

### Added — flint forge, a latency leg

- **`forge/e2e/latency/`** — the round trips a push and a restore cost,
  measured rather than counted. Every other forge drill runs on loopback
  MinIO, where a round trip is a millisecond and only the request COUNT
  is visible; the concurrent sibling upload (`62775105`) shipped with
  its win "structural rather than measured". This leg puts toxiproxy in
  front of the same MinIO with a latency toxic each way and runs the
  same binary at `FLINT_FORGE_FANOUT=4` against `=1` — what the code did
  before — with arms interleaved and the position changing, a null leg
  at RTT 0, and a fit across RTTs that must scale. A push costs **5.1
  round trips** with the fan-out and **7.1** without: exactly the
  request count, nothing hidden.
- **Run against the pre-fix binary as a control** (`cda4b21e`, no knob,
  sequential restore): both nulls pass and both measured legs FAIL,
  which is what makes the green run worth anything. Both logs are under
  `forge/e2e/results/`.
- **The shared rig now owns the tri-state verdict** (`inconc`, exit 2
  on any inconclusive leg) and the binary-freshness precondition, moved
  out of the large-repo leg so both use one copy.

### Added — flint forge, a large-repository leg

- **`forge/e2e/largerepo/`** — the size regime the suite could not
  reach. Every other forge drill runs under 12 MiB against a 64 MiB
  whole-put ceiling, which is why three shipped defects were invisible:
  the multipart upload had never been executed by any test or leg, the
  restore held every pack twice, and a restore slow enough to outlast
  the takeover window loses the repository. L1 proves the composed
  upload from the outside, by the `-<partcount>` ETag suffix S3 and
  MinIO give a multipart object and never give a whole PUT. L2 holds
  peak memory under the pack size, and also fscks the restored
  repository — a cheap restore that produces the wrong bytes is worse
  than an expensive one.
- **Run against the pre-fix binary as a control**, which is the only
  reason the leg is worth anything: L2 reads 38.9 MiB for a 96 MiB pack
  on the shipped code and **202.5 MiB (2.11x)** with the whole-object
  read put back — independently reproducing the 2.05x measured in
  §5 by a different instrument.
- **A staleness precondition, because this bit for real.**
  `cargo build --bins` SILENTLY SKIPS `flint-forge-syncer`: it carries
  `required-features = ["s3"]`, so a plain build leaves the previous
  binary at exactly the path the rig uses, and the drill reports green
  about code that is not in the tree. The leg refuses to run when any
  source under `forge/syncer` or `crates/flint-store` is newer than the
  binary, and names the rebuild.
- **`INCONCLUSIVE` is not `PASS`.** A leg that could not measure what it
  exists to measure exits 2 rather than being folded into "0 failed"
  (the rule `tests/k8s/oci-ab` earned).

### Fixed — flint forge, a restore held every pack twice

- **The restore read whole objects and needed ~2x the repository in
  memory.** `fetch_to_file` called `get_whole`, which holds the SDK's
  aggregation buffer and the contiguous `Bytes` it returns at the same
  time: measured at a flat **2.05x of object size** across 256 MiB to
  2 GiB. At the 10 GB envelope §5 sizes, ~20.5 GB — on a path that runs
  at **every pod start**, so under a memory limit it is not a slow
  restore but an OOMKill and a crash loop with no other symptom. The
  fetch is now ranged and etag-pinned: **38-40 MiB flat** from 512 MiB
  to 2 GiB (27x lower at 512 MiB, 53x at 1 GiB), byte-identical output.
  This takes design decision 9, which had been waiting on exactly this
  measurement.
- **A cut connection no longer restarts the file.** The retry budget is
  per chunk, so a transport failure partway through a multi-GiB pack
  costs one range, not everything already written.
- **A pack that moves under a restore is refused, not adopted.** The
  deliberate divergence from `tier::hydrate`, which adopts on a 412
  because a tier's object legitimately moves. A forge pack is immutable
  and content-named, so a moved etag means something wrote a pack file
  that is not the pack it is named for.
- **`list_pack_files` no longer discards the size and etag** the LIST
  already returned, so the restore fetches pinned ranges without a HEAD
  per file. The sweep's own HEAD is untouched: it reads age at the
  delete on purpose, never from a listing that is by then as old as the
  sweep.

### Known — flint forge, not fixed here

- **The lease is not renewed during restore.** `restore.rs` never calls
  `lease::renew`, and the heartbeat does not start until restore
  returns. Takeover is `QUIET_POLLS` x `heartbeat_secs` = 60 s of a
  non-rotating token, inside the 40-80 s §5 gives for a 10 GB restore,
  so a large repository can be taken over while its pod is alive and
  mid-restore. Same shape as the export/heartbeat item recorded in §17.

### Added — flint forge, the git↔S3 transfer path

- **`packio` has coverage.** The module that moves every byte between
  the repository and the bucket had none. Seven tests now cover the
  part grid, both upload paths and the fetch. Four were run against a
  deliberately broken variant to prove they can fail: three on the grid
  arithmetic, and one proving the store really does enforce the part
  minimum rather than accepting a grid S3 would reject.
- **The multipart path is exercised for the first time.** The ceiling
  is 64 MiB; the largest payload anywhere in the suite was 12 MiB, so
  every composed upload — the ordinary case for a repacked repository —
  shipped untested. A 65 MiB pack now round trips byte-identical, and
  the grid is checked at sizes up to S3's 5 TiB maximum without
  materialising them.
- **The per-push S3 protocol is pinned.** Three tests hold a batch to
  the cost section 4 documents, so a regression that adds a round trip
  to every push is visible here rather than on a request bill.

### Fixed — flint forge, S3 request cost and transfer I/O

- **`HEAD` was re-uploaded on every push.** Section 3 calls it
  "derived, once"; the code restated `ref: refs/heads/main` in every
  batch, a fifth of the fixed per-push cost. Published on change only.
  Fixed cost per batch 5 → 4 requests; steady state 8 → 7 per push.
- **Pack siblings were uploaded in series.** They are independent,
  immutable, content-named keys written unconditionally, so nothing
  orders them; each one added an S3 round trip to the batch's
  dependent chain. Now uploaded with bounded concurrency (4 — the
  bound is RAM, since `put_whole` holds the whole body).
- **Every pack under the ceiling was read from disk twice**, once to
  checksum and once for the body. One read now serves both. Both reads
  also moved off the async runtime, which carries the lease heartbeat.

### Fixed — flint-store, a test double weaker than the backend

- **`MemoryStore` accepted any checksum on a composed upload.** Real S3
  validates the full-object CRC64-NVME at CompleteMultipartUpload; the
  double never looked at `spec.crc64`, so every multipart upload in the
  tree — forge's large packs, lean's chunks — had its checksum accepted
  untested and a wrong CRC would first have been seen by a real bucket.
  The double now validates, and no existing test needed changing.

### Added — flint forge, composition drills (C1-C5)

- **A local drill suite for two products on one bucket**
  (`forge/e2e/composition/`, MinIO + the real binaries). Everything
  else in `forge/e2e/` tests forge against itself; these test forge
  meeting lean, and forge meeting a read-write passthrough mount.
  First run 30 passed / 12 failed; now 45 passed, 0 failed, 8 accepted. Every control and precondition green, so the failures are
  findings. Recorded in the design doc, section 17.

### Known — what the composition drills found (no code changed yet)

- **"One prefix, one writer" is not enforced across products.** forge
  arbitrates on `<prefix>/git/epoch`, lean on
  `<prefix>/.flint/lean/epoch`. Pointed at one prefix both acquire at
  epoch 1 with no 412, no fence and no log line, while the drill's
  forge-vs-forge and lean-vs-lean controls both contend on the same
  rig. `arbitrate` reasons over `&[FlintRepo]` and cannot see a lean CR.
- **A foreign write into the export prefix is never repaired.** The
  claim at `export.rs:27` that "a foreign write into its prefix is
  overwritten by the next export" is false: the barrier diffs a local
  scan against a local baseline and consults only the manifest pointer
  remotely, so an object changed behind it is not in the diff. Measured
  across two further exports that each republished what git changed.
- **A foreign delete is refused loudly but never restored.** The
  asymmetry is the point: the overwrite, which looks milder, is the one
  that propagates silently.

### Changed — the composition suite records accepted conditions instead of standing red

- **Four conditions the drills found are not being fixed**, three by
  decision and one because it cannot be fixed where it is observed
  (design doc section 17 carries the table and the reasoning). The
  suite now reports those eight legs as `KNOWN <id>` rather than
  `FAIL`, totals them separately, and exits green while only accepted
  conditions are outstanding — a suite that is permanently eight-red is
  one nobody reads, and a real regression would hide among them.
  A leg whose accepted condition stops reproducing reports `STALE` and
  fails, because a record that has quietly become wrong also needs a
  human. Suite: 45 passed, 0 failed, 8 accepted.

### Added — a shared prefix between two products is no longer silent

- **Each product now probes the other's lease cell at claim time**
  (`flint_store::layout`), and says what it found: the neighbour's kind,
  its cell, its holder, whether it is holding or released, and which
  field would move it. One exact-key read — not a listing, so it finds
  a writer rather than the litter one leaves, and a nested export is not
  mistaken for a collision. Detection, deliberately not enforcement:
  prevention belongs to whatever assigns prefixes, and refusing here
  would turn a diagnostic into an outage the first time a stale cell
  outlived its workspace. What it buys is the property an external
  control needs to be safe to rely on — the control still prevents, and
  you find out when it did not. A writer alone on its prefix stays
  quiet, which is drilled, because a check that cries wolf gets switched
  off. A published mirror skips the probe and its publisher does it once
  at startup instead: forge spawns a barrier per export, and
  `run_barrier` echoes only child lines containing "barrier", so a
  warning raised there would have been discarded — a check whose output
  is thrown away is worse than none, because it reads as coverage.

### Fixed — flint lean, a reader adopted a foreign write into a published mirror

- **A workspace published by one writer is now marked as such, and its
  readers refuse rather than adopt.** `checkout`'s etag-pinned refusal
  was guarded by `if pinned`, so it fired only under a gated citation;
  for the cadence/hybrid manifests forge's export writes, the next arm
  took over and did an explicit S3-wins adopt — right for a workspace an
  agent works in, where an object past its citation means a human wrote
  newer bytes, and exactly inverted on a mirror, where it means a
  stranger did. A reader therefore copied bytes no manifest cites into
  its tree and reported success (composition drill C4). `LeanManifest`
  and `Pointer` now carry `sole_writer`, set by the installing pass from
  `FLINT_SYNC_SOLE_WRITER`; forge's export sets it. The flag is in the
  manifest rather than in the reader's configuration on purpose — a
  reader that must be configured to be careful will be deployed without
  it. Ordinary workspaces keep the S3-wins arm, guarded by its own test.
  Not reached, and not reachable at the reader: a manifest-less reader
  (a passthrough or lite mount) has nothing to check against and still
  takes the foreign bytes.
- **`export.rs`'s claim that a foreign write "is overwritten by the next
  export" is withdrawn.** It was false — the barrier diffs a local scan
  against a local baseline — and the comment now records what C3
  measured instead.

### Fixed — flint forge, a blocked export took the repository with it

- **A second writer on the export prefix wedged the whole repository.**
  `flint-sync`'s claim loop never gives up, `run_barrier` awaited it
  with no timeout, and `maybe_run` is awaited inline in the serving
  loop whose `select!` also carries the lease heartbeat. A read-write
  lean workspace mounted over the export prefix therefore stopped
  forge's pushes *and* its lease renewal on a **different** prefix —
  silently, because the child's stderr is only read after it exits, and
  with the status listener still answering Ready from its own task.
  `run_barrier` now spawns with `kill_on_drop` and waits under
  `FLINT_FORGE_EXPORT_TIMEOUT_SECS` (default 300, the export floor's
  default); on elapse the child is killed and `ExportBlocked` names the
  prefix and points at `<export>/.flint/lean/epoch`. A blocked export
  then holds off, doubling per consecutive failure and capped at an
  hour, because the blocker is a misconfiguration that stands until
  someone clears it — without that the loop re-enters the doomed
  barrier every batch and rebuilds the same outage. Residual: the loop
  still stalls for up to one timeout, so the structural fix is to move
  the export off the serving loop.

### Fixed — flint forge, the remaining falsifiers

- **The legible export froze permanently after the first restart.**
  lean makes every upload conditional and PARKS a file whose etag it
  did not last write — right for lean, whose baseline lives on the
  volume with the workspace. Forge's export has no volume: the baseline
  sat on the pod's `emptyDir`, so the first restart destroyed it, every
  object then looked foreign, and every file parked. Permanently,
  because nothing rebuilds a baseline — the published workspace froze
  while `main` moved on. The cluster run found `README.md` still holding
  the first seed commit's text, 164 files parked, `up=0`. The baseline
  is now preserved to the bucket after each successful barrier and
  rehydrated at startup. It prevents the loss; it does not repair a
  prefix already stuck, which still needs the export prefix cleared.
- **The agent image could not use the LFS the server offers.**
  `flint-forge-git` is what agent pods run and it shipped no `git-lfs`
  client, so the batch API answered correctly and no agent could reach
  it — with multi-modal agents being the reason forge carries LFS at
  all. Added to the image.

### Fixed — flint forge, the clone storm

- **A restore came back with no bundle advertisement.** `advertise`
  writes into the repository's LOCAL git config, and both that config
  and the bundle module's own record live on the pod's `emptyDir`,
  while the bundle object and the snapshot naming it live in the
  bucket. So every restart served a repository whose bundle existed,
  was paid for, and was advertised to nobody — until `every_secs`
  elapsed and a new one was cut. For forge that window is not an edge
  case: a repository that idles to zero restores at the moment a clone
  storm wakes it, which is exactly when the lever should be pulled.
  `bundle::readvertise` now re-signs the snapshot's bundle during
  startup, before the server reports Serving.

### Fixed — flint forge, first cluster run

Three defects that only a real cluster could find. All three were in
code whose unit tests were green.

- **A `--git-only` gateway.** The file API's two credentials are built
  before the git door is wired and both refuse to start without a
  value, so a forge-only cluster — no hubs, no root key, no inbound
  token — could not run `flint-hub-gateway` at all. The chart's own
  NOTES described a deployment that could not exist. `--git-only` now
  serves the git door alone and touches nothing about `FlintShare`, so
  a forge cluster installs no CRD it has no use for.
- **A git-only door had no probes.** `/healthz` and `/readyz` live in
  `proxy::routes`, which `--git-only` does not mount, so both 404'd and
  kubelet killed a door that was serving correctly. `git::health_routes`
  now carries them, with the same split: liveness up immediately,
  readiness False until the repository cache has listed.
- **The NetworkPolicy blinded the operator that wrote it.** A policy
  selecting a pod is default-deny for every port it does not name, and
  it named only the git port — so the operator's own `/status` poll was
  denied, and every guarded repository sat in `Starting` forever with
  the pod 2/2 Ready, the syncer reporting `serving`, and nothing
  logging an error. The policy now admits the operator to the status
  port. The unit test that was there asserted `ports.len() == 1, "the
  git port only"`: it passed, because it was encoding the bug.

- **A new repository could never create its default branch.** A direct
  push to `main` was refused because it is protected; a `refs/for/main`
  merge request was refused with `no such merge target` because `main`
  did not exist yet. Between them a fresh repository was unusable from
  birth. A merge request into the DEFAULT branch now creates it — which
  is within the authority `mergeInto` already checked — while a merge
  request into any other missing ref is still refused, so this cannot
  be used to conjure arbitrary refs. Every merge test seeded `main` by
  direct push first, which is why none of them could see it.

Also: `flint-forge-chart` can now render the door itself
(`door.deploy`), with the RBAC it actually needs — `flintrepos` and
`tokenreviews`, neither of which the lite chart's gateway role grants.


### Added

- **`s3.csi.chert.us`: the two identity modes nothing had exercised**
  (`s3csi/e2e/aws-identity.sh`, A1-A3), on EC2 against a real bucket.
  `ambient` on a LEAN workspace WORKS: the syncer is handed nothing, its
  own credential chain checks out the workspace and publishes, and the
  worker carries no key, no token and no brokered credential. Like the
  passthrough leg before it, A1 GATES on the platform rather than
  judging it — a pod with nothing injected must first obtain an identity
  from the default chain, or the leg is recorded as skipped.

  The suite carries the control that separates an exchange from a
  fallback: the broker logs one line per issue, and a workspace that
  mounts while the broker issued NOTHING for it did not do a
  web-identity exchange — it fell through its default chain to another
  identity, which on a node whose instance role can reach the bucket
  looks exactly like success. Without that control this suite reported
  a pass it had not earned.

### Fixed


- **flint forge: git LFS**, for the multi-modal case. A pack is
  delta-compressed and rewritten whole by `repack -a`, so weights,
  video and audio committed as ordinary blobs make every clone, repack
  and restore pay for them again; with `spec.lfs.enabled` the bytes
  live at `<keyPrefix>/lfs/objects/<oid>` — immutable, content-named,
  the layout the packs already use — and the pointers stay small in
  git. The batch API is served by the syncer, because it needs the
  bucket credentials the door deliberately has none of, and **the
  objects never cross the server**: the response hands the client a
  presigned URL, so a 4 GB checkpoint goes straight to the object store.
  `flint-store` grows `presign_put` behind a presigning client that
  sets `RequestChecksumCalculation::WhenRequired` — the SDK's default
  adds a checksum header to PutObject, a presigned URL signs the
  headers it was built with, and a git-lfs client does not send it, so
  S3 answers 403 with nothing in it about checksums. An object already
  in the bucket is offered no upload action, which is the dedupe that
  makes LFS cheap. Nothing collects LFS objects, deliberately.

- **flint forge, phase 5: the fleet levers.** Clone bundles, the
  agent-branch pruner, and `docs/flint-forge-for-agents.md`. The syncer
  cuts a bundle on a floor, uploads it beside the packs, advertises a
  presigned URL through `uploadpack.advertiseBundleURIs`, and re-signs
  at half the URL's TTL — so a thousand agents cloning at once pull the
  bytes from the object store instead of through one pod's NIC, which
  is what binds first. `flint-store` grows `presign_get`, defaulted to
  a refusal so a backend that cannot sign says so rather than
  advertising a URL that will not resolve. The pruner takes an agent
  branch only when it is already contained in the default branch AND
  has been quiet past a TTL: age alone would delete somebody's
  unfinished work, and a merge that just landed must not take the
  branch out from under the agent still pushing to it. Its deletions go
  through the ordinary batch — one CAS, one ref transaction. Bundles
  are swept by the same four rules as packs. Both levers are off unless
  asked for.
- **`spec.wipSnapshots` is gone from `FlintRepo`**, replaced by
  `spdk-csi-driver/docker/forge/wip-snapshot.sh` and a section in the guide. Forge owns
  repository servers, not agent pods, and injects nothing into them, so
  a field asking for a sidecar was a field the operator would silently
  ignore. The script is plumbing — `write-tree`, `commit-tree`, `push`
  — because `git commit` against a throwaway index still moves HEAD.

- **flint forge, phase 4: the legible export.** A `FlintRepo` with
  `spec.export` publishes a chosen ref's tree as a lean workspace, so
  lite, lean and passthrough readers can mount what forge holds with no
  forge code in them. Forge writes no manifest: it materialises the tree
  and runs the shipped `flint-sync barrier` over it, inheriting lean's
  ordering — upload, CAS, deletes LAST — rather than re-deriving the one
  thing a crash makes load-bearing. The tree is updated by a two-tree
  `read-tree -m -u` against an index kept beside it, not by `git archive
  | tar -x`: that pipeline rewrites every file, so the next scan
  re-uploads the whole tree, and it leaves deleted paths behind, so the
  export would publish files the ref no longer has. The export runs
  after the push is acknowledged and never CASes the snapshot — it
  stashes its commit and the next batch's single CAS carries it.
  `spec.export.refs` must name exactly one ref, refused at admission,
  because a lean workspace is one tree.

- **flint forge, phase 3: the operator** (`forge_operator`,
  `flint-forge-operator`, `flint-forge-chart`, and the two server
  images). A `FlintRepo` becomes a ConfigMap carrying its branch
  policy, a headless Service, and a Deployment of one pod — the syncer
  plus nginx/fcgiwrap/`git http-backend`, 25m/32Mi each, `Recreate`,
  an `emptyDir` cache and no PVC anywhere. A slim controller rather
  than a trim of lite's, which is 4,000 lines of PVC, hibernate,
  reprovision and expand; what is shared is the code that carries a
  lesson — the wake-stamp skew rules, extracted so both front ends
  enforce one of them, and `hubstatus::suspendable`, which forge's
  `/status` was written in the shape of. One idle rung, because an
  `emptyDir` cache makes `Suspended` and `Hibernated` the same state.
  The operator arbitrates the bucket subtree (earliest CR wins, ties on
  uid so every replica agrees; an export prefix is a claim too, which
  the CRD's CEL rule cannot see), polls the server's own `/status`, and
  never treats a failed poll as idle. The syncer now releases its lease
  on SIGTERM, so a successor claims at once instead of waiting out six
  quiet polls, and re-reads its branch policy between batches, so a
  policy edit takes effect on the next push without rolling the server
  and dropping every clone in flight. `crdgen -- forge` emits the CRD.

- **flint forge, phase 2: the door and the branch policy.**
  `lite_gateway::git` serves `/git/<namespace>/<repo>.git` with a
  `Door::Git` arm on the gateway's existing resolve-wake-dial decision.
  An agent authenticates with HTTP basic whose password is its own
  projected ServiceAccount token (audience `forge.chert.us`); the door
  reviews it, caches the verdict briefly so a thousand clones are not
  four thousand `TokenReview`s, checks `spec.consumers`, and forwards
  the verified principal as `X-Remote-User` while the credential itself
  stops at the door. `Git-Protocol` is forwarded, without which every
  clone silently degrades to protocol v0 and bundle URIs cannot work at
  all. The three routes stream both ways with no length limit — the
  file API's own upload route would answer 411 to a push. The upstream
  URL is the CR's endpoint plus a `&'static str`, so the caller's path
  segments are a lookup key and never a path. New `FlintRepo` CRD
  (`forge_operator::crd`) carrying the identity, the consumers and the
  branch policy; the door is off unless `flint-hub-gateway --git` is
  set, and off means the CRD is neither listed nor watched.
  `pre-receive` applies the rendered branch policy at the edge for the
  message, and the syncer applies the same document at the writer for
  the guarantee — a repository whose hooks are misconfigured must not
  become an open one. `flint-forge-credential` is the agent-side git
  credential helper.

- **`s3.csi.chert.us`: a hardening suite on real nodes**
  (`s3csi/e2e/aws-hardening.sh`, L1-L7) for the paths the passthrough
  suite left: a lean workspace under a graceful node reboot and under a
  hard power-off, a broker outage that outlives the credential, 120
  tenants on one node through a plugin roll, a 100,000-file workspace,
  a one-GiB workspace's real ceiling, and what a preserved undrained
  tree costs. Measured on all-spot EC2 against a real bucket; all seven
  legs green.

  Three properties the suite had to establish to test the preservation
  path at all, each worth knowing: a killed syncer is relaunched and
  drains normally (so killing one costs nothing), a worker's termination
  grace is derived from its workspace's `floorSecs` (an hour's floor
  gives a 3681 s grace, and an unpublish waits that budget out before
  giving up on a drain), and a workspace filled to its own ceiling
  cannot attest a drain because the attestation is itself a file.

  At 100,000 files: the tree publishes in 100 s (~1,000 objects/s)
  behind a 2 KB pointer over 24 chunks, a cold checkout completes in
  83 s *with a node-plugin roll landing mid-checkout*, a five-file
  change writes five objects and one chunk rather than the whole
  manifest, and a successor supersedes a frozen holder in 67 s and
  rotates the 100,006-entry manifest in about one second, losing no
  entry. The mid-checkout roll is the case the kind rig could never
  reach: there a 200-file checkout finishes inside the roll's window,
  so the leg passed without ever testing what it claimed.

  At 120 tenants on one node: all Running in 71 s, one worker each,
  every sampled tenant reading, the node-plugin roll under them
  restarting no worker and unmounting nothing, a new tenant admitted
  after it, rotation continuing, and everything reclaimed in 44 s.
  About 28 MiB of node memory per tenant-plus-worker; the plugin's own
  resident set stayed at 64-82 MiB.

### Changed

- **`identity.mode: webIdentity` is now REFUSED on a
  `FlintPassthroughMount`, by name.** It is honoured on a
  `FlintLeanWorkspace` and cannot be on a passthrough mount: Mountpoint
  for Amazon S3 has no web-identity credential provider. Its
  configuration guide lists instance profiles, ECS task roles, `~/.aws`
  profiles, static keys and `--no-sign-request`, and neither
  `AWS_WEB_IDENTITY_TOKEN_FILE` nor a custom STS endpoint. Measured
  against mount-s3 1.24.0: given a JWT token file, a valid `arn:aws:`
  role ARN and an STS endpoint pointing at a listener under our control,
  it sends that listener nothing while `curl` from the same container
  reaches it — the exchange is never attempted. Previously the CR
  accepted the mode and the tenant met a mounter that died with "No
  signing credentials available", which names nothing it can act on.
  The refusal names the reason and the mode to use instead. The lean
  syncer's client is the Rust AWS SDK, which does implement the
  provider and does honour the endpoint override, so it completes the
  exchange against the broker's facade over plain http — which the
  design had assumed impossible.

- **The chart no longer promises an ordering Kubernetes is not
  configured to give.** `workers.priorityClassName` was documented as
  the ordering mechanism for node shutdown — kubelet terminating by
  priority so a worker outlives the tenant still writing into it. That
  ordering *is* kubelet's graceful node shutdown, and it is off unless
  `shutdownGracePeriod` is set, which it is not on a stock kubeadm node
  (0s on Amazon Linux 2023). A lean workspace still drains on a reboot,
  because the syncer drains on SIGTERM whoever sends it and systemd
  signals everything on the way down — measured: the unpublished write
  reached the bucket 5 s after `systemctl reboot`, in a generation
  marked `boundary_source: drain`. What is lost without the kubelet
  setting is the *ordering* and the *budget*. The values file now says
  so, gives the kubelet configuration, and names the one case nothing
  saves: a machine that simply stops, where everything since the last
  publish is gone and `floorSecs` is what bounds the exposure.
- **A cloud instance termination is a graceful shutdown, and the
  passthrough suite no longer calls it a node loss.** `terminate-
  instances` hands the guest an ACPI power button; the drain runs. The
  leg is renamed to what it measures, a planned termination, and points
  at the hardening suite's power-off leg for the hard shape.
- **The drill's bucket observer is pinned to the control plane**
  (`s3csi/e2e/rig-s3.yaml.tpl`). It had been scheduled onto the worker
  a node-loss leg destroys, so six assertions failed on an empty answer
  while the driver had behaved correctly throughout: a window that dies
  with what it watches reports "nothing", and nothing reads as "the
  object is not there".

### Known

- **A preserved undrained tree is kept forever, and nothing reclaims
  it.** When a syncer cannot attest its drain the driver moves the tree
  aside rather than deleting it, which is the right call and is
  deliberate (`state.rs`: an undrained tree is never removed). There is
  no expiry, no cap, no reclaim verb, no listing, and no event as they
  accumulate — only the `DrainNotAttested` event written with each one.
  On a node with a small root disk they add up: three of them took
  1.1 GiB on an 8 GB node during this campaign, kubelet crossed its
  DiskPressure threshold, and it evicted *unrelated* tenants. A
  preserved tree is also an unmounted ext4 image rather than a
  browsable directory, so recovering it means a read-only loop mount —
  a procedure the chart now documents. Sizing guidance and that
  procedure are in the chart's notes; bounding the retention is not
  built.

- **flint forge, phase 1: the per-repo syncer** (`forge/syncer`, the
  `flint-forge` crate; design of record
  `docs/plans/flint-forge-design.md`). A git server per repository with
  S3 behind it: agents are stock git clients, the server is real git,
  and this crate is the one process that stands between the repository
  on local disk and the bucket. Not wired into any image or chart yet.
  `receive-pack` serialises nothing between pushes, and under
  `receive.procReceiveRefs` git performs no old-oid check and no
  `denyNonFastForwards` for the handed-off commands, so the hook
  decides nothing and relays: the syncer batches the pushes that arrive
  together, judges each command against both the local ref and the
  last-synced snapshot AND the batch's own running view, runs
  `refs/for/*` merges and packs the loose objects they create, renews
  the lease once, uploads the packs, CASes the snapshot once, applies
  one `update-ref` transaction, and only then reports. A snapshot 412
  under the writer lock can only be a second server, so it fences —
  reads included. The lease heartbeats on a timer, adopts its own lost
  renew response rather than fencing on it, and a successor rotates the
  snapshot before serving. Restore re-reads once before believing a
  pack is missing and refuses to serve a repository it cannot `fsck`.
  27 tests, including four that run a real `git push` through the real
  `proc-receive` hook.

- **`s3.csi.chert.us`: the passthrough suite on real nodes**
  (`s3csi/e2e/aws-passthrough.sh`, fourteen legs). On an all-spot EC2
  cluster against three real buckets (plain, SSE-KMS by bucket default,
  cross-region): throughput, a 5000-object prefix, sixteen tenants on
  one node, a container restart, a kubelet restart mid-read, a real node
  reboot, node loss under a Deployment tenant, a thirty-minute rotation
  soak, ambient identity, SSE-KMS, cross-region, a VPC gateway endpoint,
  an S3 partition, and a broker roll mid-read. Ambient identity is gated
  on the platform rather than judged: a pod on the node with nothing
  injected must obtain an identity from the default credential chain,
  otherwise the leg is recorded as skipped with the chain's own words.
  The chart's notes now say what a lost node does to a DaemonSet roll
  on a cluster without a cloud controller, and that the driver neither
  proxies nor injects a platform's metadata credentials.

### Fixed

- **A mounter that died before serving lost its last words.** The node
  plugin sees a dead FUSE endpoint the instant its descriptor closes and
  read the worker's `mount.error` before the supervisor had written it,
  so the tenant's FailedMount event said only "mounter died before
  serving the mount" while the file held the credential chain's own
  verdict. The plugin now waits up to three seconds for the file and
  the event carries it. Found on EC2 with an ambient mount whose
  platform could not complete the chain.

### Changed — flint forge, compaction tiers (X18) and no batch window (X20)

- **The full repack every 24 packs is replaced by geometric folds of
  plain packs beside the serving loop** (`forge/syncer/src/fold.rs`;
  design `docs/plans/forge-compaction-tiers-design.md`, three candidates
  refuted twice each). git's `split_pack_geometry` over pack BYTES picks
  the tiers to roll up; `pack-objects --stdin-packs` rolls them into a
  side directory on a task of their own, the pack is uploaded before it
  is named, and only the commit — renames with the index last, ONE CAS
  from the snapshot's list minus the inputs plus the roll-up, never the
  directory — is on the loop. The base is rebuilt by reachability with
  the one bitmap when the tiers reach half of it, at most hourly, after
  `reflog expire`; the restore's proof is `--no-reflogs`, because a
  warm restart keeps a reflog that names what a rebuild dropped and the
  plain proof refuses a restorable repository (reproduced on git
  2.50.1, with the control). Superseded packs stay on disk 15 min for
  readers and are subtracted from every listing; a ledger sweep deletes
  them from the bucket past the grace; the full LIST sweep runs hourly
  and never with a fold in flight; the fold ticks its own progress
  counter so it cannot keep a wedged batch's holder renewing. Nothing
  new enters the bucket: no multi-pack index, the snapshot unchanged,
  the sweep's predicate unchanged. `FLINT_FORGE_FOLD_FACTOR=0` keeps
  the shipped rule as the control arm until the wire re-match has run.
- **A lone push pays no batch window.** `FLINT_FORGE_BATCH_WINDOW_MS`
  defaults to 0: a batch is what queued on the channel while the
  previous batch ran, drained without waiting; the 400 ms window was
  0.48 s of a 1 KiB push's 0.58 s on the wire.

### Measured — the re-match with tiers and no window (runca, 2026-09-06)

- **Forge against walgit again, forge at `drill-02f251b8`.** P9's 48
  pushes: 1,021 → 36 s, the worst push 816 → 0.83 s; P2: 1.1 → 14.1
  pushes/s with a 1.86 s median against walgit's 10.3/s and 3.26 s;
  P1 at 64 MiB and 1 GiB won beyond spread; P7 within 1.24× solo at
  the mid-ladder state and faster than walgit after the base rebuild;
  X13 on the wire (readiness withdrawn 78 s into an S3 cut, no
  restart, clean recovery). Bytes over the run: 47.8 GB for ≈ 6.8 GB
  pushed against walgit's 16.5 GB — the log2 tax on ten 1 GiB pushes
  (git's split extension reaching them from below) and one 12 GiB
  base rebuild the restart brought forward; a third cause first read
  as the pack cap under P2's rate was withdrawn on a second reading of
  the bucket (design §13.1). Three rules in `fold.rs`, below. Under the rule
  pre-registered for the re-match "walgit behind the door" is not
  written as the decision; the bytes, three to one, are the next
  number. Locally, the repack rig at 256 MiB / 100 pushes: tiers 7.8×
  against 8.5× on the blob shape and 32× against 83× on the source
  shape.

### Measured — flint forge against walgit, push for push

- **The control arm pre-registered in the simplification note's §9
  ran on EC2 the same day** (`forge/e2e/walgit/`: walgit `e5295e6`
  built on the cluster, one agent with stock git against both arms on
  one bucket, results in `results/`). Forge won the 1 GiB push (27.4 s
  against 30.8 s, ranges disjoint), held the concurrent-writer leg and
  drew the eight-clone leg at the client's NIC. It lost the write path
  at rate by an order of magnitude — 1.1 against 11.2 pushes per second
  from 32 pushers, 48 pushes of 8 MiB in 1,021 s against 34 s — from
  one cause, X18: the full repack every 24 packs uploaded 33× the bytes
  pushed, held one push for 816 s and left five copies of the
  repository in the bucket (40 GB for 8 GB of content). It lost the
  first `ls-remote` after a cold start (30 s against 0 s: X14) and paid
  0.48 s of batch window on a lone push (X20). walgit refused its first
  cold clone with a 503 stock git does not retry, answered no read
  while its bucket was cut off (forge served from its clone), and
  recovered a force-pushed-over tip from its log where forge has
  nothing (X15). Neither side met the rule's letter; the decision on
  "walgit behind the door" is deferred to a re-match after X18 and X20
  are built, on terms written in §9.1. Rig defects found and fixed on
  the way are in the README's results.

### Fixed — flint forge, the holder's own term (X13)

- **A syncer that cannot renew its lease stops serving reads after the
  challenger's takeover window.** `Hold` records when a renewal last
  landed; after `heartbeat × QUIET_POLLS` without one the renewer marks
  `renewalOverdue`, `/healthz` answers 503 (readiness, headless DNS and
  the door follow), the lease is kept and the process stays up; the
  next renewal that lands restores readiness with the same epoch.
  `/status` carries `epoch.renewalOverdue` and `epoch.termSecs`.
  `f11-s3-outage.sh` runs its stand-down leg before any push and
  judges it by readiness with the restart count unchanged.

### Corrected — flint forge documentation

- **The design claimed a self-fence the code never had.** Falsifier 11
  and the failure-model row in `docs/plans/flint-forge-design.md` said
  a server that cannot renew its lease exits at the lease TTL; a
  renewal that errors without a 412 has always been "keep serving
  reads, keep trying", and falsifier 11's stand-down leg passed only
  because the push leg before it crashed the process. Recorded as X13
  in the simplification note with X14–X22, the gaps a reading of
  Cursor's Continuity and walgit against the code exposed; the
  architecture document's lease plate and prior-art page corrected
  (walgit implements receive-pack itself and is verified by a seeded
  fault simulation, not production).

## [1.45.0] - 2026-09-04

The passthrough and lean sidecar-injection webhooks are gone. Both
front ends are delivered by one CSI node DaemonSet, `s3.csi.chert.us`. Every
machine identifier moved off `flint.io` to `chert.us`.

### Changed

- **Machine identifiers moved from `flint.io` to `chert.us` (BREAKING).**
  The API group is `chert.us/v1alpha1`, the S3 CSI driver is
  `s3.csi.chert.us`, and every label, annotation and StorageClass parameter
  key moves with them — `nfs.chert.us/server-ip`, `pnfs.chert.us/layout`,
  `chert.us/share`, `chert.us/mount`, and the rest. The product is still
  Flint: crate and binary names (`flint-s3-csi-node`, `flint-s3-broker`,
  `flint-sync`), Docker Hub repositories, chart names (`flint-s3-csi`,
  `flint-lean`, `flint-passthrough`) and the CRD kinds
  (`FlintPassthroughMount`, `FlintLeanWorkspace`, `FlintShare`) are
  unchanged. Identifiers carry the bare domain rather than
  `flint.chert.us` deliberately: a future brand change should touch
  charts and docs, never an API group. `home:` on every chart is now
  <https://flint.chert.us>, with the repository moved to `sources:`.

  This project's SemVer surface names the StorageClass `parameters`
  schema and the `volume_context` key namespace, so this is breaking by
  the definition at the top of this file — and no migration is attempted.
  `flintshares.chert.us` is a different CustomResourceDefinition from
  `flintshares.flint.io`, so an existing cluster would gain an empty new
  CRD while its old CRs sat untouched under the old one; a PV annotated
  `nfs.flint.io/server-ip` is simply invisible to a driver reading
  `nfs.chert.us/server-ip`. On a cluster already running Flint: drain the
  volumes, uninstall the old charts including their CRDs, then install
  the new ones. The node driver's plugin directory moves as well
  (`/var/lib/kubelet/plugins/s3.flint.io` becomes `.../s3.csi.chert.us`), so
  no mount may be live across that step.

  Drill captures under `tests/chaos/artifacts/` keep the old identifiers
  on purpose; they are dated evidence, not current configuration. See
  `tests/chaos/README.md`.
- **Lean manifests are chunked, on by default, and the pointer's wire
  format changed shape (forward-only).** `.flint/lean/current` is now a
  tagged union: either `entries_key` + `entries_seq` (one whole-manifest
  generation) or `chunks` (a list of content-addressed chunk refs); a
  document carrying both or neither is refused. A publish costs
  O(changed) — a chunk whose address is already in the pointer is not
  sent — and a small project is one chunk, so it pays what the single
  generation already cost. A workspace migrates on its next barrier;
  legacy layouts stay readable forever. **A pre-1.45.0 `flint-sync` or
  gateway cannot read a pointer a 1.45.0 writer publishes** — the
  migration is fail-closed by design, a one-way format decision per
  workspace, not a tuning change; roll the readers before the writers.
  Superseded chunks are reaped after every successful install, and the
  reaper judges a candidate's age by a HEAD immediately before the
  delete, never from the listing it started with (an adopted chunk is
  refreshed, and a pre-fence listing cannot see the refresh). Known and
  deliberate, unchanged by this release: the arbitration half of design
  §6.3, no history window for chunks (needs pointer snapshots, §9), and
  the gateway's HITL CAS not carrying `prev_chunks`. Design of record:
  `docs/plans/flint-lean-chunked-manifest-design.md`.
- **Drill leg S12** closes the lean gap the CSI cutover opened: the
  in-band publish verb, driven from the tenant pod. A tenant writes a
  nonce to `.flint/publish` in its own mount and the leg holds the ack
  to that nonce within 90 s, `status: ok`, a manifest that advanced and
  cites the new file, and the bucket carrying the bytes — over a
  workspace whose 1-hour floor means the cadence cannot have done it.
  It also asserts §3.2's replacement for the in-pod exec surface that
  CSI removed: `flint-sync ctl` is unreachable for a tenant now, so the
  leg proves the control socket is a socket in the tenant's own view of
  the tree, on the SAME inode the worker bound, and that
  `flint-sync ctl status` and `flint-sync status` answer in the worker.
- **The lean manifest is an immutable generation plus a small mutable
  pointer.** `<prefix>/.flint/lean/manifest` was ONE object holding every
  entry, read whole and rewritten whole under `If-Match` — ~264 MiB at 1M
  entries, where an idle barrier tick once cost 27 s and 1.3 GiB. The
  cost of everything scaled with the size of the project rather than with
  what changed. Entries now live in write-once
  `.flint/lean/manifests/<seq>-<flush-uuid>` objects, and
  `.flint/lean/current` — a few hundred bytes naming the live one — is
  the only mutable metadata object and the only thing a publish CASes.

  The immediate win is the takeover. `rotate_for_takeover` existed to
  invalidate a straggler's outstanding handle, and did it by rewriting
  the whole document: a multi-MB GET and PUT per claim, which also moved
  the ETag every other syncer's no-change early exit compares against, so
  one claim cost every follower a full fetch and parse of a document in
  which nothing had changed. It is now one small CAS — asserted at **at
  most three requests total**, with the entries object's ETag unchanged
  across it. `seq` moves so a stale handle is still stale; `entries_seq`
  does not, which is what will let a cross-cluster follower skip the
  fetch entirely.

  Worth knowing about the mechanism, because it is not what it looks
  like: the manifest CAS is `If-Match` on the object's **ETag**, and
  nothing on the write path ever compared epochs — `cas_write_stamped`
  only *stamps* one. So the `seq` bump was never the fence. It existed
  because a PUT of identical bytes reproduces the same MD5 ETag, the same
  reason the epoch cell carries a salt. Moving `seq` elsewhere and
  leaving the manifest alone would have silently removed the protection
  rather than made it cheap.

  Migration is fail-closed, and deliberately does not delete the legacy
  key: `manifest::load` maps a missing object to `Ok(None)`, `None` means
  *first write*, and a barrier answers that with `If-None-Match: *` — so
  an old `flint-sync` pointed at a migrated workspace whose legacy key
  had simply been removed would conclude the project is empty and re-seed
  over it. The key is instead overwritten with a document that cannot
  parse as a manifest, so an old binary refuses. A pointer naming a
  missing generation is likewise an error, never an empty workspace.

  Superseded generations are reaped, and the reaper is not symmetric:
  below the live pointer everything is superseded and a window of five is
  kept so a reader mid-resolve is never yanked; above it, an object may
  be a publish still in flight, so age decides (one hour) and an object
  the store cannot date is left alone — a leak beats deleting a live
  publish. That also collects the orphan a crash between the entries PUT
  and the pointer CAS leaves behind.

  Design of record: `docs/plans/flint-lean-manifest-pointer-design.md`.
  Chunked entries — a publish costing O(changed) rather than O(entries) —
  build on this and land separately, so each can be attributed.
- **A lean workspace's `sizeLimitGib` is now enforced by a filesystem —
  before this it was enforced by nothing.** Under the webhook delivery
  the workspace tree was an `emptyDir`, so kubelet's own accounting
  evicted a pod that overran its `sizeLimitGib`. Under the CSI delivery
  the tree is a plugin-owned DIRECTORY on the node's root filesystem,
  and the field described nothing at all: `VolumeState::tree_image` —
  *"the loop image backing the tree, if quota mode is on"* — was `None`
  at every site that constructed it. A runaway workspace's only limit
  was the node's disk, which it shares with the kubelet, the container
  runtime and every other pod on the machine.

  The ceiling is now a sparse ext4 image, one per volume, loop-mounted
  at the tree (`s3csi/quota.rs`), so overrunning it is `ENOSPC` inside
  the tenant's own `write(2)` and the bound holds by construction. The
  image is formatted only when the plugin created it — reformatting one
  that survived a plugin restart would erase a live workspace — and the
  tree's ownership is applied after the mount, since a `chown` before it
  lands on the directory the mount then hides. It is torn down at
  unpublish and during publish cleanup, or the mount holds the state
  directory busy and the volume can never be retried.

  Sparse, so an image costs what is written rather than what is
  declared: the ceilings on a node may sum to more than the node's disk,
  exactly as `emptyDir` sizeLimit did. It bounds one tenant's blast
  radius; it is not a reservation. A workspace whose ceiling cannot be
  built is **refused**, not published unbounded — `workers.quota=false`
  on the chart, or `sizeLimitGib: 0` on the CR, are the ways to ask for
  an unbounded tree on purpose. `e2fsprogs` is now named explicitly in
  the node image, where `mkfs.ext4` had been arriving as an implicit
  dependency of the base.
- **Drill legs S14 and S18.** S14 is lean holder identity in two arms
  that control each other: a syncer killed over the same tree
  self-recognises (same holder id, `seq` unchanged, epoch still bumped),
  while a pod replacement after the holder is SIGSTOPped — frozen, so it
  stops renewing and never releases — claims under a new holder id,
  rotates the manifest, keeps every entry, and takes at least the
  quiet-poll floor to do it. Waking the straggler then requires it to
  fence itself on the 412 and exit `Succeeded`/0 without reclaiming the
  cell. The epoch bumps on both arms, so an assertion on the epoch alone
  would pass either way; and a worker cannot be force-deleted to fake an
  unclean death, because the admission policy admits DELETE only from
  the node ServiceAccount, that node's kubelet and the kube-system GC.
  S18 is the quota above, with a `sizeLimitGib: 0` sibling as the
  control — ENOSPC alone proves nothing, since a node with a full root
  disk answers a write the same way.
- **Worker termination is ordered by a PriorityClass and a `preStop`
  hook — there is no PodDisruptionBudget.** A budget over the workers
  (`minAvailable`, the "never voluntarily evict" idiom for bare pods)
  was built and then removed: it guarded only the eviction API, and a
  worker is separated from its tenant on three paths, of which eviction
  is the one a pure-spot fleet is *least* likely to take. Node reboot
  and spot reclamation go through kubelet's graceful shutdown, where a
  budget is inert; a panic goes through nothing at all. It also
  contradicted the workers' own
  `cluster-autoscaler.kubernetes.io/safe-to-evict: "true"` — a budget
  refusing every eviction and an annotation inviting one resolve, in the
  autoscaler, as "never scale this node down" — and it blocked drains
  for as long as any tenant declined to terminate, which ends with
  `--disable-eviction` and no protection at all.

  What replaces it is one mechanism per path that has one. A chart-owned
  PriorityClass `flint-s3-worker` (`value: 100000`, `preemptionPolicy:
  Never`) ranks workers above tenants, and kubelet's graceful-shutdown
  manager terminates by priority, lowest first — so on a reboot or a
  spot reclaim the tenant stops writing before its worker goes. On the
  eviction path, every worker now carries a `preStop` hook running
  `flint-s3-worker await-release`, which blocks until
  `NodeUnpublishVolume` writes a `released` marker into the worker's
  `comm` directory: an evicted worker keeps serving its tenant's mount
  until the volume is genuinely released. The eviction is *accepted* —
  nothing is refused and the drain converges — it simply does not take
  the mount with it. The wait is bounded by `workers.prestopSecs`
  (default 60), **added to** `terminationGracePeriodSeconds` rather than
  carved out of it so a lean syncer's final publish keeps its full drain
  budget, and the hook exits 0 when the budget expires so it can never
  wedge a node.

  `safe-to-evict: "true"` and the Node `ownerReference` with
  `controller: true` both stay, and the annotation is now load-bearing:
  a Node ownerReference is not a controller kind the autoscaler
  recognises, so a bare worker without it blocks scale-down outright.
  Drill leg S16 asserts the ordering behaviourally — the worker
  outranks its tenant, an eviction is accepted and sets a
  `deletionTimestamp`, the tenant reads the same checksum ten seconds
  into the worker's own termination, and a real `kubectl drain`
  completes with no worker and no orphaned mount — and asserts that no
  budget exists in the workers namespace, so one cannot creep back and
  make the leg pass for the wrong reason. The broker keeps its budget:
  a Deployment, `minAvailable: 1`, rendered only above one replica.
- **The lean operator's `StagedWorkRecovered` message named a place that
  no longer has the binary.** It said to run `flint-sync recover-staged`
  "in a pod on this workspace"; under CSI that binary exists only in the
  worker pod in `flint-workers`, which a tenant cannot exec into. The
  condition now gives the reachable recipe, and a unit test fails if it
  stops naming one.
- **Two lean protocol suites were wrongly marked retired.**
  `lean/e2e/run-verbs.sh` (B1-B25) and `run-chaos.sh` (C1-C12) never used
  the lean webhook — they create no CR, read no label, need no operator,
  and drive `flint-sync` directly against MinIO on hand-authored pods.
  The banner claiming otherwise is the worse failure mode: a suite nobody
  runs because it says not to. Corrected in place, with why a worker pod
  could not host those legs anyway.
- **The block/pNFS driver is `disk.csi.chert.us` (BREAKING).** Formerly
  `flint.csi.storage.io`, a domain that was never ours. Its keys move to
  `disk.chert.us/*` — `disk.chert.us/lvol-uuid`,
  `disk.chert.us/replica-sync-state`, `disk.chert.us/role`,
  `disk.chert.us/rejoin-bounce`, the `disk.chert.us/bounce` taint, and
  the node topology key `topology.disk.chert.us/node`. The S3 driver
  moves with it, from `s3.chert.us` to `s3.csi.chert.us`, so both drivers
  read the way the ecosystem writes driver names (`ebs.csi.aws.com`,
  `disk.csi.azure.com`) and are visibly distinct from the key prefixes
  that share their domain. Key prefixes never carry the `.csi.` infix;
  driver names always do.

  Note that `disk.chert.us/role` (`block` | `nfs-shared`, the
  volume_context role hint) and `chert.us/role` (`lite`, the hub
  operator's label) are different keys with different meanings. They were
  distinct before this rename and are kept distinct by it — folding the
  driver's keys into the bare `chert.us/*` family would have merged them.

  BREAKING, and unlike the group rename there is no version of this that
  an existing volume survives: `spec.csi.driver` is immutable on a PV, so
  volumes bound to `flint.csi.storage.io` cannot be adopted by the
  renamed driver — they must be drained and reprovisioned. The kubelet
  plugin directory moves with the name
  (`/var/lib/kubelet/plugins/disk.csi.chert.us`), and so does the
  per-driver staging path under `plugins/kubernetes.io/csi/`, so no mount
  may be live across the upgrade.

- **`s3.csi.chert.us` (new chart `flint-s3-csi`) replaces both mutating
  webhooks.** A pod gets an S3 prefix or a lean workspace as ONE
  `csi:` ephemeral volume naming a `FlintPassthroughMount` or
  `FlintLeanWorkspace` in its own namespace — no label, no injected
  container, no Secret in the pod's namespace, no privilege in the pod,
  and the tenant namespace can enforce PodSecurity `restricted`. The
  privileged part is one DaemonSet that performs the `mount(2)` and
  hands the FUSE fd to an unprivileged, flint-owned worker pod (the
  AWS Mountpoint CSI v2 shape); the lean syncer runs unchanged in the
  same kind of worker. `spec.consumers.serviceAccounts` on both CRDs
  names who may mount (ABSENT = nobody); the pod's ServiceAccount is
  kubelet-asserted, never chosen by the pod. Design of record:
  `docs/plans/csi-node-mount-design.md`. Drills: `s3csi/e2e`
  (single cluster, 18 legs) and `s3csi/e2e/multi` (two clusters, one
  S3 endpoint outside both).
- **`flint-s3-broker`**: an STS-shaped identity exchange
  (`AssumeRoleWithWebIdentity`) that turns the kubelet-minted, pod-bound
  ServiceAccount token into short-lived keys — backend `static`, `sts`,
  or `rest` (the application's own JWT-enforcing REST API decides). The
  worker reads its keys from a loopback credential door; the pod never
  sees them.
- **flint-passthrough chart is now the CRD alone** (0.2.0): no
  Deployment, no RBAC, no webhook. **flint-lean chart** keeps the thin
  controller (claim, posture, sweep) and drops the webhook, its cert
  Secret and its Service. `flint-passthrough-operator` no longer exists;
  `flint-lean-operator` injects nothing.
- CRDs: `FlintPassthroughMount` gains `consumers`, `identity`;
  `FlintLeanWorkspace` gains `consumers`, `identity`, `uid`, `gid`
  (`uid` is REQUIRED under the CSI delivery: the syncer runs as the
  app's uid).
- Release scope `passthrough` is now `s3csi` (accepted as an alias):
  the `flint-s3-csi` chart and its three images, the CRD chart, the
  mounter base.

### Fixed

- **flint-lean: five holes around the manifest CAS, from the 2026-09-03
  integrity audit** (`docs/plans/flint-lean-integrity-audit-2026-09-03.md`).
  The cadence barrier's between-chunk renewal never fenced a deposed
  writer (it returned Ok on exactly the deposed condition), so a
  straggler taken over mid-barrier completed every remaining data PUT
  over the cited generation; the barrier now fences on the cell that
  renewal already read, at no extra request — the gated lanes were
  already fenced. A renew whose own previous response was lost read
  the resulting 412 as a deposal and self-fenced (exit 0; permanent
  under CSI): one read now tells a cell that still names this holder
  from a takeover. The SIGTERM drain attests a completed drain in the
  tree (`.flint-sync/drained.json`), retries for the budget the
  delivery stamps (`FLINT_SYNC_DRAIN_BUDGET_SECS`) and, on failure,
  leaves the lease UNRELEASED instead of attesting a clean handoff.
  State and control files are fsynced (file and directory), and the
  tree is `syncfs`ed before the marker or a baseline that vouches for
  materialised files, so a power loss cannot leave a baseline
  describing zero-length files that the next scan publishes. With
  `FLINT_SYNC_PROJECT_ID` stamped (the operator's env list and the CSI
  delivery both stamp it), the syncer reads the claim cell before its
  first claim step and refuses a prefix claimed by another project —
  refuse-foreign is enforced on the data plane, not only by the
  operator's verdict. The refusal is `LeanError::Refused` and exits
  **78** (`EXIT_REFUSED`, sysexits `EX_CONFIG`): the one code the CSI
  delivery treats as final. The first S22 run showed why that contract
  has to exist — a refusal exiting 1 was restarted by `OnFailure`,
  relaunched by the supervisor from its persisted launch record, and
  reported to the tenant as "checkout in progress" for as long as the
  pod lived.
- **`s3.csi.chert.us`: a dead mounter's source mount outlived its
  volume.** `unmount_all` tested `path.exists()` before the mount table,
  and a dead FUSE mount answers `stat` with `ENOTCONN` — so the one mount
  that most needed unmounting was skipped, the state file was removed,
  the directory removal failed on the busy mount, and every kubelet retry
  found no state and did nothing: the source stayed mounted for the life
  of the node. Found by leg S9 + SU on a real node (EC2, 2026-09-04),
  where the worker kill is a SIGKILL of the container's processes and the
  mount really dies; on kind the same leg never produced a dead mount.
  The loop now judges by the mount table alone, and a volume directory
  with no state file (a half-removed volume) finishes its own teardown on
  the retry instead of being skipped as "nothing of ours".
- **Drills: the same legs on real nodes.** `run-s3csi.sh` and
  `multi/run-multi.sh` gained the substrate knobs `STORE=minio|s3`
  (a real bucket: `BUCKET`, `S3_REGION`, `S3_KEY_FILE`),
  `NODE_EXEC=docker|nodesh` (`scripts/nodesh.sh` in place of `docker exec`
  into the kind node) and `NODE` (default: the first worker, not the
  tainted control plane); fixtures are rewritten at apply time, the
  bucket literal is `$BUCKET`, `rig-s3.yaml.tpl` is the real-bucket rig
  (its seed wipes every version first — a versioned bucket keeps the
  last run's objects and the legs count), `build-images.sh PUSH=1
  ARCH=amd64` pushes the images a real cluster pulls, and
  `s3csi/e2e/aws-drill.sh` drives the campaign on two all-spot EC2
  clusters from trove. Two legs learned what a real node is: the worker
  kill is now a SIGKILL of the pod's cgroup when there is no `crictl`
  (Amazon Linux 2023 ships `ctr` only), and the plugin pod is selected
  by `spec.nodeName`, not list order — on a two-node cluster
  `items[0]` was the control plane's, so S17 rolled one pod and read
  another. `scripts/nodesh.sh` no longer lets kubectl's `pod "…" deleted`
  line into captured output. The multi-cluster drill ran end to end for
  the first time on EC2: its seed gate had demanded 11 objects of a
  12-object seed since the file was written and exited before any leg
  — fail-closed, so no kind multi-cluster number was ever produced,
  right or wrong (MinIO lists twelve as well, measured) — and its
  manifest resolver now reads the chunked layout. The kind multi path
  is unproven end to end until it is run there. EC2 evidence (us-west-1, m6i.large spot,
  real S3): three single-cluster runs on s3a — 177 ok / 6 bad (every failure a kind assumption in the drill), 181 / 2 (S17's own vacuity guard, and the leaked dead mount above, found by SU), then 182 / 1 with the fix, the 1 being S17's guard exactly as on kind; and the multi-cluster drill 22 / 0 across s3a and s3b (M1–M3) once its seed count and manifest resolver matched a real bucket and the chunked layout.
- **`s3.csi.chert.us`: four more from the same audit.** A lean worker
  that exited on its own (`Succeeded`: fenced) under a still-mounted
  tenant is relaunched on the next republish, not only a `Failed` one.
  A syncer whose container exited **78** (a refusal a restart cannot
  change) is recognised as final from its termination record even
  though `OnFailure` keeps the pod `Running` — the publish fails
  `FailedPrecondition` with the syncer's own last line (both project
  names), a `SyncerRefused` event carries it too, and the worker is torn
  down rather than relaunched in place; the tenant's mount succeeds on
  kubelet's next retry once the claim is its own, with no restart. A `Running` worker whose supervisor lost its launch
  record (a node reboot empties the memory-backed comm dir) gets the
  launch sent again in the same pod (`SyncerRelaunched`). And
  `NodeUnpublishVolume` removes a lean tree only when the syncer's own
  drain attestation post-dates the SIGTERM; a drain that failed every
  attempt or was fenced leaves the pod just as gone, and its tree is now
  preserved under `<plugin>/undrained/` (`DrainNotAttested`) instead of
  removed. Drill legs S20–S22 cover the four; S14 tolerates the
  relaunch landing before it looks.
- **`s3.csi.chert.us`: a plugin restart no longer restarts a lean
  checkout in progress**, a published lean workspace can no longer be
  started over by a republish that finds its target unmounted (it is
  rebound, or refused by name), a lean syncer lost at the pod level is
  relaunched over the same tree from the next republish
  (`SyncerRecreated`), the final drain exchanges for a key that covers
  its whole budget before the SIGTERM, and an undrained tree is
  preserved under `<plugin>/undrained/` and named in an
  `UndrainedTreePreserved` event instead of being removed. Republish
  liveness comes from one watch per node instead of a GET per volume,
  its probe no longer LISTs the bucket, and a broker outage at
  exchange time is `Unavailable` (retried) rather than
  `PermissionDenied`.

- **A published lean workspace could have its tree deleted under the
  running pod.** `is_mountpoint` compared device numbers, which cannot
  see a bind mount whose source and target share a filesystem — which
  is every lean bind (both live under `/var/lib/kubelet`). A republish
  therefore missed the "already published" branch, took the "unfinished
  publish, start over" path, and removed the volume directory while an
  agent was writing into it; the next publish captured only the files
  written after the wipe. The test now reads `/proc/self/mountinfo`,
  and the cleanup path refuses a published lean volume outright. Found
  by the kind drill, in code that had never been released.
- The credential document the worker serves on its loopback door now
  always carries `Token` (empty when there is none): the CRT tolerates
  its absence, the AWS Rust SDK the lean syncer uses does not, and both
  read the same file. The door is also bound before the child process
  is spawned, and every credential arm carries a region.
- The broker's registration table is in memory, so the node plugin
  re-registers before every credential refresh; a broker restart no
  longer leaves mounted pods unable to refresh until their keys expire.
- The workers admission policy admits the kubelet's own delete of a
  pod bound to its node — without it every exited worker sat
  `Terminating` forever, retried every ten seconds.

### Removed

- The webhook e2e rig `passthrough/e2e`. The lean rigs under `lean/e2e`
  still describe the label-injected shape and no longer run as written;
  the protocol suites there are to be re-targeted at the worker pod
  (design §10.2 S12).

## [1.44.0] - 2026-09-02

Two silent data defects that shipped in 1.43.0, and a session handshake
that refused its own advice.

Nothing here announces itself on the wire. A striped read could return
**zeros with `NFS4_OK`** — no error, no log line, no client-visible
anomaly — and the MDS could serve a tiered file's **stub** as if it were
the file. Both are 1.43.0 regressions and both are invisible from the
client, so there is no mitigation to apply: the upgrade is the fix.

### Fixed

- **A bounded LAYOUTGET advertised the wrong stripe width — zeros with
  `NFS4_OK`.** The width came from `segments.len()`, which is a
  per-unit count, so a bounded READ grant advertised width **1**. The
  client then read stripe index 0 while the bytes actually lived on
  `file_id % 3`, and the DS answered the read of an unwritten region
  successfully. The width now comes from the pinned placement.
  Root-caused and field-verified on a live fleet: 98 read errors before,
  **0 after**, with the serving gate at 548/548.

- **F68: the MDS served a striped file's tier stub.** A separate hole in
  the same area, and equally quiet — the client receives stub bytes and
  a success status.

- **EXCHANGE_ID named a `csa_sequence` that CREATE_SESSION was
  guaranteed to reject.** A case-1 (`ExistingConfirmed`) EXCHANGE_ID
  replied with the legacy `sequence_id` field — always 0 for a confirmed
  record — while CREATE_SESSION validates against `initial_cs_sequence`.
  The server told the client to send a value it would then refuse with
  `NFS4ERR_SEQ_MISORDERED`. It bites any client that needs a **new**
  session against a **surviving confirmed** record: a fresh connection
  after a server restart, or a client whose session was lost but whose
  record was not. A Linux client that renews its persisted session never
  reaches the path, which is why no suite caught it.

- **Tier eviction starved by delegated reads, and a leaked descriptor
  per delegated file.** Both are reachable only with delegations
  enabled, which is off by default in this release. The eviction probe
  asked the fd cache "is there a writable descriptor for this inode"
  rather than asking the open state "does a client hold a write open";
  since the READ path opens read+write deliberately and a delegation
  holder reads under the delegation stateid — a key CLOSE never reaps —
  one read pinned a file as non-evictable permanently. The probe now
  consults `file_has_write_open`, and delegation teardown releases the
  cached descriptor on every removal path.

### Added

- **NFSv4.1 READ delegations — implemented, and shipping DARK behind
  `FLINT_NFS_DELEGATIONS`.** OPEN_DELEGATE_READ with the full
  recall-or-die machinery: CB_RECALL, DELEGRETURN, DELEGPURGE,
  TEST_STATEID/FREE_STATEID, `SEQ4_STATUS_RECALLABLE_STATE_REVOKED`,
  an anti-flap cooldown and a circuit breaker. Measured on the wire
  against a kernel client: inside the attribute-cache window warm
  re-access metadata traffic goes **80 → 0**, and across a full tier
  evict/hydrate cycle a holder re-reads **nothing** (40 → 0 READs).
  pynfs and nfstest both clean for the read-delegation set; every
  remaining failure in those suites is a WRITE delegation, which is an
  explicit non-goal. **The feature is not finished** — several restart
  and DS legs are open — and the default stays off.

- **Concurrency model checking** of the delegation table with AWS
  `shuttle`, behind the non-default `shuttle-test` feature. Nothing
  ships with it enabled.

### Gates at the tag

Rust suite **2391/0 on macOS, 2363/0 on Linux** (the Linux suite is the
one that counts — a third of this code is `cfg(target_os = "linux")`).
pynfs full NFSv4.1 conformance on both binaries. Tier leg passes on its
data claim with a demonstrably loud control arm.

**One measured number that does not match the design, recorded rather
than smoothed over:** across a tier cycle past `acregmax`, a delegation
holder's *metadata* RPCs do not go to zero — they are unchanged in total
(42 vs 42) and merely reshaped from OPEN/CLOSE into GETATTR/ACCESS. The
data path delivers what was claimed; the metadata path does not. This is
open, and it is one reason delegations stay dark.

## [1.43.0] - 2026-08-31

The write path, the small-file path, and a deadlock that shipped dark.

v1.42.0 measured `splice(2)` and shipped it dark; this release turns it
on by default — after fixing the deadlock the dark path was hiding.
**The kernel counts pipe capacity in slots, not bytes**, so a full-size
READ at an unaligned offset could park the server on a pipe that looked
half-empty. Any v1.42.0 image serving a client whose block size exceeds
`rsize` (a 4 MiB O_DIRECT read is enough) can wedge permanently;
upgrading is the fix, and `FLINT_NFS_SPLICE=1` should not be set on
1.42.0 images.

### Fixed

- **splice pipe-slot deadlock**: the splice path counted pipe capacity
  in bytes where the kernel counts buffer slots; a READ spanning more
  slots than remained free wedged the connection permanently. Reachable
  on v1.42.0 with `FLINT_NFS_SPLICE=1` and any reader whose block size
  exceeds `rsize`. No test suite covered the shape (it needs a
  full-size read at an unaligned offset); the perf gate's rig now does.
- **EXCHANGE_ID purge storm against the pNFS data server**: the DS
  answered DESTROY_CLIENTID and DESTROY_SESSION with no-op acks, so a
  destroyed client's confirmed record survived, every fresh incarnation
  of that client drew `EXCHGID4_FLAG_CONFIRMED_R`, and Linux answers
  that with PURGE_STATE — an EXCHANGE_ID bearing the all-ones boot
  verifier, forcing a case-5 discard on every re-association and
  leaking client records, leases, and sessions without bound. Both
  verbs are real now (CLIENTID_BUSY / STALE_CLIENTID / BADSESSION arms
  per RFC 8881 §18.37 and §18.50); a full drill runs at zero case-5
  discards.
- **A layout write moves the change attribute**: LAYOUTCOMMIT now bumps
  the change counter and sets mtime, so a client that wrote through the
  data server no longer reads its own stale cache back; and an MDS
  restart re-seeds device control endpoints instead of orphaning them.
- **A reused S3 prefix refuses to serve the previous project** (B12):
  the tier stamps `<prefix>.flint/owner` with the share's identity and
  refuses foreign starts before the epoch claim; `adoptData` is the
  explicit takeover path.
- **NodePublish self-heals the stale-staged CSI wedge** (F29): publish
  re-drives NodeStage from its own inputs, so an operator rollout that
  raced staging no longer wedges the volume until a suspend/resume
  cycle.

### Performance

- **NFS WRITE at parity with knfsd** (was 0.46x): the request tail was
  copied one byte at a time (15% of total system CPU), UNSTABLE writes
  hopped threads they did not need, and large inbound records now land
  in pooled buffers (page faults per burst: 6540 → 1).
- **READ: `splice(2)` on by default** — the payload moves file → pipe →
  socket without entering userspace, at 2.8x less server CPU per byte;
  with it, mimalloc as the default allocator, `block_in_place` for READ
  bodies, and the per-operation deep clone of the session (slot table
  plus every cached reply, cloned to read three u32s) is gone. The perf
  gate's read ratio vs knfsd stands at 1.28 this release (baseline
  floor 0.39).
- **Fore-channel headroom**: advertising exactly 1 MiB as the maximum
  request halved the effective RPC size the Linux client would use;
  +2 KiB of headroom lets a 1 MiB READ actually be 1 MiB (READ op
  count halved at bs=1M).
- **Small-file metadata at knfsd wire parity**: repeated stats are
  answered from a counter-validated attribute cache, containment checks
  use one `openat2` instead of a realpath walk, READDIR hands out the
  filehandles LOOKUP was minting (`ls -l` over 1000 files: 1002 LOOKUPs
  → 2), and directory caches are no longer told they are stale on every
  visit (the ACCESS storm is gone).
- **The pNFS data server adopts the standalone lane's READ path**
  (clamp → splice → pooled fallback): the DS-lane differential moves
  from 0.63x to 0.95x of knfsd.

### Changed

- **One wire layer, two lanes**: the standalone server and the pNFS
  data server now share a single RPC-record ingress (fragment
  reassembly, whole-record ceiling, pooled reads), one
  segment-to-socket writer, one `channel_attrs4` decode and
  fore-channel negotiation, and one READ fast path. Policy — dispatch,
  trust and stateid models, fd caches, the DRC — stays per-lane. The
  DS gains the fragment reassembly and the 2 GiB reply guard it never
  had.

### Gates at the tag

- Perf differential vs knfsd: read 1.280 / write 0.910 / meta 0.743
  (floors 0.390 / 0.514 / 0.565); falsifiability arm refused as
  required.
- pynfs 4.1 full suite: **171/0/91 on both binaries** (standalone and
  hub posture), exact baseline match.
- fsx + fsstress torture: PASS (fsx 20000 ops buffered + O_DIRECT,
  fsstress 4x500 namespace storm).
- macOS suite 2228/0; Linux-in-lima suite 2249/0 (unprivileged).

## [1.42.0] - 2026-08-28

The read path, and a conformance defect it uncovered.

`splice(2)` was the last untried lever on NFS READ, and it is worth what
the measurement said it was: **the payload costs 36% of the CPU per byte
it used to**, which closes almost all of the distance to the in-kernel
server — the CPU gap to knfsd goes from **1.83x to 1.07x**. It ships
**dark**, behind `FLINT_NFS_SPLICE=1`, because the conformance suites
have only been run with it off.

Chasing an unrelated pynfs failure while measuring it turned up a real
EXCHANGE_ID defect: a client colliding with another principal's
confirmed record was answered `NFS4ERR_OK` where RFC 8881 requires
`NFS4ERR_CLID_INUSE`.

### Added

- **Zero-copy READ behind `FLINT_NFS_SPLICE=1`** (default **off**). A
  READ stages file → pipe inside the blocking task it already used, and
  the reply path moves pipe → socket. The payload never enters
  userspace.

  Measured in-server, 5 interleaved reps per arm, paired per-rep ratios,
  4 readers on an idle 2-vCPU Linux VM:

  | arm | cpu-ms/GiB | MiB/s | CPU vs knfsd | throughput vs knfsd |
  |---|---|---|---|---|
  | copy path | 495 | 3195 | 1.83x | 56% |
  | **splice** | **290** | **4935** | **1.07x** | **86%** |
  | knfsd | 270 | 5753 | — | — |

  Median CPU ratio **0.358** (range 0.344–0.397 over 10 paired reps) and
  **+59% throughput** (median 1.59x).

  Scoring is **cpu-ms/GiB, not MiB/s**: an earlier throughput-scored
  measurement of the same change came back 0.989x — indistinguishable
  from nothing — because a single-stream read is not CPU-bound. The
  server-CPU metric is what the change is actually about, and the
  throughput gain is a consequence of it rather than the thing measured.

  Three constraints hold the path off by construction rather than by
  remembering a guard: `can_splice` **defaults to false**, so every
  in-process consumer of a READ result is correct without knowing splice
  exists (this immediately caught the HTTP File API, which consumes READ
  bytes in-process and touches no socket); GSS is excluded, because a MIC
  computed over the body needs a body in userspace; and a slot-cached
  reply is excluded, because the cache must be able to replay contiguous
  bytes.

  **The retract is structural, not added.** The tier's post-read consult
  already runs inside that blocking closure, so every error return
  between staging and success *drops* the staged pipe, and dropping
  retracts it — the pipe is destroyed and not one byte reaches the
  client. Staging to a pipe rather than straight to the socket is the
  whole reason the existing control flow stays correct.

  Still off by default: pynfs and nfstest have only been run with the
  flag **off**. Running both with it **on** is the gate before this
  becomes the default.

- **The tier refuses to start against an object store that does not
  enforce conditional writes.** The hub trusted, without ever checking,
  that its store honours `If-Match`/`If-None-Match`. Against a store that
  accepts those headers and ignores them — some S3-compatible backends,
  and any proxy that strips them — the tier's compare-and-swap
  arbitration silently degrades to last-writer-wins, with no error
  anywhere to explain the lost writes. `flint-lean` already refused to
  start on a non-conformant bucket; the hub started and trusted.

  The probe is deliberately a strict *subset* of the existing version
  probe: it does **not** require bucket versioning, which a hub does not
  need and which would refuse a perfectly good deployment at startup.

### Fixed

- **`EXCHANGE_ID` answered a client collision with `OK`** where RFC 8881
  §18.35.4 case 3 requires `NFS4ERR_CLID_INUSE`. A second principal
  presenting an existing `co_ownerid` was allowed to supersede the
  incumbent, with the incumbent's teardown merely *deferred* until the
  newcomer confirmed.

  Deferral is case **5**'s rule — client reboot, principal *unchanged* —
  and applying it here was both non-conformant and **weaker than the
  answer the RFC asks for**: the superseded clientid stayed usable
  (pynfs `EID5e` caught exactly that, `CREATE_SESSION` answering `OK`
  where `NFS4ERR_STALE_CLIENTID` was due), and it bought no safety,
  because the colliding peer can confirm its own new clientid one
  operation later and trigger the cascade anyway. Refusing outright is
  strictly stronger.

  Both arms of case 3 are fixed, not one: the RFC's record pattern for
  it is `{ ownerid_arg, *, old_principal_arg, ..., confirmed }` — the
  **verifier is a wildcard** — so a confirmed record held by a different
  principal is a collision whether or not the verifier matches. The
  matching-verifier arm was previously labelled "case 9 alt" in the
  source, which is the `UPD_CONFIRMED_REC_A` update family and does not
  apply without that flag.

  The answer now turns on the incumbent, as the RFC specifies: live
  state under an unexpired lease → `NFS4ERR_CLID_INUSE` and nothing is
  touched; no state, or an expired lease → the record is deleted
  **immediately** and a new shorthand clientid is minted.

- **Seven POSIX-fidelity defects in the tier**, each seen red before the
  fix. Every one is silent — nothing fails, and the damage surfaces
  later as missing data or a wrong attribute:

  - the server's own `.flint-nfs` directory was publishable and
    evictable, so truncating `fh.key` would have made every filehandle in
    the export permanently stale;
  - the evictor opened a client-writable path **by name** with no symlink
    guard and no identity re-check, so a substituted inode or a planted
    symlink could be truncated instead of the intended file;
  - unlinking one name of a hard-linked file deleted the shared object
    and dropped the surviving name's rows, leaving the remaining link
    pointing at nothing;
  - a re-key deleted a bucket object another live row still cited;
  - a failed hydration permanently rewrote the file's mtime, so a
    transient S3 error silently changed metadata nothing would restore;
  - a DR restore stripped setuid and setgid from every file it restored;
  - `FATTR4_LINK_SUPPORT` was hardcoded true while `LINK` is refused with
    `NOTSUPP` under the tier. Clients *ask* before they try — `tar`,
    `pax`, `rsync -H` and `cp -a` read that bit to choose between linking
    and copying — so the lie turned a supported fallback into a hard
    error in the middle of an extract.

- **A two-month-old test flake, correctly diagnosed this time.**
  `read_count_is_clamped_to_the_response_ceiling` was green alone and red
  in the full suite, and had been recorded as `(dev, ino)` marker
  aliasing — a tier test's eviction marker landing on the test file's
  reused inode. Instrumenting an actual failure refuted that: the failing
  run showed **no marker on the file at all**.

  The real cause is the *other* half of the window guard. `MARKER_CYCLE`
  is one process-global counter bumped by every marker insert anywhere,
  and a read window is valid only if it has not moved — so **any** test
  planting **any** marker inside the window breaks it, related or not. It
  needed the full suite because two process-global statics have to line
  up: `capture::enable()` is deliberately sticky with no disable, so one
  tier test leaves the consult live for every test after it; and
  `is_evicted` is gated on capture being enabled while `marker_cycle()`
  is not.

  The product behaviour is deliberate and unchanged — a global counter
  means an unrelated file's eviction costs one spurious `DELAY` retry,
  which the eviction module weighs explicitly against per-identity
  narrowing. Production evicts rarely; a test binary evicts constantly.
  So the fix is test isolation: every cycle-bumping test now takes the
  rig lock this one already held. The assertion is also self-diagnosing
  now, reporting the capture state, the marker, and the cycle delta, so a
  recurrence names its own cause instead of pointing at the response
  ceiling it has nothing to do with.

- **A Linux-only red suite that macOS could never have shown — and this
  one *was* inode aliasing.** `tier::import`'s adopt test lost
  `src/nested/main.rs`: the row never reached the backend while the
  adopt still reported it marked. Not a race — it reproduced 5/5 in the
  full suite, in `tier::import` alone, and **single-threaded**, then
  narrowed to an exact pair of tests.

  The preceding test marks one file durable and drops its `TempDir`.
  Measured on the VM rather than argued: the next `TempDir`'s
  `src/nested/main.rs` gets **inode 268093 — the same inode** ext4 just
  freed. `capture::queue_mark` returns early for a known-durable
  identity, so the mark is dropped in silence, and `adopt_local_tree`
  counts at the note call rather than at the queueing, so it reports 3
  files while 2 rows exist. APFS allocates differently, which is exactly
  why every macOS run was green.

  **Production is not exposed:** a real unlink goes through the server,
  `tier::identity` fires, and `capture::forget` clears the memo — that
  function's own comment already names ext4 inode reuse as the hazard.
  Only a tree that vanishes without the server knowing leaves a stale
  entry, and a `TempDir` drop is precisely that. So the fix is a
  test-only reset of the capture maps at rig construction, not a change
  to how the product keys them.

### Changed

- **A READ payload is no longer required to be memory the server holds.**
  The reply path carries *segments* rather than buffers, and a segment is
  either bytes or a staged pipe. Consequently `ReadResult` and
  `OperationResult` lose `Clone` — a pipe has one reader — which is only
  affordable because the size check no longer clones every result to
  measure one length. That clone was itself the copy that mattered on the
  read path; segmenting the RPC layer alone measured 0.989x.

### Not published

**No images or charts have been pushed for this release yet.** The tag
records the code; `1.41.1` remains the current installable release until
`dilipdalton/flint-driver:1.42.0`, `dilipdalton/flint-pnfs:1.42.0` and
the three charts are published. This is called out because the same gap
shipped silently once before — `1.41.0` was tagged and never published,
and had to be superseded by `1.41.1`.

## [1.41.1] - 2026-08-27

**Supersedes 1.41.0, which was tagged but never published.** The
in-flight byte bound 1.41.0 introduced was not reachable: the sidecar
read `FLINT_SYNC_FETCH_INFLIGHT_MB`, but the webhook — which builds the
sidecar's entire environment — never stamped it, and no CR field carried
it. Every workspace ran the binary default and there was no place a user
could change it. The changelog called it tunable; it was not.

Install 1.41.1. No `flint-lean` images were ever pushed for 1.41.0.

### Fixed

- **`spec.fetchInflightMb`** (default 512) now exists on
  `FlintLeanWorkspace` and the webhook stamps it, so the knob the
  read-path release headlines is actually settable. Declaring it env-only
  instead was considered and rejected: the webhook owns the sidecar's
  environment, so "env-only" in the operator path means *unsettable*, and
  putting it in the guard test's exceptions list would have documented a
  dead knob rather than a deliberate one.

This is the same class as the fan-out default the release itself fixed —
a value that exists in the binary and cannot be reached from the CR — and
it shipped in the very commit that fixed the other half. The repo's own
guard test, `every_knob_the_sidecar_reads_is_stamped_by_the_webhook`,
names exactly this and was red at `v1.41.0`; it had not been run after
the perf commit, because lean work runs the lean crate's battery and
never the operator's. Green now, with the whole hub suite: 1973 passed,
0 failed.

## [1.41.0] - 2026-08-27

**A lean-scoped read-path release: the agent-blocking checkout, measured
rather than reasoned about.** Scope matches 1.38.0/1.39.0 — only the
`flint-lean` chart (now `0.5.0`) and the two images it pulls are
published. The CSI driver chart, the lite charts and the SPDK target
image are untouched and stay at 1.37.0.

`1.40.0` is reserved for the passthrough front end, in flight when this
was cut; this release deliberately skips it rather than claim it.

### Changed — the read path

The headline is one default. A fresh checkout of 20,000 small files at a
25 ms round trip runs **39.6 s → 21.3 s (−46%)** purely from the fan-out
default moving 16 → 32. That is time the agent spends unable to read its
first file.

The number that outlives the release is the model behind it. Measured
wall clock fits `(files / fanout) × RTT + floor`, and setting the two
terms equal puts the useful ceiling at **`RTT / per-file-floor`,
independent of file count** — so ~32 for same-region S3 and higher only
as the round trip grows. `fanout` is no longer a guessed constant; there
is a rule for when to change it.

- **Fan-out default 16 → 32**, in the CRD (which is the one that counts:
  the API server applies that default when a workspace omits the field,
  so the Rust constant alone would have shipped inert).
- **An in-flight byte bound on the checkout window**, default 512 MiB,
  tunable with `spec.fetchInflightMb` (see 1.41.1 — as shipped in
  1.41.0 the knob was NOT reachable). `fanout` bounded the
  number of concurrent fetches but never their size, and each whole
  object is held in RAM before it reaches disk — so peak RSS was
  `fanout × largest object`, an unbounded product, in a sidecar that
  ships with no memory limit. Measured on 32 × 32 MiB: **916 → 533 MiB**.
  It also ran **25% faster**, which was not predicted: holding 916 MiB
  in flight costs more in memory pressure than the extra width buys.
- **Slice-by-8 CRC-64/NVME**, same digest, **3.36× faster** (352 → 1184
  MiB/s). This is the resume row's inner loop — a restarted container
  re-CRCs every present file before it can serve — so a 1 GiB workspace
  resume goes **3.20 s → 1.18 s**, and a 20 GiB one 58 s → 17 s.
- **Compact JSON for the manifest and the baseline.** Same 3,001-file
  tree: **830 → 601 KiB (−27.6%)**, 283 → 205 B/entry. It moves on every
  checkout, every barrier merge and CAS, and every gateway read verb.
  `mc cat`, `jq` and the raw quoted-path greps the rigs use are all
  unaffected — verified against a live bucket.
- **`GET /status` answers by HEAD, not GET.** It reports scalars and not
  one entry, so it had been downloading and parsing a document that runs
  to tens of MB to return three numbers. Request count is unchanged at
  three.
- **Largest-first checkout admission.** Path-order admission appended the
  biggest object's transfer to the tail of the fan-out window. Worth
  −4.4% at 25 ms here, and it scales with the largest file rather than
  the tree.
- **A read timeout on the S3 client.** The default provider bounds only
  connect, and stalled-stream protection arms after headers arrive, so
  nothing bounded the wait for a response that never starts. One pooled
  connection to a reclaimed peer hung a fan-out slot, and because the
  window is collected whole, the entire checkout waited and the
  agent-start marker never landed.
- **Two allocations off the barrier**: `Bytes::from(body.clone())` was a
  full memcpy of every published body, and the gated lane rewrote the
  whole O(files) baseline every tick whether or not the scan set moved —
  the guard the cadence path has always had.

### Fixed

- **A takeover rotation dropped the manifest's boundary-source stamp.**
  `rotate_for_takeover` clones the standing manifest and re-CASes it
  through a path that passes no source, so the DOCUMENT carried e.g.
  `sentinel` through the clone while the OBJECT STAMP lost it — exactly
  the GET/HEAD divergence the writer documents as forbidden. Invisible
  for as long as every reader used GET; it surfaces as a null
  `boundary_source` the moment one HEADs, which `/status` now does. Both
  halves land together, and the writer now stamps the document's own
  source so the two cannot disagree.
- **The `flint-store` test target had not compiled since `f2080edd`.**
  Three `self.bump(...)` calls sat in free test functions where there is
  no `self`, so the whole lib-test target failed to BUILD and every test
  in that crate was silently unrunnable. Nothing caught it because lean
  work runs its own crate and never builds this one's tests.

### Upgrade notes

- **`fanout` default changes for workspaces that do not set it.** A
  `FlintLeanWorkspace` with no `spec.fanout` moves from 16 to 32 on
  chart upgrade. Set `spec.fanout: 16` to hold the old behaviour. Nothing
  else in the CR surface changed.
- **The measurements are from a local rig with injected latency**, not
  real S3: MinIO behind a latency proxy on one machine. Ratios under
  controlled round trips are sound; the absolute per-request floor is
  rig-specific, and on a faster S3 path the useful fan-out ceiling is
  higher than 32, not lower. A proxy-shaped re-measurement is still the
  open item it was in 0b.
- Checkout now reports phase timing (manifest / fetch / commit) on
  stderr, which is what makes any of the above attributable.

## [1.40.0] - 2026-08-27

**The third front end, published: an S3 prefix as a directory in a pod,
with one mounter and no control plane behind it.** Scope is
passthrough-only — the new `flint-passthrough` chart (`0.1.0`), the
shared operator image, and a new mounter image. The CSI driver chart,
the lite charts, the lean chart and the SPDK target image are untouched.

Cut AFTER `1.41.0`, and numbered below it on purpose: `1.41.0` reserved
this number for exactly this work rather than claim it. One consequence
worth stating plainly — the operator image published here is built from
a tree that already contains `1.41.0`'s lean read-path work, because
that is what the branch holds. Nothing routes lean traffic through it:
the `flint-lean` chart pins `1.41.0`, whose images are a separate,
still-pending publish.

### Added — flint-passthrough

`FlintPassthroughMount` names a bucket subtree; a pod opts in with one
label; a mutating webhook injects a native sidecar that FUSE-mounts it.
There is no checkout, no manifest, no claim, no publish boundary and no
controller — reads and writes go straight to the bucket. Reach for
`flint-lean` instead when a pod wants a working tree with a boundary.

Two costs, both structural and both enforced rather than documented:

- **The sidecar is PRIVILEGED.** `mountPropagation: Bidirectional` is
  the only way a mount made in a sidecar reaches the app container, and
  the API server allows that mode only on a privileged container. In a
  namespace enforcing PodSecurity `baseline` or `restricted` the mutated
  pod is REJECTED — proven by a drill leg, not asserted.
- **A mounter crash is not recoverable in place.** Every container
  already running holds a private copy of the FUSE filesystem; when the
  mounter dies that copy goes ENOTCONN and the replacement's fresh mount
  does not reach it. The sidecar detects the case and reports itself NOT
  READY so the pod leaves its Service endpoints, and the pod must be
  recreated. Also proven by a drill leg, including the pod-level
  `Ready: False`.

### Changed — one mounter, not two

The component was built with a `driver` field selecting s3fs or
Mountpoint for S3. It ships with **Mountpoint for S3 and nothing else**,
and the field is gone.

The reason is not line count, though ~200 lines went with it — including
the launcher fragment that re-exported a Secret's contents into
s3fs-shaped environment variables, which was the only place a credential
touched a shell. It is that a second driver was offering a POSIX
*approximation* — rename as copy+delete, append by rewriting the whole
object — with no coordination behind it: two pods writing one key is
last-writer-wins, undetected. That is a worse answer than "use the front
end that has a publish boundary". So passthrough now does fast lazy
reads and whole-object sequential writes, and `git`, `pip install` and
sqlite do not work here at any setting, on purpose.

Removing a field is where this could have gone wrong quietly, and both
directions are now closed:

- **`spec.driver` is a TOMBSTONE in the CRD, not an absence.** Deleting
  it outright would have the API server PRUNE it — a CR asking for s3fs
  stored without the ask, mounted with a write model it did not choose,
  first noticed by a workload failing at 3am. Declared-and-refused makes
  it a `kubectl apply` error naming the field.
- **`spec.mountOptions` containing `-o` is refused at admission.**
  mount-s3 takes only `--long` flags, so `-o` is an s3fs option that
  outlived s3fs; unrefused it is a privileged sidecar in
  CrashLoopBackOff whose reason exists only in a container log. Found by
  running the rig against a CR written before the removal.

### Fixed — the mount was owned by root, so the workload could not write

mount-s3 reports the MOUNTING user as the owner of everything in the
mount, and the mounter is root. An unprivileged pod therefore read all
of its objects and got EACCES on its first create — which reads as a
bucket policy problem and is not one. `spec.uid`/`spec.gid` were the fix
and nothing pointed at them.

The pod's own `securityContext.runAsUser`/`runAsGroup` is now the
default for both, which is the right answer wherever the question comes
up at all; the CR still wins when it says something, and a pod that
declares nothing runs as root and needs neither. Found by the rig's
write-through leg, which failed for this reason and no other.

### Fixed — two release-machinery holes, one of them live

- **`stage-prebuilt.sh` never staged `flint-passthrough-operator`**,
  which `Dockerfile.operator.prebuilt` COPYs unconditionally. This is
  not "an operator image without passthrough" — it is no image at all,
  a release that dies at `docker build` with `COPY failed`. Staged in
  every scope now, alongside a new `passthrough` scope for the three
  scripts.
- **`publish-images.sh` read `--dry-run` from `$2` alone.** Once a scope
  argument existed, `publish-images.sh <ver> passthrough --dry-run` —
  the natural way to write it — set the scope variable to
  `"passthrough"`, left `dry` empty, and PUBLISHED FOR REAL from a
  command whose author had just asked it not to. Both flags are now
  scanned over the whole argument list.

`release.sh` gained the passthrough chart gate: both images published at
the chart's appVersion, the lean-named operator alias proven to be the
same DIGEST as the lite image, the recipe proven to install
`/usr/local/bin/flint-passthrough-operator`, and the mounter recipe
proven to install a PINNED mount-s3 and to verify `fusermount` exists.

### Verification

kind drill **42/42** (`passthrough/e2e/run-passthrough.sh`), against the
chart and a locally built image, every read leg asserting CONTENT written
before the pod existed and every refusal carrying an accepted control ·
lib tests **29/29** for the module.

Two of the drill's reds were real and are fixed above; two more were the
rig telling the truth about itself — MinIO's `emptyDir` had lost the seed
after a restart, and leg A1 refused to let any read leg be trusted until
it was reseeded. One leg was VACUOUS and is not any more: A7 asserted
that unlink removes an object without first proving the object existed,
which passes trivially when the write never happened.

New gates that keep the hand-written CRD honest, since this spec is
plain serde with no schemars derive to diff against:
`the_crd_and_the_struct_agree_on_every_field` compares the shipped CRD's
properties against the struct's fields in BOTH directions — a struct
field the CRD lacks is a knob the API server prunes, and a CRD property
the struct lacks denies every pod that opts into the mount. It found a
dead `spec.resources` on its first run: accepted, stored, and never read
by the injector, which takes the sidecar's resources from the chart.

## [1.39.0] - 2026-08-26

**A lean-scoped correctness release, and it supersedes 1.38.0 for anyone
running `boundaryMode: gated`.** Scope matches 1.38.0: only the
`flint-lean` chart (now `0.4.0`) and the two images it pulls are
published. The CSI driver chart, the lite charts and the SPDK target
image are untouched and stay at 1.37.0.

### Fixed — two independent paths that destroyed committed data

Both are `gated` only, which is opt-in — but gated exists to protect
coherent views, so the exposure landed exactly on the workspaces that
asked for the strongest guarantee. Both shipped in `flint-sync:1.38.0`.

- **The reaper deleted the successor's cited version.** The rule was
  "delete every version of a touched key that is neither the cited one
  nor current". Its `is_current` guard protects exactly ONE version, on
  the assumption that at most one foreign generation appears between the
  lane and the citation — and a successor in gated mode does not stop at
  one, because its cadence is stage → cite → stage. A straggler thawing
  inside the reaper therefore found the successor's CITED version
  noncurrent-and-not-`keep`, and deleted it. The plan asserted the
  opposite in four places. Now narrowed to the version this workspace's
  own record names, fenced every 8 paths, and fail-closed when the
  installed manifest names no version.

- **The lane deleted versions the boundary cites, and no crash was
  required.** The upload lane reclaimed superseded versions under ONE
  guard — "not the version I just wrote" — with no reference to the
  installed manifest. `citation_pass` clears the pending stage LAST,
  after the CAS, the reaper, the baseline save and the intent clear, and
  four ordinary `?` returns sit in that window (the withheld-delete GC's
  `store.delete`, its HEAD arm, `append_conflict`, and
  `reclaim_superseded`, which itself awaits `renew_if_due` and
  `verify_not_deposed`). One transient store error after a successful
  CAS left a stage naming versions the boundary now cites, and the next
  lane pass reaped them. There were TWO such sites — the supersede path
  and the cancel path, the second with no manifest reference at all.
  Both now RECORD into `pending_reclaims`; only the citation-time reaper
  deletes, under its four guards.

### Fixed — availability and correctness

- **A restarted claimant stranded its agent.** An incarnation that came
  up owing an ack it could never honor sat in `claim` without answering,
  leaving the agent blocked on a sentinel forever. It now writes
  `refused-fenced` and flips the capability marker before waiting.
- **A stale ack retired a fresh boundary.** `ack_matches` compared too
  loosely, so an ack from a previous honor could satisfy a pending
  record written after it.
- **A FIFO at a sentinel path wedged the poll arm.** `read_bounded` now
  opens `O_NONBLOCK | O_NOFOLLOW` and refuses anything that is not a
  regular file, with a once-per-process notice rather than a log flood.
- **`recover-staged` ignored the durable orphan summary** and paid for a
  prefix-wide version listing every time.
- **`/status` paid for a HEAD it already had** — the manifest's
  last-modified now rides the single GET.

### Changed

- **`stagedBacklogCapObjects` now counts recorded version reclaims as
  well as staged paths.** The old predicate counted paths only, so one
  hot file rewritten every tick was a single stage entry forever and the
  cap never fired on it — while `drain_need_secs` sized the pod's
  termination grace from that same cap. Measured: recorded reclaims grow
  at exactly 1 per hot path per tick, and the cap now beats the
  visibility-lag bound above roughly 83 continuously-rewritten paths at
  `floorSecs: 60` / `visibilityLagBoundSecs: 3600`. Below that it is
  inert. Total `DeleteObjectVersion` count is unchanged — the deletes
  moved from the lane to the citation rather than doubling.

### Release machinery

- **`flint-sync`, `flint-lean-operator` and `flint-lean-gateway` are now
  staged and published by the scripts.** Until this release the image
  every workspace pod RUNS was built by hand from a recipe in a comment
  at the top of its own Dockerfile — absent from `stage-prebuilt.sh` and
  from `publish-images.sh`, with only `release.sh`'s after-the-fact "is
  the tag on the Hub?" check standing between it and a silent wrong-code
  release. `stage-prebuilt.sh` gained a second staleness clock for the
  lean crate that includes `crates/flint-store`, because the sidecar
  links it and a store edit changes the binary with no `lean/sidecar`
  file touched.

### Verification

`lean/sidecar` battery **117/117** · TLC gate **65/65** (up from 63:
`ProbeGatedGC` proves a withheld delete actually LANDS at a citation,
`ProbeGatedRestart` makes `Inv_NoResurrection` falsifiable in the mode
that widens the resurrection window) · bucket drill **28/28** with the
roster reconciled · kind boundary drill 14/14 · agent-pod rig 9/9
against the released chart.

## [1.38.0] - 2026-08-26

**A lean-scoped release.** Only the `flint-lean` chart and the two images
it pulls are published; the CSI driver chart, the lite charts and the
SPDK target image are untouched and stay at 1.37.0. The CSI chart has
zero files changed since v1.37.0, and republishing every image at a new
tag to ship a lean chart would be cost without meaning.

**One image, two names** (chart `0.3.0`). The lean control plane ships in
the same build artifact as `flint-lite-operator` — same crate, same
build, the chart picks the binary — but asking someone to pull an image
called "lite" to install flint-lean reads as a dependency it does not
have. That image is now also published as `dilipdalton/flint-lean-operator`,
copied cross-repo from the **identical manifest digest** (no rebuild), and
the lean chart names it. Nothing else changes: same bits, same tags, and
`scripts/release.sh` refuses to publish the chart unless the two digests
are equal, so the names cannot drift.

### Added

- **Boundary verbs.** An agent declares a coherent point by writing
  `.flint/publish` (or `.flint/sync`) into the workspace it already has,
  and reads the answer from `.flint/publish.ack`: `ok` means the named
  boundary is installed in the bucket, `partial` means it installed
  without something the agent declared, `refused-fenced` means this
  sidecar lost the lease and is saying so rather than leaving the agent
  waiting. No port, no client, no credential — the workspace is the
  interface. A workspace that ignores them pays nothing: measured at 20
  bucket requests per 22 s idle with the verbs off and 20 with them on.
- **`.flint/remote.seq`** — a local news ticker fed by the barrier's own
  HEAD, so N agents learn of foreign publishes at zero added bucket
  cost, with a heartbeat field that separates "no news" from "sidecar
  dead".
- **Gated boundary mode** — durability split from visibility. The upload
  lane makes every changed file durable as a new object version
  immediately; ONE compare-and-swap then decides when readers may see
  the whole set. A reader sees the entire change or none of it. Gated is
  REFUSED without a visibility lag bound, so unbounded staleness is
  impossible by construction.
- **`flint-sync recover-staged`** and a durable `orphans.json`, so
  uncited work is recoverable from bucket truth alone after a pod
  replacement takes the emptyDir with it.
- **The lean operator, CRD and mutating webhook** — one
  FlintLeanWorkspace per subtree; the webhook injects the sidecar as a
  native sidecar so the workspace is materialized before the agent's
  first line, and an opted-in pod whose workspace is missing or refused
  does not schedule.
- **Opt-in `/metrics`**, rendered from the same struct as
  `gauges.json`, with the label set fixed at `{workspace, namespace}`.
- **A production image recipe for `flint-sync`**
  (`docker/Dockerfile.sync.prebuilt`) and the lean binaries added to the
  operator image — see Fixed.

### Fixed

- **The chart could not install.** `flint-lean-chart` execs
  `/usr/local/bin/flint-lean-operator` from the `flint-lite-operator`
  image, and that binary was not in it — an install was a
  CrashLoopBackOff on "no such file or directory". The sidecar image the
  webhook injects had no production recipe anywhere. Both fixed, and
  `scripts/release.sh` now gates the lean chart the way it gates the
  others: `grep -c flint-lean scripts/release.sh` was 0.
- **The sidecar could not reach a TLS S3 endpoint.** `flint-store` builds
  the AWS SDK with `rustls`, which resolves to `rustls-native-certs` —
  the system trust store — so a certless base image fails every HTTPS
  endpoint. Every drill missed it because MinIO is plain HTTP. The image
  carries `ca-certificates`, and a shell, which the injected startupProbe
  needs.
- **A long barrier starved the lease renewal.** The run loop is one
  `select!`, so while the floor arm ran — and that call contains the
  whole upload loop — the renewal arm could not fire. A deposed straggler
  therefore could not learn it was deposed, and worse, a HEALTHY sidecar
  could outrun the 60 s takeover window and have a standby take the lease
  off a live writer. The upload phase is chunked and renews between
  chunks if due: no added requests on a short barrier.
- **The gateway ignored `pinned_reads`** and returned 409 for every
  staged-but-uncited file — the human read path went dark exactly when
  gated mode was doing its job. It now resolves the cited `version_id`
  the way `checkout` does.
- **No boundary recorded which clock installed it** outside gated mode,
  and once stamped, the drain's ack and its manifest named two different
  clocks. Both fixed; the ack and the bucket now agree.
- **`flint-sync status` could never report a pending sentinel** — it
  spelled the record's filename a second time and got it wrong.
- **A resumed checkout could adopt a stale generation**, stamping the
  baseline with the cited etag over older content, leaving a divergence
  nothing would reconcile. Present files are now verified by size and
  CRC before adoption.
- **The webhook's mount injection collided silently.** A pod declaring
  its own mount at the workspace path failed admission with the API
  server's "must be unique", naming neither flint nor the knob. It now
  refuses with the path, the offending volume and `spec.mountPath`.

### Verification

Lean battery 102, lean formal gate 61 runs, boundary drill 14 legs on
kind, bucket drill 27 legs against a real MinIO in one pass, and the
published chart installed on a three-node AWS cluster publishing to real
S3 over TLS. Verbatim logs are committed under `lean/e2e/results/`.

### Known limitations

- The S3 proxy is the plan of record and is not built; until it lands,
  `credentialsSecretRef` gives the sidecar a scoped credential (the agent
  container holds none in either posture).
- No enforced data-plane fencing: a deposed sidecar's writes land as
  uncited versions that destroy nothing and no coherent reader resolves,
  but a raw-key reader can still see them.
- One writer per workspace subtree; full checkout only; the v1 file-count
  cap is ~250k and falls out of manifest size, not byte count.

## [1.37.0] - 2026-08-24

**The conformance release.** The NFS server was written from scratch and
had only ever been measured by one suite, pynfs, whose last recorded run
was four months and 17,827 insertions ago. Pointing a second suite at it
— `nfstest`, and only two of its seventeen tools — found three shipped
bugs in an afternoon. Re-running pynfs found that three of the four
failures it had recorded as "deliberately deferred" were already fixed
and nobody had noticed, and the fourth was misdiagnosed. pynfs is now
**171 passed, 0 failed, 91 skipped** — the first clean run this server
has had, against a Linux server running as root, which is the only
posture whose results are attributable.

Minor rather than patch: `CREATE` now honours attributes it previously
discarded, and a directory listing returns cookies of a different shape.
Nothing on the declared SemVer surface (CSI gRPC verbs, StorageClass
`parameters`, `volume_context` keys) changed.

### Fixed — the NFSv4 wire, found by pointing a second suite at it

- **Every byte-range lock from a non-zero offset to end-of-file was
  refused.** `length == 0` was treated as the to-EOF sentinel; RFC 8881
  §18.10.3 says the sentinel is all 1s and that zero is invalid. A Linux
  client sends all 1s, so `offset.checked_add(u64::MAX)` overflowed for
  every offset above zero and answered NFS4ERR_INVAL — the plain `fcntl`
  `l_len = 0` idiom. Offset 0 worked, which is why it survived: the one
  case anyone tries by hand is the one case that works. LOCKT and LOCKU
  had no range validation at all; an unvalidated LOCKU trims nothing and
  still answers NFS4_OK, so a client believes it released a lock it still
  holds. `nfstest_lock`: 324 failures to **5296/5296**.
- **`mkdir(0700)` produced a world-readable directory.** The COMPOUND
  decoder parsed `createattrs` and threw them away — "consumed for wire
  alignment" — and the dispatcher handed the handler a hardcoded empty
  attribute set, so every requested mode was dropped and every directory
  came out `0755`. The handler was correct the whole time, which is why a
  unit test at that level passed with the bug fully present.
- **A directory listing could silently omit a file.** READDIR cookies
  were positions in a fresh re-enumeration, and the cookie verifier had
  one-second granularity, so a mutation in the same wall-clock second
  shifted every later index while the verifier still said "unchanged" —
  an entry present for the whole listing was left out of an NFS4_OK
  reply. Cookies now come from the directory stream's own offsets and
  the verifier is nanosecond-granular. The old design also re-`stat`ed
  the entire directory on every call, so a full listing cost
  O(entries²) syscalls.
- **A non-reclaim OPEN succeeded during the grace period.** Grace
  answered two questions with one boolean: whether the window is open,
  and whether anything is reclaimable. These are now separate, so an
  unreclaimed 4.1 client sees NFS4ERR_GRACE (RFC 8881 §18.51.3) while
  the hub's own file API — which dispatches with no session and can
  never *be* reclaim-complete — is held only when something really is
  reclaimable. Closes pynfs RECC3.
- **Unbounded allocation from an unauthenticated frame.** Array counts
  were read off the wire and passed to `Vec::with_capacity` before any
  bounds check, so a ~30-byte COMPOUND declaring `op_count = 0xFFFFFFFF`
  requested a multi-hundred-GiB allocation from any host that can reach
  port 2049 — decode runs before the RPC credential is inspected. On
  Linux with default overcommit the reservation is lazy and the server
  survives, so this is memory amplification rather than a remote kill in
  that configuration; it aborts under strict overcommit. Bounded at all
  six unguarded sites against what the remaining bytes could describe.

### Fixed — the hub and the standalone server had drifted apart

The flint-lite hub runs `flint-pnfs-mds`, not `flint-nfs-server`. Three
recovery hooks had been wired into the latter only.

- **Byte-range locks were never persisted or restored on the hub.** The
  lock *stateids* survived and EXCHANGE_ID answered CONFIRMED_R, so a
  client concluded "session lost, state intact", never reclaimed, and was
  never told — while a second client's conflicting LOCK was granted. Both
  front-ends now bind and restore through one call, so the two cannot
  drift again.
- **F33 self-fencing was never armed by the binary flint-lite ships.** A
  node fault that stops kubelet but not the pod left the process alive
  with wedged I/O while clients hung on established flows.
- **An unusable `state.db` crash-looped the hub on a share whose data was
  intact.** Reachable from an ordinary image rollback, since there are no
  migrations. Now quarantined and recreated when the database holds only
  bookkeeping, and still refused when it is a data map (pNFS/block
  volumes, or any tiered hub, where `tier_evicted` rows decide whether a
  file reads as its contents or as zero bytes).

### Changed

- CI runs `cargo test --lib --tests`. Roughly 49 integration tests were
  compiling and passing and were never being executed by the job.
- `make test-nfs-protocol` is gated by `scripts/check-pynfs.py` against a
  committed floor, and no longer ends in `|| true` — under which a suite
  that collapsed to zero passes, or never started, still exited 0.
- `tests/delegation_test.rs` deleted: two tests that printed a list of
  assertions living in another module and then called `assert!(true)`.

## [1.36.0] - 2026-08-23

**The many-clusters release.** The common shape for an agent fleet is
several k8s clusters mounting one hub, and it had never been drilled at
cluster level. Doing so found six defects, all shipped, all in the same
place: NFSv4 client identity is `Linux NFSv4.<minor> <nodename>` and
nothing else, so two clusters routinely present byte-identical bytes and
the server is required by RFC 8881 §18.35.5 to read the second as the
first one rebooting.

Minor rather than patch for one reason: `phase: Ready` now carries an
additional precondition. Nothing on the declared SemVer surface (CSI gRPC
verbs, StorageClass `parameters`, `volume_context` keys) changed, but a
share's observable status did, and a version number is a poor place to
hide that.

### Fixed — NFSv4 client identity, one hub and many clusters

- **A colliding `co_ownerid` cost another cluster its locks, permanently.**
  The RFC 8881 case-5 cascade tore down sessions, stateids, delegations
  and the client record but not the locks — and structurally could not,
  because the session handler held no reference to the lock table. Since
  `remove_client` drops the lease first, and the only reaper iterates
  expired *leases*, what was left behind was unreachable by every code
  path there is. Persisted and re-seeded at startup, so a restart did not
  clear it either, and the range was refused to every agent in every
  cluster for the life of the volume.
- **An `nconnect >= 2` mount silently dropped the case-5 cleanup
  obligation.** The Linux client sends one EXCHANGE_ID per connection for
  trunking detection, so the second one hits case 4, replaces the
  unconfirmed record, and started the replacement's `pending_replaces` at
  `None`. This cut both ways: it *masked* the cross-cluster steal, which
  is why a rig kept failing to reproduce it, while breaking reboot cleanup
  for everyone. pynfs EID5f passes over it because it uses one connection.
- **The owner-index guard reached one removal site of four.** The
  conditional removal went in on the EXCHANGE_ID replacement path and
  stopped there; the public `remove_client` — reached from
  DESTROY_CLIENTID, the lease sweep and the case-5 cascade — kept an
  unconditional remove, so a departing client evicted a *live* peer and
  that peer's next EXCHANGE_ID minted a second clientid for an owner that
  already had one.

### Fixed — the lease sweep

- **A sweep that stripped a client's locks could then decline to retire
  it.** `courtesy_release_expired` read the expired set, stripped those
  clients' locks, then called `cleanup_expired()`, which read the expired
  set *a second time*. `renew_lease` is lock-free, so a SEQUENCE landing
  between the two reads renewed the lease and the second read no longer
  saw the client: its locks were already gone, its session and stateids
  survived, and `sr_status_flags` is hardcoded 0 — so nothing told it. It
  carried on believing it held a byte range the server had handed away.
- **A lock granted mid-sweep was orphaned forever.** Stripping locks
  before retiring the record left a window in which a lock could still be
  granted to a client the sweep was about to destroy — after which it had
  no client, no lease and no reaper. The record is now retired first,
  which closes the window because `LOCK` can no longer be founded on a
  client that is gone.
- Both were found by TLC, not by review, and neither is reachable with a
  single client: both counterexamples require a second agent, because the
  sweep runs at the top of every COMPOUND and reaps *every* expired
  client rather than the caller's.

### Fixed — the operator

- **`Ready` could be reported with no address.** The phase was decided
  from `available_replicas` alone while `status.address` was resolved
  separately, so a `type: LoadBalancer` share with no `advertiseAddress`
  published `Ready` with a null address for as long as the cloud provider
  took to populate `status.loadBalancer.ingress` — minutes, on AWS, and
  cross-cluster consumers are exactly the population that needs a
  LoadBalancer. The address is now an input to the phase.
- **The lite chart's NetworkPolicy admitted the wrong port.** It rendered
  `.Values.service.port`, so a non-default port admitted the Service's
  port while the pod listens on 2049 — every allowlisted CIDR denied.
- **`nfsClientCIDRs` cannot restrict cross-cluster consumers**, and both
  charts said it could. With `externalTrafficPolicy` unset, kube-proxy
  SNATs: measured 1486 of 1486 connections arriving from the hub's own
  gateway address and none from either remote node. Corrected in place
  rather than removed, because the knob still works for same-cluster
  consumers.

### Fixed — the front door told cross-cluster consumers the wrong thing

- **`mountHazard` was `null` in exactly the configuration a real cluster
  proved unsafe.** The gateway returned "no hazard" whenever
  `suspendWithSessions: false` was set, on the reasoning that "the ladder
  will hold while any client holds a lease". It does not: a lease
  *expires*, so a client that is partitioned rather than gone stops
  renewing, the count reaches zero on its own, and the guard stops
  guarding — which the CRD's own documentation says two files away, and
  which was measured across a one-way packet cut as guard-holding at
  t=49–99, lease 1 → 0 at t=99, suspended at t=111 with the mount still
  held. Both branches now warn, and both lead with the keepalive, because
  that call crosses a different network path from the mount and so still
  arrives when the mount's path is cut. Wire-visible: `mountWarning`
  appears where it was previously null.
- The unit test asserting that silence was itself pinning the defect
  (`assert_eq!(mount_hazard(...), None)`); it now asserts the requirement,
  with an anti-vacuity check that the two branches still say different
  things.
- **`activeLeases` is documented as "unexpired NFSv4 leases" and is not.**
  It is `LeaseManager::active_count`, which is `leases.len()` — lease
  *rows*, including expired-but-unswept ones — so it runs up to one 30s
  sweep behind. The error is in the protective direction and is precisely
  why the drill's guard survived to t=99 rather than lapsing at the 90s
  lease, which is the reason it could not be left wrong: anything
  reasoning about how long the guard lasts must add the sweep interval.

### Added — a design of record for idle-suspend under a remote mount

- `docs/plans/idle-suspend-cross-cluster-design.md`, from a 20-agent
  design workflow. **Not implemented, deliberately.** Its own verdict is
  that a hub-side signal *narrows* this window and cannot close it: at the
  wire, a hard node loss and a partition are the same event, and any rule
  that holds for one holds for the other for as long as it cannot tell
  them apart. The remaining work changes idle behaviour and cost on a
  pure-spot fleet and includes a deliberately unbounded hibernate latch —
  trades to be made deliberately, not inherited from a release.
- It also corrected two things worth recording: a credential-free wake
  path already ships (`flint-hub-gateway`'s `/wake`, one bearer token, no
  Kubernetes credential) and was simply absent from the documentation a
  cross-cluster operator would read; and the obvious fix — hold when a
  client vanishes without saying goodbye — would have partly reverted the
  periodic lease reaper added three days earlier, which exists because a
  partitioned share sat pinned awake for 770 seconds.

### Added — a formal model of the client-record lifecycle

- `formal/FlintClientIdentity.tla`, 15 gate runs, written because the
  drill found three defects in one state machine by hand in an afternoon
  — that density, not a design question, is the signal that says model it.
  It then found three more, including the one-removal-site-of-four above,
  which it caught by *shape* rather than by a run: the model applies its
  index guard at every removal site uniformly, so the asymmetry in the
  code had nowhere to hide.
- Two required-pass vacuity probes keep it honest. `NoCollide` runs with
  unique owners and **all three defects switched back on** and finds
  nothing, which is the machine-checked statement that the natural
  abstraction makes every theorem in the module vacuous. `Nconnect1` does
  the same from the other side and explains the pynfs gap.
- The lease dimension models no clock at all — a lease lapses by a
  nondeterministic action — so no result can be an artifact of the 90s/30s
  numbers, which is exactly what a rig cannot control.
- One design result worth knowing before implementing the obvious fix:
  `sr_status_flags` is addressed to a **client id**, and two clusters
  sharing a `co_ownerid` share one, so a revocation notice can be consumed
  by the wrong cluster entirely. Unique client names are a *precondition*
  for that report being deliverable, not merely a way to avoid state loss.
- Gate: 189 → 196 runs, 14 spec modules.

### Added — tests

- `tests/regression/many-clusters-one-hub.sh`, a three-cluster drill:
  baseline, identity collision (counting distinct owner *byte arrays*,
  since the hub logs them as `{:?}` and grepping for the literal string
  matches nothing), the idle ladder, and a partition leg driven with
  `iptables -j DROP` — AWS security groups are stateful and cannot
  express a one-way cut.
- The partition leg carries a control: a connected, quiet share at 3.4x
  the idle threshold that never suspends. Without it the leg would pass on
  a hub that suspended for any reason at all.

### Documentation

- The agent-fleet guide gains "One hub, many clusters: give every client a
  unique name" — the wire capture, which name matters for a
  kubelet-mounted PV versus a pod that mounts itself, and how to audit a
  running fleet.
- **The guide's HTML and PDF never contained that warning at all.** They
  were known to be stale; they were in fact missing the single most
  important item for the shared-hub case. Both regenerated.

## [1.35.1] - 2026-08-22

Four fixes, two of which cost data or client state rather than time.
Nothing new — the SemVer surface (CSI gRPC verbs, StorageClass
`parameters`, `volume_context` keys) is unchanged.

### Fixed — the tier

- **A hub that could not read the bucket's manifest could still publish
  an empty one over it.** On a manifest it cannot parse, the hub logs
  "The hub will serve an empty export; do NOT let it publish over the
  bucket" — and nothing enforced that. `set_import_refused` wrote a
  status string read only by two status surfaces, the flush loop was
  spawned unconditionally twelve lines later, and every tick ended in
  `write_manifest_barrier`, whose only guard was the epoch fence.
  Directories, symlinks and every mode/uid/gid exist **only** in the
  manifest, so one barrier from an empty export erases the tree's shape;
  `rpo::evaluate` then reports clean and the idle ladder deletes the PVC
  holding the last copy. The orchestrator now carries a publish fence,
  checked before the epoch check and again inside the barrier itself.

- **The write reserve was defeated by write speed** (drill item D8).
  `admit_bytes` compared a 2s-stale gauge against one write's length, and
  it is called **per WRITE op**, not per PUT — so a streaming write had
  each chunk admitted against a snapshot that had not seen its
  predecessors. Measured: 600 MiB onto 539 MiB free returned 201 on
  every chunk and consumed the whole reserve with `nospcWriteRefusals`
  still 0. Admissions are now tallied against the cached gauge, which
  forces a real `statvfs` before the reserve is spent. The tally never
  decides a refusal — that is still made on fresh numbers, so this
  cannot produce a false NOSPC. Cluster-measured on a 1Gi volume with a
  991 MiB PUT: unfixed left 158 MiB of a 256 MiB reserve, fixed left 256.

### Fixed — pNFS

- **Every flint-lite hub advertised the same NFS server identity.** The
  MDS passed an empty `volume_id`, landing in the arm that returns the
  constants `flint-nfs` / `flint-nfs-standalone`, while each hub mints
  clientids from 1 out of its own table. The kernel's
  `nfs4_detect_session_trunking` treats same-owner servers as one server
  across addresses and requires EXCHANGE_ID to return the same clientid
  on each, so an agent mounting **two workspaces** was handed two
  unrelated hubs under one identity. The hub now advertises its
  persistent server id, which already lives in the state.db on the PVC
  and is therefore stable across restarts.
  **Upgrade note:** a hub that has already served clients changes its
  advertised identity once, on the restart that adopts this build.
  Clients re-establish state rather than reclaiming it — a stall on a
  hard mount, within the restart the upgrade already costs.

### Fixed — the operator

- **Hibernation released the disk up to 30 minutes late.** The reclaim
  runs on a later reconcile because the hub needs its full termination
  grace to drain, but only one follow-up was scheduled (15s) against a
  120s default grace, and on that near-certain miss the share fell into
  the parked requeue (1800s). Nothing rescued it: Pods are not watched,
  so the hub pod finally disappearing raised no event. Measured before
  the fix: `Hibernated` at 19:44:21, PVC still Bound eleven minutes
  later. After: reclaimed 11s after `Hibernated`. No data was ever at
  risk — but `status.phase: Hibernated` read as "disk released" while it
  was still allocated.

### Added — tests

- Seven regression drills under `tests/regression/`, including a
  fence-and-identity drill whose control is wired into its exit code: it
  runs the same legs against the previous image and **fails if they pass
  there**.

## [1.35.0] - 2026-08-21

The gateway release. Every hub already served an HTTP file API, but
reaching one meant knowing its in-cluster address and holding its
per-share bearer token — so a projects service that browses 3000 of
them needed 3000 addresses and 3000 credentials. `flint-hub-gateway`
is one door in front of all of them.

### Added — flint-hub-gateway

- **One addressable door for every hub's file API**, off by default
  (`gateway.enabled`). It ships **inside the `flint-lite-operator`
  image** — same crate, same build, a different `command` — so
  enabling it pulls no new image and there is no second thing to
  publish, scan and keep in step.

- **One credential instead of one per project.** Each share's token is
  `HMAC-SHA256(root, endpoint:bucket:keyPrefix:version)`, so a single
  root key derives every hub's credential and there is nothing to store
  or fan out. Whoever provisions a share writes the same value into
  that share's Secret; `flint-hub-gateway --derive-for <ns>/<name>`
  reads the CR and prints what the serving gateway will compute, so
  there is one implementation and not two. Revoke one project by
  bumping its `chert.us/api-token-version` annotation.

- **A project may have several volumes.** Addressed as
  `/v1/projects/<id>/volumes/<v>/files*`, resolved from
  `chert.us/project-id` + `chert.us/volume-id`. Nothing in the operator
  reads the project id — uniqueness keys on the bucket prefix subtree —
  so N hubs per project was always legal and is now addressable. A bare
  path on a multi-volume project answers **409 naming the choice**,
  never a silent pick.

- **`/status` is unreachable through it, by construction.** The hub
  serves an unauthenticated `/status` on the same listener as the file
  API — tier recovery point, epoch holder, lease list, lifecycle phase.
  The gateway's verb table is a closed enum whose upstream path is a
  `&'static str`, so no caller byte reaches the path and no request
  shape — including handwritten `..` traversal that `reqwest`
  normalises away — can reach it.

- **RBAC is `get,list,watch,patch` on flintshares and nothing else.**
  No Secrets, which is the point: the workspace namespaces hold every
  tenant's S3 credentials beside the per-share API tokens. No `create`
  (provisioning stays the front door's decision), no `delete`, no
  `update`.

- **`POST …/wake`** returns a mountable `{address, serverId}` and
  **re-stamps on every call — it is the keepalive**. The idle ladder
  suspends when the wake annotation is stale AND the hub's own activity
  clock is quiet, and **an agent holding an NFS mount while computing
  in memory trips both**. A suspended share under a `hard` mount blocks
  in uninterruptible sleep and nothing wakes it, because an NFS client
  cannot write a Kubernetes annotation. Pair with
  `idle.suspendWithSessions: false`, which is opt-in — the default
  suspends even while a client holds a lease.

- **`?wake=false` for fleet crawls.** A projects service iterating
  every project must not start 2700 parked hubs, each `Hibernated` one
  a full DR import. It refuses with `503 Parked` and no `Retry-After`,
  in under a second, stamping nothing. A typo is a `400`, never a
  default. `GET …/volumes` touches no hub at all and reports `serving`
  per volume.

- **Bodies stream, in both directions.** Measured through a 128Mi
  container: a 256 MiB round trip moved peak RSS from 10 MiB to 12 MiB,
  byte-identical, with the checksum as the guard that anything moved at
  all. A cold read relays the hub's `503` **with its `Retry-After`
  intact** rather than substituting a bare 502 at the proxy's own
  deadline — a download waits the hub's `hydrateWaitSecs` plus a
  margin, because the two budgets otherwise race and default to the
  same 30s.

### Added — operator

- **`status.apiEndpoint`: an addressable door for the hub's 8080.** A
  per-share **headless** Service (`clusterIP: None`), because 3000
  routable Services cannot be guarded and would exhaust the service
  CIDR. Exposure is concentrated in the one gateway instead.

- **A conflict loser is told who won.** `status.conflictWith` carries
  `{namespace, name, prefix, relation, subPath}` and a `CONFLICT`
  printer column — machine-readable, instead of a sentence to regex out
  of a condition message. The address is published **only when the
  winner is in the same namespace**, since handing out a mount target
  across namespaces would answer a typo'd prefix with a pointer at
  another tenant's live data.

- **`/status` now says whether the file API is actually serving.** A
  `fileApi.enabled: true` share whose token Secret uses the wrong KEY
  produced a hub indistinguishable from a healthy one: the route table
  is never assembled, so every `/files*` call answers **404, not 401**,
  while `/status` answers 200 on the same socket and the pod is Ready.
  `fileApi.routesMounted` distinguishes the three cases, and absent
  still means "never asked for".

### Fixed

- **The hub's phase gate answered strangers before auth ran.** The gate
  composed ahead of authentication, and it rejects with a 503 whose
  body NAMES the phase — so anyone who could reach the port learned
  `Starting`, `ClaimingEpoch`, `Importing`, `Reconciling` or `Draining`
  without a credential, and the `Retry-After` confirmed the gate had
  fired even when the body did not. Those are exactly the phases that
  say a share is mid-DR-import or mid-drain. Auth runs first now; a
  valid token still gets the 503 and the `Retry-After`, which is the
  whole value of the gate.

- **`.flint/` was reserved only at depth 1, not throughout the tree.**
  Flush and import both tested only the first path component, so
  `nested/.flint/epoch` read as an ordinary client file in both
  directions. Reachable when one share's prefix is an ancestor of
  another's — the case the store-side epoch **cannot** fence, because
  it keys on the exact prefix string so `t/` and `t/sub/` never contend
  — and then import materializes the inner share's live control objects
  as client files, and flush publishes them back over that share's live
  epoch cell. Neither side ever errored. Reserved at every depth now;
  nothing legitimate is refused.

- **`networkPolicy.apiClientSelectors` had never produced a valid
  peer.** One `nindent` short, and it failed in two shapes: two keys
  (the shape a real front door needs) aborted `helm template`
  outright, while one key — the shape the operator guide documented —
  rendered *successfully* as `{podSelector: null, matchLabels: {…}}`,
  which is not a NetworkPolicyPeer. An empty podSelector selects every
  pod in the namespace and the stray `matchLabels` is ignored, so the
  rule admitted something nobody wrote and helm exited 0. Any claim
  that a browse front door was admitted to a hub's 8080 by selectors
  was false in the field.

### Security

- Eight kubeconfigs are no longer tracked, and internal hostnames are
  gone from the tree. This repository is public.

### Upgrading

- **⚠ CRD schema version 4 → 6.** The self-bootstrap refuses to
  downgrade a newer schema, so a mixed fleet is safe, but a 1.34.0
  operator does not know `status.conflictWith` or `status.apiEndpoint`.
- The gateway is **off by default**; nothing changes for an install
  that does not set `gateway.enabled`.
- Enabling `networkPolicy` admits the gateway to the hubs' 8080
  automatically. That peer fails **closed** — a wrong selector times
  out every file request while the policy still reads correctly — so
  it is now asserted against an enforcing CNI rather than only
  rendered.

## [1.34.0] - 2026-08-20

The disk-sizing release. **This section was reconstructed after the
fact**: 1.34.0 was tagged and published without a changelog entry, and
the release policy requires one because the GitHub release notes
mirror it verbatim. The content below comes from the chart's own image
notes, written at the time.

### Added

- **`persistence.autoExpand`** grows a share's claim from what the
  bucket actually holds. The hub publishes the project's
  `logicalBytes` and `largestObjectBytes`; the operator sizes against
  them (`bufferPercent` default 100, `maxSize` required). Growth is an
  in-place expansion — same PVC, no data movement, no outage. **The
  operator still does not write spec**: the target rides an annotation
  recording the `persistence.size` it came from, so editing size always
  wins. ⚠ Needs a StorageClass with `allowVolumeExpansion: true`, or
  the API server refuses and the share reports `ExpansionRefused`.
- **`persistence.reprovisionOnShrink`** honours a smaller size by
  rebuilding the disk: verify the bucket can restore the tree, release
  the claim, create a new one, import. Refused for a share with no
  bucket (its PVC is the only copy) and for an adopted `existingClaim`.
  New `Reprovisioning` phase; costs a wake, so a fresh `serverId` and
  every client remounts. Deliberately **not** abortable by
  `requested-at` — a rebuild was asked for explicitly.
- The two cannot fight: a shrink that `autoExpand` would simply grow
  back is refused with its reason, rather than spending an outage and a
  DR import to end up where it started.

### Fixed

- **⚠ A shipped bug: an object larger than the PVC minus its reserve
  hung the read FOREVER.** The demand hydration lane could not tell "no
  room now" from "no room ever" and treated the first as wait — but
  eviction reclaims only what is already local, so that wait could
  never end. The marker stayed set, every content lane answered
  `NFS4ERR_DELAY`, and a hard mount hung with no error, no counter and
  no condition. Now `NOSPC` at request time, counted, and surfaced as a
  `HydrationUnblocked` condition naming the size to raise the claim
  past.
- The operator read the hub's tier gauges from the **wrong path** (top
  level, not under `tier`). With `#[serde(default)]` a wrong path
  parses cleanly and yields `None` forever, so `HydrationUnblocked`
  reported a vacuous `True` and `autoExpand` would have shipped inert.

### Upgrading

- **⚠ CRD schema version 2 → 4.** A 1.33.0 operator does not know the
  `Reprovisioning` phase, and `status.phase` is a schema enum.

## [1.33.0] - 2026-08-20

The fleet-survival release. The flint-lite operator can now hold its
stated design target — 3000 `FlintShare`s with ~300 live hubs — which
it demonstrably could not before. Every claim below was measured on a
real cluster, and the two that could not be measured cleanly are named
as such rather than quoted.

### Fixed — the operator OOMKilled at fleet scale

- **At 3000 shares both operator replicas were `OOMKilled`** (exit 137)
  against the 256Mi limit, 8 restarts each and still climbing 26 minutes
  in, having brought up 131 of 300 hubs. The fleet **never converged**,
  because the CrashLoop re-enters the same herd.

  The cause was one unset knob: the controller's reconcile concurrency
  is `Config::default()`, which is `0` — documented as UNBOUNDED — and
  this binary never overrode it. A cold start therefore admitted ~3000
  simultaneous reconciles, each snapshotting the whole fleet: ~2–3 GB of
  transient allocation.

  Capped at 32 with a 250 ms debounce. Same cluster, same fleet: **0
  restarts, 49–53 MiB, 300 of 300 hubs, converged in 1389s.**

### Changed — arbitration stops being the dominant CPU term

- `conflict::admit` is O(rank²) and ran on **every reconcile**,
  re-deriving an answer that only changes when the fleet changes.
  Measured at N=3000: **13.5 ms** for the median share, **52.6 ms** for
  the newest, so a full fleet pass was **~47 seconds of CPU** — 0.16 of
  a core steady against a chart request of `50m`, and 3.1 cores at the
  fastest legal requeue setting.

  Replaced by a table built once per fleet change: **~2.5 ms for the
  whole fleet, 18,516×.**

  **A note for anyone reimplementing this: a `BTreeSet` successor lookup
  is wrong.** Sibling prefixes are incomparable, so several descendants
  of one prefix are admitted together — and `admit` names the **oldest**
  overlap while a successor lookup names the **lexicographically
  first**. The winner is published in the rejection message, so naming
  the wrong one is a user-visible lie. The index takes the minimum age
  rank over the descendant range.

### Fixed — the operator triggered itself

- Two condition **messages** embedded a live seconds counter, so
  `status` changed on nearly every reconcile, which fired the operator's
  own FlintShare watch, which scheduled another reconcile. Gain is
  `1/(1 − min(1, d))` for a reconcile of `d` seconds: **non-terminating
  once a reconcile takes a second**, and invisible at the four-share
  scale every prior drill ran at.

### Changed — a parked share now costs approximately nothing

- Measured before: 3000 shares with 300 live produced **~99 apiserver
  writes/s with nothing changing** (11.83 flintshare applies + 87.15
  child-object applies), most of it 2700 parked shares re-applying four
  identical objects on a timer.

  Parked shares now re-check when their next ladder rung is **near**
  rather than every 300s (clamping the raw threshold capped at 300s, so
  `hibernateAfterSecs: 86400` meant 288 wakeups a day to say "not yet"
  287 times), and skip the applies while a render-hash stamp matches.

  Measured after, 3000 parked shares settled: **0.006–0.024 flintshare
  writes/s and ~0.22/s child objects**, operator at **1m CPU / 77 MiB**.

  **A stale stamp still forces a full apply.** This operator is
  level-triggered — its correctness argument is that it re-asserts
  desired state regardless of what it believes — and a hash cannot see a
  hand-edited ConfigMap or a stripped label. The stamp carries a
  timestamp, and a stale (or future-dated) one re-applies everything.

### Changed — hubs now request resources, and that is visible

- A hub with no `spec.resources` rendered `resources: None` and ran
  **BestEffort**: the scheduler saw a zero-cost pod, packed by pod count
  alone, and every hub was first out under node memory pressure. Hubs
  now default to **100m / 128Mi, requests only, no limits** (a hub is a
  filesystem server whose working set belongs to the caller; a limit
  makes it killable mid-operation).

  **⚠ Plan for it.** 300 live hubs now ask for **30 vCPU**. On a cluster
  that cannot supply it they sit `Unschedulable` instead of silently
  oversubscribing — which is the point, but it is a change in what a
  fleet requires. Measured directly: 162 of 300 pods `Insufficient cpu`
  on a 16-vCPU rig.

- The operator is sized to `500m` / `128Mi` request with a **512Mi**
  limit and **no CPU limit** — reconcile wall time is the denominator of
  the self-trigger amplification above, so throttling the operator
  pushes in exactly the wrong direction. 512Mi is ~5.8× the worst
  measured spike (a watch relist briefly holds the store twice: ~88 MiB
  at 3000 shares).

### Not changed, deliberately

- **The epoch lease stays at 10s × 6 (60s).** `30 × 4` was implemented
  and reverted before release: it is a third of the PUTs for the same
  failure tolerance, but it **doubles takeover latency after an unclean
  death**, and nothing had measured it on a cluster. The last real
  number for a foreign takeover is 80s at 10 × 6; there is no matching
  one for 30 × 4. A timing change to the fencing lease should not ship
  on a unit test. Both remain per-share knobs.

### Verification

1704 tests on macOS, **1712 on real Linux**. Two rig runs on real
clusters (~$2.10 total, both torn down).

**Stated plainly: two things are not measured.** S7 has not been
re-measured against a converged fleet *with* live shares — the
parked-only experiment isolates the term but is not the mixed steady
state. And real exponential backoff (`error_policy` returns a flat 30s
under a doc comment claiming otherwise) is **not built**: a fleet that
cannot converge still pays 15s requeues forever, which is exactly what
made one rig run void.

## [1.32.0] - 2026-08-20

The cold-read-guard release. One shipped bug, found while validating
1.31.0 on a real cluster, plus two documentation defects
that between them stopped a new user mounting a share at all. The
validation run that found it also passed all seven of its own legs
against 1.31.0 — the three fixes that release shipped are now
cluster-proven, not just unit-proven.

### Fixed — a cold read failed its own guard

- **After a hibernate/DR wake, the first `GET` of every file answered
  409.** The download's terminal check refuses when the file's `change`
  attribute moved under the read. That is how a rename-over is caught,
  and it is worth keeping: a caller handed the new file's bytes under
  the old file's `ETag` has been given the wrong object.

  But the tier REWRITES THE LOCAL INODE when it hydrates a stub — a
  pwrite into the marker inode, which `hubfs::render_etag` already
  documents for the `If-Match` case — so on a cold file the hub's own
  hydration moved `change` and the read failed its own guard.

  Measured on a real cluster after a hibernate that deleted the PVC:
  13 of 13 files answered 409 on first touch and 200 on the immediate
  retry. Every caller paid two round trips for bytes that were never in
  doubt, and a caller that did not retry saw a cold project as broken.

  On the streaming path it was worse. Past a committed `200` the
  mismatch cannot be a clean 409 any more, so it poisoned the body
  instead — a reset connection on a file nothing had touched.

  The hydration is now forced with a one-byte probe, parked on exactly
  as the read loop would, BEFORE the guard's baseline is taken. A
  replacement landing in that window is still caught: `fileid` and the
  logical size must both survive it, which a rename-over or a resize
  does not. The `ETag` published is the post-hydration one, because the
  pre-hydration tag names bytes the caller did not receive and would
  412 on their next `If-Match` for no reason they could see.

  Re-proven on the same cluster, same corpus, same hibernate: 13 of 13
  files 200 on first touch, all byte-identical, with `stubsCreated: 13`
  in `/status` confirming the tree really was cold.

### Changed — success is no longer reported under an `error` key

- `POST /files/folder` answered `{"error":"created"}` on a 201, and
  `PUT` / `DELETE` / `POST /files/move` did the same with their own
  words. Success came back through the error body because both shared
  one helper. Anything scanning for `error` to detect failure read every
  successful mutation as a failure.

  They now answer `{"status":"created"|"written"|"removed"|"moved"}`.
  **This is a wire-format change** on the four mutating routes; the
  status codes are unchanged.

### Fixed — neither documented mount command worked

- The operator chart's `NOTES.txt` told users to mount
  `<address>:/data/exports`. That is a path INSIDE the container, and
  the server refuses it with `NFS4ERR_NOENT`. The export is the server
  root.
- The operator guide told users to mount `<status.address>:/`. That
  expands to `host:2049:/`, which `mount` refuses outright.

  Both now show the form that works, and that also survives a
  `spec.service.advertiseAddress` on a port other than 2049 — the host
  before the colon, the port in `-o port=`.

- The operator guide never named the keys `credentialsSecretRef` must
  carry. They are loaded with `envFrom`, so they must be
  `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` verbatim. Anything else
  leaves the SDK with no credentials at all; it then falls back to the
  instance role, and where IMDS is unreachable from pods that surfaces
  as a startup crash loop reading `bucket <name> unreachable: dispatch
  failure` — which names the bucket rather than the cause.

### Known gaps (unchanged, stated so they are not rediscovered)

- `streamThresholdBytes` has no `FlintShare` field, so operator-managed
  shares take the 8 MiB default. (This entry used to say it was
  "settable in `flint-lite-chart`". It was not: `values.yaml` documented
  the knob and `_helpers.tpl` never emitted the key, so chart installs
  took the default too. Believing the chart half worked is what talked
  us out of adding the CRD field. The chart half is fixed; the
  `FlintShare` field is still owed.)
- The write reserve (`admit_bytes` reading a stale gauge with no
  in-flight accounting) is still open.

### Verification

1691 tests on macOS, **1699 on real Linux**, zero failures. The
cold-read fix was re-run with `hydration_is_benign` reverted to the old
always-refuse behaviour and its test fails first.

## [1.31.0] - 2026-08-20

The drill-fix release. Three shipped bugs, all found by the flint-lite
real-cluster drill against real S3, plus a memory fix that matters once
hubs are 1:1 with projects. Every fix here was checked against its own
absence: each regression test was re-run with its fix reverted and
confirmed to fail first.

### Fixed — a stale device number silently emptied the manifest

- **Generation rows are keyed `(dev, ino)`, and `dev` is stable only by
  luck.** A CSI restage can hand the volume back on a different device
  minor. When it moved, every row still LOADED — so this never looked
  like data loss — but none of them matched what the tree walk found, so
  `manifest::build` counted every file as `beyond_rpo`, dropped it from
  `entries`, and the barrier published that manifest over the good one.

  Measured on a real cluster: `dev` moved 66311 → 66312 and
  `tenant-a/.flint/manifest` went from **7919 bytes and 37 entries to
  534 bytes and 4 entries** — one directory and three symlinks, not a
  single entry carrying an S3 key — while all 33 data objects sat intact
  in the bucket, no longer named by it. A share created fresh for the
  drill wrote a literally empty `{"entries":[]}` one second after its
  first restart. Proof it is the device and not the inode: `a5-probe.bin`
  has the *same* inode in the row and the live file.

  It never healed on its own — `dirtyFiles` is 0, so nothing republishes.
  Rewriting one file by hand moved `beyondRpo` 33 → 32 and left a second
  row for it, then it froze.

  The manifest is the sole input to manifest-first cold import, and
  `mode`, `uid`, `gid`, `mtime` and symlink targets live **only** there —
  the foreign-key sweep can recover bytes but not those. What kept the
  drill from losing them is that `rpoClean` also goes permanently false,
  so `HibernateDeferred` refused to reclaim the PVC.

  Startup now re-homes rows to the export root's live `st_dev`. The prune
  is not optional: deletes match on `dev` too, so a file removed during a
  drifted boot leaves its row behind, and re-homing alone would let it
  collide with a REUSED inode and claim another file's object. A row
  survives only if its inode is still live under the export root.

### Fixed — the clean epoch release was never issued

- **`is_fenced()` meant two opposite things** — "a rival deposed us" and
  "we closed the barrier on our own way out" — and the clean shutdown
  sets it one line before calling `release()`. So `store.epoch_release()`
  was never called on any clean shutdown, ever; the cell stayed HELD and
  the next hub waited out `heartbeat × lease_misses` instead of claiming
  instantly.

  Deterministic, 3/3 on hubs 10–12s old, proved by the ABSENCE of the
  inner branch's own warning, and corroborated twice: B7 measured **79s
  versus 13s** for an identity-changing wake, and E5 saw a 79s takeover
  after a demonstrably clean shutdown. That is the whole hibernate-wake
  path, since hibernate destroys the PVC and with it the `serverId`.

  The guard now records WHY it was fenced. Note the CAS was always the
  real arbiter — a deposed hub's release 412s because the token rotates
  on every renewal — so the pre-check bought nothing and cost every
  hibernate-wake about 66 seconds.

### Fixed — expired client leases were only reaped by inbound traffic

- **`nfs.activeLeases` is a raw `leases.len()`, and the only production
  caller of `cleanup_expired()` was the top of every COMPOUND.** That is
  inbound-driven, so it cannot reap the one case that matters: a volume
  whose only client is gone or partitioned sends nothing.

  The periodic sweep looked like it covered this and did not — it retires
  LAYOUT GRANT ROWS, and standalone (flint-lite) turns layouts off
  entirely, so in that posture it swept nothing at all.

  Measured under a real `iptables` partition: `activeLeases` held at **1
  for 770 seconds** against a 90-second lease, then dropped to 0 the
  instant a single file-API compound arrived, and the share suspended
  208s later — so the ladder was working throughout and the stale lease
  was the only thing pinning it. With `suspendWithSessions: false` a
  partitioned agent fleet would pin its share awake permanently.

  The courtesy-release pass now runs on both the COMPOUND path and each
  sweep tick, so the dead client's locks, sessions, stateids and
  delegations are released too rather than just the gauge being fixed.

### Changed — downloads above 8 MiB stream instead of buffering

- **Buffering every response body bounded hub memory by the DOWNLOAD CAP,
  which defaults to 5 GiB.** A 512 MiB request took `VmHWM` from 30 MB to
  541 MiB, and the same GET under a 256Mi limit was OOM-killed — which
  takes the NFS export down with it, because one process serves both.
  Hubs are 1:1 with projects, so that was a per-project cost across the
  fleet.

  Downloads now split at `streamThresholdBytes` (8 MiB). At or below it
  nothing changes: the body is buffered whole, so the status code and
  `Content-Length` are decided with every byte in hand and a shrink or
  rename-over mid-read is refused as a clean 409 before any byte ships.
  Above it the body streams and memory is O(chunk) whatever the file size.

  What streaming gives up is stated plainly: the status line ships before
  the last byte is read, so a mid-read change ends the stream with an
  error — a reset connection, never a clean short body under 200. The
  terminal re-stat that catches a rename-over still runs.

  Both the cap and the threshold are checked against the RANGE, not the
  file, so a small `Range` of a huge file keeps the buffered path.

### Known, and NOT fixed in this release

- **The write reserve is defeated by write speed.** A single 600 MiB PUT
  onto a volume with 539 MiB free returned `201 Created` and drove `df`
  to **0 bytes available** — the entire reserve consumed, with
  `nospcWriteRefusals` still 0. `admit_bytes` reads a gauge refreshed
  every 2 seconds and has no accounting for bytes already admitted but
  not yet landed; `admit_warm`, twenty lines below in the same file,
  already implements exactly that accounting and documents why. The hub
  self-healed here via publish-and-evict, but the reserve exists to keep
  the state database writable and it did not hold.

## [1.30.0] - 2026-08-19

### Fixed — an exclusion that could take a file out of service permanently

- **`tier::gate::exclude` had no deadline, and gave up nothing when it
  hung.** It set `excluded = true` and THEN waited for `in_flight` to
  reach zero with no bound, so one write syscall stuck in D-state left
  the file refusing every entrant — with no `ExclusionGuard` yet in
  existence for a `Drop` to clear. The gate is a process-local map with
  no release path and no operator surface, so the state had exactly one
  remedy: restart the hub. F33's watchdog does not cover it either —
  that probes the backing store, and this wedge happens on a healthy
  disk. Reachable today through eviction and hydration, the only two
  callers.

  `exclude` now takes a deadline (30s, generous because it waits out
  in-flight syscalls on ONE file) and returns `Option`. **There is
  deliberately no unbounded form left.** On the give-up path it clears
  the flag and notifies before returning, which is the part that
  matters and is mutation-verified: leaving the flag standing
  reproduces the original wedge exactly, and the test says so. Both
  callers already had the vocabulary for "not now" — eviction refuses
  `Busy` and retries next tick, hydration falls into its existing
  backoff — so an unrecoverable wedge becomes an ordinary retry.
- A `gate_exclude_timeouts` meter counter, bumped inside the gate so no
  future caller can forget it. The gate is otherwise uninstrumented;
  this is the only signal that a file's writes are not draining, and
  without it the caller's retry hides the symptom entirely.

### Added — conditional requests on the hub's file API

- **Every object now carries an `ETag`**, on downloads, on upload
  responses, and on every listing entry. It renders the fattr4 CHANGE
  attribute together with the fileid, which makes it the SAME validator
  a mounted client uses to order its cache: an entity-tag held by a UI
  and a change value held by a mounted process name one version of one
  file rather than two schemes that happen to agree. Listings carry it
  so a caller can browse a directory and write conditionally afterwards
  without re-reading each file.
- **`If-Match` on PUT / DELETE / move becomes a VERIFY (RFC 5661
  §18.30) inside the same compound as the RENAME or REMOVE it guards.**
  A compound stops at its first error, so a file that changed under the
  caller is never replaced: 412, and the write is refused whole. Before
  this, two PUTs to one path both answered 201 and one was discarded
  with nothing anywhere recording it — the lost-update half of the bug
  whose interleaving half was fixed in 1.29.0 by giving each upload its
  own temp name. A refused upload takes its temp with it.
- **`If-None-Match: *` is create-if-absent; `If-None-Match` on a GET
  revalidates to 304.** On an evicted file that 304 is the difference
  between a header and real, billed S3 egress, because revalidation
  answers before hydration is triggered.
- Entity-tags this server did not mint are refused with 400 rather than
  412, so a caller with a bug learns it instead of retrying forever.
  Weak validators are refused on writes (`If-Match` is defined on strong
  comparison); a multi-tag `If-Match` is refused rather than reduced to
  its first element, which would report a check that never ran.

  **What this is NOT is a lock, and the docs say so where a caller will
  read it.** An NFS compound is explicitly not atomic, so a writer on
  the mount can still land between the VERIFY and the mutation. This
  closes the lost update between API callers — two browser tabs, a
  retried upload, two agents on one project — which is the race this
  surface actually runs into. It is not a degraded imitation of an
  object store's compare-and-swap: it is exactly the strength of NFS's
  own optimistic concurrency control, which the HTTP door was alone in
  not exposing. `If-None-Match: *` is weaker still — NFS has no
  operation that fails a compound BECAUSE a name resolved, so it is a
  stat with a race window, documented as such.

  **A concurrency drill measures the guarantee rather than asserting
  it, and it rewrote what the docs claim — three times.** Eight writers
  doing read-modify-write against one file, 200 appends. The
  unconditional control loses 168-174 every time. `If-Match` loses
  **32-66 on an idle machine and 90-102 under CPU load**: a benefit
  ranging from 5x down to under 2x, and a residual from 16% to 51%.

  The first figure published here came from a SINGLE sample and read
  "5x, 16% residual". Repeating it gave a range. Repeating it under load
  gave a much worse one, and explained the spread: a COMPOUND is not
  atomic, and **CPU contention widens the server-internal VERIFY→RENAME
  gap by descheduling a task inside it** — so the guard is weakest
  exactly when concurrent writers are most likely, which is the opposite
  of the comforting assumption. The front-door contract now says to size
  expectations from the loaded number.

  The test asserts DIRECTION only. Every fixed ratio tried — 3x, then
  2x — was flaky at about 1 in 5, because the benefit is not a constant;
  encoding one load's ratio as a threshold is a lie the suite tells
  intermittently. An earlier version of the leg
  asserted zero loss and failed; the leg was wrong, not the code, and
  the front-door contract now publishes the measured residual so nobody
  builds a multi-user editor on top of a safety net believing it is a
  serialiser. The drill's leg 1 is an anti-vacuity control that proves
  the storm actually races before leg 2 claims credit for surviving it.

  Two defects the drill found on the way, both real and both fixed
  here: a download's `ETag` came from the opening stat while its bytes
  came from per-chunk LOOKUPs, so a rename-over mid-read shipped one
  file's bytes under another file's validator (now re-stat'd and 409'd);
  and `Stale`/`FhExpired` answered `500`, which under concurrent writers
  is ordinary and retryable — a conditioned mutation now answers `412`
  like any other "the object you named is not the object here", and a
  racing read answers `409`, so callers meet one contract instead of an
  unexplained server error the first time two tabs save at once.

  Two things the drill ruled OUT, recorded so they are not re-chased:
  making the change counter a global sequence fixes nothing (tried
  against the failing leg, no effect, reverted), and moving the VERIFY
  adjacent to the RENAME with LOOKUPP does not work at all — the
  filehandle it yields is not one RENAME accepts, and every conditional
  write answered STALE.

  Nineteen tests, four of which drive the fs layer directly rather than
  HTTP. That is deliberate: the upload handler pre-checks a precondition
  with a stat before writing a temp, and that shortcut alone satisfies
  every HTTP-level test — delete the VERIFY from the compound and they
  all still pass while the guarantee is gone. Verified by mutation:
  removing the VERIFY fails 4 tests, and dropping just the fileid half
  of the tag (which is what catches a rename-over onto a fresh inode)
  fails 1.
- **The front-door contract now states what a caller owes**
  (`docs/flint-lite-operator.md`): send `If-Match` and handle 412 by
  re-reading, treat `If-None-Match: *` as a check rather than a lock,
  and know that a 304 is still activity — a UI revalidating on a timer
  pins a project awake exactly as re-downloading does. Written where
  ensure-live and keepalive already live, because the front door is a
  web service handling untrusted input and two tabs on one project is
  its ordinary case, not its exotic one.
- **Fixed a pre-existing ~1-in-5 flake across the tier test rigs.** The
  capture pending queue is process-global and `durable::drain_pending`
  takes ALL of it into whichever backend called, so two tier tests
  running in parallel stole each other's marks and the loser found its
  own files missing from its own backend. The tests already guarded the
  case where another test's notes land here; the inverse was never
  covered. All four rigs (import, hydrate, evict, flush) now hold a
  `capture::test_exclusive()` guard from construction to drop, covering
  queue AND drain as one critical section — serialising only the drain
  leaves the theft window open. Costs ~13s of suite time and buys a gate
  that means something: 0 occurrences in 34 runs, against roughly 1 in 5
  before.
- The delete drill is `#[cfg(target_os = "linux")]`. On macOS racing
  `remove_file` against one path reports success to several callers at
  once — harness, not server; the identical drill on Linux yields
  exactly one winner every round, verified before gating it. The
  macOS-suite-is-not-the-suite rule earned its keep twice in this
  change.
- Documented one behaviour that is otherwise unexplainable from the
  outside: on a TIERED share an entity-tag changes when a file is
  evicted or hydrated, because both rewrite the local inode and the tag
  derives from its change attribute. It fails closed (re-read, never a
  lost edit) and a tier-less share is exact, but a caller seeing a lone
  412 must not read it as evidence of a concurrent editor.

## [1.29.0] - 2026-08-19

### Fixed — four defects found by designing the cluster drill

- **Both charts' default-deny NetworkPolicies FELL OPEN.** Per the
  NetworkPolicy API an ingress rule whose `from` is empty or missing
  matches ALL sources; both charts rendered `from: []` under a comment
  claiming it "admits NOTHING". Enabling the policy without setting a
  client list published 2049 and the read-write file API to the entire
  cluster, while reading as protection. Rules are now omitted entirely
  unless they have a peer — a policy with no rules denies everything.
- **Every operator Event was refused 403, silently.** kube-runtime's
  Recorder publishes `events.k8s.io/v1` and the chart granted only the
  core group. Publishing is best-effort by design so a lost event never
  fails a reconcile, which is exactly why nothing noticed:
  `AdoptionBlocked`, `ReclaimRefused`, `IdleSuspended`, `Woken`,
  `CredentialsMissing` — all dropped, while the docs told operators to
  read them.
- **Two concurrent PUTs to one path corrupted the file.** The upload
  temp name was keyed on the process id, and one hub serves every
  request for a share — so both uploads opened the same temp file,
  interleaved their bytes into it, and each renamed it over the target.
  Both callers were told 201 Created. A UI retrying a slow upload is
  enough to trigger it.
- **`suspendWithSessions` was documented inverted.** The CRD said to
  "set it" to refuse suspending under a live mount; the code arms the
  guard on `false`. Anyone following the documentation got a share that
  suspends out from under its own mount.


### Added

- **The front-door contract** (`docs/flint-lite-operator.md`): the
  deterministic share name (`fs-<project-id>`) that makes ensure-live
  idempotent across racing replicas, the `chert.us/project-id` label
  and its PROJECT printer column, the ensure-live loop, mandatory
  keepalive, and how to answer "why did my project suspend". Plus a
  narrow `frontDoor` ClusterRole (off by default): get/list/watch/
  create/patch on flintshares and nothing else — no delete, no pods,
  no PVCs, no secrets — with read-only access to the operator's
  leader-election Lease, which is the only way to tell "this share is
  waking" from "no operator is running, so nothing will ever happen".
- **`status.serverId`**, mirrored from the hub's `/status` (which now
  publishes `serverId` and `podName`). A change means the share came
  back on a fresh PVC and every stateid a client still holds is stale:
  a front door that records it with a brokered mount can tell "the hub
  bounced, carry on" from "remount before trusting that handle". The
  operator carries the last known value forward rather than blanking it
  on a pass that made no round trip.
- **`chert.us/wake-intent: warm|cold` is now wired**, having been a
  parsed-but-inert annotation a front door might reasonably have
  started writing. It overrides `hydrateWarmAfterImport` for exactly
  one boot — what the front door knows and the operator cannot, namely
  whether a person is about to open the project — and is consumed once
  the hub is serving. An unrecognised value reads as no intent rather
  than as `cold`; guessing "do less" on a typo would surface only as a
  slow project.
- **Operator high availability**: two replicas by default, one a warm
  standby, with a PodDisruptionBudget and soft anti-affinity. Wake is
  level-triggered and only the operator writes the annotation the
  render keys on, so while no operator reconciles, no share in the
  cluster can be woken — the whole wake path used to ride on one pod's
  node. Leader election already gated the reconcile itself, so the
  standby costs a lease renewal. `replicas: 1` restores the old
  posture; the chart refuses `replicas > 1` with leader election off.
- **`spec.service.advertiseAddress` on FlintShare**: what `status.address`
  should say, verbatim. It is the only way a consumer OUTSIDE the
  cluster gets a mountable address — every derived value is
  in-cluster-only except a LoadBalancer's ingress, and NodePort is the
  quiet trap: it returns the `.svc` DNS name rather than a node
  address, so a foreign client reads the address, mounts it, and fails
  on a name it cannot resolve. Admission requires an explicit port,
  because an NFS client handed a bare host silently uses 2049. IPv6
  must be bracketed. The Service itself is untouched — this changes
  only what is advertised, so the in-cluster path is unchanged.
- **`networkPolicy` in the flint-lite and flint-lite-operator charts**:
  default-deny ingress with explicit holes. Off by default (an empty
  client list breaks every mount, and only the cluster's operator knows
  its node CIDRs) and it needs a CNI that enforces NetworkPolicy. The
  operator chart also renders a no-ingress policy for the operator pod,
  which serves nothing at all. Note the shape: a NetworkPolicy covers
  only its own namespace, so `networkPolicy.hubNamespaces` lists the
  namespaces to render a hub policy into — a share in an unlisted
  namespace is unprotected and nothing detects that.

### Changed

- **A boot-only setting no longer forces a rollout.** The pod-template
  checksum is computed over the config with `hydrateWarmAfterImport`
  stripped: the warm fill runs during import and never again, so a hub
  that is already serving gains nothing from a restart that changes it
  — while the restart costs mounted clients a ~90s grace window. Without
  this, consuming `wake-intent` would roll the hub minutes after it
  woke, hanging the agent the wake was for.
- **The Secret watch is label-selected** (`chert.us/credentials`).
  Unselected, it held every Secret in the cluster in the operator's
  memory — service-account tokens, other tenants' credentials — to
  notice changes in the few a FlintShare names. A missing label is not
  a correctness problem: the checksum comes from a direct `get` during
  reconcile, so a rotation still rolls the hub on the next periodic
  pass. Shares report `CredentialsWatched: false` and say how to fix it.
- **`poll_hub` no longer lists every pod in the namespace.** It runs
  once per poll per share, so at fleet scale it is the dominant
  API-server term, and in a namespace holding many shares each poll
  paged in every other share's pods to discard them client-side. The
  selector comes from the Deployment rather than from the share's
  labels, because those differ for an adopted share and a Deployment's
  selector is immutable.
- **The MDS gRPC control plane no longer starts in `mode: standalone`.**
  It binds `0.0.0.0:50051`, carries `DeleteVolume`, and is
  unauthenticated unless `FLINT_PNFS_CONTROL_TOKEN` is set — which
  nothing in the flint-lite charts sets. A standalone hub refuses
  `dataServers` by construction and has no CSI driver in front of it,
  so every verb on that port was either meaningless or destructive,
  reachable by any pod in the cluster, against a hub whose PVC may be
  the only copy of the data. pNFS deployments are unaffected: they keep
  the port, the bearer token, and the CSI chart's `flint-pnfs-control`
  NetworkPolicy.

### Fixed

- **`reclaim: Delete` no longer destroys an adopted PVC.**
  `spec.existingClaim` and `reclaim: Delete` are both the user's words
  and they contradict each other. Hibernation has always resolved that
  by refusing — "the operator did not create it and does not get to
  delete it" — while CR deletion resolved it by deleting and logging
  `adopted=true`, so one field meant two different things depending on
  the route that reached it. Adoption is the documented migration path
  off a helm release, so an adopted claim is evidence something else
  still believes it owns that data; refusing leaks a PVC, which is
  visible and removable with one command. Now refused in both paths,
  with a `ReclaimRefused` event.
- **A request stamp from the far future no longer pins a share awake.**
  `chert.us/requested-at` is clamped to "wanted right now" when it is
  in the future, which is the right reading of ordinary clock skew and
  the wrong one without a ceiling: a front door running an hour fast
  held the share up for an hour, reporting `requested 0s ago` every
  pass — indistinguishable from real demand, and logged nowhere. Past
  one full `suspendAfterSecs` ahead the stamp is discarded rather than
  clamped, the hub's own activity clock decides, and the operator warns
  and emits an `ImplausibleRequest` event naming the skew. Waking is
  unaffected: it is presence-only, so a skewed stamp still wakes a
  suspended share, which is the safe direction.
- **The crypto-provider guard now walks `[[bin]]`** instead of naming
  two files by hand. It covered 2 of the 9 binaries that build, so the
  guard's own rationale — "what shipped broken was a binary that never
  called it" — still described a gap it had: the next binary to grow a
  kube client would have shipped unchecked, which is exactly the shape
  of the 1.26.0/1.27.0 startup panic.

## [1.28.0] - 2026-08-19

### Added — the idle lifecycle and the hub's HTTP surface

- **`/status` on the hub**: the operator's answer to questions
  Kubernetes cannot answer — is anyone using this share, are its bytes
  safely in the bucket, is a DR import halfway through. Served on its
  own port, ClusterIP-only and deliberately NOT on the consumer-facing
  Service, which carries NFS and may be a LoadBalancer. **`rpoClean` is
  `null` for a share with no bucket, never `true`**: absence means "the
  question does not apply", and a controller reading it as "clean"
  would delete the only copy of the data.
- **The file API** (`spec.monitoring.fileApi`): browse and edit a
  share over HTTP without mounting it, dispatching NFS compounds
  in-process so the bytes are the same filesystem a kernel client sees.
  Bearer-token auth against an existing Secret; there is no
  token-optional mode for a surface that can rewrite every file. A
  symlink is returned as DATA and never followed (409), and writes
  during the post-restart grace window answer 503 with a `Retry-After`
  rather than failing opaquely.
- **The idle ladder** (`spec.idle`): a quiet share scales to zero and
  keeps its PVC (`IdleSuspended`); stamping `chert.us/requested-at`
  brings it back. Hibernation additionally deletes the PVC and is
  refused at admission without `spec.bucket`, because that PVC is then
  the only copy. **Suspending requires two independent signals to
  agree** — the front door's heartbeat is stale AND the hub's own
  activity clock says idle — and an unreachable hub is never treated as
  idle. State lives in CR *annotations*, not spec and not status: the
  reconciler is level-triggered and re-renders `replicas` on every
  pass, so a suspend recorded where the renderer does not read it is
  undone seconds later, forever.
- **`spec.idle.suspendWithSessions`**: refuse to suspend while a client
  still holds a lease. Off by default — an idle NFSv4 mount renews its
  lease forever, so defaulting it on would pin every mounted share
  awake, which is the state the ladder exists to end.
- **Manifest-first tier import**: a bucket whose manifest the hub
  cannot read is now REFUSED rather than imported as a flattened tree
  and then published back over the real one. Only the manifest carries
  directories, symlinks, modes and owners.

### Added — the flint-lite operator (`FlintShare`)

- **`chert.us/v1alpha1 FlintShare`** and `flint-lite-operator`: one
  custom resource per volume instead of one helm release per volume.
  The operator renders the same four objects the lite chart renders
  (ConfigMap, RWO PVC, Service, single-replica Recreate Deployment) —
  a golden test compares its output against a fixture regenerated from
  `helm template` by `scripts/check-render-parity.sh`, and the fixture
  records the chart's hash so a chart edit without a regenerated
  fixture fails the suite. New chart: `flint-lite-operator-chart`
  (RBAC, leader-election Lease, CRD bootstrap). Docs:
  `docs/flint-lite-operator.md`.
- **The tier knobs are schema**: `spec.settings` is an all-`Option`
  mirror of the server's `TierKnobs` with ZERO schema defaults, so a
  typo is refused at admission while an unset knob still takes the
  SERVER's default (a CRD default would be materialized into stored
  objects at admission — stale-values-by-construction). Parity with
  the server type is unit-tested in both directions. `TierConfig` is
  split into identity + `TierKnobs` (`#[serde(flatten)]`; the on-disk
  `tier:` block is unchanged).
- **Fleet uniqueness**, enforced by the controller because CEL cannot
  see other objects: at most one share per `(endpoint, bucket, prefix
  subtree)` across all namespaces, oldest wins, losers carry a
  `Conflict` condition and are scaled to zero. Unarbitrated duplicates
  are not merely wasteful — when one hub dies for a lease window the
  other TAKES OVER the prefix and serves that data at its own address.
- **Chart→CR adoption** (`spec.existingClaim`): the operator adopts an
  existing release's objects in place and holds `AdoptionBlocked`
  while any foreign pod still mounts the claim. RWO is node-granular,
  so a second Deployment can share a node with the first — two sqlite
  writers on one `state.db`, which the epoch provably cannot fence
  (both pods self-recognize as the holder).
- **The operator owns its CRD**: it server-side-applies its compiled-in
  copy at startup, guarded by a `chert.us/crd-schema-version`
  annotation so an old operator cannot stomp a newer schema. Helm never
  upgrades `crds/`, and a frozen structural schema silently prunes
  every knob added later.

### Fixed

- **⚠ The NFS server followed symlinks — a shipped credential-theft
  hole.** `ln -s /data/state/state.db s && cat s` through any mount
  read the hub's entire state database, and the IRSA token was equally
  reachable; the export root (`/data/exports`) and the server's own
  state (`/data/state`) are siblings, so a link out of the export
  landed on both. `CREATE` also truncated the link TARGET. Path
  resolution is now beneath the export root, and a symlink is data.
- **SEEK lied about evicted stubs**, so `cp --sparse` and `tar` copied
  a cold tiered file as zeros and reported success — wrong data, not an
  error.
- **A created-never-written file was invisible to the tier.** `touch
  .gitkeep` produced no capture note and no dirty row, so `rpoClean`
  read true with the file existing nowhere but the PVC. Hibernation
  would have deleted it permanently.
- **The idle ladder was evaluated every 300s regardless of
  `suspendAfterSecs`.** `Decision::Hold` fell through to the settled
  requeue, so a share set to suspend after 20s was recorded `Held` at
  "activity 0s ago" and not looked at again for five minutes. The
  decision function was pure and correct throughout — the defect was
  entirely in when it got called, which is why the unit suite could not
  see it and a real API server found it immediately. Each rung is now
  re-checked on its own knob, floored so a small threshold cannot
  become a poll per second and capped so arming the ladder never costs
  more than leaving it off.
- **Hibernation could act on another pod's answer.** `hibernatable()`
  authorised the PVC delete on `rpoClean` alone while `epoch.held` was
  parsed and unused. `rpoClean` describes A volume; it is an answer
  about THIS pod's volume only if this pod holds the tier epoch, and
  self-recognition is gated on the state directory's occupancy lock, so
  a second live process on the same PVC genuinely does not hold it.
- **`spec.idle.suspendWithSessions` was a knob nothing honoured**: the
  CRD advertised it and the decision implemented it, but the reconciler
  passed a hardcoded `None` for the session signal, so it could never
  fire. The hub had published `nfs.activeLeases` all along.
- **The foreign-key sweep moved out from behind the NFS listener**, so
  a large bucket no longer holds the export closed while it folds
  keys in. The eviction marker is now placed BEFORE the name is linked
  — a stub with rows but no marker reads as a 0-byte file, and its
  first small write publishes over the real S3 object under an
  `If-Match` that succeeds — placement is no-replace so a client's
  fresh bytes cannot be swapped for a stub, and the marker cycle is not
  bumped, which would storm every concurrent reader on a large bucket.
- **⚠ The CSI driver could not start in 1.26.0 or 1.27.0.**
  `csi-driver` panics on its second statement —
  `Client::try_default()` — with "Could not automatically determine the
  process-level CryptoProvider from Rustls crate features". rustls 0.23
  picks its provider from its own crate features and refuses to guess
  when several are enabled; until 1.26.0 only `ring` was in the tree,
  and the AWS SDK added for the S3 tier brought `aws-lc-rs` alongside
  it. Every binary that builds a kube client is affected (the driver in
  all modes, and the dashboard backend it hosts). **NOT affected**: the
  hub (`flint-pnfs-mds`) — it does not use kube, and the S3 tier passes
  its provider to the SDK explicitly rather than through the process
  default, which is why every tier drill and the real-S3 gate stayed
  green while this was broken. Fixed by installing the provider
  explicitly at the top of `main` (`install_crypto_provider()`), with a
  test that reads each binary's source and fails if one builds a kube
  client without installing it first.
- **flint-lite chart: a settings change now reaches the running hub.**
  The pod template gained a `checksum/config` annotation, so
  `helm upgrade` with changed `tier.settings` (or `logLevel`, or the
  prefix) rolls the Deployment. Before this, the ConfigMap updated and
  nothing else happened — the server parses `--config` once at boot and
  has no reload path, so `kubectl get cm` showed the new value while
  the hub kept the old one indefinitely.

## [1.27.0] - 2026-08-18

### Added — the cold-read release (flint-lite S3 tier, agent workloads)

- **Cold-read fan-out**: restores fetch up to
  `tier.settings.hydrateFetchParallel` (default 6) ranged GETs
  concurrently. One S3 stream is ~80–200 MB/s — the L4 gate measured
  whole-file hydration at 72.5 s/GiB sequential; the fan-out divides
  it (~10–13 s/GiB expected at 6 streams). Completions are consumed in
  offset order, so the stream CRC, sequential writes, and every
  crash/retry/adopt contract are byte-identical to the sequential
  posture. Peak restore buffering ≈ `hydrateConcurrency ×
  hydrateFetchParallel × 8 MiB`.
- **Warm fill** (`tier.settings.hydrateWarmAfterImport`, default off;
  `hydrateWarmConcurrency`, default 16): after an import that ran (DR
  reinstall, bucket adopt — the all-stubs world), the hub bulk-restores
  the tree smallest-first instead of paying one round-trip per first
  touch — the fix for single-threaded tools (`grep -r`, builds)
  sweeping a cold tree. Runs on a dedicated pool (demand hydrations
  never queue behind it; a client read of a mid-fill file absorbs into
  its restore), stops short of the eviction watermark rather than
  fight it, survives hub restarts via a durable pending note, and
  reports one `tier warm fill done` summary line. Lite chart **0.2.0**
  (the settings schema gained the two knobs).

### Fixed

- **Hydration-completion storms no longer disturb readers**: the
  eviction-marker cycle guard's evidence is now insert-only —
  restore completions stop bumping the global counter that READ and
  COPY/CLONE windows re-verify against. Before this, any hydration
  burst (and the warm fill by construction) could spuriously DELAY
  reads of fully-present files and livelock a long server-side COPY.
  Machine-certified before the code moved: the FlintTierMarker strict
  run holds with clear-bumps off, and a new `InsertBlind` mutation
  pins the insert bump as load-bearing (the formal gate is now 173
  runs, also picking up FlintTierSession, the multi-volume two-level
  lease modeled ahead of its implementation).

Validation for this cycle: the FlintTierMarker tranche 7/7, macOS
1514/1514 + Linux 1521/1521 suites, the 4-phase MinIO tier drill (the
new warm leg restores 36/36 stubs with zero client reads against a
size-equality oracle), the 44-leg chaos drill, and both kind e2es.

## [1.26.0] - 2026-08-18

### Added — flint-lite: the standalone POSIX hub, with an S3 cold tier

**New chart `flint-lite` (0.1.0)** — one pod on any CSI driver's RWO PVC
serving full NFSv4.2 (enforced byte-range locks, close-to-open coherence,
atomic rename) with the pNFS machinery off. Four objects, no CSI stack, no
SPDK, no CRDs; consumers mount plain NFS with nothing installed
(`docs/flint-lite.md` has the recipes). The hub image (`flint-pnfs:1.26.0`)
is the first published tag carrying `mode: standalone`.

**S3 cold tier** (`tier.*` in the lite chart): every mutation captured
durably pre-ack; closed generations publish to a bucket prefix on a flush
cadence (RPO = the flush floor, default 60s, with a DR manifest at every
barrier); cold files evict at a disk watermark and hydrate back on first
touch (readers park on NFS4ERR_DELAY); NOSPC-before-EIO space model with
auto-released ballast; a volume-epoch claim fences a second hub on the same
prefix BEFORE the listener binds. Disaster recovery is reinstalling over
the same bucket+prefix: the namespace imports as evicted stubs and content
hydrates on demand. v1 scope is the standalone posture only — a pNFS MDS
refuses the tier at boot.

Validation shipped with it: a MinIO e2e (18 legs), a 12-phase chaos drill
(44 legs, split-brain/outage/kill-9/degraded-network), a scale drill, two
kind e2es, an L4 run against real S3 from a real cluster, and two new TLA+
modules (FlintTierEpoch, FlintTierMarker; the formal gate is now 165 runs).
Eight bugs were found and fixed by that battery before release — six by
drills, two by the models.

### Fixed

- **First-operation failures on flint NFS mounts**: sqlite's first
  transaction and git's first commit had never worked on any flint mount
  (silent-zeros read of a just-created file; fixed alongside three sibling
  server bugs). Affects every NFS consumer, not just lite.

### Changed

- **Multi-arch images restored**: `flint-driver:1.26.0` and
  `flint-pnfs:1.26.0` publish linux/amd64 + linux/arm64 (1.25.x were
  amd64-only). `spdk-tgt` stays at 1.6.1 (unchanged, amd64).
- The lite profile flag inside `flint-csi-driver-chart` (never published)
  is replaced by the standalone `flint-lite` chart; setting
  `lite.enabled=true` now refuses at render with a pointer. Rationale: a
  Helm chart installs its `crds/` unconditionally, so the profile silently
  planted the VolumeSnapshot CRDs a hub never uses.

## [1.25.2] - 2026-08-15

### Fixed — DATA LOSS: a shrinking `ftruncate` could destroy the whole file

**Affects 1.25.0 and 1.25.1. Upgrade if you use `layout: pnfs-block`.**

Truncating a block-class file to a non-zero size freed the extent containing
the truncation point — including the prefix the syscall promises to keep. The
client then read zeros, and nothing errored anywhere.

It was the common case rather than an edge: extents are merged, so a
sequentially-written file is one row (the rig reports one extent row for a
64 MiB file), and truncating such a file to *any* non-zero size dropped all of
it. Reclaim now frees the intersection of the row and the reclaimed range,
re-mapping whatever survives at its original physical bytes.

The truncation point is also rounded **up** to a block boundary before
reclaiming. The allocator is byte-granular and would otherwise release a range
starting mid-block, then hand that block's second half to another file — and
since clients do whole-block I/O, the next read-modify-write by either file
would clobber the other. The last partial block now stays allocated as slack.

### Fixed — a block-layout PVC could be created ReadWriteMany

CreateVolume's pNFS path returned before the driver's access-mode handling,
while the driver advertises `MULTI_NODE_MULTI_WRITER` fleet-wide, so an RWX
`layout: pnfs-block` claim provisioned cleanly and then behaved as nothing in
particular. Block-class volumes are now refused unless single-node
(`ReadWriteOnce`/`ReadWriteOncePod`) and `volumeMode: Filesystem`.

A block-layout client writes raw extents granted to it exclusively, so a second
node's grant excludes the first rather than sharing with it. `ReadWriteOnce` is
not a simplification here — it is what the layout means. Use `layout: pnfs` for
a shared filesystem.

### Fixed — a composer death left its volumes undeletable

The controller resolved every volume to a single MDS shard by hash, and that
shard is exactly the one a composer death removes (shard and target share a
node). The volume was therefore not only unservable but impossible to delete,
leaving the lvol, the PVC and the namespace finalizer stuck indefinitely.

ControllerPublish, ControllerUnpublish and DeleteVolume now ask the owning shard
first and then its siblings. ControllerPublish is the one that changes an
outcome: it is what a restarting pod calls, so a consumer can now recover onto
the surviving copy while the composer's node is still gone.

ControllerExpand deliberately does **not** fan out — the arena ceiling lives in
the owning shard's state, and a sibling raising a ceiling it cannot back would
report space the array cannot serve.

### Unchanged

`replicas: 2` remains durability, not availability. A composer death still
leaves the client's NFS mount pointed at a shard that cannot be rescheduled;
what changes here is that the volume can now be re-attached by a restarting
consumer and, failing that, deleted.

## [1.25.1] - 2026-08-15

### Fixed

**A surviving MDS shard can now answer a re-attach for a volume it never
created.** This is the last of the four stacked defects that stranded a client
after a composer death. The class gate read `volume_is_scsi`, which is the
geometry cache, which is seeded from that shard's own sqlite — and shards share
nothing. Every survivor therefore answered "not block-class" for a volume that
is emphatically block-class, and the sibling fan-out shipped in 1.25.0 bought
nothing. The gate now falls through to the composition witness when its local
rows come up empty: **a seat is proof of class**, since seats are minted only by
the block composition path, so no files-class volume can have one. The consult
runs only on the empty-rows path, so a volume's own shard still answers with no
witness round trip and still works through a witness outage. An unreadable
witness fails **closed**, with a message distinct from the class refusal.

Proven on hardware (4-node cluster, real NVMe/TCP): with the composer's whole
node powered off, a sibling answered the re-attach 39s later and the client
moved to the survivor's target at +119s, with zero "not block-class" refusals.
The intervening lease refusal is the eviction horizon working as designed.

**A failed `nvme connect` now says why, when the cause is a host-identity
clash.** The kernel keys a host on the pair (hostnqn, hostid) and refuses a
second id under the same NQN, but nvme-cli surfaces only `Failed to write to
/dev/nvme-fabrics: Invalid argument` — the reason goes to the kernel ring
buffer. Both connect paths now name the incumbent controller, its hostid, what
it is serving, and the remedy. Flint does **not** disconnect the incumbent: that
controller is carrying a live volume.

### Upgrade note — drain NVMe-oF connections when upgrading from < 1.25.0

Rolling csi-node is not sufficient. Connections established by a pre-1.25.0
driver were made without `-I`, so nvme-cli invented a hostid for them, and a
kernel controller is **not** torn down when its pod is replaced. A node with such
a connection still alive will refuse *every* later NVMe-oF attach — including
volumes unrelated to the incumbent — until it is drained. Restart the pod
consuming that volume so it is unstaged and re-staged by the new driver. From
1.25.1 the failure explains itself; before it, it is a bare `Invalid argument`.

### Unchanged, and still true

`replicas: 2` remains durability, not availability, and this release does not
change that. The redirect restores the **NVMe data session** to the survivor.
The client's NFS metadata mount still targets the dead shard's ClusterIP, whose
Service has no schedulable endpoint (the shard is node-pinned with RWO state),
so a consumer still stalls after a composer death. Measured, not inferred.

### Testing

`make test-pnfs-replica-mdsdeath-rig` adds the node-death shape to the
replication rig. The existing rig killed only the target and left the composer's
MDS running, so re-attaches were always answered by the shard that owned the
volume's geometry — the one shard for which this class of defect is invisible.
It was green throughout the campaign whose client was stranded.

## [1.25.0] - 2026-08-15

### The pNFS block tier (RFC 8154/9561 SCSI layout over NVMe) — EXPERIMENTAL

A block-class volume lets the client kernel (>= 6.11, `CONFIG_PNFS_BLOCK`) do
raw NVMe/TCP extent I/O against spdk-tgt with the MDS out of the data path.
Opt-in: `pnfs.blockLayout.enabled`, plus a StorageClass with
`layout: pnfs-block`. `replicas` defaults to 1.

**What `replicas: 2` does and does not do.** It places two copies on two
distinct targets in one zone, mirrors writes, rebuilds a stale leg, and
arbitrates a promotion through a shared witness (one ConfigMap per volume under
resourceVersion CAS). On a composer death the seat moves in ~20s, the eviction
horizon is honoured, the surviving copy holds the acked bytes, and the client
keeps its device node.

**It does NOT keep a client serving through that death, and we do not call it
failover.** The volume's MDS shard is pinned to its target's node (lvols are
node-local) with its state on an RWO PVC, and the client's mount targets that
shard's Service — so a lost node takes the volume's layout class, geometry,
extent rows and LAYOUTGET lane with it. The witness closed arbitration, not
control-plane failover. Treat `replicas: 2` as durability for re-hydratable or
scratch data, not availability.

### Fixed — four P1s, each found only by running the block tier on hardware

**Every I/O silently degraded to MDS proxying under a containerized consumer.**
The kernel resolves a SCSI layout's device by path under `/dev/disk/by-id`, in
the mount namespace of whichever process first triggers the layout — and a
container has no such directory. All three lookups returned `-ENOENT`, the
client logged `pNFS: no device found`, and files were created and stayed
**zero bytes**. csi-node now warms the device from the host namespace at
NodePublish, and the consumer inherits the resolved deviceid.

**Any csi-node restart broke every later NVMe-oF attach on that node.** Both
connect paths passed a stable host NQN with no `-I`, so nvme-cli supplied a
hostid it auto-generated inside the (ephemeral) container. The kernel keys a
host on the pair and refuses a reused NQN under a different id. **This affects
ordinary SPDK volumes, not just the block tier.** The hostid is now derived
from the host NQN.

**A target restart permanently broke a composed volume's export.** SPDK stamps
the bdev's uuid into the reservation's ptpl record and validates it on the next
`add_ns`; `bdev_raid_create` was called with no uuid, so every restart rebuilt
the composition under a new one and the namespace was refused forever — no
namespace, so no listener, so nothing on 4420. The raid uuid is now pinned and
the ptpl path follows the bdev.

**The block redirect lane could not reach any MDS.** csi-node runs
`hostNetwork` without `ClusterFirstWithHostNet`, so no `.svc.cluster.local`
name resolved at all, and it was never given the control-plane token that
`AttachBlockNode` requires. Both fixed in the chart; the lane also now asks
sibling shards, since a composer death takes out the shard the volume was
created on.

### Also

**The composition witness had an untestable failure mode, and it was hiding a
fail-open.** `drop_leg` — a gRPC entry point reached by DeleteVolume's fan-out
— treated an *unreadable* witness the same as a confirmed no-seat and destroyed
a volume the target was actively composing. A per-method outage overlay now
makes that case reachable in tests.

**`replicas: 2` is installable via helm for the first time.** blockExport is
per-node, so its config had to be per-shard (`blockExport.shards[i]`); a single
shared ConfigMap could only ever describe one target.

### Prior release-candidate content (1.25.0-rc1, 2026-08-05)

The theme is data that was wrong rather than absent. Two of the three headline
fixes produced a plausible-looking result instead of an error, which is why
they survived as long as they did.

**Striped reads could return silent zeros (F67).** A lost placement binding
left the MDS unable to say where a stripe lived, and the read path filled the
gap with zeros rather than failing. Nothing upstream could distinguish that
from a genuinely sparse file. Found during the read-variance investigation,
where six separate instrument bugs shared the same shape — "reads zero instead
of erroring".

**The ~5s cold-open stall was ours, not the client's (F69).** A no-create OPEN
left the current filehandle at the parent directory. The client re-OPENed,
received EISDIR, and waited out a 5-second kernel timeout. It had been read as
client-side slowness for the whole campaign. Measured 6.3s -> 0.75s on lima;
**fleet numbers have not been re-measured.**

**A DS could be granted before it could be reached (F68b).** The data server
bound its listener before registering, so a layout could hand a client an
address that was not yet serving.

**The MDS applies fallback I/O to the stripes instead of refusing it (F66)**,
closing the straggler-EIO case where one unreachable DS failed the whole read.

Also in this release:

- **A READ payload reaches the socket without being copied three times.**
  71.3% CPU reduction, measured; the cost was allocator mmap churn.
- **Operator `mountOptions` replace the driver's defaults** instead of racing
  them, so a class carrying rsize/wsize/vers/timeo lands intact while the
  driver's own sec=sys and nconnect survive.
- **pNFS multipath trunking** — GETDEVICEINFO now carries per-DS address lists,
  with `pnfs.server.dataServers.multipathServices` provisioning K extra
  per-pod Services. Kernel-trunk-proven. **The mount must carry `nconnect>=2`
  or the kernel silently refuses every trunk**, and the scaling rematch is
  still pending.
- **`FLINT_DS_ODIRECT`** — opt-in O_DIRECT read path on the DS. **Default off,
  and never measured against a real DS.** The supporting data is one layer up:
  on fast NVMe a fully-cached buffered read measured *slower* than a cold one
  and less than half O_DIRECT, narrowing to ~1.2x at four concurrent streams.
  Treat as experimental.
- **`spdkTarget.hugepages.enabled=false` now works.** It used to drop the
  kubelet reservation without telling SPDK, so EAL init failed; it now also
  emits `--no-huge -s <MB>`. Default unchanged (`true`) because no real cluster
  has booted the `--no-huge` path. Passing `--no-huge` via `extraArgs` is now a
  render-time error, since by hand it sets the flag without dropping the
  reservation.
- Chart `version` and `appVersion` agree again, and **`flint-driver` and
  `flint-pnfs` move in lockstep** — they had drifted to 1.24.1-rc2 and
  1.24.1-rc6, which is exactly the split `values.yaml` warns about, since the
  MDS half of geometry lives in the same crate.

### Known gaps

- No cluster gate has been run on this bundle. Each change was proven on the
  cluster it was written for; none has been regression-tested together.
- Multipath trunking's scaling rematch is outstanding.
- F69's fleet-level numbers are unmeasured.
- `FLINT_DS_ODIRECT` is unmeasured on a DS.

## [1.24.0] - 2026-08-01

The pNFS-as-a-PVC release. The theme is duplication: two of the three
headline bugs are a copy of something that drifted from its original, and
the third is a build that copied the builder's CPU into the product.

**The MDS had its own RPC layer.** Pointing the general 4.1 conformance
suite at the metadata server for the first time scored 160/171, where the
standalone server scores 171/171. The cause was not in the session code:
`pnfs/mds/server.rs` carried ~510 lines copied out of `nfs/server_v4.rs`
in the original pNFS commit, and the copy never received the SEQUENCE
reply-cache fix or the F55 drain gate. Eight months of fixes landed on
one path and silently not the other, and nothing tested the difference
because nobody had ever run the general suite against the MDS. The fork
is deleted rather than patched. **MDS is now 171/171.** The remaining
RECC3 "failure" is not one — grace is 90s from server start, so that test
is only meaningful inside the window; restart the MDS and it passes 4/4.

**Symlink containment dereferenced the leaf.** The export-containment
check called `canonicalize()` on the whole path, which follows a trailing
symlink — so naming a link inside the export that pointed elsewhere was
judged an escape and refused (`NFS4ERR_RESOURCE` on LOOKUP,
`NFS4ERR_IO` on CREATE). It resolves the parent and rejoins the leaf now.
Never MDS-specific; standalone passed only because its export tree had no
such links.

**pNFS volumes are now tunable per PVC.** New StorageClass parameters
`pnfs.chert.us/{stripeSize,stripeWidth,dirGid,dirMode}`, persisted through
the state backend and reloaded at MDS start so placement survives a
restart, plus online expand. Unknown `pnfs.chert.us/*` keys are REFUSED at
provision — a typo used to be indistinguishable from success. The chart
can finally render a pNFS StorageClass at all (`storageclass.yaml`
hardcodes the four SPDK parameters, so `--set
storageClass.parameters.layout=pnfs` rendered nothing).

**`sec=sys` is the load-bearing fix in that wave.** The mount requested no
auth flavour, so it negotiated AUTH_NULL, no uid reached the server, and
every file a pod created landed owned by root — measured uid=0 before,
uid=1000 after. That is why ownership-sensitive workloads would not start
on a pNFS PVC. The mount is also NFSv4.2 now; the server has supported
4.2 since 1.23.0 and only the mount option said otherwise.

**spdk-tgt 1.6.1: the image's minimum CPU was whichever spot node built
it.** SPDK's `configure` defaults `--target-arch` to `native` and the
Dockerfile never set it, so DPDK was compiled for the build machine and
that became a hard requirement of the shipped image — making flint's
hardware floor an accident of scheduling and unreproducible between
builds. On anything older, DPDK aborts with `This system does not support
"VPCLMULQDQ"`, and because spdk-tgt is an *init* container the whole
`flint-csi-node` DaemonSet init-crashloops and the node has no CSI driver
at all. Measured on i3en.xlarge (Skylake-SP): 7/7 nodes down. Now pinned
to `corei7`, DPDK's own generic x86 baseline.

Also fixes two pre-existing breakages that had `cargo test` red on main: a
clippy `approx_constant` on a test fixture, and a doc example calling
`NfsServer::new(config)?` that became async on 2026-07-07.

## [1.23.0] - 2026-08-01

The correctness-under-measurement release. Two independent waves, and the
thing they have in common is that neither set of bugs was visible from
reading the code — every one of them was found by running the thing and
looking at the wire.

**pNFS truncate.** A truncate applied to the MDS stub and then fanned out
to N data servers leaves a window in which the DSes still hold bytes past
the new EOF; the `truncate_dirty` gate exists to make that window
unobservable, and TLC found that it did not. Closing F65 took nine
further defects, every one of which had been invisible because the
server's own logs reported success — the recall was emitted, refused on
the wire, and scored as an ack.

**NFSv4.2.** Two of these are reachable from an ordinary user command.
`cp --reflink=always` emptied the destination before the ioctl that
decides whether a clone is even possible, so on ext4 a failed rebuild
left the client told "CLONE failed" with the data already gone. And a
single `copy_file_range()` never returned: COPY's hardcoded zero write
verifier never matched COMMIT's, so a Linux client read every successful
copy as a server reboot and reissued it — 264,601 times for one 1 MiB
request, the server performing the full copy each time. Alongside those,
4.2 operations turned out not to be gated on the negotiated minor version
at all, which made the pNFS mount's `minorversion=1` a client convention
rather than a server property.

Two judgements made during this release were overturned by measuring
them: the COPY verifier was deferred as cosmetic (it was an infinite
loop), and `space_used` was deferred pending evidence (the evidence was
`tar --sparse` restoring a 24 MiB file as zeros).

**No live upgrade path is provided and none is needed: flint is not
deployed anywhere.** The MDS state database schema was collapsed to a
single version with the migration machinery removed; a database written
by an earlier build is refused at open with an actionable error rather
than migrated.

### Added

- **A TLA+ model of the pNFS truncate gate** (`formal/FlintTruncate.tla`,
  seven configs). It carries two theorems and is explicit that only one
  holds: `Inv_ClearImpliesFlushed` (the gate's own claim — whenever the
  mark is absent, no DS holds content past the MDS size) is proven, and
  `Inv_NoStaleServe` is deliberately NOT listed in the shipped config,
  because one residual still defeats it. The counterexample that started
  the wave was three steps from `Init`.
- **A synthetic NFSv4.1/pNFS client** (`tests/k8s/pnfs-drills/synth_client.py`)
  that holds layouts across events the harness schedules, answers
  `CB_LAYOUTRECALL`, and has a `--deaf` mode that accepts callbacks and
  never replies. A real kernel returns its layout ~80 ms after each I/O,
  so the states this release is about are not reachable with one. It is
  explicitly **not** a conformance oracle — pynfs remains that.
- **An XDR callback decoder for the drills** (`cb-decode.py`). The drill
  previously ran `grep -c CB_` over binary XDR, which is structurally
  always zero, so it passed by not looking.
- **Regression coverage for the pNFS READ/WRITE stub guard**, which had
  shipped since 2026-07-06 with nothing in the tree that would go red if
  it were deleted. Both dispositions are now asserted by exact status;
  the `FailFast` arm is reachable only because the test double overrides
  `fallback_io_disposition` directly rather than inheriting the trait
  default, which cannot produce it.
- **`docs/plans/v42-copy-sparse-hardening.md`** — the conformance and
  measurement work this release does *not* do, with the deciding question
  stated plainly: nobody has established whether a Linux client falls
  back cleanly when COPY returns `NFS4ERR_NOTSUPP`, and the READ_PLUS
  precedent does not transfer because its fallback target is mandatory.

### Fixed

- **`tar --sparse` backed up striped files as nothing.** A pNFS file's
  MDS stub is `set_len`-only, so `blocks()` is 0 while the size is real —
  the metadata signature of a fully sparse file — and `FATTR4_SPACE_USED`
  reported that verbatim. Measured on a real Linux client: `tar --sparse`
  of a 24 MiB striped file produced a **10,240-byte archive** and restored
  a file containing **zero** non-zero bytes, exit status 0; `du` said 0.
  A backup that silently contains nothing. The MDS now reports
  `space_used = size` for pinned files — per file, so a genuinely sparse
  never-layouted file still reports its real allocation. `cp
  --sparse=auto/always` was verified unaffected (it reads the data).
- **COPY livelocked a real Linux client, and the server did the work every
  time.** `wr_writeverf` was a hardcoded zero, commented "sync copy:
  unused". Linux (verified on the wire, kernel 6.8) issues COPY and COMMIT
  in ONE compound and compares COPY's verifier against COMMIT's; zeros
  never match, so the client read every successful copy as a server reboot
  and reissued the identical COPY forever. Measured: one 1 MiB
  `copy_file_range()` produced **264,601 COPY RPCs**, each of which the
  server actually performed, and the syscall never returned. COPY now
  reports the same per-lifetime verifier as WRITE and COMMIT; the same
  operation now takes **2 RPCs** and returns. Every reply was
  individually well-formed and said NFS4_OK — only the *relation* between
  the two verifiers was wrong, which is why no single-operation assertion
  could have caught it.
- **COPY silently dropped the tail of its own arguments.** `COPY4args`
  ends with `ca_source_server<netloc4>` and the decoder stopped before it,
  so the array's length word was read as the next opcode. For the ordinary
  empty case that word is 0 — reserved — so the COMPOUND was truncated to
  one operation plus an OP_ILLEGAL. Worse, a **non-empty** list is an
  inter-server copy request, and it was ignored while a **local** copy was
  performed and reported OK. The array is now consumed arm by arm (an
  unknown `netloc_type4` is BADXDR, since an unknown discriminant means an
  unknown width) and a non-empty list returns `NFS4ERR_NOTSUPP`.
- **COPY's reply contradicted itself.** `cr_synchronous` echoed the
  client's *request* rather than what the server did, while
  `wr_callback_id` was encoded as an empty array — so an async request got
  a reply that simultaneously said "this is asynchronous" and "there is
  nothing to wait for". flint emits no CB_OFFLOAD and dispatches neither
  OFFLOAD_STATUS nor OFFLOAD_CANCEL; there has never been an asynchronous
  copy to describe. It now reports TRUE, and the fsync is unconditional,
  which makes the hardcoded `wr_committed = FILE_SYNC4` true by
  construction instead of true only when the client happened to ask.
- **COPY and CLONE accepted ranges that run off the end of the source**
  (RFC 7862 §15.2.3 and §15.13.3: "MUST fail with NFS4ERR_INVAL"), and
  **COPY accepted a source and destination that were the same file** —
  which is not merely non-conforming but corrupting, since the chunk loop
  is a memcpy where a same-file copy needs a memmove. CLONE's rule is
  deliberately weaker, matching the RFC: same file is legal there unless
  the ranges overlap. Comparison is by `(dev, ino)`, not path, because the
  filehandle layer follows a rename-alias table.
- **COPY and CLONE never advanced the destination's change attribute**,
  the very ordering key `change_counter` exists to protect — its module
  doc names "two extends of a COPY burst" as the disease. Mostly masked by
  the ctime floor, except when a prior bump landed in the same clock tick.
- **SEEK reported success for offsets past the end of the file, and could
  never report EOF.** Linux returns ENXIO for two different questions —
  "past EOF" and "no more content of that type" — and RFC 7862 §15.11.3
  gives them opposite answers: the first MUST be `NFS4ERR_NXIO`, the
  second is OK with `sr_eof` TRUE. Both were collapsed into a success.
  `sr_eof` was additionally hardcoded false, so the RFC's own worked
  example (`SEEK 0 CONTENT_HOLE` on a dense file → `eof=1, offset=size`)
  was answered wrongly. An unknown `sa_what` was treated as HOLE and now
  returns `NFS4ERR_UNION_NOTSUPP`. `NxIo` and `UnionNotsupp` had both been
  declared and never used.
- **ALLOCATE/DEALLOCATE offsets above `i64::MAX` reached `fallocate` as
  negative values** — a wire `u64` cast straight to `off_t`. Rejected
  before the cast now. ENOSPC also maps to `NFS4ERR_NOSPC` rather than
  a generic I/O error.
- **Two dead attribute encoders deleted** (493 lines, zero callers) that
  disagreed with the live encoder on `space_used`. Two encoders answering
  one attribute differently is how the next reader gets it wrong.
- **CLONE destroyed the destination before it knew it could clone.** The
  whole-file path opened the destination `.truncate(true)` *before*
  issuing the FICLONE ioctl and returned an error on failure with the
  file already emptied. `mkfs.ext4` is a shipped option and ext4 has no
  reflink, so on ext4 **every** whole-file CLONE emptied the destination
  and rebuilt it non-atomically; if the rebuild then failed (ENOSPC,
  EACCES) the client was told CLONE had failed and the data was gone.
  Now FICLONERANGE, which writes nothing on failure. Live on the
  standalone RWX mount (`vers=4.2`) — nothing to do with pNFS.
- **CLONE read one request two ways.** `count == 0` meant "replace the
  whole destination file" in its `(0,0,0)` branch and "to source EOF,
  leave the tail alone" in its range branch. One path now, one reading.
  The range branch also computed `len() - src_offset` on `u64` with no
  `[profile]` overflow checks in the workspace, so a source offset past
  EOF wrapped to ~16 EiB in release; that is now `NFS4ERR_INVAL`.
  `std::fs::copy` is gone from CLONE entirely — it is whole-file, it
  truncates, and it carries the source's permission bits.
- **NFSv4.2 operations were not gated on the negotiated minor version.**
  The COMPOUND decoder and dispatcher routed COPY, CLONE, ALLOCATE,
  DEALLOCATE, SEEK, READ_PLUS and IO_ADVISE purely by opcode number, and
  the only minor-version check rejected `> 2`. The pNFS MDS mount is
  `minorversion=1`, so its safety was a *client convention* — one
  hand-mount against the MDS Service port reached every 4.2 handler.
  They are now `NFS4ERR_OP_ILLEGAL` outside a 4.2 COMPOUND.
- **COPY, CLONE, ALLOCATE, DEALLOCATE and SEEK ignored striped files.**
  Only READ and WRITE consulted the pNFS stub guard. For a placement-
  pinned file the MDS's local file is a sparse size-only stub, so COPY
  read zeros and reported success, DEALLOCATE punched a hole in a file
  that is already all holes, and SEEK answered "the whole file is one
  hole" — the F15 fake-sparse class. All five now return
  `NFS4ERR_NOTSUPP` for pinned files, per file rather than per role, so
  files that were never layouted stay fully usable on an MDS.
  COPY and CLONE are guarded inside the handler rather than the
  dispatcher because their source is SAVED_FH: a `current_fh`-keyed
  guard structurally cannot see it.
- **F65 — a truncate did not recall held layouts.** The gate is a
  LAYOUTGET-time check, so a layout acquired *before* the truncate walked
  straight past it and the read never reached the MDS at all.
  `note_truncate` now recalls and revokes the file's layouts between
  marking the gate and fanning out.
- **C1 — the callback carried the layout stateid verbatim** where RFC 8881
  §12.5.3 wants `seqid+1`, so a conforming client rejected every recall.
- **C2 — `CB_SEQUENCE` hardcoded slot 0 / seqid 1.** Per-session
  back-channel slot sequencing now holds the lock across the reply await
  (§2.10.6.1).
- **C3 — a refused reply was scored as an ack.** This is why C1 and C2
  could hide: `Ok(_reply) => Acked` discarded the status, so the server
  logged success either way. Replies are classified now, including a
  compound in which `CB_LAYOUTRECALL` never ran.
- **C4 — LAYOUTCOMMIT re-extended the truncated stub.**
- **C5 — one back-channel writer per session against an `nconnect=4`
  mount**, so a session's other bound transports were never tried.
- **C6 — a grant could escape both the gate and the recall.** LAYOUTGET
  reads the gate and publishes the layout with no lock between them, so a
  grant could pass the check, have the mark arm under it, and publish
  after the recall's snapshot. The publish now re-reads the gate and
  revokes what it just inserted.
- **C8 — callbacks were sent with AUTH_NONE and refused at the RPC layer**
  (`reply_stat = MSG_DENIED`, in 419 µs — an active refusal, not a
  timeout). `csa_sec_parms<>` was never decoded; the server now answers
  with the credential the client offered.
- **C9 — the back channel was registered but never announced.** RFC 8881
  §18.36.3 makes `csr_flags` the server's answer to `csa_flags`, and
  Linux sends zero `BIND_CONN_TO_SESSION` on a v4.1 mount — so that
  echoed `CONN_BACK_CHAN` bit *is* the entire handshake. Without it the
  client refuses callbacks one layer below the auth check C8 fixed. The
  flag cannot be set alone: `nfs4_verify_back_channel_attrs` only runs
  when it is set, and the old 1 MB `csr_back_chan_attrs` against Linux's
  `PAGE_SIZE` offer would have failed the mount.
- **R2 — a self-recall stalled the connection read loop** for the full
  callback timeout.
- **R3 — a post-recall LAYOUTRETURN was answered SERVERFAULT**, which
  aborts the compound Linux folds it into and leaks the open behind it.
- **R4 — the truncate-dirty gate did not survive an MDS restart.** It is
  persisted and the retry re-armed on load.
- **A truncate's cost was linear in the number of layout holders.**
  Recalls ran sequentially with a 10 s callback timeout each, so three
  wedged holders cost 30 s of blocked SETATTR. Per-session ordering is
  required (a back channel negotiates `ca_maxrequests=1`); nothing
  required it *across* sessions. Measured 30.43 s → 10.45 s at three deaf
  holders — linear to flat.
- **The MDS-fallback delay ceiling was re-armed by every restart.** The
  gate's age lived in a process-local `Instant`, so an MDS that bounced
  more often than the ceiling could DELAY a fallback client without
  bound — the exact livelock the ceiling exists to prevent.
- **LAYOUTGET and GETDEVICEINFO answered layout types they do not serve.**
  Both decoded type 4 (FFLv4) and replied `NFS4_OK` with a files-layout
  body; GETDEVICEINFO echoed the requested type back over it, so a
  type-4 caller got a structure explicitly labelled FFLv4. Both now return
  `NFS4ERR_UNKNOWN_LAYOUTTYPE`. LAYOUTRETURN stays lenient by design — it
  emits no body, so there is nothing to mislabel.

### Changed

- **The MDS state schema is a single version with no migrations.** Nine
  incremental versions and their stepwise `ALTER` chain are replaced by
  one `CREATE TABLE` batch that already contained every column they
  added. The migration code had zero test coverage — every backend test
  builds a fresh schema — so the one path that would run against real
  state was the only one nobody exercised.
- **The dead FFLv4 layout encoder is deleted** (~440 lines). It had no
  callers, was never advertised, and had never been on a wire, but five
  green unit tests asserted its own output. Two documents told a future
  implementer to "re-enable FFLv4, ~3 days"; both now say it must be
  written fresh, and list what a fresh one must satisfy.

### Known gaps

- **`Inv_NoStaleServe` still does not hold**, for one reason that is not
  F65: revocation is server-side, so it binds only clients the recall
  reaches. A client with no live back channel at all cannot be bound
  however well the callback is encoded. Closing it needs the DS to refuse
  reads past the pending size — a DsControl fence before the `set_len`
  fanout — not the MDS to ask more politely.
- **R1 is a liveness exposure, not a correctness one.** A client recalled
  by a truncate that then parks is refused a new layout for as long as
  the park lasts. Measured on hardware: `STILL TRYLATER after 251.01s —
  never converted to an error`, refuting the audit's predicted
  "90 s DELAY then NFS4ERR_IO" (that ceiling is on the *fallback* path,
  not the LAYOUTGET path — both readings were right about different
  code).
- **The fallback-ceiling and schema changes have no live gate.** F65
  itself was gated end-to-end on hardware with wire proof; these landed
  after that cluster was torn down.

## [1.22.0] - 2026-07-30

The maintenance-and-proof release. A routine `helm upgrade` used to be
able to take a replicated volume fully down with zero real failures;
this release makes the csi-node roll a drained, barriered, node-by-node
operation and turns it on by default. Alongside it, the correctness
argument moved from prose to machine-checked models — TLA+ now covers
the replica lifecycle, claims, snapshots, expansion, the availability
envelope, cutover, the pod layer, and the DaemonSet roll itself, and the
models found real bugs the tests could not (F56, F59, F61, F62).

### Added

- **The maintenance drain roll — DEFAULT ON, and the headline behaviour
  change of this release.** The csi-node DaemonSet now runs
  `updateStrategy: OnDelete` and the controller's maintenance roller
  drives every template change node-by-node: drain the node's serving
  legs out of the raid (the FENCE), delete the pod, and advance only at
  full redundancy judged on raid membership rather than pod readiness
  (the BARRIER), with marks that die with their holder (the LEASE).
  Without it, k8s `RollingUpdate` gates on pod readiness, which knows
  nothing of raid membership — TLC refutes that gate directly
  (`FlintReplicationRollUnfenced.cfg`).

  **Rolls are now partial by design.** A node hosting a serving
  composition is REFUSED rather than rolled, and skipped with an
  operator-facing event; the campaign converges "except for N announced
  refusals". A `helm upgrade` may therefore legitimately leave
  consumer-hosting nodes on the old revision until you relocate the
  consumer and re-run. This is deliberate — a loud incomplete roll
  instead of a silent outage. The LOCAL half (rolling the node a
  consumer sits on) remains design-only; see
  `docs/f62-local-half-outage-and-blind-barrier.md`. Restore the old
  unattended behaviour with `maintenance.drainRoll.enabled: false`.
- **Bounce-free RWX admission (S2).** The hot-rejoin window now runs on
  the live serving raid, replacing the NFS-server bounce with ~228 ms of
  quiesce. Live-gated with the kill switch both ON and OFF.
- **kube-Lease leader election for the orchestrators (P1).** The
  single-orchestrator invariant is mechanical now rather than a
  deployment convention.
- **`StorageId` / `StagedHandle` newtypes (P2).** The identity-domain
  crossing that produced the F44/F45/F46 family is a compile-time
  surface.
- **Bounded dead-target detection (P4).** Closes the TCP-blackhole gap
  behind the 150–177 s RWX stall; measured 36 s after the fix.
- **TLA+ models plus a TLC gate (`scripts/check-tla.sh`, run out of
  band — not wired into CI)** covering the replica lifecycle/writer
  set, claims (the F50/F53 multi-process layer), snapshots at
  block-content level, expansion, the availability envelope, cutover,
  the pod layer, and the DaemonSet roll — plus a deterministic
  crash-sweep sim harness for hot rejoin.
- **`rust-ci` actually runs the driver's test suite.** It had been a
  developer belt that nothing enforced on push.
- **Chaos drills 3.12, 3.13, 3.14 and 2.11.** 3.14 is the maintenance
  roll's live gate; 2.11 is the all-at-once upgrade shape.

### Fixed

- **F62 — a roll could destroy a live raid composition.** Rolling the
  node that hosts a serving composition tore it down while `staged`
  stayed set, so NodeStage was never called again and only the periodic
  strike repair could rebuild it. The roller now models the
  composition's lifetime and refuses the step.
- **F61 — the drain PASS was conflated with the MARK**, so a roll step
  could advance on evidence it had not actually earned.
- **F63 — a refusal hole on `plan_roll`'s marked-node completion path.**
- **F60 — the cutover bounce is belted** by a commit-time preflight,
  a bounce claim with a deadline, and attempt backoff. The model
  refuted the first draft belt as check-then-act.
- **F59 — two rollers could double-drain**; found by the model and the
  fix sharpened by it.
- **F56 — partial expand fan-out crossed with the §5 chase produced a
  permanent size livelock.** Catch-up owns size convergence now.
- **F57 standby replacement**, per-leg maintenance suppression, a
  device high-water floor, and forced-stale guards.
- **F55 — an NFS shutdown could truncate in-flight replies**, which
  clients saw as EIO and postgres as a PANIC. Shutdown is frame-atomic
  and drains in-flight replies before exit.
- **F54 §3 — the prestage consumer is identity-verified pre-connect**,
  so a zombie never rides into the window.
- **Two fail-open paths into a single-survivor direct serve (F36c).**
- **The node-agent's data-path repair is free of the monitor pass
  chain**, and a dead component is now fatal rather than silent.
- **Probe-not-parse everywhere it converges (P3)** — the F48/F54 class
  of "parse SPDK's untextual errors" audited out.

### Notes

- Drill 3.14 passed on runap (4 runs) and again on runar against these
  bits: fence + barrier + lease + the F62 refusal proven on the wire
  under load, zero unfenced degrades, never fewer than one in_sync leg,
  consumer through with zero PANIC/EIO/ESTALE and zero restarts.
- Drill 2.11 (all-at-once: every tgt under the volume killed at once,
  raid host included) passed on two clusters — never a degraded-direct
  serve, never an acked-tail risk, composition rebuilt in 105 s.
- This file skips 1.7.0 through 1.21.0; those releases were tagged and
  published without CHANGELOG entries.

## [1.6.0] - 2026-07-04

### Added

- **Two-altitude topology view.** The dashboard topology page is a real
  data-path graph now (React Flow): the volume altitude draws
  consumer → access device → RAID bdev → members → backing disks, with
  edge encodings for health (color), access path (solid local / dashed
  NVMe-oF), and recovery (animation); a rebuild renders as an animated
  source→target edge with live progress. The cluster altitude lays one
  card per node (disk-state ring, replica/capacity counts) with
  replica-placement links between nodes, drill-through into the volume
  view. Node/edge details, sync state, NQNs, and the RAID/NVMe-oF
  explainers live in an on-demand drawer instead of inline walls of
  text.
- **`identity.rs` owns every derived name** (Phases 0–4 + CI lint):
  lvols, snapshots, epochs, NQNs, lvstores — one constructor set, one
  published contract (`docs/identity-contract.md`), and now the inverse
  parser (`lvol_owner`) that maps any lvol name back to its owning
  volume.
- **NFS server-pod liveness reconciler.** A bare NFS server-pod death
  (node loss, OOM-kill, manual delete) now self-heals: the controller
  reconciles the pod back, republishes the Service endpoint, and
  clients resume in ~30–42 s.
- **Incremental replica-rebuild kuttl suite** joins `make test`
  (isolated run, exercises the epoch/catch-up orchestrators
  end-to-end).
- Dashboard sessions survive a page refresh (token in sessionStorage,
  per-tab; still expires server-side and on backend restart).

### Fixed

- **Every live lvol on a replicated cluster was reported as an
  orphaned "cleanup candidate."** Orphan detection allowlisted lvols
  against the legacy single-replica `lvol-uuid` PV attribute, which
  replica-set PVs don't carry — so replicas, user snapshots, and epoch
  snapshots all showed as deletable orphans, cloned onto every disk of
  their node. Classification now parses each lvol's owner from its
  name via the identity contract (robust to `_hr` recovery renames),
  fills the long-empty `provisioned_volumes` per disk, and attributes
  both provisioned entries and true orphans to the disk whose lvstore
  actually hosts them.
- **RWX client unpublish tore down the NFS server's live export.**
  `ControllerUnpublishVolume` treated every departing non-home node
  as a remote block consumer and removed the volume-level NVMe-oF
  target — but RWX/ROX consumers are NFS clients with no block path,
  and that target is the NFS server's backing export. One client
  finishing was enough to strand the server's initiator in a
  reconnect loop with its journal pinned (unkillable server pod
  until `ctrl_loss_tmo`). Unpublish now classifies shared volumes by
  PV access modes (the ControllerUnpublish side of the 1.4.0
  NodeUnstage fix) and leaves their target alone; `DeleteVolume`
  owns its teardown. RWO fencing semantics are unchanged, including
  when the PV is unreadable.
- **RWX teardown ordering.** `DeleteVolume` tore down the backing
  volume's NVMe-oF targets immediately after *issuing* the NFS server
  pod delete — while the pod, the volume's consumer, was still
  flushing its dirty ext4 journal through those targets. The kernel
  initiator then reconnect-looped against the vanished subsystem with
  the journal pinned in D-state, leaving the pod unkillable until
  `ctrl_loss_tmo` (~10 minutes). Deletion now waits (bounded, 90 s)
  for the pod object to be removed — kubelet's signal that the volume
  was unmounted and flushed — before target teardown proceeds.
- Clients are never bound to a Terminating NFS server pod; dead-NFS
  mountpoint probes are bounded and no longer misread as "not
  mounted"; `NodeGetVolumeStats` filesystem calls are bounded so a
  dead NFS mount cannot starve the node plugin.
- Shared (RWX/ROX) volume expansion is refused loudly instead of
  silently corrupting state (client-side expand cannot reach the
  server's backing filesystem).
- Snapshot timeline shows real creation times (VolumeSnapshotContent /
  sync-record timestamps) on two lanes — user snapshots and engine
  epochs — with CR-path user-snapshot deletion that keeps the CR and
  SPDK content in step; the old always-empty "Topology View" tab and
  its dead-code renderer are gone.
- Disk-delete refusals surface the node agent's actual status and
  reason (e.g. 409 "N logical volumes still exist") instead of a
  generic 502; the snapshot detail modal's disabled "coming soon"
  Delete/Clone buttons are removed.

### Changed

- The legacy `spdk-controller-operator` deployment defaults **off**
  (verified unreachable in the identity audit); remove any explicit
  `spdkOperator.enabled: true` override when upgrading.

## [1.5.0] - 2026-07-03

Dashboard release: the operations dashboard gains structure (URL
routing, a real test safety net, this repo's first CI), a coherent
visual system, and sheds its last fabricated data. No changes to the
public API surface (CSI gRPC verbs, StorageClass parameters,
`volume_context` keys).

### Added

- **Deep-linkable dashboard state.** Tabs, cross-tab filters, and
  volume/snapshot detail selections live in the URL (react-router);
  refresh and back/forward are safe, and any view can be shared as a
  link.
- **Frontend safety net + CI.** 73 Vitest/RTL tests with MSW fixtures
  typed against the generated OpenAPI schema (contract drift is a
  compile error), and two GitHub Actions gates: the dashboard suite
  and OpenAPI-spec freshness in both directions (the Rust structs are
  the schema's sole author).
- **Primitive UI kit with one status vocabulary.** Chip, ProgressBar,
  Card, Skeleton, AsyncView, and ConfirmModal primitives; a single
  status-color vocabulary aliased to semantic Tailwind tokens; errors
  never blank present data (stale banner instead); destructive flows
  gate on a typed phrase. Entry bundle code-split 1013 KB → 296 KB.
- **Node agent `POST /api/disks/delete`** — the strict inverse of
  disk initialize: a no-op on an uninitialized disk, a 409 refusal
  while any logical volume still exists on the store. The dashboard's
  delete proxy is now documented in the OpenAPI spec.
- **Committed end-to-end bulk-init drill**
  (`spdk-dashboard/scripts/bulk-init-drill.mjs`) — Step 0 of the
  remote-builder runbook: every fresh builder's pristine scratch NVMe
  exercises the full select → manifest → confirm → LVS-Ready flow
  against a real agent before being repurposed.

### Fixed

- **Epoch snapshots resolve to their volume.** `epoch-<pv>-<seq>`
  names now parse to their PV (right-anchored; the trailing segment
  must be the numeric sequence), so Tier-2 epoch snapshots no longer
  pile into a single "unknown" bucket in the snapshot tree. Tree
  entries are labeled with the PV name; the backend also re-derives
  ids as a fallback for older agents.
- **Disk lvol counts were always 0** (release-check-found). The SPDK
  lvol counter matched a `lvol_store_name` field that
  `bdev_get_bdevs` does not emit; live stores therefore always
  reported zero lvols — which also meant the new delete endpoint's
  refusal guard could not fire. The counter now matches
  `lvol_store_uuid` and the `<lvs>/<name>` alias, and
  `delete_blobstore` re-counts against fresh SPDK state immediately
  before the destructive RPC instead of trusting a discovery
  snapshot.
- Frontend strictness: zero `any` types; `noUncheckedIndexedAccess`.

### Removed

- **Fabricated dashboard data.** The Remote Storage tab (pure
  client-side mocks; no backend routes ever existed) and the snapshot
  list's invented per-snapshot storage consumption are gone. The
  snapshot tree's real backend analytics (SPDK bdev consumption)
  remain.

### Changed

- The frontend image's `nginx.conf` is the single source of truth;
  the chart no longer overlays it with a ConfigMap.

## [1.4.0] - 2026-07-03

Tier-2 hot rejoin ships: non-disruptive standby admission for
attached RWO volumes. Validated at 2–4 replicas through staggered
multi-failure drills: zero acked-write loss across 145,000+ fsync'd
writes, 5 controller deaths, 12+ leg kills, and one full raid
collapse.

### Added

- **Hot rejoin (Tier-2).** Leased quiesce windows (100–200 ms esnap
  path; O(delta) inline fenced-final-delta path, chosen adaptively by
  a delta estimator), epoch catch-up with coverage-aware source
  selection, esnap localization with local-chain resume, crash-decode
  reconciler (adopt/scrub/resume/demote), defensive unquiesce, and
  per-volume rejoin claims. `spdk-tgt` 1.4.0 = SPDK v26.05 + raid
  skip_rebuild / leased-quiesce patch v3. Operator runbook:
  `docs/tier2-operator-runbook.md`. Drill-only fault knob
  `FLINT_HOT_REJOIN_FAULT` (never set in production).
- **NFSv4 state persistence across server replacement** (`state.db`
  on the export volume) — closes 1.3.0's "dirty open state lost at
  bounce" limitation. Locks remain memory-only.
- Node agents reap dead reconnect-looping NVMe-oF controllers.
- Operations dashboard phases 0–2d: backend-enforced bearer auth,
  TanStack Query data layer + backend aggregate cache, live replica
  sync state, live volume detail, engine event timeline with
  hot-rejoin windows, bulk disk initialization, and OpenAPI-generated
  frontend types.

### Fixed

- **Latent 1.3.0 shared-volume unstage bug (found by this release's
  gate).** NodeUnstage classified NFS consumers by `findmnt` on the
  staging path, but RWX/ROX consumers mount at publish time — so
  every shared-volume consumer unstage ran the block teardown, whose
  per-replica sweep could delete the NFS server's live backing
  exports. Classification now reads the PV's access modes (`findmnt`
  only as a fallback).
- Staggered-failure fixes from the 3-failure drill campaign: chase and
  catch-up sources resolve via the record's live uuid and fail over by
  lineage coverage; E_f cuts on each survivor's live head; the
  localization backfill and phase-4 admission sources are
  coverage-probed; the orphan sweep learned the hot-rejoin name
  shapes; esnap-resume prefers the local chain.

## [1.3.0] - 2026-06-12

Self-healing release: every common single-failure (replica node loss,
consumer spdk-tgt restart, lone container restart, same-node reschedule
race) now heals autonomously, typically within ~3 minutes and without
workload restarts. All changes validated live on AWS i4i clusters with
forced failure injection.

### Added

- **Consumer data-path self-healing (4 layers).** Storage-baseline
  recovery re-adopts disks after a lone `spdk-tgt` restart (~30 s);
  data-path-lost detection flags volumes whose raid vanished under a
  live attachment (3-strike, PV annotation + events); in-place repair
  rebuilds the raid and loopback export with a **pinned NVMe namespace
  identity** so the kernel initiator reattaches without a workload
  restart; and the cutover orchestrator bounces as a last-resort
  fallback. Escape hatch: `FLINT_DATA_PATH_REPAIR=disabled`.
- **Scheduling escalation for cutover bounces.** Every bounce applies a
  self-expiring `NoSchedule` taint (`disk.chert.us/bounce`,
  TTL `FLINT_CUTOVER_TAINT_SECS`, default 120 s) to the bounced node so
  the replacement cannot reuse the stale staged volume — reassembly
  bounces are now deterministic instead of scheduler-dependent.
- **Orphan sweep (§10-14).** Node agents reap lvols and NVMe-oF
  subsystems whose owning PV no longer exists (3-strike confirmation,
  strict parsers, ublk-verified ephemeral handling).
  `FLINT_ORPHAN_SWEEP=disabled` to opt out.
- Dashboard backend `/healthz` endpoint; liveness/readiness probes
  moved off the aggregate `/api/dashboard` endpoint.

### Fixed

- **RWX volume identity aliasing (six fixes).** An RWX volume's three
  identities (user PV, synthetic backing PV, volumeHandle) corrupted
  each other: zombie raids at unstage blocked every later restage; a
  permanent data-path false positive drove endless NFS-pod bounce
  loops; duplicate epoch/catch-up streams broke snapshot lineage and
  standby admission; replica exports were squatted under alias NQNs;
  an RWX consumer's unstage could detach the live raid's legs; and NFS
  server bounces invalidated every client file handle (now pinned per
  volume via `PNFS_INSTANCE_ID`; foreign handles answer `NFS4ERR_STALE`
  so clients recover by re-walking).
- Retention pin lifecycle: held until standby admission (not copy
  completion) and advanced with the standby's chase mark — epoch
  history no longer grows unbounded behind a chasing standby.
- Dashboard: unreachable nodes can no longer hang the aggregate fetch
  past the liveness deadline (bounded per-node timeouts), and the
  frontend no longer substitutes mock data when the backend is
  unreachable — it keeps last-known data and shows an error banner.

### Known limitations

- **RWX cutover transparency requires clean client state.** A client
  holding dirty open state (unsynced writes) across an NFS server
  bounce can have those writes dropped: the server's NFSv4 state is
  in-memory and does not survive pod replacement. Read-mostly and
  fsync-disciplined workloads ride through transparently. Persistent
  state (SQLite backend on the exported volume) is the next milestone.
- Migration from ≤1.2.0: existing volumes cross onto the pinned
  namespace identity at their next detach/restage; existing NFS server
  pods mint stable file-handle ids at their next recreation.

## [1.2.0] - 2026-06-11

- **Incremental replica rebuild** (phases 1–5b) and superblock-less
  raids.
- **Bounded unstage umount** — a wedged NFS mount can no longer hang
  `NodeUnstageVolume` indefinitely.

## [1.1.1] - 2026-06-10

- **NVMe-oF fencing admits the consumer node.**
  `ControllerPublishVolume` whitelisted the controller pod's host NQN
  instead of the consuming node's, so every cross-node single-replica
  attach was fenced out with EIO. (1.1.0 introduced the phase-0
  fencing and was superseded by this tag without a standalone
  release.)

## [1.0.0] - 2026-05-04

First stable release. Production-ready for SPDK-based deployments;
no-SPDK deployments supported with documented feature subsets. From
this release onward, breaking changes to the CSI gRPC surface,
StorageClass parameters, or `volume_context` keys require a `MAJOR`
version bump.

### Storage architecture

- **High-performance local block storage via SPDK userspace I/O.**
  Bypasses the kernel block layer; delivers full NVMe bandwidth from
  a userspace target backed by `ublk` on each worker. Per-worker
  hugepage and disk requirements documented in the README.
- **Multi-replica volumes via NVMe-oF RAID across nodes.** RAID-1
  mirrors and optional RAID-5f, transparent to the NFS protocol layer.
  Survives single-disk and single-node loss without client-visible
  outages beyond the underlying NVMe-oF reconnect window.
- **pNFS data path** (RFC 8881 FILE layout). Parallel-server NFSv4.1
  with stripes across multiple data servers; opt-in via StorageClass
  `parameters.layout: pnfs`. Single-host bench shows ~1.6× write
  throughput over single-server NFS at fsync=1 (ADR 0003); cross-host
  scaling measurable via the included Kubernetes bench harness
  (`make test-pnfs-cross-host`).
- **Volume snapshots and clones** in SPDK mode via `bdev_lvol_snapshot`
  and `bdev_lvol_clone`. Instant copy-on-write; space-efficient.
- **Online volume expansion** without downtime.
- **CSI inline ephemeral volumes** for pod-scoped temporary storage.

### pNFS production hardening

- **Persistent NFSv4.1 / pNFS server state** (`Phase B`). Client IDs,
  sessions, stateids, layouts, and pNFS file handles survive MDS pod
  restarts via a SQLite-backed `StateBackend` (WAL + NORMAL crash-
  safe). Kernel clients reconnecting after a restart resume against
  the same record set with no `STALE_CLIENTID` or `BAD_STATEID` storm.
  Verified end-to-end via `make test-pnfs-restart` with byte-for-byte
  hash matching across restart.
- **DS death recovery** (`Phase A`). Heartbeat monitor detects a dead
  data server, fans out `CB_LAYOUTRECALL` to all affected client
  sessions via the back-channel, and forcibly revokes layouts after
  the RFC 5661 §12.5.5.2 deadline if clients don't return them.
  Verified end-to-end via `make test-pnfs-recall`.
- **NFSv4.1 RFC conformance.** Pynfs full suite: 167 PASS / 4 FAIL /
  91 SKIP (5.8× the original audit baseline of 26 PASS). Six suites
  at 100%, nine more above 70%. The four remaining failures are
  documented niche cases that do not cascade or corrupt data.

### CSI integration

- **StorageClass `parameters.layout: pnfs`** opts a volume into the
  pNFS data path. Default StorageClasses use single-server NFS or
  direct SPDK block per existing chart configuration.
- **`volume_context` namespaces.** Production keys live under
  `disk.chert.us/*` (SPDK mode) and `pnfs.chert.us/*`
  (pNFS mode). These namespaces are stable from 1.0.0; new keys may
  be added in `MINOR` releases, removals or renames require `MAJOR`.
- **VolumeSnapshot CRD preflight.** At controller startup, the driver
  checks for the cluster-wide `VolumeSnapshot{,Class,Content}` CRDs
  and logs a one-line warning with the install command if any are
  missing. Non-fatal: non-snapshot RPCs work without the CRDs.
- **Snapshot guards for unsupported volume types.** `CreateSnapshot`
  and `CreateVolume`-from-snapshot/PVC return `FAILED_PRECONDITION`
  (final, non-retryable per CSI) for pNFS volumes, replacing a prior
  `NOT_FOUND`-induced retry loop in `external-snapshotter`.

### Operations & ergonomics

- **Helm chart** for installation under Kubernetes 1.21+. Optional
  pNFS mode (`pnfs.enabled: true`); SPDK enabled by default.
- **Web dashboard** for disk discovery, initialization, and monitoring.
- **`NOTES.txt`** rendered after `helm install` surfacing the
  `VolumeSnapshot` CRD prerequisite explicitly.
- **Test surface:** 330 Rust unit tests, KUTTL system tests across
  SPDK + pNFS paths, Lima e2e harnesses for pNFS protocol / restart /
  recall flows, and a scaffolded cross-host bench harness.

### Deployment modes

| Mode | Storage backend | Snapshots | Replication | Status |
|---|---|---|---|---|
| Production-SPDK | SPDK blobstore | ✅ Native COW | ✅ NVMe-oF RAID | Recommended |
| Production-no-SPDK (single-server NFS) | Filesystem | ⏸️ Roadmap | ❌ Customer-provided | Supported |
| Production-no-SPDK (pNFS) | Filesystem | ❌ Not supported | ❌ Customer-provided | Supported with limits |
| Dev/QE (Kind/Lima) | Loopback | Optional | None | Dev only |

### Container images

Published to Docker Hub under the `dilipdalton/` namespace for
`linux/amd64`:

```
dilipdalton/flint-csi-driver:1.0.0
dilipdalton/spdk-target:1.0.0
dilipdalton/flint-dashboard:1.0.0
```

Aliases: `:1.0`, `:1`, `:latest`. **Production deployments should pin
to an immutable tag (`:1.0.0`).** The chart's `values.yaml` defaults
to `:latest` for development convenience; production users should set
each `images.<component>.tag` to `"1.0.0"`.

### Known limitations

- **pNFS volumes do not support snapshots in any deployment mode.**
  Snapshot RPCs against pNFS sources return `FAILED_PRECONDITION`.
  Workaround: use a non-pNFS StorageClass for volumes that need
  snapshots, or use SPDK mode for performance + snapshot capability.
- **No-SPDK volumes have no Flint-level replication.** Durability
  comes from the underlying block volume (EBS/PD/Ceph RBD/etc.). For
  cross-node redundancy without external durable storage, use SPDK
  mode with NVMe-oF RAID.
- **`linux/arm64` container images are not published in this release.**
  ARM64 is a planned target; x86-64 ships first to match the primary
  deployment fleet (Cloudera customer infrastructure and current QE/CI).
  ARM64 builds will follow in a subsequent release.
- **`VolumeSnapshot` CRDs are a cluster-wide prerequisite** not
  installed by the Flint chart (cluster-singleton; bundling them
  would conflict with other CSI drivers). Without them, the bundled
  `snapshot-controller` Deployment will `CrashLoopBackOff`. See
  README "Snapshot Prerequisites" for the install command. The Flint
  controller logs a startup warning if missing.
- **pNFS Flex Files (FFL) layout is not implemented and is deferred
  indefinitely.** Replication is handled at the SPDK NVMe-oF RAID
  layer (below the protocol); FFL would duplicate that capability
  with client-side write amplification and a separate rebuild
  scanner. Decision recorded in
  `docs/plans/pnfs-production-readiness.md`.

### Upgrade notes

This is the first tagged release. There are no prior stable versions
to upgrade from. Operators running pre-1.0 builds should reinstall
fresh against `v1.0.0`. The pre-1.0 git history is preserved at the
`archive/config` and `archive/disk_mgmt` tags for forensic reference;
neither tag represents a supported upgrade source.

### Security

No security advisories at this release.

[Unreleased]: https://github.com/ddalton/flint/compare/v1.67.0...HEAD
[1.67.0]: https://github.com/ddalton/flint/compare/v1.66.0...v1.67.0
[1.66.0]: https://github.com/ddalton/flint/compare/v1.65.0...v1.66.0
[1.65.0]: https://github.com/ddalton/flint/compare/v1.64.0...v1.65.0
[1.64.0]: https://github.com/ddalton/flint/compare/v1.63.0...v1.64.0
[1.63.0]: https://github.com/ddalton/flint/compare/v1.62.1...v1.63.0
[1.62.1]: https://github.com/ddalton/flint/compare/v1.62.0...v1.62.1
[1.62.0]: https://github.com/ddalton/flint/compare/v1.61.3...v1.62.0
[1.61.3]: https://github.com/ddalton/flint/compare/v1.61.2...v1.61.3
[1.61.2]: https://github.com/ddalton/flint/compare/v1.61.1...v1.61.2
[1.61.1]: https://github.com/ddalton/flint/compare/v1.61.0...v1.61.1
[1.61.0]: https://github.com/ddalton/flint/compare/v1.60.3...v1.61.0
[1.60.3]: https://github.com/ddalton/flint/compare/v1.60.2...v1.60.3
[1.60.2]: https://github.com/ddalton/flint/compare/v1.60.1...v1.60.2
[1.60.1]: https://github.com/ddalton/flint/compare/v1.60.0...v1.60.1
[1.60.0]: https://github.com/ddalton/flint/compare/v1.59.1...v1.60.0
[1.59.1]: https://github.com/ddalton/flint/compare/v1.59.0...v1.59.1
[1.59.0]: https://github.com/ddalton/flint/compare/v1.58.0...v1.59.0
[1.58.0]: https://github.com/ddalton/flint/compare/v1.57.1...v1.58.0
[1.57.1]: https://github.com/ddalton/flint/compare/v1.57.0...v1.57.1
[1.57.0]: https://github.com/ddalton/flint/compare/v1.56.0...v1.57.0
[1.56.0]: https://github.com/ddalton/flint/compare/v1.55.0...v1.56.0
[1.55.0]: https://github.com/ddalton/flint/compare/v1.54.0...v1.55.0
[1.54.0]: https://github.com/ddalton/flint/compare/v1.53.0...v1.54.0
[1.53.0]: https://github.com/ddalton/flint/compare/v1.52.0...v1.53.0
[1.52.0]: https://github.com/ddalton/flint/compare/v1.51.0...v1.52.0
[1.51.0]: https://github.com/ddalton/flint/compare/v1.50.0...v1.51.0
[1.50.0]: https://github.com/ddalton/flint/compare/v1.49.0...v1.50.0
[1.49.0]: https://github.com/ddalton/flint/compare/v1.48.0...v1.49.0
[1.48.0]: https://github.com/ddalton/flint/compare/v1.47.0...v1.48.0
[1.47.0]: https://github.com/ddalton/flint/compare/v1.46.0...v1.47.0
[1.46.0]: https://github.com/ddalton/flint/compare/v1.45.0...v1.46.0
[1.45.0]: https://github.com/ddalton/flint/compare/v1.44.0...v1.45.0
[1.44.0]: https://github.com/ddalton/flint/compare/v1.43.0...v1.44.0
[1.43.0]: https://github.com/ddalton/flint/compare/v1.42.0...v1.43.0
[1.42.0]: https://github.com/ddalton/flint/compare/v1.41.1...v1.42.0
[1.41.1]: https://github.com/ddalton/flint/compare/v1.41.0...v1.41.1
[1.41.0]: https://github.com/ddalton/flint/compare/v1.40.0...v1.41.0
# 1.40.0 was cut AFTER 1.41.0 (which reserved the number), so it is
# compared against v1.41.0 rather than v1.39.0 — that diff is the
# passthrough work and nothing else.
[1.40.0]: https://github.com/ddalton/flint/compare/v1.39.0...v1.40.0
[1.39.0]: https://github.com/ddalton/flint/compare/v1.38.0...v1.39.0
[1.38.0]: https://github.com/ddalton/flint/compare/v1.37.0...v1.38.0
[1.37.0]: https://github.com/ddalton/flint/compare/v1.36.0...v1.37.0
[1.36.0]: https://github.com/ddalton/flint/compare/v1.35.1...v1.36.0
[1.35.1]: https://github.com/ddalton/flint/compare/v1.35.0...v1.35.1
[1.35.0]: https://github.com/ddalton/flint/compare/v1.34.0...v1.35.0
[1.34.0]: https://github.com/ddalton/flint/compare/v1.33.0...v1.34.0
[1.33.0]: https://github.com/ddalton/flint/compare/v1.32.0...v1.33.0
[1.32.0]: https://github.com/ddalton/flint/compare/v1.31.0...v1.32.0
[1.31.0]: https://github.com/ddalton/flint/compare/v1.30.0...v1.31.0
[1.30.0]: https://github.com/ddalton/flint/compare/v1.29.0...v1.30.0
[1.29.0]: https://github.com/ddalton/flint/compare/v1.28.0...v1.29.0
[1.28.0]: https://github.com/ddalton/flint/compare/v1.27.0...v1.28.0
[1.27.0]: https://github.com/ddalton/flint/compare/v1.26.0...v1.27.0
[1.26.0]: https://github.com/ddalton/flint/compare/v1.25.2...v1.26.0
[1.25.2]: https://github.com/ddalton/flint/compare/v1.25.1...v1.25.2
[1.25.1]: https://github.com/ddalton/flint/compare/v1.25.0...v1.25.1
[1.25.0]: https://github.com/ddalton/flint/compare/v1.24.0...v1.25.0
[1.24.0]: https://github.com/ddalton/flint/compare/v1.23.0...v1.24.0
[1.23.0]: https://github.com/ddalton/flint/compare/v1.22.0...v1.23.0
[1.22.0]: https://github.com/ddalton/flint/compare/v1.21.0...v1.22.0
[1.6.0]: https://github.com/ddalton/flint/compare/v1.5.0...v1.6.0
[1.5.0]: https://github.com/ddalton/flint/compare/v1.4.0...v1.5.0
[1.4.0]: https://github.com/ddalton/flint/compare/v1.3.0...v1.4.0
[1.3.0]: https://github.com/ddalton/flint/compare/v1.2.0...v1.3.0
[1.2.0]: https://github.com/ddalton/flint/compare/v1.1.1...v1.2.0
[1.1.1]: https://github.com/ddalton/flint/compare/v1.0.0...v1.1.1
[1.0.0]: https://github.com/ddalton/flint/releases/tag/v1.0.0
