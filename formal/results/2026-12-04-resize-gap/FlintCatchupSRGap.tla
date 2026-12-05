---------------------------- MODULE FlintCatchupSRGap ----------------------------
(***************************************************************************)
(* Rev 18 (FlintCatchupSR, a202f0f8) unchanged, plus two invariants that   *)
(* say its resize never meets data: while any leg is mid-move no write has *)
(* been submitted, landed or acknowledged, by the application or the       *)
(* zombie; and once any write exists every leg's move is done. Every write *)
(* (Submit, Zombie, ZombieAck) bumps ver and waits on FsOK (fsz >= 2),     *)
(* which waits on FsGrow, ControllerExpandVolume's ack and every move.     *)
(***************************************************************************)
EXTENDS FlintCatchupSR

Moving == \E r \in R : mv[r] \in {1, 2, 3, 5}

Inv_GapNoWriteInMove ==
  Moving => /\ ver = 0 /\ pend = {} /\ acked = Zero
            /\ \A q \in R : head[q] = Zero

Inv_GapNoGrowAfterData == ver > 0 => \A r \in R : mv[r] = 4
=============================================================================
