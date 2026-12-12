# Breaking Flint on purpose: the restart drills behind every release

*Dilip Dalton · 2026-12-12*

Every Flint release has to survive the restart gate before it ships. The gate is 16 drill runs on three EC2 nodes. They kill storage processes, cut network paths and partition nodes while PostgreSQL commits under load. The release script will not publish a chart without a passing record.

On Flint 1.67.0, every drill passed and no acknowledged commit was lost. On 1.67.0's first release candidate, the gate caught a recovery bug that had passed every other test. It left a volume one replica short for five minutes. This article covers what the drills do, what they found, how the gate itself was tested, and, briefly, how Flint performed beside Mayastor on equal hardware.

*Disclosure: I am the author and maintainer of Flint, so this is not a neutral account. It makes no claims about other storage projects. Where Mayastor appears, it reports only what we observed running it, at the version named, on our own test cluster. This article was drafted with Claude (Anthropic) and edited by me.*

## What Flint is

Flint is a Kubernetes CSI driver for block volumes and shared volumes. It runs an SPDK target on every node, which polls its own CPU cores and needs hugepages. A replicated volume is a RAID1 on the node that runs the application. Each write goes to a local replica and is mirrored to replicas on other nodes over NVMe-oF/TCP. Each read goes to the replica with the fewest reads in flight, so under load the remote replicas serve some of them.

