------------------------- MODULE FlintCatchupSGSymV -------------------------
(***************************************************************************)
(* FlintCatchupSGSym with FlintCatchupSRSymV's VIEW (f7dbaffd): every      *)
(* variable but the three write-only ghosts vouched, tornMarked and        *)
(* tornServed, which rev 19 reads no more than rev 18 does.  Rev 19's new  *)
(* variables (otl, tgt, nx, ackT, asz) stay in the view.                   *)
(***************************************************************************)
EXTENDS FlintCatchupSGSym

ViewVars == <<ver, head, hAl, hPar, sPres, sCon, sAl, sPar, anc, recorded, nextSeq,
              cutK, cutTgt, cutDone, cutGone, members, attached, path, dState, mark,
              reverted, sb, pin, riskRec, pend, acked, fails, badAdmit, badLoss, ackedEver, used,
              tainted, floor, mustRev, restamp, cfgAt, conf, tr, htr, zx, cutAck,
              stamp, nseq, aseq, agen, asize, rgenA, rmemA, hold, due, sole, zseq, zgen, zsize, zm0,
              zrgen, zrmem, zst, badAck, zAcked, zfreed, zLeg, zjv, zexcl, postMove, legalJ, riskTail,
              tornBare, zpost,
              lv, cells, prv, otl, mv, fan, ctl, tgt, nx, ackT, fsz, rsz, asz, hw, shortAdm, unfinished, wiped>>
==============================================================================
