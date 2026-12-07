------------------------- MODULE FlintCatchupSGRFrozen -------------------------
(***************************************************************************)
(* With no stamp, the stamp's variables keep their Init values: every live *)
(* step leaves them alone (NoStamp; EndRaidS sets hold and due FALSE,     *)
(* which they are; MoveS is NoStamp), except the zombie's writes (zjv) and *)
(* hygiene's ghost (zfreed).  The record proof's RFrozen, checked here.    *)
(***************************************************************************)
EXTENDS FlintCatchupSGRInd

RFrozen ==
  /\ stamp = [r \in R |-> [seq |-> 1, gen |-> 0, size |-> NR, mem |-> R, rgen |-> 0, rmem |-> R]]
  /\ nseq = 1 /\ aseq = 1 /\ agen = 0 /\ asize = NR /\ rgenA = 0 /\ rmemA = R
  /\ zrgen = 0 /\ zrmem = {} /\ hold = FALSE /\ due = FALSE /\ sole = {}
  /\ zseq = 0 /\ zgen = 0 /\ zsize = 0 /\ zm0 = {} /\ zst = FALSE
  /\ badAck = FALSE /\ zAcked = FALSE /\ zLeg = 0 /\ zexcl = FALSE /\ postMove = FALSE
  /\ legalJ = [x \in Blocks |-> {}] /\ riskTail = FALSE /\ vouched = FALSE /\ tornMarked = FALSE
  /\ tornServed = FALSE /\ tornBare = FALSE /\ zpost = {}
=============================================================================
