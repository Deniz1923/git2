-------------------------- MODULE GcHorizonTrace --------------------------
(* Validates a real execution trace emitted by git2 gc failpoint + recovery runs
   (`GcHorizonTraceData`) against `GcHorizon!Init` and `GcHorizon!Next`. *)

EXTENDS Integers, FiniteSets, Sequences, TLC

INSTANCE GcHorizonTraceData

VARIABLES
    idx,
    horizon,
    gc_phase,
    live_ops,
    live_views,
    live_cas

GC == INSTANCE GcHorizon

traceVars == <<idx, horizon, gc_phase, live_ops, live_views, live_cas>>

TraceTypeOK == GC!TypeOK
TraceNeverDeletesReachableRecord == GC!NeverDeletesReachableRecord
TraceHorizonOnHeadChain == GC!HorizonOnHeadChain
TraceNoDanglingKeptReference == GC!NoDanglingKeptReference

TraceInit ==
    /\ idx = 1
    /\ Len(Trace) >= 1
    /\ horizon = Trace[1].horizon
    /\ gc_phase = Trace[1].gc_phase
    /\ live_ops = Trace[1].live_ops
    /\ live_views = Trace[1].live_views
    /\ live_cas = Trace[1].live_cas
    /\ GC!Init

TraceNext ==
    /\ idx < Len(Trace)
    /\ LET nxt == Trace[idx + 1] IN
       /\ idx' = idx + 1
       /\ horizon' = nxt.horizon
       /\ gc_phase' = nxt.gc_phase
       /\ live_ops' = nxt.live_ops
       /\ live_views' = nxt.live_views
       /\ live_cas' = nxt.live_cas
       /\ GC!Next

TraceDone ==
    /\ idx = Len(Trace)
    /\ UNCHANGED traceVars

TraceSpec == TraceInit /\ [][TraceNext \/ TraceDone]_traceVars

=============================================================================
