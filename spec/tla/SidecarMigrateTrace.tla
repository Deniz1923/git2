------------------------ MODULE SidecarMigrateTrace ------------------------
(* Validates a real execution trace emitted by git2 sidecar migrate failpoint,
   rollback, and resume runs (`SidecarMigrateTraceData`) against
   `SidecarMigrate!Init` and `SidecarMigrate!Next`. *)

EXTENDS Integers, FiniteSets, Sequences, TLC

INSTANCE SidecarMigrateTraceData

VARIABLES
    idx,
    formatMarker,
    migrateMarker,
    dirsReady,
    looseCas,
    packedRecipes,
    phase

SM == INSTANCE SidecarMigrate

traceVars == <<idx, formatMarker, migrateMarker, dirsReady, looseCas, packedRecipes, phase>>

TraceTypeOK == SM!TypeOK
TraceAllPayloadsAlwaysReadable == SM!AllPayloadsAlwaysReadable
TraceNeverRemoveLooseBeforeFormat5 == SM!NeverRemoveLooseBeforeFormat5
TraceNoPartialFormat5WithoutDirs == SM!NoPartialFormat5WithoutDirs
TraceCleanTerminalHasNoMarker == SM!CleanTerminalHasNoMarker

TraceInit ==
    /\ idx = 1
    /\ Len(Trace) >= 1
    /\ formatMarker = Trace[1].formatMarker
    /\ migrateMarker = Trace[1].migrateMarker
    /\ dirsReady = Trace[1].dirsReady
    /\ looseCas = Trace[1].looseCas
    /\ packedRecipes = Trace[1].packedRecipes
    /\ phase = Trace[1].phase
    /\ SM!Init

TraceNext ==
    /\ idx < Len(Trace)
    /\ LET nxt == Trace[idx + 1] IN
       /\ idx' = idx + 1
       /\ formatMarker' = nxt.formatMarker
       /\ migrateMarker' = nxt.migrateMarker
       /\ dirsReady' = nxt.dirsReady
       /\ looseCas' = nxt.looseCas
       /\ packedRecipes' = nxt.packedRecipes
       /\ phase' = nxt.phase
       /\ SM!Next

TraceDone ==
    /\ idx = Len(Trace)
    /\ UNCHANGED traceVars

TraceSpec == TraceInit /\ [][TraceNext \/ TraceDone]_traceVars

=============================================================================
