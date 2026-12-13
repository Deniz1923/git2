--------------------- MODULE NativeMergeSequencerTrace ---------------------
(* Validates a real execution trace emitted by git2's native merge/rebase
   sequencer runs (`NativeMergeSequencerTraceData`) against
   `NativeMergeSequencer!Init` and `NativeMergeSequencer!Next`. *)

EXTENDS Integers, Sequences, TLC

INSTANCE NativeMergeSequencerTraceData

VARIABLES
    idx,
    state,
    pending_present,
    before_durable,
    conflict_present,
    repo_view,
    refs_published,
    rr_cache_intact,
    ops_appended,
    steps_remaining

NMS == INSTANCE NativeMergeSequencer

traceVars == <<
    idx,
    state,
    pending_present,
    before_durable,
    conflict_present,
    repo_view,
    refs_published,
    rr_cache_intact,
    ops_appended,
    steps_remaining
>>

TraceTypeOK == NMS!TypeOK
TraceBeforeViewProtected == NMS!BeforeViewProtected
TraceUpdateRefsOnlyOnCommit == NMS!UpdateRefsOnlyOnCommit
TraceSingleOpOnCompletion == NMS!SingleOpOnCompletion
TraceAbortRestoresAllState == NMS!AbortRestoresAllState
TraceRrCacheNeverDestroyed == NMS!RrCacheNeverDestroyed

TraceInit ==
    /\ idx = 1
    /\ Len(Trace) >= 1
    /\ state = Trace[1].state
    /\ pending_present = Trace[1].pending_present
    /\ before_durable = Trace[1].before_durable
    /\ conflict_present = Trace[1].conflict_present
    /\ repo_view = Trace[1].repo_view
    /\ refs_published = Trace[1].refs_published
    /\ rr_cache_intact = Trace[1].rr_cache_intact
    /\ ops_appended = Trace[1].ops_appended
    /\ steps_remaining = Trace[1].steps_remaining
    /\ NMS!Init

TraceNext ==
    /\ idx < Len(Trace)
    /\ LET nxt == Trace[idx + 1] IN
       /\ idx' = idx + 1
       /\ state' = nxt.state
       /\ pending_present' = nxt.pending_present
       /\ before_durable' = nxt.before_durable
       /\ conflict_present' = nxt.conflict_present
       /\ repo_view' = nxt.repo_view
       /\ refs_published' = nxt.refs_published
       /\ rr_cache_intact' = nxt.rr_cache_intact
       /\ ops_appended' = nxt.ops_appended
       /\ steps_remaining' = nxt.steps_remaining
       /\ NMS!Next

TraceDone ==
    /\ idx = Len(Trace)
    /\ UNCHANGED traceVars

TraceSpec == TraceInit /\ [][TraceNext \/ TraceDone]_traceVars

=============================================================================
