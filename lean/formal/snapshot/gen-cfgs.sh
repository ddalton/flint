#!/usr/bin/env bash
# Writes every cfg of LeanSnapshot.tla from the table below: one world each,
# the design's arms with ONE thing moved, and the verdict expected of it,
# written before any run. ./check.sh reads the "\* expect:" line.
set -euo pipefail
cd "$(dirname "$0")"

# The worlds. S: one snapshot name, so a re-cut after a drop; W: two, so
# a drop next to a standing snapshot that shares its handles. W and X get the
# view and the symmetry (the README's "reduced": verdicts exact, counts not).
S='Paths = {p1, p2}
    Names = {n1}
    MaxCommits = 3
    MaxCuts = 2
    MaxBodies = 3
    MaxDrops = 1
    MaxAges = 2
    MaxCrashes = 1
    MaxPasses = 2
    MaxPins = 1'
W='Paths = {p1, p2}
    Names = {n1, n2}
    MaxCommits = 3
    MaxCuts = 2
    MaxBodies = 3
    MaxDrops = 1
    MaxAges = 2
    MaxCrashes = 1
    MaxPasses = 2
    MaxPins = 1'
# X: W with every budget one larger. Box-scale: the cluster.
X='Paths = {p1, p2}
    Names = {n1, n2}
    MaxCommits = 4
    MaxCuts = 3
    MaxBodies = 4
    MaxDrops = 2
    MaxAges = 2
    MaxCrashes = 1
    MaxPasses = 3
    MaxPins = 1'

# The design. Each cfg overrides some of these.
DESIGN=(OldBinary=TRUE OldHasSweepFix=TRUE CollectorsSpareSnapshots=TRUE SweepRereadsCurrent=TRUE CommitCarriesRegistry=TRUE
        CutRebuildsBody=TRUE 'RegistryRead="split"' DropKeepsEntry=TRUE BodySweepGrace=TRUE
        PinnedRevalidates=TRUE FormatGate=TRUE GateSticky=TRUE
        PassWithinGrace=FALSE CutWithinGrace=TRUE)
INV='TypeOK Inv_LiveComplete Inv_SnapshotComplete Inv_SpareSetReadable Inv_SnapshotKept Inv_SnapshotIsTheCutInstant Inv_PinnedSound'
INV_HARM='TypeOK Inv_LiveComplete Inv_SnapshotComplete Inv_SpareSetReadable Inv_SnapshotKept Inv_PinnedSound'
INV_NOLIVE='TypeOK Inv_SnapshotComplete Inv_SpareSetReadable Inv_SnapshotKept Inv_SnapshotIsTheCutInstant Inv_PinnedSound'

cfg() { # name world expect invariants what overrides...
    local name=$1 world=$2 expect=$3 inv=$4 what=$5
    shift 5
    local kv k val
    # bash 3.2 (macOS) has no associative arrays: the last setting of a key wins.
    value() { val=; for kv in "${DESIGN[@]}" "$@"; do if [ "${kv%%=*}" = "$k" ]; then val=${kv#*=}; fi; done; }
    {
        echo "\\* $what"
        echo "\\* expect: $expect"
        echo "\\* spec: LeanSnapshot.tla"
        echo "SPECIFICATION Spec"
        echo "CONSTANTS"
        echo "    Nil = Nil"
        case $world in S) echo "    $S";; W) echo "    $W";; X) echo "    $X";; esac
        for k in OldBinary OldHasSweepFix CollectorsSpareSnapshots SweepRereadsCurrent CommitCarriesRegistry CutRebuildsBody \
                  RegistryRead DropKeepsEntry BodySweepGrace PinnedRevalidates FormatGate \
                  GateSticky PassWithinGrace CutWithinGrace; do
            value "$@"
            echo "    $k = $val"
        done
        echo "INVARIANT $inv"
        if [ "$world" != S ]; then echo "VIEW StrictView"; echo "SYMMETRY Sym"; fi
    } > "$name.cfg"
}