![A three-replica Flint volume on a three-node Kubernetes cluster: the application's node runs the RAID1 inside its SPDK target, over the local replica and NVMe-oF/TCP legs to the replicas on the other two nodes](../architecture/csi/flint-replicated-volume.svg)

*A three-replica Flint volume, as both the drills and the benchmark below ran it. Drawn by [`docs/architecture/csi/replicated-volume.py`](../architecture/csi/replicated-volume.py).*

Shared ReadWriteMany volumes are exported over NFS by a server pod that Flint manages. Everything below ran Flint 1.67.0 (driver 1.67.0, spdk-tgt 1.11.0) on Kubernetes 1.34.

## Why a release needs a gate

In August 2026, a change gave the kernel NVMe initiator on the application's node a 20-second fail-fast bound. It passed every unit test. But a storage target takes 20 to 125 seconds to restart. So for almost three months, in every release, a slow restart under a mounted volume ended in a read-only filesystem.

Nothing caught it until the restart drills ran again in October, and 1.60.2 fixed it. Since then, the release script refuses to publish a chart without a passing restart-gate record.

## How the gate runs

The gate runs on three EC2 i4i.2xlarge nodes, all of them storage nodes, with the release candidate installed. It takes about 70 minutes. The faults are real:

- **Processes:** storage processes are killed with SIGKILL through AWS Systems Manager.
- **Network paths:** paths are cut with iptables.
- **Nodes:** a node is partitioned off the network until Kubernetes marks it NotReady.

The workload is PostgreSQL 16 on a three-replica volume, with data checksums on and synchronous commit. A load pod commits continuously and appends each acknowledged commit to a ledger. A drill fails if any of these happens:

- An acknowledged commit is missing from the database.
- `pg_amcheck` finds a damaged table or index, or the database logs show corruption.
- The volume is not writable afterwards.
- The volume's attachment, NVMe or mount state disagrees across the nodes.

The shared-volume drills run the same checks through NFS. From the fourth replicated-volume drill on, every replica must be back in sync within five minutes, or the gate fails. So each drill after it starts from a fully redundant volume.

## The drills

The 16 runs are 12 drills, four of them run twice. A kernel-level test runs first. Every drill also has to pass the checks above.

| Drill | What it breaks | What else must hold |
| --- | --- | --- |
| Kernel test | Stops the target under a kernel NVMe controller on the same node | The controller waits out the outage, its loss timeout then fails it, and a blocked unmount is released |
| 2.2a | Kills the storage target on the node hosting the RAID | The RAID is repaired in place |
| 1.9, twice | The same kill on Postgres's node; the second lands during Kubernetes' restart back-off | Postgres stays on its node, and writes resume within 180 s |
| 2.7 | Kills the targets of both remote replicas at once | Writes continue on the local replica |
| 2.11 | Deletes the flint-csi-node pod, node agent and storage target together, on all three nodes at once | No replica is rebuilt short or served from a degraded path |
| 2.12, twice | Restarts the RAID host's target, then black-holes one replica's NVMe/TCP port | The replica is dropped, then rejoins and catches up |
| 2.13, twice | Kills the RAID host's target under a raw block volume | Every block written is read back intact |
| 212L | 2.12, then kills the rejoin's copy source 4 s after the rejoin commits | The stuck replica is demoted within 150 s, and all replicas return to sync |
| 2.14 | Partitions the application's node off the network | Its old replica is marked stale and rebuilt, never reused as it is |
| 3.1 | Moves a shared volume's NFS server to another node | Never two NFS servers at once; file ownership unchanged |
| 3.2 | Deletes the NFS server pod | No stale file handles on the clients |
| 3.3a, twice | Kills the target under the NFS server | The NFS server is not restarted |
| 3.8 | Ten rounds of shared-volume churn | File ownership unchanged |

![No acknowledged commit lost: the longest pause per drill ranged from 5 s to 138 s, in two full restart-gate runs on Flint 1.67.0](2026-12-restart-drills/commit-pauses.svg)

<details>
<summary>The chart's numbers: the longest pause between consecutive acknowledged commits, in seconds</summary>

| Drill | Gate run 1 | Gate run 2 |
| --- | ---: | ---: |
| 2.11 | 138 | 138 |
| 2.14 | 117 | 128 |
| 212L | 82 | 108 |
| 2.12 again | 133 | 106 |
| 2.12 | 77 | 73 |
| 1.9 again | 38 | 42 |
| 3.2 | 31 | 40 |
| 1.9 | 27 | 27 |
| 3.3a again | 26 | 26 |
| 3.1 | 20 | 24 |
| 3.8 | 21 | 23 |
| 2.2a | 15 | 15 |
| 3.3a | 35 | 14 |
| 2.7 | 6 | 5 |

From `results.csv` (`stall_s`) of two full gate runs on Flint 1.67.0, EC2 3 × i4i.2xlarge, 2026-12-12. The chart is drawn by [`commit-pauses.py`](2026-12-restart-drills/commit-pauses.py).

</details>

Most drills pause commits for longer than 20 seconds, the bound that shipped from August to October 2026. With that bound in place, the October runs of 1.9 and 3.3a ended in read-only filesystems. Drill 2.13 runs a raw block volume with no Postgres, so it is not plotted: its I/O resumed in 19 s and 30 s, with every block intact.

## What the gate caught in 1.67.0-rc1

The first release candidate of 1.67.0 failed the gate. Five minutes after drill 2.13, one replica of the Postgres volume was still not back in sync.

The cause was a race in the replica rejoin. A restarted replica rejoins by catching up from a healthy one. If that copy source died just after the replica had joined, the replica waited out a 300-second grace period before Flint demoted and rebuilt it. For those five minutes, the volume had two good copies instead of three. 1.67.0 hands the replica off within 60 seconds instead.

Whether a gate run hits this depends on where the replicas land. 1.66.0 had the same code and passed the gate, on a different placement. So the gate now has a drill that makes the race happen on purpose. Drill 212L runs 2.12, and four seconds after the rejoin commits it kills the copy source.

- **On 1.67.0-rc1:** the stuck replica was demoted after 356 seconds, against a limit of 150.
- **On 1.67.0:** it took 56 seconds.

## A pass is a sample of one

A drill that passes once has passed on one placement and one timing. So the gate now does three more things:

- It runs the race-prone drills twice.
- It moves the RAID to a different node with each release.
- It writes where every drill ran into the gate record.

The new gate then had to prove itself. A test that cannot fail proves nothing, so the new drill was also run against the known-bad 1.67.0-rc1, where 212L failed as it should.

The gate's first full run on 1.67.0 failed too, and that failure was the gate's own. Drill 2.13 started while a replica from the drill before was still copying. 2.13's kill took that copy's source, and the replica needed about five and a half minutes to be rebuilt. The gate now waits for every replica to be in sync before 2.13 begins. The second full run passed all 16 drill runs.

## Performance beside Mayastor, briefly

We ran Flint 1.67.0 and Mayastor 2.12.2 (OpenEBS chart 4.6.2) on the same three EC2 i7ie.6xlarge nodes. Both are built on SPDK: Flint on SPDK 26.09 with its own patches, and Mayastor on OpenEBS's fork of SPDK 25.05 ([pinned in spdk-rs](https://github.com/openebs/spdk-rs/blob/0eb8ec9c05acfb09a74b11df576be1be88ec5e11/nix/pkgs/libspdk/default.nix)). The drivers took turns, three runs each. The setup was equal:

- **Polling cores:** each driver had two, on the same two CPUs.
- **Settings:** three-replica volumes, with everything else at its default. With those defaults, the kernel's NVMe connection to the volume had 24 I/O queues under Flint and 2 under Mayastor.
- **Load:** fio ran on one node, on CPUs clear of the polling cores. With both drivers, it reached the volume through a target on that same node.

The table gives the median of each driver's three runs. fio's CPUs were chosen by measuring Flint alone, so we also reran Mayastor's tests with fio on several other CPUs, to check that the choice did not hold it back.

| Test (fio, 4 KiB unless noted) | Flint 1.67.0 | Mayastor 2.12.2 |
| --- | --- | --- |
| Random read, 4 jobs × queue depth 32 | 362k IOPS, p99 0.82 ms | 168k IOPS, p99 3.82 ms |
| Random write, 4 jobs × queue depth 32 | 173k IOPS, p99 1.22 ms | 105k IOPS, p99 5.60 ms |
| 70% read / 30% write, 4 jobs × queue depth 32 | 185k + 79k IOPS, read p99 0.93 ms | 103k + 44k IOPS, read p99 3.88 ms |
| Sequential read, 1 MiB | 4.67 GB/s | 1.86 GB/s |
| Sequential write, 1 MiB | 620 MB/s | 620 MB/s |

**Big writes tied.** Sequential writes ran at about 620 MB/s with both drivers. With three replicas, every write has to reach two other nodes, and 620 MB/s matches AWS's limit of 5 Gbps for a single network flow between instances outside a cluster placement group ([AWS: single-flow traffic](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/ec2-instance-network-bandwidth.html)). So the network set that number, not either driver.

**Reads show the biggest gap.** With both drivers, the remote replicas served reads too. During a 70-second random-read run with 128 requests in flight, Mayastor's reads split exactly evenly across the three nodes' disks. Flint's local disk served 48% of them and the two remote disks the rest: SPDK's RAID1, whose read path Flint leaves unchanged, sends each read to the replica with the fewest reads in flight. With one request at a time, a read took 88 µs on average with Flint and 290 to 360 µs with Mayastor. Sequential reads ran at 4.67 GB/s with Flint and 1.86 GB/s with Mayastor, three times the 620 MB/s write ceiling.

**Writes are closer.** With 128 requests in flight, Flint completed 1.65 times as many writes per second as Mayastor, against 2.15 times as many reads. Single-request writes were too sensitive to the setup to rank. Just moving fio to another CPU changed Mayastor's rate by 40%, and Flint's varied from run to run as well, so we do not compare them.

**The tail stayed short.** With 128 requests in flight, Flint's 99th-percentile latency stayed under 1.3 ms in every test and run. Mayastor's was between 2.2 and 6.8 ms, depending on the test and on where fio ran. With these defaults, Flint's connection had 24 I/O queues to Mayastor's 2; we did not test whether that accounts for the difference.

**What this does not show.** This is one cluster shape: three i7ie.6xlarge nodes outside a placement group, two polling cores per driver, default settings. Inside a cluster placement group, AWS allows 10 Gbps per flow, so the write ceiling and the read results could change. We did not test that, and we did not tune Mayastor beyond its defaults.

## What the drills do not cover yet

- **Losing a whole node.** Drill 2.8 terminates a node and checks that its replica is placed elsewhere and rebuilt. It needs a fourth node, and it was off in these runs.
- **212L's inconclusive path.** When the kill misses its window, 212L retries once. On EC2 it hit the window on the first try in all three runs, so that path has been tested only against stubs.
- **More shapes.** The gate runs one instance type (i4i.2xlarge), one kernel, and one workload volume at a time.
- **A laptop.** In a kind cluster, the kernel's NVMe controllers never reconnect after a target restart. So the gate needs real VMs for now.

## Try it

You need nodes with a spare NVMe or SSD disk each, hugepages reserved, and the `nvme-tcp` kernel module loaded. [The README's quick start](../../README.adoc#csi-quick-start) lists the exact steps.

1. Install the chart:

   ```bash
   helm install flint-csi \
     oci://registry-1.docker.io/dilipdalton/flint-csi-driver-chart --version 1.67.0 \
     --namespace flint-system --create-namespace
   ```
2. Open the dashboard (`kubectl port-forward -n flint-system svc/flint-dashboard 3000:3000`) and initialize the disks Flint may use. Initializing erases them.
3. Create a claim on the `flint` StorageClass, or on your own class with `numReplicas: "3"` for a replicated volume.

The gate is [`tests/chaos/restart-gate.sh`](../../tests/chaos/restart-gate.sh), and every release's record is in [`tests/chaos/gate-records/`](../../tests/chaos/gate-records/). Issues and questions are welcome on [GitHub](https://github.com/ddalton/flint/issues).

Flint is open source under the MIT License and is provided without warranty. Test it on your own hardware before trusting it with data.

OpenEBS, Mayastor, Kubernetes, PostgreSQL, SPDK, AWS and EC2 are trademarks of their respective owners. Flint is an independent project, not affiliated with or endorsed by any of them.
