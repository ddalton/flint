# What modelling the snapshot design found

This records everything `LeanSnapshot.tla` turned up, and how, so the cost
of writing and checking it can be weighed against what it found. "How
found" says whether the model checker found it, or whether it came from
reading the code to write the model:

- **Checker**: the checker produced a counterexample that wasn't expected
  before it ran.
- **Checker, confirmed**: the action was written because reading the code
  suggested the failure; the checker then showed it breaks an invariant.
- **Modeling**: noticed in the code while writing the model; the checker was
  not needed to find it.

| Model | Defects in shipped code | Design corrections | Checker | Checker, confirmed | Modeling |
|---|---|---|---|---|---|
| Snapshots (`LeanSnapshot.tla`) | F1 | D1–D8 | 2 (D7, D8) | 3 (F1, D1, D5) | 4 (D2, D3, D4, D6) |

## Snapshots (`LeanSnapshot.tla`)

Written 2026-12-17, before any snapshot code. It covers the cut, the drop,
a pinned read, the reaper, the orphan sweep, the body sweep and a
pre-snapshot binary. The design holds exhaustively with one snapshot name
(`MCSnap`: 516,969,667 distinct states at depth 24, in 416 s on one 40-CPU
machine) and, under the reductions, with two (`MCSnapWide`: 219,795,708,
depth 23). The runs are in `README.md`.

### In shipped code

| # | Defect | How found | Likelihood | Ticket | Status |
|---|---|---|---|---|---|
| F1 | **The orphan sweep could delete a UI save that had already committed.** It judged citations by the document its own commit installed, not the current one (`sweep_orphans(installed, ...)`, `untracked.rs:237`; called at `barrier.rs:1712`). The gateway commits without the cell, so a save that lands after the writer's CAS is cited only by a newer document. Only the 600 s write-age grace protected it. When the pass reached its orphan sweep more than 600 s after the save's PUT, the sweep deleted the handle, and the live document then cited bytes that did not exist. The pass could be that slow because a long reap ran before it, or the save could have sat that long between its PUT and its CAS. Snapshots play no part. Confirmed against the shipped barrier by a scratch test, since deleted. A whole UI save ran in a hook after the writer's pointer CAS, with `untracked_grace_secs = 0` standing in for the elapsed grace. The writer's barrier reported `swept=1`, the current document cited `ui.txt@ui-…`, and its bytes were gone. The comment on `UNTRACKED_GRACE_SECS` called the grace "churn control, not a safety margin"; for a committed UI save it was the only margin. | Checker, confirmed (`Inv_LiveComplete`; now `Bug_SweepJudgesByInstalledNoSnapshots`, 4 steps, 4,038 distinct states) | Low at the default grace. It needs a pass, or a save in flight, to outlive 600 s. High if a deployment lowers `untracked_grace_secs` on the strength of that comment. | — | Fixed in #143 |