rm -f ./*.cfg

# The design: every promise holds. It assumes T2 and not T0: G may elapse
# inside a collection pass. The reaper spares by the registry its pass
# installed, the orphan and body sweeps by the orphan sweep's re-read (§6).
cfg MCSnap S pass "$INV" "The design (every rule, T2, no T0), one snapshot name."
cfg MCSnapWide W pass "$INV" "The design, two snapshot names: a drop beside a standing snapshot sharing its handles."
cfg MCSnapX X pass "$INV" "The design, two names and every budget one larger (cluster)."
cfg MCSnapT0 S pass "$INV" \
    "The design with T0 assumed as well: under T0 the orphan sweep's re-read must never spare anything." \
    PassWithinGrace=TRUE

# Each rule off: the promise it carries must break.
cfg Bug_SweepJudgesByInstalled S "Inv_LiveComplete or Inv_SnapshotComplete or Inv_PinnedSound" "$INV" \
    "F1, the orphan sweep before its fix: it judges by the installed document alone." \
    SweepRereadsCurrent=FALSE
cfg Bug_SweepJudgesByInstalledNoSnapshots S "Inv_LiveComplete" "TypeOK Inv_LiveComplete" \
    "F1 with no snapshot promise checked: the live document loses a committed UI save." \
    SweepRereadsCurrent=FALSE
cfg Bug_CollectorsIgnoreSnapshots S "Inv_SnapshotComplete or Inv_PinnedSound" "$INV" \
    "Today's collectors, which know no snapshot (§6): a captured handle is collected." \
    CollectorsSpareSnapshots=FALSE
cfg Bug_CommitDropsRegistry S "Inv_SnapshotKept" "$INV" \
    "A pointer write that does not carry the registry (§5, e.g. the gateway's overlay edit)." \
    CommitCarriesRegistry=FALSE
cfg Bug_CutRetryStaleBody S "Inv_SnapshotIsTheCutInstant or Inv_SnapshotComplete" "$INV" \
    "A lost cut CAS retried with the first body (§4 step 4: commit_edit's closure kept it)." \
    CutRebuildsBody=FALSE
cfg Bug_CutRetryStaleBodyHarm S "Inv_SnapshotComplete or Inv_PinnedSound" "$INV_HARM" \
    "The stale-body retry without the instant stamp: it must still cost a snapshot its bytes." \
    CutRebuildsBody=FALSE
cfg Bug_NoDropGrace S "Inv_PinnedSound" "$INV" \
    "A drop that removes its entry at once (§7): a pinned checkout in flight loses its handles." \
    DropKeepsEntry=FALSE
cfg Bug_BodySweepNoGrace S "Inv_SnapshotComplete or Inv_SpareSetReadable or Inv_PinnedSound" "$INV" \
    "A body sweep with no grace (§6): it takes the body of a cut whose CAS is still in flight." \
    BodySweepGrace=FALSE
cfg Bug_PinnedRestartsOntoLive S "Inv_PinnedSound" "$INV" \
    "load_from's restart used unmodified (§8): a pinned miss restarts on current." \
    PinnedRevalidates=FALSE
cfg Bug_NoFormatGate S "Inv_SnapshotKept or Inv_SnapshotComplete or Inv_PinnedSound" "$INV" \
    "No format gate (§9): a pre-snapshot binary commits and collects on a workspace with snapshots." \
    FormatGate=FALSE

# Design alternatives and the timing assumptions.
cfg Design_OldBinaryLacksSweepFix S "Inv_LiveComplete or Inv_SnapshotComplete or Inv_SpareSetReadable or Inv_PinnedSound" "$INV" \
    "The release before snapshots without F1's fix: F1 in its own passes, and a pass across the first cut." \
    OldHasSweepFix=FALSE
cfg Design_OldBinaryLacksSweepFixSnap S "Inv_SnapshotComplete or Inv_SpareSetReadable or Inv_PinnedSound" "$INV_NOLIVE" \
    "The same with the live document unchecked: its pass across the first cut takes a captured handle." \
    OldHasSweepFix=FALSE
cfg Design_GateFollowsRegistry S pass "$INV" \
    "The format reverts once the registry is empty (§9). Expected to HOLD: a drop's grace is in the registry." \
    GateSticky=FALSE
cfg Design_RegistryBoth S pass "$INV" \
    "Collectors spare by the installed registry as well as the one read at the delete: no safer, more kept." \
    'RegistryRead="both"'
cfg Design_RegistryAtDelete S pass "$INV" \
    "The reaper too spares by the registry read just before the deletes: holds, and costs it a read (§6)." \
    'RegistryRead="delete"'
cfg Design_T0RereadSparesNothing S pass "TypeOK Probe_RereadSpared" \
    "Under T0 the orphan sweep's re-read never spares anything: F1 needs a pass that outlives G." \
    PassWithinGrace=TRUE
cfg Design_RegistryAtInstalledT0 S pass "$INV" \
    "Collectors read the registry from the document their CAS installed (§6), under T0: enough (D1)." \
    'RegistryRead="installed"' PassWithinGrace=TRUE
cfg Design_RegistryAtInstalled S "Inv_SnapshotComplete or Inv_SpareSetReadable or Inv_PinnedSound" "$INV" \
    "The same without T0: a snapshot cut during a pass that outlives G is not spared." \
    'RegistryRead="installed"'
cfg Design_CutOutlivesGrace S "Inv_SnapshotComplete or Inv_SpareSetReadable or Inv_PinnedSound" "$INV" \
    "T2 off: a cut's CAS comes after its body has aged, and the body sweep takes it." \
    CutWithinGrace=FALSE

# Probes, in the design: each must be violated, or its world never reaches it.
for p in Cut CutRetried Collected OldCommitted Dropped Pruned PinDone PinRefused CapturedDue AgedInPass RereadSpared; do
    cfg "Probe_$p" S "Probe_$p" "Probe_$p" "Probe: the design's world reaches $p."
done
ls ./*.cfg | wc -l
