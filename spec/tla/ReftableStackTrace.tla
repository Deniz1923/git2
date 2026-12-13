------------------------- MODULE ReftableStackTrace -------------------------
(* Validates a real execution trace emitted by git2 reftable append, compaction,
   and failpoint recovery runs (`ReftableStackTraceData`) against
   `ReftableStack!Init` and `ReftableStack!Next`. *)

EXTENDS Integers, FiniteSets, Sequences, TLC

INSTANCE ReftableStackTraceData

VARIABLES
    idx,
    stack,
    logical_refs,
    logical_logs,
    state,
    pending

RT == INSTANCE ReftableStack

traceVars == <<idx, stack, logical_refs, logical_logs, state, pending>>

TraceTypeOK == RT!TypeOK
TraceLogicalMatchesStack == RT!LogicalMatchesStack
TraceCompactionNeverChangesLogical == RT!CompactionNeverChangesLogical
TraceCrashNeverExposesPartial == RT!CrashNeverExposesPartial
TraceResumeReachesTarget == RT!ResumeReachesTarget
TraceDivergedOnlyOnMismatch == RT!DivergedOnlyOnMismatch

TraceInit ==
    /\ idx = 1
    /\ Len(Trace) >= 1
    /\ stack = Trace[1].stack
    /\ logical_refs = Trace[1].logical_refs
    /\ logical_logs = Trace[1].logical_logs
    /\ state = Trace[1].state
    /\ pending = Trace[1].pending
    /\ RT!Init

TraceNext ==
    /\ idx < Len(Trace)
    /\ LET nxt == Trace[idx + 1] IN
       /\ idx' = idx + 1
       /\ stack' = nxt.stack
       /\ logical_refs' = nxt.logical_refs
       /\ logical_logs' = nxt.logical_logs
       /\ state' = nxt.state
       /\ pending' = nxt.pending
       /\ RT!Next

TraceDone ==
    /\ idx = Len(Trace)
    /\ UNCHANGED traceVars

TraceSpec == TraceInit /\ [][TraceNext \/ TraceDone]_traceVars

=============================================================================
