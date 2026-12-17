# Point-in-time snapshots on lean — design

Status: **DESIGN, modelled before code.** No code yet. The model is
`lean/formal/snapshot/LeanSnapshot.tla` and its results are in §10. Written
2026-12-17 against `main` at `aa6d4bfe`. Line numbers are at that commit.

## 0. What a snapshot is

A snapshot is a **named, immutable view of a whole workspace tree as it
was at one instant**. Other pods mount it read-only while the live
workspace keeps changing. It is one consistent tree, not a history of
each file: every path in it shows the version the workspace cited at
that instant, and nothing later.

The motivating use is promotion. A workspace's files are frozen at the
moment someone promotes them to a scheduled job, and the job reads the
frozen tree on every run, however the workspace moves on.

Not in scope here:
- per-file version history;
- restoring a snapshot over the live tree, or rolling back (§12);
- a writable copy of a snapshot, which is a branch
  (`flint-lean-branching-design.md`);
- snapshots shared across prefixes;
- the legacy single-object layout. A cut on a legacy workspace is
  refused, and its next publish migrates it first.

## 1. What lean has today

Every piece a snapshot needs exists, except keeping an old generation.

- **A publish is one atomic swap of the whole tree.** The pointer
  `.flint/lean/current` is "the ONLY mutable metadata object"
  (`manifest.rs:116-124`). A commit, a UI save and a takeover rotation each
  move it with one compare-and-swap.
- **File bytes are never overwritten.** Every write lands at a fresh handle
  `files/<path>@<flush>` (`lib.rs:686-695`), and a retired handle is never
  cited again (immutable-objects design, R3).
- **File lists are shared between generations.** The pointer names
  content-addressed chunks, and a publish writes only the chunks that
  changed.
- **An old generation survives about 10 minutes.** Each commit logs what
  it stopped citing (`cas_write_retiring`, `manifest.rs:1269`). The
  collectors spare a log younger than the retire age G
  (`RETIRE_GRACE_SECS = 600`, `manifest.rs:1499`) and delete what it names
  after that.
- **Three collectors run in a writer's commit section, after its CAS**
  (`barrier.rs:1660-1810`):
  - the **reaper** deletes the handles a due log names that the installed
    document does not cite (`untracked.rs:363`);
  - the **orphan sweep** deletes every handle the installed document does
    not cite, that no young log names, and that is older than 600 s by
    write age (`untracked.rs:237`). #143 has it spare what the current
    document cites as well (F1, §10);
  - the **chunk sweep** deletes chunks the live pointer does not name,
    behind a fence on the pointer's etag (`manifest.rs:1636`).

Nothing in lean can name an old generation, keep one, or mount one:
- The chunk sweep says so itself: "Adding one back means retaining pointer
  SNAPSHOTS so their chunk sets are enumerable" (`manifest.rs:1621-1627`).
- The read-only reader follows every publish (`reader.rs:1-12`).
- `load_from` only ever starts from the live pointer (`manifest.rs:493`).

## 2. The design in one paragraph

A snapshot is a copy of the pointer, stored as an immutable **body**
object. It is **registered in the pointer itself**: a map from snapshot
name to body, set by an ordinary pointer CAS. Because registration is a
CAS on the pointer, a snapshot can only ever capture the document that
was current when its CAS landed, and that document cites only live
objects. From then on:
- **every pointer write carries the registry forward,** and prunes the
  entries whose drop is older than G;
- **every collector spares what the registry names.** The sweeps read
  it from the pointer the orphan sweep now re-reads just before deleting,
  and the reaper from the pointer its pass installed (§6);
- **dropping a snapshot is one CAS** that marks its entry `dropping`. The
  entry, and so everything it names, stays spared for G (§7);
- **a pinned reader** resolves the name once, checks out the body, and
  never moves.

All snapshot state is in the pointer. No snapshot verb writes a second
object that a collector must also find, so no verb can be half done.

