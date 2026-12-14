# Flint's SPDK patch series

The spdk-tgt image (`docker/Dockerfile.spdk`) is upstream SPDK at the tag in
[`BASE`](BASE) plus these patches, applied in order with `git apply`. Each
patch is a `git format-patch` commit: its message says what it changes, why,
and where it stands upstream.

Never edit a patch file by hand. Work on the series in a scratch clone of
upstream SPDK (no fork) with [`scripts/spdk-patches.sh`](../../scripts/spdk-patches.sh):

```sh
scripts/spdk-patches.sh tree /path/spdk         # SPDK at BASE + the series, one commit per patch
#   ... amend a commit, or commit a new patch on top ...
scripts/spdk-patches.sh test /path/spdk         # unit tests: blob, lvol, vbdev_lvol, raid, raid1
scripts/spdk-patches.sh export /path/spdk       # rewrite this directory (and BASE)
scripts/spdk-patches.sh check                   # applies to BASE exactly as the image build does
```

`test` needs SPDK's build dependencies (its `scripts/pkgdep.sh`; the
image's builder installs them). On a host without root, a missing Python
module can come from the distribution's package unpacked into a scratch
directory: `apt-get download python3-tabulate && dpkg-deb -x python3-tabulate_*.deb DIR`,
then `PYTHONPATH=DIR/usr/lib/python3/dist-packages`.

Upgrading SPDK is `tree /path/spdk <tag>`. `git am -3` merges a patch
whose surrounding code moved and stops on a real conflict (resolve it, then
`git -C /path/spdk am --continue`). A patch that upstream has merged comes
out empty (`git -C /path/spdk am --skip`) and drops out of the series. Then
`test`, `export`, review the diff of this directory, and run the release
gates (the restart gate and the EC2 drills) on the new image.

The base moved from v26.05 to v26.09 on 2026-11-02. Only 0006 stopped:
v26.09 generates its RPC decoders from `schema/schema.yaml`, so the patch's
hand-written decoders became schema entries (its raid code is unchanged).
The other eleven applied with their changed lines identical. 0013 is new
with v26.09. The assessment behind the move is
[`docs/spdk-2609-upgrade/README.md`](../docs/spdk-2609-upgrade/README.md).

Any change here changes the spdk-tgt image: `scripts/release.sh` refuses a
release whose chart still pins an spdk-tgt tag older than the last change
to this directory or the Dockerfile.

## The patches

