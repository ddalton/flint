# Catch-up gate: the open runs, 2026-12-04 and 05 (vc cluster)

The runs this directory set up for one large machine ran instead on the on-prem vc cluster,
32 nodes as one `tla-mc -cluster` search (`cluster.sh`), with the tlapm reruns on a 33rd node.
The inputs are `run.sh`'s: the same queue, every cfg and module md5 asserted before tla-mc
starts. `runs.out` has every line, `logs/` every node's log (neither committed).

## The machines and the checkers

- **Cluster:** vc0140 (node 0) and vc0106-0109, vc0111-0130, vc0133-0139, each 40 cores (2×
  Xeon Silver 4114), 125 GB, Rocky 9.7, shared with a CDP cluster. Left out: vc0102 (no ssh),
  vc0103-0105 and vc0110 (an Ozone SCM with a 64 GB heap each), vc0131 (impala leaves 56 GB),
  vc0132 (swapping; the straggler of 2026-11-07).
- **tla-mc 0.4.1** (`784e1a28`, the user's choice over the pinned 0.3.0; flint's tla-mc gate
  passed on it on 2026-12-02, main's `formal/tla-mc-gate/README.md` at `7880c51f`), built on vc0140. Every run is
  compiled: node 0 generates and builds the checker, and the same binary runs on every node.
  `-workers 40 -fpmem 20000 -queue-mem 10000` a node; spill in `/tmp` (1.1 TB free a node).
- **`cluster.sh`** (`9b62139c` drove `item7-crash` and `item7-zombie`; the committed
  `34eb074f` adds `adopt`, `stage`, `qstatus` and `collect`, and staged every queued run from 2026-12-05): `run.sh`'s queue and md5 assertions; every node's checker
  detached, so a run outlives the driving machine's ssh sessions; a watchdog a node that stops
  its checker under 12 GB available or 60 GB free (none fired).
- **tlapm `bfa9468`** on vc0101: the 2026-11-07 controls' build (install sha256 `1453bd21`,
  `../2026-11-07-controls/RESULTS.txt` §1). `tlapm-rerun.sh` (`ba2a90ac`) ran unchanged, with a
  `patch` that is `git apply -p1 --unidiff-zero` (the nodes have no `patch`; the controls'
  diffs have no context lines). The script asserts the flipped proof's md5 after the diff.

## Results