A format gate makes a pre-snapshot binary refuse such a workspace,
because that binary would otherwise drop the registry and delete the
snapshots' files.

## 3. Objects

**The registry**, a new pointer field:

```
"snapshots": { "<name>": { "body": "<key>", "seq": <captured seq>, "at": <unix s>,
                           "dropped_at": <unix s, only once dropped> } }
```

- It is small: one entry per snapshot. Each entry names its body and
  never embeds the chunk list, so the pointer stays a few hundred bytes
  plus the entries. The pointer is read on every idle tick, so its size
  is the cost to watch (§11).
- The registry is authoritative. A body nothing registers is not a
  snapshot, whatever its key says.

**The body** is at `.flint/lean/snapshots/<name>-<uuid>`. It is written
once (`If-None-Match: *`) and is a `Pointer` without the registry: the
captured `seq`, `chunks`, `tombstones`, `sole_writer`, `boundary_source`
and `epoch`. Its chunks are the live pointer's chunks at the cut. No
chunk is written or rewritten by a cut.

**The gate** (§9): while the workspace has the snapshot format, the
pointer names its chunk list under a key pre-snapshot binaries do not
know.

## 4. Cutting a snapshot

**A standalone cut** captures the current document.
1. Load the pointer `P` (etag `e`). Refuse if `P` is on the legacy layout
   or already registers the name.
2. PUT the body `B = P` without the registry, at a fresh key.
3. CAS the pointer `If-Match: e` with `P` plus `snapshots[name] = B`.
   `seq` goes up, as for every pointer write. Entries are unchanged, so a
   reader's cheap path loads nothing new.
4. On a lost CAS, start again from step 1 with a **new body built from
   the document the retry CASes over**. The first body is left as an
   unregistered orphan for the body sweep (§6).

Step 4 is the rule implementations get wrong. `commit_edit` re-runs its
edit closure on each attempt against the newer document
(`manifest.rs:659-707`). A closure that captured the body key from the
first read registers a body of a document the pointer has already moved
past. Such a body can cite a handle that the intervening commit retired
and that a collector may already have deleted. The model's
`Bug_CutRetryStaleBody` is that closure.

**A cut with a publish** is the exact form of "freeze what I just
published". The barrier writes the body for the document it is about to
install (it knows the chunk list before its pointer CAS,
`publish_chunk_list`, `manifest.rs:1151-1231`) and registers it in the
same CAS. A lost CAS re-merges and rebuilds the body, by the same rule as
step 4.

Neither form needs a lease. The CAS is the serialization point, exactly
as for the gateway's lease-free edits.

## 5. Every pointer write carries the registry

The registry is "theirs" to every writer. A commit copies it from the
document its CAS replaces, and only the snapshot verbs change it. Four
sites build a pointer today, and each has to carry it:

| site | today |
|---|---|
| a writer's view commit (`barrier.rs:1459`) | builds `ChunkedDoc` from the merge |
| `cas_write_chunked` (`manifest.rs:1130`), so `commit_edit`, the ingress sweep's adoptions and the barrier's whole-document path | builds `ChunkedDoc` from the `LeanManifest` |
| the gateway's overlay edit (`manifest.rs:868-879`) | builds `ChunkedDoc` and `Pointer` field by field, from nothing |
| the takeover rotation (`manifest.rs:1441`) | `..p.clone()`: carries it already |

A site that forgets drops every snapshot with no error. The collectors
then take their files. The gateway's overlay edit is the likeliest to
forget, because it starts from nothing. The model's
`Bug_CommitDropsRegistry` is any of these sites forgetting.

Carrying the registry is also when an expired drop is pruned (§7). A
write leaves out an entry whose `dropped_at` is at least G in the past,
by the writer's clock. That is the clock the retire logs already use.

## 6. Collection

**The spare set** is everything an entry in the registry names, in
whatever state the entry is:
- the entry's body;
- the body's chunks and tombstones object;
- every handle the body's entries cite.

