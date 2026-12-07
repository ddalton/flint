# The record shape's proof: the record (2026-12-07)

The plan is `../FlintCatchupRProof-PLAN.md`. This file records the run that checked the whole
proof on a fresh cache, and its controls.

## The claim

`THEOREM Safety == Spec => []Goal` (`../FlintCatchupRProof.tla`, line 8188), with
`Goal == Inv_NoNewLoss /\ Inv_MembersHold /\ Inv_RaidHolds`:
- `Inv_NoNewLoss`: TypeOK; no admission loses an acked write its source holds, or brings a value
  that is neither legal nor held by a member of its assembly (`Inv_AdmitNoLoss`); and every acked
  write is held by a record-in_sync replica (`Inv_AckedHeld`).
- `Inv_MembersHold`: every configured member holds every acked write, once no write is in flight.
- `Inv_RaidHolds`: an attached raid with a member and its quorum has a member holding every acked
  write.

It is proved for `FlintCatchupSG` rev 22 (`fc704f84`) under:
- `ASSUME Const`: any finite, non-empty set of replicas, with no size bound; MaxVer, MaxEpoch and
  MaxFails any naturals; MaxAsm and Retain at least 1.
- `ASSUME Record` (lines 20 to 30):
  - the record shape: Stamp FALSE, AckAfterMark TRUE, StageDefer FALSE;
  - the code's capture: gated, best effort, no trust confirm;
  - the consumer crash and the zombie move, both on;
  - the final rules: LastFails, WholeMark, InWriteGuard, MonitorGuard, OperatorMark;
  - Resize FALSE.

Safety only. The resize is model-checked, not proved (`../results/2026-12-07-record-resize/`).
Liveness is not covered, and neither is whether the code is the model.

## The proof

- **Generated** by `../gen-FlintCatchupRProof.py`, never hand-edited: T's preamble and type layer
  (`FlintCatchupTProof.tla`, `cf71b06a`) with S's fixes and the record's, then the parts here in
  name order. 8,194 lines, 246 lemmas and theorems, no `OMITTED`.
- **The invariant.** `IndAll == TypeOK /\ IndT /\ IndS /\ IndN /\ IndR` (`40-ind.tla-part`; the
  conjuncts are in `../FlintCatchupRInd.tla`, `ed7a367f`). Every conjunct holds from Init up to
  three replicas and two failures (`../results/2026-12-07-record-peel/`).
- **Who wrote what.** Eight agents in parallel wrote parts 51 to 58 and 60, one lemma per `Next`
  disjunct (`AGENTS.md` is their brief). The type layer, 40, 59 and 61 are main's.

What changed on the way:
- **One invariant change.** `R_ZxStale` was strengthened to `zx # 0 => dState[zx] = "stale"`. Two
  agents asked for it: a standby zombie leg breaks `I_StandbyLegal` at the zombie's write. It was
  peeled before the proof used it.
- **The type layer.**
  - `S_TyZombieMove` typed S's detach branch, which the record shape never takes.
    `ZMB_TyZombieMove` (58) types the immediate stage instead.
  - `S_TyStage` and `S_TyStageAdmit` were rewritten for `NoStamp`.
  - `T_RevertD`'s `TyTrust` step is split. In one piece every backend timed out on it in SG's
    larger context, though S's proof of the same step passes on the same host.

## The record (rec1)

`rec1.record`, 2026-12-07 from 19:48:20Z to 20:34:44Z.
- **Inputs**, their md5s written by `record.sh`: `FlintCatchupRProof.tla` `880f20ad`,
  `FlintCatchupRInd.tla` `ed7a367f`, `FlintCatchupSG.tla` `fc704f84`. Generating from this commit
  gives `880f20ad`.
- **Ranges.** 15 jobs, cut at lemma boundaries, cover lines 1 to 8193 (8194 ends the module). Each
  job runs in a new job directory, so no fingerprint is reused.
- **tlapm** `bfa9468`, 4 threads per job, 3 jobs at once, `--stretch 5`, each job in a systemd
  scope with MemoryMax 24G (`rjob.sh`).
- **Result.** Every job exited 0 with nothing failed: **13,394 obligations, 3,903 proved by a
  backend and 9,491 trivial.** The longest job took 16.5 minutes.

## The controls

`mkctl.py` builds three copies of the proof, each with one premise of `ASSUME Record` flipped. Only
that line's text changes, so the record's ranges apply. Each control must fail, and only where the
proof uses its premise. Under Record each premise guards one action; the only other place SG reads
any of them is the fs grow (SG:1641), which `D_Resize` rules out.

| Control | md5 | Flipped | Guards | Must fail in |
|---|---|---|---|---|
| `ctlA` | `5ddbff05` | `AckAfterMark` FALSE | `Complete`'s ack (SG:744) | `I_CompleteR`, at `R_HoldIn` |
| `ctlC` | `79b34ff8` | `CaptureGated` FALSE | `Unstage`'s capture (SG:1120) | `STG_Unstage`, at `R_InSyncNE` |
| `ctlM` | `12e03926` | `MonitorGuard` FALSE | the monitor's `MarkStale` (SG:804) | `I_MarkStaleR`, at `R_InSyncNE` |

The same flips, model-checked from Init (the peel's `Ctl_` arms), break the same conjuncts.

**Status: running**, from 20:37Z (`ctlA.record`, `ctlC.record`, `ctlM.record`). The settings are
rec1's; the three share the host's five slots.

## Rerun

```
python3 formal/gen-FlintCatchupRProof.py
MEMMAX=24G THREADS=4 formal/rproof/record.sh formal/FlintCatchupRProof.tla NEWTAG 3 \
  $(sed -nE 's/^RESULT rec1-([0-9]+-[0-9]+) .*/\1/p' formal/rproof/rec1.record)
python3 formal/rproof/mkctl.py /tmp/rp    # then record.sh on each control, the same ranges
```

`rcheck.sh` needs root ssh to the tlapm host, with `rjob.sh` in `/root/catchup/rproof` there. A job
name is never reused.
