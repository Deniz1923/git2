------------------------ MODULE SidecarMigrate ------------------------
(* Formal safety specification of atomic Format 4 -> Format 5 sidecar
   migration (`crates/git2-core/src/migrate.rs`).

   Finite model:
     - Reachable payloads R = {1, 2, 3}.
     - Payload 1 is small (stays loose in cas/); payloads 2 and 3 are >= 64 KiB
       and eligible for packing into packs/ + recipes/.
     - Migration writes `pending/migrate`, creates `packs/` + `recipes/`,
       optionally packs eligible payloads WITHOUT deleting loose `cas/`,
       atomically switches `format` from "4" to "5", and ONLY THEN unlinks
       redundant loose `cas/` records and clears `pending/migrate`.
     - A crash may happen at any step; either re-running `sidecar migrate`
       completes the upgrade to "5", or `rollback` while `format = "4"` restores
       clean Format 4 state.
*)

EXTENDS FiniteSets

Payloads == {1, 2, 3}
Packable == {2, 3}

Phases == {
    "Idle4",
    "MarkerWritten",
    "DirsCreated",
    "Packed",
    "Format5",
    "CleanedUp"
}

VARIABLES
    formatMarker,
    migrateMarker,
    dirsReady,
    looseCas,
    packedRecipes,
    phase

vars == <<formatMarker, migrateMarker, dirsReady, looseCas, packedRecipes, phase>>

TypeOK ==
    /\ formatMarker \in {"4", "5"}
    /\ migrateMarker \in {"None", "Active"}
    /\ dirsReady \in BOOLEAN
    /\ looseCas \subseteq Payloads
    /\ packedRecipes \subseteq Packable
    /\ phase \in Phases

Init ==
    /\ formatMarker = "4"
    /\ migrateMarker = "None"
    /\ dirsReady = FALSE
    /\ looseCas = Payloads
    /\ packedRecipes = {}
    /\ phase = "Idle4"

WriteMigrateMarker ==
    /\ phase = "Idle4"
    /\ formatMarker = "4"
    /\ migrateMarker' = "Active"
    /\ phase' = "MarkerWritten"
    /\ UNCHANGED <<formatMarker, dirsReady, looseCas, packedRecipes>>

CreateFormat5Dirs ==
    /\ phase = "MarkerWritten"
    /\ dirsReady' = TRUE
    /\ phase' = "DirsCreated"
    /\ UNCHANGED <<formatMarker, migrateMarker, looseCas, packedRecipes>>

PackEligibleCas ==
    /\ phase = "DirsCreated"
    /\ dirsReady
    /\ packedRecipes' = Packable
    /\ phase' = "Packed"
    /\ UNCHANGED <<formatMarker, migrateMarker, dirsReady, looseCas>>

SwitchFormatTo5 ==
    /\ phase \in {"DirsCreated", "Packed"}
    /\ dirsReady
    /\ formatMarker' = "5"
    /\ phase' = "Format5"
    /\ UNCHANGED <<migrateMarker, dirsReady, looseCas, packedRecipes>>

CleanupOneLoose(p) ==
    /\ phase = "Format5"
    /\ formatMarker = "5"
    /\ p \in looseCas
    /\ p \in packedRecipes
    /\ looseCas' = looseCas \ {p}
    /\ UNCHANGED <<formatMarker, migrateMarker, dirsReady, packedRecipes, phase>>

FinishMigrate ==
    /\ phase = "Format5"
    /\ formatMarker = "5"
    /\ (looseCas \cap packedRecipes) = {}
    /\ migrateMarker' = "None"
    /\ phase' = "CleanedUp"
    /\ UNCHANGED <<formatMarker, dirsReady, looseCas, packedRecipes>>

(* Crash + resume from durable disk state *)
CrashAndResume ==
    /\ migrateMarker = "Active"
    /\ IF formatMarker = "5"
       THEN phase' = "Format5"
       ELSE IF packedRecipes /= {}
            THEN phase' = "Packed"
            ELSE IF dirsReady
                 THEN phase' = "DirsCreated"
                 ELSE phase' = "MarkerWritten"
    /\ UNCHANGED <<formatMarker, migrateMarker, dirsReady, looseCas, packedRecipes>>

(* Rollback is allowed only while formatMarker is still "4" *)
RollbackFrom4 ==
    /\ formatMarker = "4"
    /\ migrateMarker = "Active"
    /\ dirsReady' = FALSE
    /\ packedRecipes' = {}
    /\ migrateMarker' = "None"
    /\ phase' = "Idle4"
    /\ UNCHANGED <<formatMarker, looseCas>>

Next ==
    \/ WriteMigrateMarker
    \/ CreateFormat5Dirs
    \/ PackEligibleCas
    \/ SwitchFormatTo5
    \/ \E p \in Payloads : CleanupOneLoose(p)
    \/ FinishMigrate
    \/ CrashAndResume
    \/ RollbackFrom4
    \/ UNCHANGED vars

Spec == Init /\ [][Next]_vars

(* Safety invariants *)
AllPayloadsAlwaysReadable ==
    IF formatMarker = "4"
    THEN Payloads \subseteq looseCas
    ELSE Payloads \subseteq (looseCas \cup packedRecipes)

NeverRemoveLooseBeforeFormat5 ==
    formatMarker = "4" => looseCas = Payloads

NoPartialFormat5WithoutDirs ==
    formatMarker = "5" => dirsReady

CleanTerminalHasNoMarker ==
    phase \in {"Idle4", "CleanedUp"} => migrateMarker = "None"

=============================================================================
