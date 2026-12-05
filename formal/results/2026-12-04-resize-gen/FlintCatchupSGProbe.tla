---------------------------- MODULE FlintCatchupSGProbe ----------------------------
(***************************************************************************)
(* Reachability probes for rev 19 (FlintCatchupSG). Each says a situation  *)
(* never happens; each must FAIL, which shows rev 19 reaches what rev 18  *)
(* could not.                                                              *)
(***************************************************************************)
EXTENDS FlintCatchupSG

Moving == \E r \in R : mv[r] \in {1, 2, 3, 5}

\* a write exists while a leg is mid-move
Probe_DataInMove == ~(Moving /\ ver > 0)
\* an acked request's node expand is pending while a later request's fan-out has grown
\* the array past the acked size
Probe_LateNode == ~(nx /\ fan /\ ~ctl /\ rsz > ackT - 1)
\* a second request (one acked before it) is moving a leg with data present
Probe_SecondGrowData == ~(ackT > 2 /\ ver > 0 /\ Moving)
\* a member not mid-move (its move done or none this request) keeps stamp bytes below its
\* tail: an admission's align left its old tail's bytes
Probe_AlignJunk == ~(attached /\ \E q \in members : mv[q] \in {0, 4} /\ \E p \in cells[q] : p < lv[q])
=============================================================================
