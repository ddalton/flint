----------------------------- MODULE LeanSnapshot -----------------------------
(***************************************************************************)
(* Point-in-time snapshots on lean, modelled before any code.              *)
(* Design: docs/plans/flint-lean-snapshots-design.md.                      *)
(*                                                                         *)
(* A snapshot is a body (an immutable copy of the pointer's entries) that   *)
(* the pointer's REGISTRY names. Every snapshot verb is one pointer CAS: a *)
(* cut registers an entry, a drop marks it `dropping`, and the first       *)
(* commit after G has elapsed prunes it. So everything the collectors must *)
(* spare is in the one object they read anyway. The subject is the race   *)
(* between those verbs and the collectors: the reaper and the orphan sweep *)
(* (untracked.rs), and the new body sweep. The chunk sweep's half is       *)
(* LeanChunkGC.tla's `retained`, which is set by the same CAS that moves   *)
(* the pointer, as a registration is here.                                 *)
(*                                                                         *)
(* Objects are HANDLES: a version of a path, never overwritten, never      *)
(* cited again once a document stops citing it (R3). Data as tokens: a     *)
(* handle is <<path, gen>>, a body is [seq, ents].                         *)
(*                                                                         *)
(* No clock. `Age` is the retire age G elapsing, which is also the orphan  *)
(* sweep's write-age grace (both 600 s): young retire logs become due,     *)
(* fresh objects become old, a dropping entry expires. Two timing          *)
(* assumptions are arms, so what each one carries is checked, not argued:  *)
(*   PassWithinGrace  T0: a collection pass ends within G of its CAS. The  *)
(*                    design does NOT assume it (FALSE): the orphan sweep  *)
(*                    re-reads the pointer before it deletes (FINDINGS F1) *)
(*   CutWithinGrace   T2: a cut's body PUT precedes its CAS by less than   *)
(*                    the body sweep's grace                               *)
(*                                                                         *)
(* Out of scope: the upload/commit race and the lease (LeanP1.tla), chunk  *)
(* sharing and adoption (LeanChunkGC.tla), the merge, restore.             *)
(***************************************************************************)
EXTENDS Naturals, FiniteSets, TLC

CONSTANTS
  Nil, Paths, Names,
  MaxCommits,   \* pointer moves by a commit (writer, gateway, ingress)
  MaxCuts,      \* cuts started
  MaxBodies,    \* body PUTs, a retry's included
  MaxDrops, MaxAges, MaxCrashes, MaxPasses, MaxPins,
  OldBinary,    \* a pre-snapshot binary also commits and collects
  OldHasSweepFix, \* that binary already has F1's fix (the release before snapshots)
  \* ---- rules: TRUE = the design, FALSE = the mutation --------------------
  CollectorsSpareSnapshots, \* the collectors spare what a registry entry names
  SweepRereadsCurrent,      \* F1's fix: the orphan sweep spares what the CURRENT
                            \*   document cites too (FALSE: the code before it)
  CommitCarriesRegistry,    \* every pointer write copies the registry
  CutRebuildsBody,          \* a lost cut CAS starts over with a new body
  RegistryRead,             \* which registry the collectors spare by:
                            \*   "installed" | "delete" | "both" | "split"
                            \*   (split: the reaper by the installed one, the
                            \*   sweeps by the delete-time one, the code's order)
  DropKeepsEntry,           \* a drop marks its entry `dropping` for G (FALSE:
                            \*   it removes the entry at once)
  BodySweepGrace,           \* the body sweep spares a young body
  PinnedRevalidates,        \* a pinned miss re-reads the registry, never `current`
  FormatGate,               \* a pre-snapshot binary refuses the snapshot format
  GateSticky,               \* the format stays once a workspace has had a snapshot
                            \*   (FALSE: it reverts once the registry is empty)
  \* ---- timing assumptions, as arms --------------------------------------
  PassWithinGrace,          \* T0
  CutWithinGrace            \* T2

ASSUME RegistryRead \in {"installed", "delete", "both", "split"}
ASSUME MaxBodies >= MaxCuts

Gens == 1..(MaxCommits + 1)
Handles == Paths \X Gens
Bodies == 1..MaxBodies
Ents == [Paths -> Handles \cup {Nil}]
NoEnts == [p \in Paths |-> Nil]
NoBody == [seq |-> 0, ents |-> NoEnts]
NoReg == [n \in Names |-> 0]
NoStat == [n \in Names |-> "none"]
NoCut == [pc |-> "idle", name |-> Nil, seen |-> 0, ents |-> NoEnts, k |-> 0]
NoGc == [pc |-> "idle", old |-> FALSE, ref |-> NoEnts, reg |-> NoReg, due |-> {}, spared |-> {}]
NoPin == [pc |-> "idle", name |-> Nil, k |-> 0, want |-> NoEnts, got |-> {}]

VARIABLES
  \* the pointer
  doc,        \* the live document: path -> handle
  seq,        \* bumped by every pointer CAS
  reg,        \* the registry: name -> body (0 = no entry)
  rstat,      \* name -> "live" | "dropping" | "expired" ("none" with no entry)
  fmt,        \* "old" | "snap" (the gate)
  \* the store
  store,      \* handles present
  fresh,      \* handles written since G last elapsed (the write-age grace)
  retiring,   \* handles young retire logs name
  aged,       \* handles due retire logs name
  bodyOf,     \* body -> its content (the ghost of its bytes)
  present,    \* bodies present
  bodyFresh,  \* bodies written since G last elapsed
  \* the actors
  cut, gc, pin,
  \* ghosts and budgets
  acked,      \* names whose cut was acknowledged and not dropped since
  regAt,      \* name -> the seq its registration CAS replaced
  youngDrop,  \* bodies dropped since G last elapsed: the grace a drop promises
  torn, graceLost, wrong,
  nextGen, nextBody,
  commits, cuts, drops, ages, crashes, passes, pins,
  oldCommits, retried, refused, collected,
  agedInPass, reread, pruned   \* probe ghosts

ptr == <<doc, seq, reg, rstat, fmt>>
obj == <<store, fresh, retiring, aged, bodyOf, present, bodyFresh>>
act == <<cut, gc, pin>>
ghost == <<acked, regAt, youngDrop, torn, graceLost, wrong>>
budget == <<nextGen, nextBody, commits, cuts, drops, ages, crashes, passes, pins>>
probe == <<oldCommits, retried, refused, collected, agedInPass, reread, pruned>>
vars == <<ptr, obj, act, ghost, budget, probe>>

Cites(e) == {e[p] : p \in {q \in Paths : e[q] # Nil}}
\* Every body a registry names, whatever the entry's state: a collector
\* spares all of them until a commit prunes the entry.
Registered(r) == {r[n] : n \in {m \in Names : r[m] # 0}}
SnapHandles(K) == UNION {Cites(bodyOf[k].ents) : k \in K}

TypeOK ==
  /\ doc \in Ents /\ seq \in Nat
  /\ reg \in [Names -> 0..MaxBodies]
  /\ rstat \in [Names -> {"none", "live", "dropping", "expired"}]
  /\ fmt \in {"old", "snap"}
  /\ store \subseteq Handles /\ fresh \subseteq Handles
  /\ retiring \subseteq Handles /\ aged \subseteq Handles
  /\ \A k \in Bodies : bodyOf[k].seq \in Nat /\ bodyOf[k].ents \in Ents
  /\ present \subseteq Bodies /\ bodyFresh \subseteq Bodies
  /\ acked \subseteq Names /\ regAt \in [Names -> Nat] /\ youngDrop \subseteq Bodies

Init ==
  /\ doc = [p \in Paths |-> <<p, 1>>]
  /\ seq = 1 /\ reg = NoReg /\ rstat = NoStat /\ fmt = "old"
  /\ store = {<<p, 1>> : p \in Paths}
  /\ fresh = {} /\ retiring = {} /\ aged = {}
  /\ bodyOf = [k \in Bodies |-> NoBody]
  /\ present = {} /\ bodyFresh = {}
  /\ cut = NoCut /\ gc = NoGc /\ pin = NoPin
  /\ acked = {} /\ regAt = [n \in Names |-> 0] /\ youngDrop = {}
  /\ torn = FALSE /\ graceLost = FALSE /\ wrong = FALSE
  /\ nextGen = 2 /\ nextBody = 1
  /\ commits = 0 /\ cuts = 0 /\ drops = 0 /\ ages = 0 /\ crashes = 0
  /\ passes = 0 /\ pins = 0
  /\ oldCommits = 0 /\ retried = 0 /\ refused = 0 /\ collected = 0
  /\ agedInPass = FALSE /\ reread = 0 /\ pruned = 0

(* The format a pointer write leaves: a pre-snapshot binary writes the old *)
(* one; otherwise it stays, unless the gate follows the registry and the   *)
(* registry is now empty.                                                  *)
FmtAfter(old, r) ==
  IF old THEN "old"
  ELSE IF GateSticky \/ \E n \in Names : r[n] # 0 THEN fmt ELSE "old"

(* ---- commits ---------------------------------------------------------- *)
(* Any party that moves the pointer over new entries: a writer's barrier,  *)
(* the gateway's save or delete (lease-free, so also during a collection   *)
(* pass), the ingress sweep. Upload and CAS are one step here; their race  *)
(* is LeanP1's. The retire log follows the CAS, and a crash between the    *)
(* two leaves the retired handle to the orphan sweep's write-age rule      *)
(* (`cas_write_retiring`). A commit carries the registry and prunes the    *)
(* entries whose drop is older than G. A pre-snapshot binary (`old`) knows *)
(* no registry: it rebuilds the pointer without one, in the old format.    *)
Commit(p) ==
  /\ commits < MaxCommits
  /\ \E op \in {"edit", "delete"}, logged \in BOOLEAN, old \in BOOLEAN :
       /\ op = "delete" => doc[p] # Nil
       /\ ~logged => (crashes < MaxCrashes /\ doc[p] # Nil)
       /\ old => (OldBinary /\ (FormatGate => fmt = "old"))
       /\ LET h == <<p, nextGen>>
              was == doc[p]
              keepOf(n) == ~old /\ CommitCarriesRegistry /\ rstat[n] # "expired"
              r2 == [n \in Names |-> IF keepOf(n) THEN reg[n] ELSE 0]
          IN /\ doc' = [doc EXCEPT ![p] = IF op = "edit" THEN h ELSE Nil]
             /\ store' = IF op = "edit" THEN store \cup {h} ELSE store
             /\ fresh' = IF op = "edit" THEN fresh \cup {h} ELSE fresh
             /\ nextGen' = IF op = "edit" THEN nextGen + 1 ELSE nextGen
             /\ retiring' = IF logged /\ was # Nil THEN retiring \cup {was} ELSE retiring
             /\ crashes' = IF logged THEN crashes ELSE crashes + 1
             /\ reg' = r2
             /\ rstat' = [n \in Names |-> IF r2[n] # 0 THEN rstat[n] ELSE "none"]
             /\ fmt' = FmtAfter(old, r2)
             /\ pruned' = pruned + Cardinality({n \in Names : reg[n] # 0 /\ rstat[n] = "expired" /\ r2[n] = 0})
       /\ oldCommits' = IF old THEN oldCommits + 1 ELSE oldCommits
  /\ seq' = seq + 1
  /\ commits' = commits + 1
  /\ UNCHANGED <<aged, bodyOf, present, bodyFresh, act, ghost,
                 nextBody, cuts, drops, ages, passes, pins,
                 retried, refused, collected, agedInPass, reread>>

(* ---- the cut (standalone) --------------------------------------------- *)
CutRead(n) ==
  /\ cut.pc = "idle" /\ cuts < MaxCuts
  /\ reg[n] = 0 /\ n \notin acked
  /\ cut' = [pc |-> "read", name |-> n, seen |-> seq, ents |-> doc, k |-> 0]
  /\ cuts' = cuts + 1
  /\ UNCHANGED <<ptr, obj, gc, pin, ghost, nextGen, nextBody, commits, drops, ages,
                 crashes, passes, pins, probe>>

CutPut ==
  /\ cut.pc = "read" /\ nextBody <= MaxBodies
  /\ bodyOf' = [bodyOf EXCEPT ![nextBody] = [seq |-> cut.seen, ents |-> cut.ents]]
  /\ present' = present \cup {nextBody}
  /\ bodyFresh' = bodyFresh \cup {nextBody}
  /\ cut' = [cut EXCEPT !.pc = "put", !.k = nextBody]
  /\ nextBody' = nextBody + 1
  /\ UNCHANGED <<ptr, store, fresh, retiring, aged, gc, pin, ghost,
                 nextGen, commits, cuts, drops, ages, crashes, passes, pins, probe>>

(* The registration: If-Match on the pointer the cut read. Lost, the      *)
(* design starts over from the document the retry CASes over (a new body); *)
(* the mutation is `commit_edit`'s retry with a closure that kept the      *)
(* first body, which registers it over whatever is current.               *)
CutCas ==
  /\ cut.pc = "put"
  /\ IF seq = cut.seen \/ ~CutRebuildsBody
       THEN /\ reg' = [reg EXCEPT ![cut.name] = cut.k]
            /\ rstat' = [rstat EXCEPT ![cut.name] = "live"]
            /\ regAt' = [regAt EXCEPT ![cut.name] = seq]
            /\ seq' = seq + 1
            /\ fmt' = "snap"
            /\ acked' = acked \cup {cut.name}
            /\ retried' = IF seq # cut.seen THEN retried + 1 ELSE retried
            /\ cut' = NoCut
       ELSE /\ cut' = [pc |-> "read", name |-> cut.name, seen |-> seq, ents |-> doc, k |-> 0]
            /\ retried' = retried + 1
            /\ UNCHANGED <<reg, rstat, regAt, seq, fmt, acked>>
  /\ UNCHANGED <<doc, obj, gc, pin, youngDrop, torn, graceLost, wrong, budget,
                 oldCommits, refused, collected, agedInPass, reread, pruned>>

(* The cutter dies or gives up; a body it PUT is an unregistered orphan.   *)
CutAbort ==
  /\ cut.pc \in {"read", "put"}
  /\ cut' = NoCut
  /\ UNCHANGED <<ptr, obj, gc, pin, ghost, budget, probe>>

(* ---- the drop: one CAS ------------------------------------------------ *)
(* The design marks the entry `dropping`, and the first commit after G     *)
(* prunes it. The mutation removes it at once.                            *)
Drop(n) ==
  /\ drops < MaxDrops /\ reg[n] # 0 /\ rstat[n] = "live"
  /\ IF DropKeepsEntry
       THEN /\ rstat' = [rstat EXCEPT ![n] = "dropping"]
            /\ UNCHANGED <<reg, fmt>>
       ELSE /\ reg' = [reg EXCEPT ![n] = 0]
            /\ rstat' = [rstat EXCEPT ![n] = "none"]
            /\ fmt' = FmtAfter(FALSE, [reg EXCEPT ![n] = 0])
  /\ youngDrop' = youngDrop \cup {reg[n]}
  /\ seq' = seq + 1
  /\ acked' = acked \ {n}
  /\ drops' = drops + 1
  /\ UNCHANGED <<doc, obj, act, regAt, torn, graceLost, wrong, nextGen, nextBody, commits, cuts,
                 ages, crashes, passes, pins, probe>>

(* ---- G elapses -------------------------------------------------------- *)
Age ==
  /\ ages < MaxAges
  /\ PassWithinGrace => gc.pc = "idle"
  /\ aged' = aged \cup retiring /\ retiring' = {}
  /\ fresh' = {}
  /\ bodyFresh' = IF CutWithinGrace /\ cut.pc = "put" THEN bodyFresh \cap {cut.k} ELSE {}
  /\ rstat' = [n \in Names |-> IF rstat[n] = "dropping" THEN "expired" ELSE rstat[n]]
  /\ youngDrop' = {}
  /\ ages' = ages + 1
  /\ agedInPass' = (agedInPass \/ gc.pc = "fixed")
  /\ UNCHANGED <<doc, seq, reg, fmt, store, bodyOf, present, act, acked, regAt,
                 torn, graceLost, wrong, nextGen, nextBody, commits, cuts, drops,
                 crashes, passes, pins, oldCommits, retried, refused, collected, reread, pruned>>

(* ---- the collection pass ---------------------------------------------- *)
(* In a writer's commit section, right after its own CAS: the installed     *)
(* document is the current one at that moment. The ledger (the retire      *)
(* logs, due and young) is read once, here. A pre-snapshot binary's pass   *)
(* knows no registry and no body.                                         *)
GcFix ==
  /\ gc.pc = "idle" /\ passes < MaxPasses
  /\ \E old \in BOOLEAN :
       /\ old => (OldBinary /\ (FormatGate => fmt = "old"))
       /\ gc' = [pc |-> "fixed", old |-> old, ref |-> doc, reg |-> reg,
                 due |-> aged, spared |-> retiring]
  /\ passes' = passes + 1
  /\ UNCHANGED <<ptr, obj, cut, pin, ghost, nextGen, nextBody, commits, cuts, drops,
                 ages, crashes, pins, probe>>

(* The deletes. The reaper takes due handles the installed document does   *)
(* not cite; the orphan sweep takes old handles it does not cite and no    *)
(* young log names (`untracked.rs`), and, with F1's fix, that the current  *)
(* document does not cite either: one pointer read just before the delete. *)
(* The reaper needs no such read, since a due handle is never cited again  *)
(* (R3). In the design every collector spares what a registry names, read  *)
(* per RegistryRead ("delete" is that same pointer read), and the body     *)
(* sweep takes an old body no such registry names. A pre-snapshot binary   *)
(* knows no snapshot. If it has F1's fix, its re-read meets the snapshot   *)
(* format when a cut has landed since its pass began, refuses it, and its  *)
(* orphan sweep deletes nothing; without the fix nothing stops it.         *)
GcDelete ==
  /\ gc.pc = "fixed"
  /\ LET R == CASE RegistryRead = "installed" -> Registered(gc.reg)
                [] RegistryRead \in {"delete", "split"} -> Registered(reg)
                [] RegistryRead = "both"      -> Registered(gc.reg) \cup Registered(reg)
         RR == IF RegistryRead = "split" THEN Registered(gc.reg) ELSE R
         spares == CollectorsSpareSnapshots /\ ~gc.old
         keep == IF spares THEN SnapHandles(R) ELSE {}
         keepReap == IF spares THEN SnapHandles(RR) ELSE {}
         cited == Cites(gc.ref)
         rereads == SweepRereadsCurrent /\ (gc.old => OldHasSweepFix)
         now == IF rereads THEN Cites(doc) ELSE {}
         refuses == gc.old /\ rereads /\ FormatGate /\ fmt = "snap"
         reap == (gc.due \cap store) \ (cited \cup gc.spared \cup keepReap)
         orphan == IF refuses THEN {}
                   ELSE (store \ fresh) \ (cited \cup now \cup gc.spared \cup keep)
         onlyNow == IF refuses THEN {}
                    ELSE ((store \ fresh) \ (cited \cup gc.spared \cup keep)) \ orphan
         doomed == reap \cup orphan
         bodySweep == IF gc.old THEN {}
                      ELSE present \ (R \cup (IF BodySweepGrace THEN bodyFresh ELSE {}))
     IN /\ store' = store \ doomed
        /\ aged' = aged \ gc.due
        /\ present' = present \ bodySweep
        /\ collected' = collected + Cardinality(doomed)
        /\ reread' = reread + Cardinality(onlyNow)
  /\ gc' = NoGc
  /\ UNCHANGED <<ptr, fresh, retiring, bodyOf, bodyFresh, cut, pin, ghost, budget,
                 oldCommits, retried, refused, agedInPass, pruned>>

(* ---- the pinned reader ------------------------------------------------ *)
PinStart(n) ==
  /\ pin.pc = "idle" /\ pins < MaxPins /\ reg[n] # 0 /\ rstat[n] = "live"
  /\ IF reg[n] \in present
       THEN /\ pin' = [pc |-> "loading", name |-> n, k |-> reg[n],
                       want |-> bodyOf[reg[n]].ents, got |-> {}]
            /\ UNCHANGED torn
       ELSE /\ pin' = [pin EXCEPT !.pc = "failed"]
            /\ torn' = TRUE
  /\ pins' = pins + 1
  /\ UNCHANGED <<ptr, obj, cut, gc, acked, regAt, youngDrop, graceLost, wrong,
                 nextGen, nextBody, commits, cuts, drops, ages, crashes, passes, probe>>

(* One handle of the checkout. On a miss the design re-reads the registry: *)
(* the entry still there, in any state, is a corrupt snapshot (torn); gone *)
(* less than G after its drop is a broken promise (graceLost); gone longer *)
(* is a clean refusal. The mutation is `load_from`'s restart, onto        *)
(* `current`.                                                              *)
PinFetch(p) ==
  /\ pin.pc = "loading" /\ pin.want[p] # Nil /\ p \notin pin.got
  /\ IF pin.want[p] \in store
       THEN /\ pin' = [pin EXCEPT !.got = @ \cup {p}]
            /\ UNCHANGED <<torn, graceLost, refused>>
       ELSE IF ~PinnedRevalidates
              THEN /\ pin' = [pin EXCEPT !.want = doc, !.got = {}]
                   /\ UNCHANGED <<torn, graceLost, refused>>
              ELSE IF reg[pin.name] = pin.k
                     THEN /\ torn' = TRUE
                          /\ pin' = [pin EXCEPT !.pc = "failed"]
                          /\ UNCHANGED <<graceLost, refused>>
                     ELSE IF pin.k \in youngDrop
                            THEN /\ graceLost' = TRUE
                                 /\ pin' = [pin EXCEPT !.pc = "failed"]
                                 /\ UNCHANGED <<torn, refused>>
                            ELSE /\ pin' = [pin EXCEPT !.pc = "refused"]
                                 /\ refused' = refused + 1
                                 /\ UNCHANGED <<torn, graceLost>>
  /\ UNCHANGED <<ptr, obj, cut, gc, acked, regAt, youngDrop, wrong, budget,
                 oldCommits, retried, collected, agedInPass, reread, pruned>>

PinDone ==
  /\ pin.pc = "loading"
  /\ \A p \in Paths : pin.want[p] # Nil => p \in pin.got
  /\ wrong' = (wrong \/ pin.want # bodyOf[pin.k].ents)
  /\ pin' = [pin EXCEPT !.pc = "done"]
  /\ UNCHANGED <<ptr, obj, cut, gc, acked, regAt, youngDrop, torn, graceLost, budget, probe>>

Done == UNCHANGED vars

Next ==
  \/ \E p \in Paths : Commit(p) \/ PinFetch(p)
  \/ \E n \in Names : CutRead(n) \/ Drop(n) \/ PinStart(n)
  \/ CutPut \/ CutCas \/ CutAbort
  \/ Age \/ GcFix \/ GcDelete \/ PinDone
  \/ Done

Spec == Init /\ [][Next]_vars

(* Fingerprint reductions for the strict runs (the LeanP1 gate's idiom):   *)
(* nothing names a path or a snapshot, and the counters only a probe reads *)
(* are left out of the view. A probe cfg never uses the view.              *)
Sym == Permutations(Paths) \cup Permutations(Names)
StrictView == <<ptr, obj, act, ghost, budget>>

(* ---- the promises ----------------------------------------------------- *)

(* The live document never dangles: the snapshot rules must not cost it.   *)
Inv_LiveComplete == \A p \in Paths : doc[p] # Nil => doc[p] \in store

(* A snapshot the registry names, in any state, is whole: its body and     *)
(* every handle it cites.                                                  *)
Inv_SnapshotComplete ==
  \A n \in Names : reg[n] # 0 =>
     /\ reg[n] \in present
     /\ \A p \in Paths : bodyOf[reg[n]].ents[p] # Nil => bodyOf[reg[n]].ents[p] \in store

(* What a collector must spare it can read: a body some entry names is     *)
(* never gone. Without this the model's `bodyOf` ghost would know a deleted *)
(* body's handles, which no collector can.                                 *)
Inv_SpareSetReadable == \A k \in Registered(reg) : k \in present

(* An acknowledged cut stays live until someone drops it.                 *)
Inv_SnapshotKept == \A n \in acked : reg[n] # 0 /\ rstat[n] = "live"

(* A snapshot is the document its registration CAS replaced: the instant   *)
(* the cut was acknowledged, not an earlier one.                           *)
Inv_SnapshotIsTheCutInstant ==
  \A n \in Names : reg[n] # 0 => bodyOf[reg[n]].seq = regAt[n]

(* A pinned reader serves its snapshot's bytes and nothing else, and meets *)
(* a missing handle only once its snapshot was dropped more than G ago.    *)
Inv_PinnedSound == ~torn /\ ~graceLost /\ ~wrong

(* ---- probes: each must be VIOLATED, or its world proves nothing ------- *)
Probe_Cut == acked = {}
Probe_CutRetried == retried = 0
Probe_Collected == collected = 0
Probe_OldCommitted == oldCommits = 0
Probe_Dropped == drops = 0
Probe_Pruned == pruned = 0
Probe_PinDone == pin.pc # "done"
Probe_PinRefused == refused = 0
Probe_AgedInPass == ~agedInPass
Probe_RereadSpared == reread = 0
(* A snapshot holds a handle the live document no longer cites, and its    *)
(* retire log is due: exactly what the reaper would take without sparing.  *)
Probe_CapturedDue ==
  ~\E n \in Names : reg[n] # 0 /\ \E h \in Cites(bodyOf[reg[n]].ents) :
       h \notin Cites(doc) /\ h \in aged
================================================================================
