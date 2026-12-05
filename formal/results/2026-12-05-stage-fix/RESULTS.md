# Rev 20: two candidate fixes for Finding 3 (the stage's fallback to the record)

`formal/FlintCatchupSG.tla` rev 20 (`996fb5ae`) is rev 19 (`../2026-12-04-resize-gen/rev19/`,
`fafc96dc`) with two knobs for Finding 3 (`../2026-12-04-resize-gen/RESULTS.md`: at three
replicas, after a grow's window 1, no leg's stamp is readable at its tail and the stage admits a
lost leg on the record's word). FALSE, FALSE is rev 19, the doc as written.

- **`OldTailRead`**: a reader that finds no stamp at a leg's tail also reads the tail of the PV's
  capacity (`ackT`, the last acked size), where window 1 leaves the old stamp intact:
  `Readable(q) == ~Resize \/ lv[q] \in cells[q] \/ (OldTailRead /\ ackT \in cells[q])`.
- **`MoveWait`**: no stage while an attachable leg is mid-move (grown past the PV's capacity, no
  stamp at its tail): `MidMove(q) == Resize /\ lv[q] > ackT /\ lv[q] \notin cells[q]`, and
  `Stage`, `StageDecree`, `StageRisk` and `StageRec` need `~\E q \in Attachable : MidMove(q)`.

`mkcfg.py` writes 25 cfgs, every one with both resize fixes (AlignMoves, FsToDevice FALSE), SYMMETRY
and VIEW (`../2026-12-04-resize-gen/FlintCatchupSGSymV.tla`) and rev 18's safety and resize invariants
(`../2026-11-07-resize/mkcfg.py`) plus `Inv_ReadUnique`: a control with both knobs off, then each fix at three and two replicas, MaxSz 3
and 4, the three shapes. They run on the 32-node cluster as the open-runs QUEUE's `sf-*` rows
(`../2026-11-23-catchup-open-runs/`, `-fpmem 16000 -queue-mem 6000`, cap 24 h each), staged
2026-12-05 18:24Z in this order: three replicas MaxSz 3, two replicas MaxSz 3, three replicas MaxSz 4,
each shape `Old` then `Wait`. The two-replica MaxSz 4 rows are in the QUEUE, not staged.

| Run | Result |
|---|---|
| `sf-ctl` (`Ctl_R3_lost_b1m3`) | `Inv_MembersHold` violated at depth 14 (9,742,612 distinct, 10 s), as rev 19's `item7g-lost-m3` (a violation's count is where the search stopped) |
| `sf-old-r3-lost-m3` | running from 18:33Z; at 5,112 s depth 28, 13,994,039,021 distinct, no violation (rev 19 fails at depth 14) |
| the other 17 staged | queued |

No fix is chosen yet: both are to be checked, then compared (the user, 2026-12-05).
