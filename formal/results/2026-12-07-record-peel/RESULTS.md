# The record shape's candidate invariant, peeled from Init (2026-12-07)

This is the first step of the record shape's proof (`formal/FlintCatchupRProof-PLAN.md`). The
candidate conjuncts of its inductive invariant are each checked as an invariant from Init, on
the proof's setting: the record shape (Stamp FALSE, AckAfterMark TRUE, StageDefer FALSE),
`Resize` FALSE (rev 17's rules), and the crash and the zombie move both on.

`FlintCatchupSGRInd.tla` (`eccf5dee`, then `c0b8c9d9`: see "After the proof's agents") holds the
candidates. It is S's `FlintCatchupSInd` (`c70f9660`), unchanged but its header and its EXTENDS
(`FlintCatchupSGSymV`: SYMMETRY and VIEW), with the record's own conjuncts (`R_`) at the end:
- `R_HoldIn`: every record-in_sync leg holds every acked write.
- `R_InSyncNE`: an in-sync leg is left.
- `R_ZxStale`: the zombie's leg is not in sync (stale, since the strengthening below).
- `R_ZxOut`: the zombie's leg is not a member.
- `R_JunkZx`: the zombie's junk only on its leg.

`peel.sh` runs the rounds. A round that finds a conjunct violated drops it (a PEEL line in
`peel.out`, its trace in `logs/`), until a round passes (a KEPT line).

## Results

**Peel_ (rev 22's earlier form, `FlintCatchupSG-513c2fa6.tla`, with rev 21's capture, which always
marks and confirms trust).** Of 52 candidates at R2f1e2, 9 fail, the same with the capture gated
or off:

| Candidate | Depth | Why |
|---|---|---|
| `I_Ranges` | 1 | it says `zx = 0` (T has no zombie) |
| `I_Members` | 2 | it says a member is healthy (T has no `LastFails`) |
| `I_Legal`, `I_AckedEver` | 2, 3 | a torn write, or the zombie's, is legal and never acked |
| `I_LegalS2` | 2 | it reads `zpost`, which only the stamp fills |
| `R_JunkZx` | 3 | with no stamp `zLeg` stays 0, so junk left after hygiene is on neither |
| `I_WHi`, `I_HeadHi`, `I_HeadLo` | 10, 15, 17 | T's value orders, which S restated over acked values |

The 43 left hold at R2f1e2 (867,974 states), R2f1e3 (32,679,615) and R3f1e2 (80,086,642).

**Peel2_ (rev 22, `fc704f84`, the code's capture).** The 43 and S's `I_ValidLegal` (with no stamp,
every stamp reads valid):

| Arm | Kept | Distinct | Depth |
|---|---|---|---|
| `Peel2_R2f1e2` | 44 of 44 | 587,607 | 35 |
| `Peel2_R2f1e3` | 44 of 44 | 16,315,057 | 46 |
| `Peel2_R3f1e2` | 44 of 44 | 43,000,463 | 46 |
| `Peel2_R3f2e2` | 44 of 44 | 253,577,668 | 51 |

T's `I_Hold` and `I_Fresh` survive in both halves, which S had to drop. A majority release left a
lost leg in_sync there; record-before-ack never does, so every record-in_sync leg holds every
acked write (`R_HoldIn`).

**The proof's controls (Ctl_, R2f1e2, the 44, one premise flipped).** Each breaks the conjunct its
proof step needs:

| Arm | Fails | Depth | |
|---|---|---|---|
| `Ctl_AckAfterMark` (no barrier) | `R_HoldIn` | 5 | |
| `Ctl_CaptureGated` (rev 20's capture) | `I_Hold` | 4 | every leg stale at the end: `R_InSyncNE`'s case |
| `Ctl_MonitorGuard` | `Inv_AckedHeld` | 4 | every leg stale at the end: `R_InSyncNE`'s case |

`I_Hold` (detached) and `Inv_AckedHeld` both need an in-sync leg, and the checker names the first
violated conjunct in the list. The cfgs' `\* expect:` lines name `R_InSyncNE`, and are kept as they
ran.

**After the proof's agents (2026-12-07).** Two changes, each checked here before the proof used
it:
- **`R_ZxStale` strengthened** to `zx # 0 => dState[zx] = "stale"` (was `# "insync"`). The zombie
  and admit agents both asked for it: a standby zombie leg breaks `I_StandbyLegal` at the zombie's
  write. `FlintCatchupSGRInd.tla` is now `c0b8c9d9`. Rerun with the 44:

  | Arm | Kept | Distinct | Depth |
  |---|---|---|---|
  | `Peel2_R2f1e2` | 44 of 44 | 587,607 | 35 |
  | `Peel2_R2f1e3` | 44 of 44 | 16,315,057 | 46 |
  | `Peel2_R3f1e2` | 44 of 44 | 43,000,463 | 46 |

  `Peel2_R3f2e2` was not rerun on `c0b8c9d9`.
- **`RFrozen`** (`FlintCatchupSGRFrozen.tla`, `ef4be688`): with no stamp, the stamp's variables
  keep their Init values, except the zombie's writes (`zjv`) and hygiene's ghost (`zfreed`). The
  proof's `IndR` carries it. `Frozen_R2f1e2` holds (587,607, depth 35), and so does
  `Frozen_R3f1e2` (43,000,463, depth 46).

## How they ran

Workstation, `run.sh` through `peel.sh` (`runs.out`, `peel.out`), tla-mc 0.4.1 interpreted, 4 to
6 workers. `Peel_R3f2e2_gated.cfg` was written but not run: `Peel2_R3f2e2` replaced it.
