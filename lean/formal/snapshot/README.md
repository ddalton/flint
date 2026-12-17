# LeanSnapshot.tla: point-in-time snapshots, modelled before code

The design is `docs/plans/flint-lean-snapshots-design.md`. This module checks
its race: the snapshot verbs (cut, drop, a pinned read) against the
collectors that delete what nothing cites. It was written before any
snapshot code exists, the corpus's usual order.

It is a module of its own, beside `../LeanChunkGC.tla`, for the reason that
one was. The question is what the collectors may delete once something
other than the live pointer keeps handles alive. `LeanP1.tla` answers a
different question (what a writer's tree is owed) and is far too large to
carry this one too. The chunk sweep's half of the answer is already
`LeanChunkGC.tla`'s `retained`: a set of superseded pointers, updated by
the same CAS that moves `live`, which is what a registration is here.
`Inv_RetainedComplete` holds there.

```
./gen-cfgs.sh                     # the cfgs, from the table in the script
./check.sh -workers 40            # every cfg against its "expect:" line
./trace.py results/X.log doc reg  # a counterexample, one line per state
```

## What it holds

- **The pointer:** the live document `doc` (path to handle), `seq`, the
  registry `reg` (name to body), each entry's state `rstat` (`live`,
  `dropping`, or `expired` once G has passed since its drop) and the
  format `fmt` (§9's gate).
- **The store:**
  - the handles present, which ones are fresh, and what the retire logs
    name, young (`retiring`) and due (`aged`);
  - the bodies present, and which ones are fresh.
- **The actors:** any number of committers, one cutter, one collector
  pass at a time (passes run under the cell), one pinned reader, and
  optionally a pre-snapshot binary that commits and collects.

Handles are tokens `<<path, gen>>`. A handle is never overwritten and never
cited again once a document stops citing it (R3), and the model keeps both
by construction.

## Each action, and the code it stands for

| action | the code (or the design section, where there is no code yet) |
|---|---|
| `Commit(p)` | Any pointer CAS over new entries. A writer's barrier, the gateway's `commit_edit` and overlay edit (`manifest.rs:644`, `:868`) and the ingress sweep (`untracked.rs:61`). Upload and CAS are one step; their race is `LeanP1.tla`'s. `logged = FALSE` is a crash between the CAS and `log_retired` (`cas_write_retiring`, `manifest.rs:1269`). The commit carries the registry and leaves out every expired entry (design §5). `old = TRUE` is a pre-snapshot binary: it rebuilds the pointer without the registry, in the old format. |
| `CutRead`, `CutPut`, `CutCas`, `CutAbort` | The standalone cut, design §4. `CutCas` is `If-Match` on the read. Lost, the design starts over with a new body. `CutAbort` is a cutter that dies, leaving its body unregistered. |
| `Drop(n)` | Design §7: one CAS that marks the entry `dropping` and keeps it. |
| `Age` | The retire age G (`RETIRE_GRACE_SECS`, `manifest.rs:1499`), which is also the orphan sweep's write-age grace (`UNTRACKED_GRACE_SECS`, `untracked.rs:30`). Both are 600 s, so one clock. A `dropping` entry becomes `expired`. |
| `GcFix` | The start of a writer's collection pass, right after its CAS. The ledger (`retire_ledger`, `untracked.rs:315`) and the installed document (`barrier.rs:1675-1690`) are fixed here. `old = TRUE` is a pre-snapshot binary's pass. |
| `GcDelete` | `reap_retired` (`untracked.rs:363`): due handles the installed document does not cite. `sweep_orphans` (`untracked.rs:237`): old handles it does not cite and no young log names, and, with F1's fix, that the current document does not cite either. Design §6 adds the spare set (the reaper's from the installed registry, the sweeps' from the orphan sweep's re-read) and the body sweep. |
| `PinStart`, `PinFetch`, `PinDone` | The pinned reader, design §8. The mutation of `PinFetch` is `load_from`'s restart onto `current` (`manifest.rs:533-556`). |

## The promises

| invariant | promise |
|---|---|
| `Inv_LiveComplete` | every handle the live document cites is in the store |
| `Inv_SnapshotComplete` | every body the registry names, in any state, and every handle it cites, is in the store |
| `Inv_SpareSetReadable` | a body some entry names is never gone, so a collector can always list what to spare |
| `Inv_SnapshotKept` | a cut that was acknowledged stays live until someone drops it |
| `Inv_SnapshotIsTheCutInstant` | a snapshot is the document its registration CAS replaced |
| `Inv_PinnedSound` | a pinned reader serves only its snapshot's bytes. It meets a missing handle only after a drop more than G ago, and then refuses cleanly |

`Inv_SpareSetReadable` keeps the model honest. The ghost `bodyOf` keeps a
body's contents after the body is deleted; no collector can read them
there.

## Rules, alternatives and timing assumptions

Every rule constant is TRUE in the design. Each `Bug_` cfg turns one off.

