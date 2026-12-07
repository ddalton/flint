---------------------------- MODULE FlintCatchupSGRProbe ----------------------------
(***************************************************************************)
(* Reachability probes for rev 22's resize in the record shape (Stamp =    *)
(* FALSE): FlintCatchupSGProbe's stamp-agnostic ones (LateNode,            *)
(* SecondGrowData) with no tail, and the record shape's own.  Each says a *)
(* situation never happens; each must FAIL, which shows the arm reaches   *)
(* it.                                                                     *)
(***************************************************************************)
EXTENDS FlintCatchupSG

\* a leg is grown and its call has not returned: the high-water write pending, or the
\* controller died before it
Growing == \E r \in R : mv[r] \in {1, 5}

\* a write exists while a leg is mid-grow
Probe_DataInGrow == ~(Growing /\ ver > 0)
\* an acked request's node expand is pending while a later request's fan-out has grown
\* the array past the acked size
Probe_LateNode == ~(nx /\ fan /\ ~ctl /\ rsz > ackT - Tail)
\* a second request (one acked before it) is growing a leg with data present
Probe_SecondGrowData == ~(ackT > 1 + Tail /\ ver > 0 /\ Growing)
\* a stage has attachable in-sync legs of two sizes (the guard's cohort rule has work)
Probe_GuardSplit == ~(~attached /\ \E q1, q2 \in Attachable : lv[q1] # lv[q2])
\* a leg's call has returned with the leg past both the high-water and the capacity (its
\* high-water write failed): the floor misses that grow
Probe_HwLags == ~(\E r \in R : mv[r] = 4 /\ lv[r] > hw /\ lv[r] > ackT)
\* the moved pod's new raid serves while a request's fan-out has grown a leg
Probe_RestageInGrow == ~(zx # 0 /\ attached /\ fan /\ ~ctl /\ \E q \in R : lv[q] > ackT)
=============================================================================
