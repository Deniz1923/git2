------------------------ MODULE PendingTransactionTrace ------------------------
(* Validates a real execution trace emitted by git2 failpoint + recover runs
   (`PendingTransactionTraceData`) against `PendingTransaction!Next`. *)

EXTENDS Integers, Sequences, TLC

INSTANCE PendingTransactionTraceData

VARIABLES
    idx,
    phase,
    next_action,
    total_actions,
    applied_count,
    head_updated,
    op_written,
    pending_present,
    before_durable,
    tx_round

PT == INSTANCE PendingTransaction WITH
    MaxActions <- TraceMaxActions

traceVars == <<idx, phase, next_action, total_actions, applied_count, head_updated, op_written, pending_present, before_durable, tx_round>>

TraceTypeOK == PT!TypeOK
TraceBeforeViewAlwaysDurable == PT!BeforeViewAlwaysDurable
TraceHeadNeverPointsToUncommitted == PT!HeadNeverPointsToUncommitted
TracePendingCleanImpliesConsistentRepo == PT!PendingCleanImpliesConsistentRepo
TraceHeadUpdatedImpliesTargetRepo == PT!HeadUpdatedImpliesTargetRepo

TraceInit ==
    /\ idx = 1
    /\ Len(Trace) >= 1
    /\ phase = Trace[1].phase
    /\ next_action = Trace[1].next_action
    /\ total_actions = Trace[1].total_actions
    /\ applied_count = Trace[1].applied_count
    /\ head_updated = Trace[1].head_updated
    /\ op_written = Trace[1].op_written
    /\ pending_present = Trace[1].pending_present
    /\ before_durable = Trace[1].before_durable
    /\ tx_round = Trace[1].tx_round
    /\ PT!Init

TraceNext ==
    /\ idx < Len(Trace)
    /\ LET nxt == Trace[idx + 1] IN
       /\ idx' = idx + 1
       /\ phase' = nxt.phase
       /\ next_action' = nxt.next_action
       /\ total_actions' = nxt.total_actions
       /\ applied_count' = nxt.applied_count
       /\ head_updated' = nxt.head_updated
       /\ op_written' = nxt.op_written
       /\ pending_present' = nxt.pending_present
       /\ before_durable' = nxt.before_durable
       /\ tx_round' = nxt.tx_round
       /\ PT!Next

(* Never deadlock at Len(Trace): allow stuttering at final validated step *)
TraceDone ==
    /\ idx = Len(Trace)
    /\ UNCHANGED traceVars

TraceSpec == TraceInit /\ [][TraceNext \/ TraceDone]_traceVars

TraceReachedEnd == <> (idx = Len(Trace))

=============================================================================
