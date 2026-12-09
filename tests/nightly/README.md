# Nightly: the SPDK-side tests CI cannot run

GitHub's hosted runners have no spare disk, no `nvme_tcp` and no hugepages,
so CI (`system-chainsaw`) runs only the nfs-only suite. The SPDK suites,
csi-sanity and the pNFS suite used to run only by hand, mostly at release
time. `box-nightly.sh` runs them against the newest `main` once a night on
one Linux host, so a regression shows up the next morning instead of at the
next release.

| Leg | Script | What runs |
|---|---|---|
| `spdk` | `tests/system/kind-spdk.sh SYS_RW=1` | Chainsaw `standard`, `clean-shutdown`, `replica-rebuild` |
| `barrier` | `tests/system/kind-spdk.sh SUITES=barrier` | the raid1 membership barrier drill (an NVMe-oF cut under a frozen sync record; a kubelet stop under the out-of-service taint), with `/sys` read-only, as it was checked |
| `drop` | `tests/system/kind-spdk.sh SUITES=replica-drop` | the replica-drop drill: a 3-replica volume's leg cut for 8 s and for 90 s, and its spdk-tgt killed, under a QD1 writer; at each fault each replica is snapshotted, exported and read on its own, and the leg must come back in sync and in the raid (`tests/system/kind-replica-drop-drill.sh`; artifacts in `drop/art/`) |
| `sanity` | `tests/sanity/kind-sanity.sh` | csi-sanity, passes `raw-r1 raw-r3 shim-r1 shim-r3` |
| `pnfs` | `tests/system/kind-nfs-only.sh PNFS=1` | the pNFS suite (AUTH_SYS) |

The images are built once per run, as published (`cargo zigbuild`, musl,
`Dockerfile.*.prebuilt`), and every leg runs them with `BUILD=0`. Each leg
gets its own throwaway kind cluster, named `nightly-<leg>`.

**The SPDK legs' disk.** With `SPDK_DISK_SERIAL` set, they run on the whole
disk with that serial, which every SPDK leg WIPES (found by serial: NVMe
device names can swap across reboots). Unset, they run on a loop device over
a sparse file in `$WORK`.

**Two kind traps the SPDK legs work around** (tests/system/README.md, "single-host
limits"; tests/sanity/README.md):

- `SYS_RW=1` remounts each kind node's `/sys` read-write, as a real node's
  privileged pod has it. Read-only, an unstage's `nvme disconnect` fails
  silently, the controller keeps reconnecting until `ctrl_loss_tmo`, and the
  next node's connect of that volume is refused: the second pod of
  snapshot-restore, pvc-clone and volume-expansion, and the clean-shutdown
  remount, then never start.
- The host's `nvme_core io_timeout` is raised to 600 s for the SPDK legs and
  restored after. On kind a kernel NVMe/TCP controller that resets never
  reconnects (the reconnect runs in the host's network namespace), so any
  fault that stalls I/O past the 30 s default loses the path for good, where
  a real node reconnects.

**csi-sanity always runs every spec**, so its leg compares instead of
trusting an exit code: it fails on a failed spec that
`sanity-known-failures.txt` does not list, and on a listed spec that passed
(the list is stale; shorten it in the change that fixed it). The reasons for
each known failure are in `tests/sanity/README.md`.

## Results

On the host, under `$WORK` (`/mnt/nvme/nightly`):

- `results/latest/SUMMARY`: one line per leg, the failing tests, the tail of
  each failed leg's log, and the verdict.
- `results/<UTC stamp>-<sha>/`: `build.log`, `<leg>.log`, the JUnit reports,
  and for sanity `failed.txt`, `new-failures.txt`, `known-but-passed.txt`.
  The newest 30 runs are kept.
- `history.tsv`: one line per run: stamp, commit, `PASS` / `FAIL` / `NO-RUN`
  / `REFUSED`, and each leg's result.

A night on which `main` has not moved since the last run is skipped
(`FORCE=1` runs it anyway).

## The host is the runner's for the night, or nothing runs

The preflight refuses (exit 2, a `REFUSED` line in `history.tsv`) when:

- another kind cluster is up. A leg's cleanup deletes every flint NVMe-oF
  controller in the host kernel, and kind nodes share that one kernel: it
  would cut another rig's volumes;
- a volume group `flintkindspdk` exists that is not on the runner's own loop
  device (another `kind-spdk.sh` over a real disk);
- `/` has less than 15 GB free (kind and docker live there), or `$WORK`
  less than 60 GB.

A killed run's own leftovers (`nightly-*` clusters, its loop device) are
removed instead.

## Install (once per host)

Needs docker, kind, kubectl, helm, chainsaw, cargo-zigbuild, go, python3,
lvm2, the `nvme_tcp` module, passwordless sudo, and `loginctl enable-linger`
for the user, so a user timer runs with nobody logged in.

```sh
git clone --depth 1 https://github.com/ddalton/flint ~/nightly/src   # the runner's alone
mkdir -p ~/nightly/bin ~/.config/systemd/user
install -m 755 ~/nightly/src/tests/nightly/{box-nightly.sh,junit-failures.py} ~/nightly/bin/
cp ~/nightly/src/tests/nightly/flint-nightly.{service,timer} ~/.config/systemd/user/
# ~/nightly/env (optional) is sourced first: put this host's PATH there.
systemctl --user daemon-reload && systemctl --user enable --now flint-nightly.timer
```

The clone must stay under `$HOME`: a snap-packaged docker reads build
contexts nowhere else. The runner resets it to `origin/main` on every run,
so never work in it. The `SUMMARY` says when `main`'s `box-nightly.sh` no
longer matches the installed copy; reinstall then.

Run one now: `systemctl --user start flint-nightly` (or
`FORCE=1 ~/nightly/bin/box-nightly.sh`). Follow it with
`journalctl --user -fu flint-nightly`.

The timer fires at 02:00 Pacific and only if the host is up then: a missed
night is not run at boot, when the host may have been started for other
work.