Bodies are immutable and chunks are content-addressed, so a body's object
set is computed once and cached by body key. A pass pays only for bodies
it has not seen.

**Which registry.** The orphan sweep now re-reads the pointer just before
it deletes, as its fix for F1 (§10). The orphan sweep and the body sweep
spare by the registry in that read, and it is all they need:
- **A snapshot registered during the pass** is in it.
- **A snapshot dropped during the pass** is too, because a drop only
  marks its entry (§7).
- **An entry pruned during the pass** was dropped more than G ago, so
  nothing is owed to it any more.

**The reaper** runs before that read, and needs no read of its own. It
spares by the registry of the pointer its pass installed. Its candidates
are handles whose retire logs were due when the pass read its ledger,
and a retired handle is never cited again (R3). So a snapshot that names
one copied a pointer from before the handle retired. Its CAS is If-Match
on that pointer, so it registered before the retirement too, which is
before the pass began. The installed registry names it.

No timing assumption about the pass is needed. A pass may outlive G.

The model checks the alternatives:
- Sparing by the installed registry in the sweeps as well fails once a
  pass outlives G (`Design_RegistryAtInstalled`). A snapshot cut during
  the pass is in no registry the pass reads.
- Under the assumption that a pass ends within G (T0), the installed
  registry is enough everywhere (`Design_RegistryAtInstalledT0`).
- A second read for the reaper holds and adds nothing
  (`Design_RegistryAtDelete`). So does sparing by both registries
  (`Design_RegistryBoth`).

Each collector:
- **The reaper** spares the spare set of the installed registry, and
  **the orphan sweep** that of its re-read (above). The model's collector
  does both (`GcDelete`).
- **The chunk sweep** takes the registry from the pointer it already
  fences on (`before`, `manifest.rs:1641-1668`), and unions the spare
  set's chunks into its reference set:
  - a registration between `before` and the fence moves the etag, and the
    pass aborts;
  - one after the fence names `before`'s chunks, or chunks a later
    publish wrote or rewrote, which the grace covers (rule 4).

  This is the shape `LeanChunkGC.tla` already checks. `retained` is set
  by the same CAS that moves `live` (`PubCas`, `:120`), and
  `Inv_RetainedComplete` (`:234`) holds.
- **The generation sweep** is not affected, because snapshots require the
  chunked layout.
- **The body sweep is a new collector, the fourth.** It deletes a body
  that no registry entry names and that is older than its grace: a cut
  whose CAS never landed, or a pruned snapshot's. It reads the registry
  with the same fence as the chunk sweep.
  - **Timing assumption T2:** a cut's body PUT precedes its CAS by less
    than the body sweep's grace. The chunk sweep makes the same
    assumption about a publish (`GraceCoversPublish`).
  - Without T2 the body sweep takes a body whose cut then registers it
    (`Design_CutOutlivesGrace`).

**Who collects is unchanged.** Writers collect, in the commit section,
under the cell. The gateway and readers never collect.

## 7. Dropping a snapshot

A drop is one CAS. It sets the entry's `dropped_at` and keeps the entry.
While the entry is there, every collector spares what it names, so a
pinned reader mid-checkout finishes. The first pointer write after G
leaves the entry out (§5). The body and whatever only it named then
become ordinary garbage for the body sweep, the orphan sweep and the
chunk sweep.

**A first draft did it in two steps, and the model refuted it.** The
draft removed the entry and wrote a retire log naming the body, and the
collectors spared the bodies their ledger's young logs named. That fails
when a cut and its drop both fall inside one collection pass that
outlives G. The pass's registry reads, at its start and at its delete,
never contain the entry, and its ledger was read before the drop's log
existed. So the body sweep took a body a young log still named, and the
next pass could no longer list the snapshot's handles. The checker found
this in seven steps (`Inv_SpareSetReadable`). With the grace in the
registry it cannot happen, and no crash can fall between two halves of a
drop.