The fix (#143) is in the orphan sweep, not in snapshots. Just before it
deletes, the sweep re-reads the pointer and also spares what the current
document cites. That is one GET, plus one load when the pointer moved.
Its test, `a_ui_save_committed_inside_a_writers_pass_survives_its_orphan_sweep`,
fails with `swept: 1` when the fix is undone. With the fix, T0 (a pass
ends within G) no longer carries the live document. The design assumes
it nowhere (`PassWithinGrace = FALSE`), and the old code is
`Bug_SweepJudgesByInstalled`. In the model, F1 needs a pass that outlives
G: under T0 the re-read never spares anything
(`Design_T0RereadSparesNothing` holds).

### Corrections to the design, before code

| # | Finding | How found | Status |
|---|---|---|---|
| D1 | **Which registry the collectors spare by.** The first draft had them spare by the installed document's registry and re-read it before each delete as well. Under T0 the installed registry alone suffices (`Design_RegistryAtInstalledT0` holds). Without T0 it does not: a snapshot cut during a pass that outlives G is in no registry the pass reads (`Design_RegistryAtInstalled`, `Inv_SnapshotComplete`, 6 steps). The orphan and body sweeps need the delete-time read, which is F1's re-read. The reaper needs only the installed registry: a due handle is never cited again, so a snapshot naming one was cut before the pass began. Reading at the delete for the reaper as well explores exactly the design's 516,969,667 states (`Design_RegistryAtDelete`), so it never changes a deletion; reading both holds and only keeps more (`Design_RegistryBoth`). | Checker, confirmed (each expectation was written before its run) | Design §6 |
| D2 | **A cut retried with its first body.** `commit_edit` re-runs its edit closure against the newer document on every lost CAS (`manifest.rs:659-707`). A closure that captured the body from the first read registers a document the pointer has moved past, and that body can cite a handle a collector has since taken. | Modeling, then the checker showed the harm (`Bug_CutRetryStaleBody`, `Inv_SnapshotIsTheCutInstant`, 4 steps; `…Harm`, `Inv_SnapshotComplete`, 6) | Design §4 step 4 |
| D3 | **The gateway's overlay edit would drop the registry.** It builds `ChunkedDoc` and `Pointer` field by field from nothing (`manifest.rs:868-879`), unlike the other three pointer writes, which start from the document they replace. | Modeling (`Bug_CommitDropsRegistry`, `Inv_SnapshotKept`, 4 steps) | Design §5 |
| D4 | **`load_from` would serve the live tree as the snapshot.** On a missing chunk it compares `current`'s etag with that of the pointer it loaded, and restarts on `current` when they differ (`manifest.rs:533-556`). Handed a snapshot body, they always differ. | Modeling (`Bug_PinnedRestartsOntoLive`, `Inv_PinnedSound`, 12 steps) | Design §8 |
| D5 | **The format gate had to be sticky,** in the drop-log design D7 replaced: a gate that reverted once the registry was empty handed a young drop to a pre-snapshot collector, which could not read the drop's log. With the drop's grace in the registry the reverting gate holds (`Design_GateFollowsRegistry`, 594,858,338 states), so either is allowed. | Checker, confirmed (`Inv_PinnedSound`, 9 steps, in the drop-log design) | Superseded by D7; design §9 |
| D6 | **A pre-snapshot binary would drop the registry and take snapshot files.** `Pointer` ignores unknown fields, so such a binary loads a pointer with a registry, rebuilds it without one on its next commit, and spares nothing on its next pass. | Modeling (`Bug_NoFormatGate`, `Inv_SnapshotKept`, 4 steps) | Design §9 |
| D7 | **A drop in two steps loses a snapshot in a long pass.** The first draft's drop removed the registry entry and wrote a retire log naming the body, and the collectors spared the bodies their ledger's young logs named. Once T0 was dropped, the checker found a cut and its drop that both fall inside one collection pass outliving G. Neither of the pass's registry reads contains the entry, and its ledger was read before the drop's log existed. So the body sweep took a body a young log still named, and the next pass could no longer list what that snapshot needed. The drop is now one CAS that marks the entry `dropping`, pruned by the first commit after G; `Bug_NoDropGrace` (`Inv_PinnedSound`, 9 steps) is a drop that removes the entry at once. | Checker (`Inv_SpareSetReadable`, 7 steps) | Design §7 |
| D8 | **F1's fix must ship before snapshots.** A pre-snapshot binary's pass can begin before the first cut and delete after it. Without F1's fix nothing stops it taking a handle the new snapshot captured (`Design_OldBinaryLacksSweepFixSnap`, `Inv_SnapshotComplete`, 7 steps). With the fix its orphan sweep re-reads the pointer, meets the snapshot format, refuses it, and deletes nothing. | Checker | Design §9 |

The other `Bug_` cfgs (`CollectorsIgnoreSnapshots`, `BodySweepNoGrace`)
and `Design_CutOutlivesGrace` are each one of the design's rules or
assumptions turned off. They measure the model's sensitivity, not new
defects. Each fails its named invariant within six steps.

### Corrections to the model

| # | Gap | Fix |
|---|---|---|
| M1 | The model's collector computed its spare set from the ghost `bodyOf`, which keeps a deleted body's contents. A real collector cannot read a body that is gone, so a run in which one was deleted while an entry still named it passed silently. | `Inv_SpareSetReadable`: a body some entry names is never gone. D7's counterexample is a violation of it. |
