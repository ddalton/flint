# Rev 18's resize never meets data (gate item 7)

`FlintCatchupSR.tla` rev 18 (`a202f0f8`) gates every write on the filesystem having grown:
`FsOK == ~Resize \/ fsz >= 2` (l.462), on `Submit` (l.619), the zombie's writes (l.1541) and
`ZombieAck` (l.1544), every one of which bumps `ver`. The fs grows only through `FsGrow`, which
needs ControllerExpandVolume's ack (`ctl`, l.1506); the ack needs every leg's move done
(`ExpandDone`, `mv = 4`, l.1490); and the one expand never restarts (`ExpandStart` needs
`~fan /\ ~ctl`, l.1435, and neither resets; `lv \in 2..3`). So, in the correct configuration,
every resize step happens before the first write, and nothing resizes after it. The data-safety
invariants (`Inv_NoNewLoss`, `Inv_MembersHold`, `Inv_RaidHolds`, `Inv_AckStamped`) are vacuous
in the resize windows of every rev 18 run, the three-replica arms included.

`FlintCatchupSRGap.tla` (`b43e9b17`) is rev 18 unchanged plus two invariants:

- `Inv_GapNoWriteInMove`: while any leg is mid-move (`mv \in {1, 2, 3, 5}`), `ver = 0`, no write is
  pending, nothing is acknowledged, and every head is empty.
- `Inv_GapNoGrowAfterData`: once any write exists (`ver > 0`), every leg's move is done.

The cfgs are rev 18's two-replica arms (`../2026-11-07-resize/cfg/Res_*_r2f1a3.cfg`) with the two
invariants added to the INVARIANT line and nothing else changed. tla-mc 0.4.1, compiled, 36
workers, on vc0101, 2026-12-04 (`run.sh` asserts rev 18's md5; `runs.out` has every line).

| Arm | Verdict | Distinct | Generated | Depth | 2026-11-07 (`Res_*`) |
|---|---|---:|---:|---:|---|
| lost | both hold | 48,953,028 | 238,777,563 | 43 | the same counts |
| crash | both hold | 55,993,081 | 303,729,475 | 44 | the same counts |
| zombie | both hold | 346,834,214 | 1,723,913,181 | 47 | the same counts |

Equal counts show the wrapper changes nothing. The gap is confirmed in all three shapes at two
replicas. At three replicas the gating is the same text, so the same holds there: the lost,
crash and zombie passes of `../2026-11-09-resize-sym/` and `../2026-11-23-catchup-open-runs/`
check the stamp and record handling during a grow, the size guard, and safety after the grow;
not a grow against acknowledged writes. Rev 19 (`../2026-12-04-resize-gen/`) generalizes the
model so that data exists before, during and after every grow.
