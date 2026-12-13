-------------------------- MODULE PackedCasGcTrace --------------------------
(* Validates a real execution trace emitted by Format 5 packed CAS GC compaction
   and failpoint recovery runs (`PackedCasGcTraceData`) against
   `PackedCasGc!Init` and `PackedCasGc!Next`. *)

EXTENDS Integers, FiniteSets, Sequences, TLC

INSTANCE PackedCasGcTraceData

VARIABLES
    idx,
    gc_phase,
    live_recipes,
    packs_on_disk

PGC == INSTANCE PackedCasGc

traceVars == <<idx, gc_phase, live_recipes, packs_on_disk>>

TraceTypeOK == PGC!TypeOK
TraceAllRetainedRecipesPresent == PGC!AllRetainedRecipesPresent
TraceAllLiveChunksAlwaysReadable == PGC!AllLiveChunksAlwaysReadable
TraceSharedChunkSurvivesPruning == PGC!SharedChunkSurvivesPruning

TraceInit ==
    /\ idx = 1
    /\ Len(Trace) >= 1
    /\ gc_phase = Trace[1].gc_phase
    /\ live_recipes = Trace[1].live_recipes
    /\ packs_on_disk = Trace[1].packs_on_disk
    /\ PGC!Init

TraceNext ==
    /\ idx < Len(Trace)
    /\ LET nxt == Trace[idx + 1] IN
       /\ idx' = idx + 1
       /\ gc_phase' = nxt.gc_phase
       /\ live_recipes' = nxt.live_recipes
       /\ packs_on_disk' = nxt.packs_on_disk
       /\ PGC!Next

TraceDone ==
    /\ idx = Len(Trace)
    /\ UNCHANGED traceVars

TraceSpec == TraceInit /\ [][TraceNext \/ TraceDone]_traceVars

=============================================================================