| constant | design § | its cfg | verdict |
|---|---|---|---|
| `SweepRereadsCurrent` | 6 (F1's fix) | `Bug_SweepJudgesByInstalled`; `…NoSnapshots`, the live document alone | `Inv_LiveComplete`, 4 in both: finding F1 |
| `CollectorsSpareSnapshots` | 6 | `Bug_CollectorsIgnoreSnapshots` (today's collectors) | `Inv_SnapshotComplete`, 6 |
| `CommitCarriesRegistry` | 5 | `Bug_CommitDropsRegistry` | `Inv_SnapshotKept`, 4 |
| `CutRebuildsBody` | 4 | `Bug_CutRetryStaleBody`; `…Harm` without the instant stamp | `Inv_SnapshotIsTheCutInstant`, 4; `Inv_SnapshotComplete`, 6 |
| `DropKeepsEntry` | 7 | `Bug_NoDropGrace` (the entry removed at once) | `Inv_PinnedSound`, 9 |
| `BodySweepGrace` | 6 | `Bug_BodySweepNoGrace` | `Inv_SnapshotComplete`, 5 |
| `PinnedRevalidates` | 8 | `Bug_PinnedRestartsOntoLive` | `Inv_PinnedSound`, 12 |
| `FormatGate` | 9 | `Bug_NoFormatGate` | `Inv_SnapshotKept`, 4 |
| `OldHasSweepFix` | 9 | `Design_OldBinaryLacksSweepFix`; `…Snap`, the live document unchecked | `Inv_LiveComplete`, 4; `Inv_SnapshotComplete`, 7 |
| `GateSticky` | 9 | `Design_GateFollowsRegistry` (the gate reverts) | holds |
| `RegistryRead` (`"split"` in the design) | 6 | `Design_RegistryAtDelete` (`"delete"`); `Design_RegistryBoth` (`"both"`); `Design_RegistryAtInstalled` (`"installed"`) and `…T0` | holds, with exactly the design's state count; holds; `Inv_SnapshotComplete`, 6, and under T0 holds |
| `PassWithinGrace` (T0, FALSE in the design) | 6 | `MCSnapT0`; `Design_T0RereadSparesNothing` | holds; holds: under T0 the orphan sweep's re-read never spares anything |
| `CutWithinGrace` (T2) | 6 | `Design_CutOutlivesGrace` | `Inv_SnapshotComplete`, 6 |

The steps are each counterexample's depth. Every probe (`Probe_*.cfg`) is
reached in the design's world: a cut, a retried cut, a collection, an old
binary's commit, a drop, a pruned entry, a pinned read finished and one
refused after a drop, a captured handle whose retire log is due, G
elapsing inside a pass, and an orphan the re-read spared.

## Results (2026-12-17)

- **Checker and builds.** tla-mc 0.4.3 as published (`cargo install --locked`),
  compiled. One checker per cfg, built once with `-codegen` and run with 40
  workers. Every run is of this directory's spec and cfgs as committed.
- **The S and W worlds** ran on one machine each (40 logical CPUs, 125 GB).
- **The X world** runs as one `-cluster` search over 34 such machines.
- **The reductions.** S has none, so its counts are exact. W and X use
  `VIEW StrictView` and `SYMMETRY Sym`, which keep the verdicts exact but
  not the counts (see `../README.md`, "Ghost-state reduction").

| cfg | world | verdict | distinct states | depth | time |
|---|---|---|---|---|---|
| `MCSnap` | S | holds | 516,969,667 | 24 | 416 s |
| `Design_RegistryAtDelete` | S | holds | 516,969,667 | 24 | 413 s |
| `Design_RegistryBoth` | S | holds | 517,167,711 | 24 | 366 s |
| `Design_GateFollowsRegistry` | S | holds | 594,858,338 | 24 | 535 s |
| `MCSnapT0` | S | holds | 148,119,085 | 24 | 83 s |
| `Design_T0RereadSparesNothing` | S | holds | 148,119,085 | 24 | 131 s, on a busier machine |
| `Design_RegistryAtInstalledT0` | S | holds | 147,410,703 | 24 | 80 s |
| `MCSnapWide` | W (reduced) | holds | 219,795,708 | 23 | 368 s |
| `MCSnapX` | X (reduced), 34 machines | running | | | |
| the 14 `Bug_`/`Design_` must-fails | S | each its named invariant | 4,038 to 30,389,713 | 4 to 12 | under 13 s each |
| the 11 probes | S | each reached | 3 to 12,100,734 | 1 to 10 | under 4 s each |

- **S:** two paths, one snapshot name (so a re-cut after a drop), 3
  commits, 2 cuts, 3 bodies, 1 drop, G twice, 1 crash, 2 passes, 1
  pinned read.
- **W:** S with two names: a drop beside a standing snapshot that shares
  its handles.
- **X:** W with 4 commits, 3 cuts, 4 bodies, 2 drops and 3 passes. Past
  depth 19 its frontier no longer fits in memory, and every level waits
  on the disks.

What the model found is in `FINDINGS.md`.

## Deliberate abstractions

- **The upload and its commit are one step.** The orphan sweep's race
  against a writer's upload in flight, and the lease that settles it, are
  `LeanP1.tla`'s (`SweepUnderLease`, `CommitVerifiesUploads`). The
  gateway's save in flight (`GatewaySweepGrace`) is there too.
- **A pass's deletes are one step,** and the orphan sweep's re-read is
  part of it. In the code a save can commit between that read and the
  delete. Such a save's handle is a candidate only if it was PUT more
  than G before the sweep's LIST. Under G3 (a save's PUT precedes its CAS
  by less than G), its CAS then preceded the LIST, and the re-read sees
  it.
- **Chunks are not modelled.** A snapshot's chunks are the live pointer's at
  its CAS, and the chunk sweep fences on the pointer's etag and unions
  every retained pointer's chunks. That is `LeanChunkGC.tla` at `Retain`
  of one or more.
- **One clock.** The retire age, the write-age grace and the drop grace
  are the same 600 s, and `Age` moves all three. A deployment that sets
  them apart is outside this model.
- **One cutter and one pinned reader.** Two cutters race only at the
  pointer CAS, which one cutter against any number of commits already
  exercises.
- **Restore is not modelled,** and is not designed (design §12).