| Run | Verdict | Distinct states | Generated | Depth | Wall |
|---|---|---:|---:|---:|---:|
| `smoke-bug` (positive control), 1 node interpreted, 1 node compiled, 3-node cluster | `Inv_ArrayLeBases` violated, as expected | 71 / 71 / 74 | 116 | 3 | — |
| `item7-crash` | **full pass**, no error | 7,144,950,994 | 51,523,456,595 | 55 | 2,136 s (checked in 2,073.6 s) |
| `item7-zombie` | **stopped at depth 36**, no violation: a node's memory watchdog | 48,796,037,403 to depth 36 | 294,147,775,317 | 36 (of ~45) | 29,645 s |
| `item7-zombie2` (the rerun: `-fpmem 40000 -queue-mem 6000`) | **stopped at depth 33**, no violation: vc0115's memory watchdog | 27,669,643,947 to depth 33 | 151,481,323,538 | 33 | 14,538 s |
| `nodrain-ctl` | **full pass**, no error (on 2026-11-07: clean to depth 26, then out of disk) | 28,022,124,055 | 112,983,459,873 | 49 | 11,056 s (checked in 11,030.2 s) |
| `four-zombie` | **stopped at depth 26**, no violation: vc0106's memory watchdog | 39,971,138,181 to depth 26 | 132,762,494,874 | 26 | 29,126 s |
| `item7g-*` (rev 19, three replicas, six arms) | **all violated** within 70 s: Finding 3, `../2026-12-04-resize-gen/RESULTS.md` | 8.6 M to 22.3 M | | 13, 14 | 70 s each |
| `sf-*` (rev 20's stage fixes, `../2026-12-05-stage-fix/`) | `sf-ctl` violated as expected; the fix arms running from 2026-12-05 18:33Z | | | | |

**The zombie stop (2026-12-05 00:03:55Z).** At about 50 B distinct the fingerprint table
outgrew `-fpmem 20000` and doubled (each checker went from 52-62 GB to 81-94 GB within ten
minutes); vc0106 fell under its watchdog's 12 GB floor and stopped its checker; node 0 logged
`lost node 1: Connection reset by peer` and, with six peers, hung (the rest exited rc 2). Every
state to depth 36 was checked with no violation. The rerun, `item7-zombie2`, starts with a table
twice as large, about 3 B states a node before the next doubling (the projection is 75-85 B).

**The rerun and `four-zombie` stopped the same way (2026-12-05, driverless queues).** In
`item7-zombie2`, vc0115's checker went from 48 to 88 GB between 04:02Z and 04:12Z, its watchdog
stopped it at 11 GB available, and the rest ended `lost node 9` (rc 2). The larger table did not
put the step off: it came at 27.7 B distinct, where the first run's came at about 50 B with
`-fpmem 20000`; what grows is not pinned down. `four-zombie` ended the same way at depth 26: vc0106's
checker went from 52 to 99 GB between 15:09Z and 15:27Z, and queue.sh's stall check stopped the
hung peers at its next tick. Both are clean to their depth. The rev 20 arms run at `-fpmem 16000
-queue-mem 6000` (38 GB a checker at 14 B distinct).

Inputs, asserted for every run: `FlintCatchupSR.tla` `a202f0f8`, `FlintCatchupSRSym.tla`
`b2884e17`, `FlintCatchupSRSymV.tla` `f7dbaffd`; cfgs `R3_SymV_crash_r3f1a3` `74e6f1fd`,
`R3_SymV_zombie_r3f1a3` `02b4e070`, `V_SymV_Bug_NoReserve` `f6908fc3`. (A violation's count is
where the search stopped, so the cluster's 74 is not comparable with 71.)

- **Crash, twice.** The crash arm had already passed in full on 2026-11-10, on 37 vc nodes under
  tla-mc 0.3.0 (logs kept only on the workstation, `../2026-11-09-resize-sym/logs/R3_SymV_crash_r3f1a3-fg/`):
  the same 7,144,950,994 distinct and 51,523,456,595 generated, depth 55, 2,013.7 s. That run
  went unrecorded, so §12 still called the arm bounded. Today's run, a different version on a
  different node count, matches it at every level. The levels peaked at depth 33 (670,726,573
  queued, 303,839,661 on disk); a node peaked at 45 GB, and the tightest kept 50 GB available.

## Gate item 2: the tlapm reruns

Each step alone, one line, a fresh cache, on vc0101 (`logs/vc0101/`). Stretch 20 one at a time,
then the five flipped steps again at stretch 60 side by side.

| Control | Line | Stretch 20 | Stretch 60 |
|---|---|---|---|
| BASE (unflipped) | 3639 | proved (1 proved, 1 trivial), 86 s | |
| BASE (unflipped) | 7970 | proved (1 proved, 2 trivial), 87 s | |
| K-MonitorGuard (`ebce0d04`) | 3639 | **not proved**: 3639:3 failed, 185 s | not proved, 388 s |
| K-StageOracle (`f0ab68c4`) | 3639 | **not proved**: 3639:3 failed, 307 s | not proved, 522 s |
| K-Stamp (`13588c78`) | 7970 | **not proved**: 7970:22 failed, 185 s | not proved, 387 s |
| K-TornExcluded (`19d54cc7`) | 7970 | **not proved**: 7970:22 failed, 187 s | not proved, 388 s |
| K-TornNeverSole (`0e5e65fb`) | 7970 | **not proved**: 7970:22 failed, 188 s | not proved, 388 s |

Every input md5 asserted: proof `9ed5580a` (and each flip's as recorded), Ind `c70f9660`, model
`61ae6829`. The unflipped proof proves both steps quickly, and each flip fails them at stretch 20
and 60. **So no kill on 2026-11-07 was a timeout under load: every control keeps the steps the
controls table names.** The same reruns ran on 2026-11-30 on troveval with a tlapm `bfa9468`
built there, and gave the same verdicts at both stretches (that host's `runs.out`; not recorded
before). tlapm leaves a timed-out obligation's z3 running after it reports the failure; those
were stopped once each chain had ended.