A drop names its time by the dropper's clock, as a retire log does. A
skewed clock shortens or lengthens the grace by the skew, as it does for
retire logs today.

## 8. Reading a snapshot

**The pinned reader** is a checkout from the body, never from `current`:
1. Read the pointer and resolve `name` to its body. An unknown name, or a
   dropped one, is refused.
2. Load the body and check the tree out read-only. It is never synced,
   never re-resolved and never published. The tree is on node-local disk,
   so it is fixed once the checkout ends.
3. If a fetch finds an object missing, re-read the pointer:
   - the entry is gone: the snapshot was dropped more than G ago. Refuse
     the mount and say so;
   - the entry is still there, dropped or not: the snapshot is corrupt.
     Fail loudly, as `load_from` does for a hole under an unchanged
     pointer.

`load_from`'s restart is not usable here as it stands. On a missing chunk
it re-reads **`current`**, compares that etag with the etag of the
pointer it loaded, and restarts on the live pointer
(`manifest.rs:533-556`). Handed a body, it would find the etags differ on
every miss and silently serve the live tree as the snapshot. A pinned
load passes its own revalidation, the registry check above. The model's
`Bug_PinnedRestartsOntoLive` is the unmodified restart.

**Surfaces:**
- **`FlintLeanWorkspace.spec.snapshot: <name>`.** A CR naming a snapshot
  mounts it read-only for every consumer, and refuses `serviceAccounts`
  (write access). The CSI attributes are unchanged: what a volume mounts
  comes from the CR (`s3csi/attrs.rs:129-137`).
- **Gateway routes:**
  - `POST /snapshots {name}` cuts the current document;
  - `GET /snapshots` lists them;
  - `DELETE /snapshots/{name}` drops one;
  - `GET /snapshots/{name}/files/{path}` reads a file.

  Cut and drop need write access. Read needs read access.
- **The boundary verb:** `echo <name> > .flint/snapshot` asks the next
  barrier for a cut with its publish. Phase 2.

## 9. Upgrade

**Why a pre-snapshot binary must refuse.** It ignores unknown pointer
fields: `Pointer` has no `deny_unknown_fields`. That costs the snapshots
twice over:
- **On its next commit** it rebuilds the pointer without the registry,
  and every snapshot is dropped at once.
- **On its next collection pass** it spares nothing a snapshot names.

Both happen in mixed-version windows, such as a rolling node upgrade or
an old gateway replica.

**The gate.** Lean already handles layout changes this way: the step-one
binary refuses a chunked pointer because it doesn't know the field
(`manifest.rs:132-141`). While the registry has any entry:
- the pointer names its chunk list under a new key, `chunks_s`, instead
  of `chunks`;
- a pre-snapshot binary then finds "names no entries at all"
  (`manifest.rs:201`) and refuses to load, commit or collect;
- a snapshot binary reads either key.

The gate may follow the registry, reverting to `chunks` once the last
entry is pruned. A drop's grace lives in its entry, so nothing a
pre-snapshot binary cannot see is still owed by then. The model checks
both choices (`Design_GateFollowsRegistry` and the sticky design).