| # | Patch | Kind | Upstream |
|---|---|---|---|
| 0001 | nvmf: name the listener address when a host is refused | diagnostics | Flint only |
| 0002 | lvol: FLUSH persists the blob's metadata (F5) | fix | candidate, not filed |
| 0003 | ublk: log whether the bdev takes FLUSH | diagnostics | Flint only |
| 0004 | blob: batched metadata reads in bs_recover (F5) | performance | candidate, not filed |
| 0005 | blob: log blobstore unload start and completion | diagnostics | Flint only |
| 0006 | bdev/raid: skip_rebuild on add, leased quiesce RPCs | feature (hot rejoin) | Flint only; 26.09 has no equivalent |
| 0007 | blob: up to 32 cluster allocations in flight per channel (F74) | performance | candidate, not filed |
| 0008 | blob: never write an extent page over md page 0 | fix | [Gerrit 29555](https://review.spdk.io/c/spdk/spdk/+/29555), spdk/spdk#3113 |
| 0009 | blob: ops that reach a cluster during its allocation wait their turn | fix | [Gerrit 29556](https://review.spdk.io/c/spdk/spdk/+/29556), spdk/spdk#2144 (the unmap part is Flint's) |
| 0010 | blob: zero a cluster before mapping it unwritten | fix (data exposure) | candidate, not filed |
| 0011 | bdev/uring: WRITE_ZEROES through the kernel's zeroout | performance | candidate, not filed; see Gerrit 28716 |
| 0012 | blob: a write that covers a new cluster is the cluster's only write | performance (0010's cost) | candidate with 0010, not filed |
| 0013 | bdev: lvol and raid bdevs report a volatile write cache | fix (v26.09 hosts stop sending FLUSH) | Flint only |
| 0014 | bdev/raid: membership barrier: hold raid1 writes that miss a lost base until the loss is confirmed | feature (catch-up: the record before the ack) | Flint only |
| 0015 | bdev/uring, blob, nvmf: a FLUSH or a FUA write reaches the drive | fix (an fsync, a journal commit or an O_DSYNC write was acknowledged with the data in the drive's volatile write cache) | candidate, not filed |
| 0016 | bdev/raid: bdev_raid_create takes "" for an empty raid1 slot | feature (a leg unreachable at stage can rejoin online) | candidate, not filed |

The order is the order the patches were written in. Several touch
`lib/blob/blobstore.c` and depend on the ones before them, so the numbers
are not grouped by kind; this table is. Status of what we filed:
[`docs/spdk-upstream-tracking.md`](../docs/spdk-upstream-tracking.md).

0014 is off unless `bdev_raid_create` passes `membership_barrier` (raid1
only). The driver passes it, with `barrier_hold_ms: 0` (hold until
recorded), whenever the node's spdk-tgt lists `bdev_raid_confirm_membership`
and the chart's `driver.membershipBarrier` is not `disabled`. The node agent
records each loss the raid reports in the volume's sync record, then
confirms it, or fails the held writes of a consumer the volume has left
(`spdk-csi-driver/src/membership_barrier.rs`; design:
`docs/incremental-replica-rebuild.md` §12, "The record shape, as built").
The patch's RPCs:
- `bdev_raid_confirm_membership(name, seq, uuid)` refuses a uuid that is
  not the raid's (`-ESTALE`);
- `bdev_raid_fail_membership(name, uuid)` fails the held writes, and every
  later one, until a confirm;
- the `get_bdevs` report's `settled` says no loss was being noted while it
  was read.

A failed base write the raid cannot place fails the whole write, and a slot
whose loss is unconfirmed refuses a new base with `-EAGAIN`.

Tested (2026-12-05) by unit tests, its own in `bdev_raid_ut` and
`raid1_ut` and every suite `spdk-patches.sh test` runs, on an arm64 build
(valgrind clean). It was also tested on an x86 image built from
`Dockerfile.spdk`, by
[`scripts/spdk-barrier-live.sh`](../../scripts/spdk-barrier-live.sh). Real
writes through a raid1 whose third base fails one are held, and a confirm
with the wrong uuid leaves them held. With the right one they complete,
with the data on both good bases. Otherwise they fail at `barrier_hold_ms`,
or at once on `bdev_raid_fail_membership`. Not tested yet: I/O from an
NVMe-oF initiator against a running spdk_tgt, and the driver against a
cluster.

0016 changes nothing unless `bdev_raid_create` names a base bdev `""`,
which v26.09 refuses. With it, a raid1 without a superblock leaves that
slot empty, as a member the online raid lost leaves its slot (name and uuid
null, not operational), and comes online with the members named (at least
one); `bdev_raid_add_base_bdev`, with a rebuild or `skip_rebuild`, fills it
later. Other levels, a superblock, or fewer members than the level needs
are refused with `-EINVAL`. The empty slot takes the smallest member's
size, and records no barrier loss. NodeStage names `""` for each member it
leaves out (`spdk-csi-driver/src/raid_empty_slot.rs`), so a hot rejoin adds
the leg to the live raid when it returns, and a 2-replica volume with one
leg reachable is a raid `[leg, ""]` rather than served direct. Against an
spdk-tgt without 0016 the create is refused before anything is made, and
the stage assembles as before: the leg rejoins only at the next stage (a
hot rejoin is not eligible, PR #108), and one leg is served direct.

Tested (2026-12-09) by two new `bdev_raid_ut` tests and every suite
`spdk-patches.sh test` runs, and through the RPC by
[`scripts/spdk-empty-slot-live.py`](../../scripts/spdk-empty-slot-live.py)
against an spdk_tgt built from the series tree (no hugepages, no PCI): it
passed, and against the same tree without 0016 it was refused at the first
create. Not tested yet: an spdk-tgt image, and I/O through the raid.

Until 2026-10-22 these were loose files in `spdk-csi-driver/`
(`nvmf-hostlog.patch` ... `blob-alloc-window-order.patch`), each applied by
its own `patch -p1` line in the Dockerfile. Each commit message names its
old file. The conversion was checked byte for byte: v26.05 plus `git apply`
of this series gives the same tree as v26.05 plus `patch -p1` of the old
files.

`test/unit/lib/nvmf/ctrlr.c/ctrlr_ut` did not link with 0001 until
2026-11-02, when 0001 gained the `spdk_nvme_transport_id_trtype_str` stub it
needs (the image builds no unit tests, so nothing noticed);
`spdk-patches.sh test` runs it now.
