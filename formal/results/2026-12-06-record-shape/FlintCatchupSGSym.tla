-------------------------- MODULE FlintCatchupSGSym --------------------------
(***************************************************************************)
(* SYMMETRY over the replica ids for FlintCatchupSG rev 19 (fafc96dc), for *)
(* gate item 7 at three replicas: FlintCatchupSRSym (b2884e17) on SG.      *)
(*                                                                         *)
(* Rev 19 adds no use of replica order to rev 18's: its new per-leg state  *)
(* (otl) is a function on R, AlignTo and RaidResize take Max and Min over  *)
(* lvol sizes, and block positions are numbers, not replica ids.  Its      *)
(* CHOOSE and First uses are rev 18's, line for line: Max and Min, First   *)
(* (CoverageWalk FALSE only; every arm here has it TRUE) and NewestS.      *)
(***************************************************************************)
EXTENDS FlintCatchupSG, TLC

Perms == Permutations(Reps)

Maximal(q) == \A p \in VAtt : ~Newer(View(stamp[p]), View(stamp[q]))

\* every maximal view the read could choose agrees on the fields it reads
Inv_ReadUnique ==
  \A q1, q2 \in VAtt : Maximal(q1) /\ Maximal(q2) => Core(View(stamp[q1])) = Core(View(stamp[q2]))
==============================================================================