**F1's fix must ship first.** A pre-snapshot binary's collection pass can
start before the first cut and delete after it. With F1's fix, its
orphan sweep re-reads the pointer before deleting. It meets the snapshot
format there, refuses it, and deletes nothing. Without the fix, nothing
stops it taking a handle the new snapshot captured
(`Design_OldBinaryLacksSweepFixSnap`). It would also lose live data on
its own (F1). So the snapshot release's predecessor must carry the fix
(#143).

## 10. The model

`lean/formal/snapshot/LeanSnapshot.tla` is a module of its own beside
`LeanChunkGC.tla`. Its contents:
- one live document of paths to handles;
- committers;
- a cutter and a dropper;
- one collector pass at a time;
- a pinned reader;
- an optional pre-snapshot binary.

Its `README.md` maps each action to the code it stands for. Its
invariants are the promises, not the mechanism:

| invariant | promise |
|---|---|
| `Inv_LiveComplete` | every handle the live document cites is in the store |
| `Inv_SnapshotComplete` | every body the registry names, and every handle it cites, is in the store |
| `Inv_SpareSetReadable` | a body some entry names is never gone, so a collector can always list what to spare |
| `Inv_SnapshotKept` | a cut that was acknowledged stays live until it is dropped |
| `Inv_SnapshotIsTheCutInstant` | a snapshot is the document its registration CAS replaced |
| `Inv_PinnedSound` | a pinned reader serves only its snapshot's bytes, and finds a handle missing only after a drop older than G |

**Results** (2026-12-17, tla-mc 0.4.3, compiled), with G allowed to
elapse inside a collection pass:
- **The design holds exhaustively:**
  - one snapshot name, exact counts: 516,969,667 distinct states, depth 24;
  - two names, with the view and the symmetry: 219,795,708, depth 23.
- **Every rule is load-bearing:** turned off one at a time, each fails
  the invariant it carries, within twelve steps.
- **Every probe is reached.**
- **Each alternative in this document** gives the verdict its section
  states: the reverting format gate and a second registry read for the
  reaper hold, and the installed registry alone for the sweeps fails.

The model's `README.md` has every run, and the 34-machine run of the
largest world.

What modelling changed here is recorded in the model's `FINDINGS.md`:
- **A defect in shipped code (F1), unrelated to snapshots.** The orphan
  sweep judged by the document its pass installed, so a UI save committed
  during a pass longer than the 600 s grace was deleted while the live
  document cited it. It was confirmed against the shipped barrier, and is
  fixed in #143. That fix is also what this design's collectors read the
  registry from.
- **Two corrections the checker forced:**
  - the drop's grace moved from a retire log into the registry (§7);
  - F1's fix must ship before snapshots (§9).
- **Which registry each collector needs:** a first draft spared by the
  installed registry and re-read it before each delete as well. The
  sweeps need only the re-read, and the reaper only the installed one.
- **Four hazards from reading the code** to write the model, now rules
  here:
  - §4 step 4: rebuild the body when a cut retries its CAS;
  - §5: the gateway's overlay edit must carry the registry;
  - §8: a pinned load must not use `load_from`'s restart;
  - §9: the format gate.

## 11. Costs

- **Pointer size.** Each registry entry is about 100 bytes, read on every
  idle tick and written on every commit. A workspace with thousands of
  snapshots pays for them there. No cap is proposed; whether one is
  needed is an open question.
- **Storage.** A snapshot keeps every handle and chunk it names, until it
  is dropped. A snapshot of an unchanged tree costs one body object.
- **Collection.**
  - One body load per new snapshot. The body's object set is then cached,
    and its chunks are usually already in the chunk cache.
  - The body sweep: one LIST of `snapshots/` per pass.
  - The registry read is the orphan sweep's re-read, which F1's fix adds
    anyway.
- **A drop.** One CAS. The entry stays in the pointer for G.
- **A cut.** One pointer GET, one body PUT and one pointer CAS. No chunk is
  written.

## 12. Open questions

1. **Restore.** Making a snapshot the live tree again must not re-cite
   retired handles, or R3 (and the reaper's unconditional delete) falls.
   A restore that copies each handle server-side to a fresh handle and
   commits the copies keeps R3. Not designed here.
2. **Retention policy.** Who drops snapshots: the caller, a CR field
   (`keepSnapshots`), or a lifecycle rule. Unbounded retention is the
   default this design gives.
3. **Cut at a seq.** The ack a publish returns names a seq. `POST
   /snapshots {name, seq}` could refuse unless the current pointer is still
   at that seq, for callers that want a standalone cut to mean exactly
   what they published. The combined verb already does.
