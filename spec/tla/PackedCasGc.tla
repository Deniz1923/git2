------------------------ MODULE PackedCasGc ------------------------
(* Formal safety specification of Format 5 packed CAS garbage collection
   and pack compaction (`crates/git2-core/src/gc.rs`).

   Finite model:
     - Recipes R1 (pruned old op), R2 (retained op), R3 (pinned by tag).
     - Chunks: C_dead (only in R1), C_shared (shared by R1 and R2!), C_live (only in R2), C_tag (only in R3).
     - Initial packs:
         P1 holds {C_dead, C_shared, C_live} (partially dead once R1 is pruned)
         P2 holds {C_tag}
     - Compaction creates a new pack P_new containing only surviving chunks
       from partially-dead packs BEFORE deleting R1 or removing old pack P1.
     - Crashes at any phase resume safely without losing C_shared, C_live, or C_tag.
*)

EXTENDS FiniteSets, TLC

Recipes == {"R1", "R2", "R3"}
Chunks == {"C_dead", "C_shared", "C_live", "C_tag"}
PackIds == {"P1", "P2", "P_new"}

RecipeChunks(r) ==
    CASE r = "R1" -> {"C_dead", "C_shared"}
      [] r = "R2" -> {"C_shared", "C_live"}
      [] r = "R3" -> {"C_tag"}

RetainedRecipes == {"R2", "R3"}
LiveChunks == UNION {RecipeChunks(r) : r \in RetainedRecipes}

Phases == {
    "Idle",
    "HorizonPublished",
    "NewPackWritten",
    "DeletingRecipes",
    "OldPacksRemoved"
}

VARIABLES
    gc_phase,
    live_recipes,
    packs_on_disk

vars == <<gc_phase, live_recipes, packs_on_disk>>

AvailableChunks == UNION {packs_on_disk[p] : p \in DOMAIN packs_on_disk}

TypeOK ==
    /\ gc_phase \in Phases
    /\ live_recipes \subseteq Recipes
    /\ DOMAIN packs_on_disk \subseteq PackIds
    /\ \A p \in DOMAIN packs_on_disk : packs_on_disk[p] \subseteq Chunks

Init ==
    /\ gc_phase = "Idle"
    /\ live_recipes = Recipes
    /\ packs_on_disk = [P1 |-> {"C_dead", "C_shared", "C_live"}, P2 |-> {"C_tag"}]

PublishHorizon ==
    /\ gc_phase = "Idle"
    /\ gc_phase' = "HorizonPublished"
    /\ UNCHANGED <<live_recipes, packs_on_disk>>

WriteCompactedPack ==
    /\ gc_phase = "HorizonPublished"
    /\ "P1" \in DOMAIN packs_on_disk
    /\ LET surviving == packs_on_disk["P1"] \cap LiveChunks IN
       packs_on_disk' = packs_on_disk @@ ("P_new" :> surviving)
    /\ gc_phase' = "NewPackWritten"
    /\ UNCHANGED <<live_recipes>>

DeleteDeadRecipe(r) ==
    /\ (gc_phase \in {"NewPackWritten", "DeletingRecipes"} \/ (gc_phase = "HorizonPublished" /\ "P_new" \in DOMAIN packs_on_disk))
    /\ r \in (live_recipes \ RetainedRecipes)
    /\ live_recipes' = live_recipes \ {r}
    /\ gc_phase' = "DeletingRecipes"
    /\ UNCHANGED <<packs_on_disk>>

RemoveOldPartialPack ==
    /\ (gc_phase \in {"NewPackWritten", "DeletingRecipes"} \/ (gc_phase = "HorizonPublished" /\ "P_new" \in DOMAIN packs_on_disk))
    /\ (live_recipes \ RetainedRecipes) = {}
    /\ "P1" \in DOMAIN packs_on_disk
    /\ packs_on_disk' = [p \in (DOMAIN packs_on_disk \ {"P1"}) |-> packs_on_disk[p]]
    /\ gc_phase' = "OldPacksRemoved"
    /\ UNCHANGED <<live_recipes>>

FinishGc ==
    /\ (gc_phase = "OldPacksRemoved" \/ (gc_phase = "HorizonPublished" /\ "P1" \notin DOMAIN packs_on_disk /\ (live_recipes \ RetainedRecipes) = {}))
    /\ gc_phase' = "Idle"
    /\ UNCHANGED <<live_recipes, packs_on_disk>>

(* Crash resets phase to Idle/HorizonPublished while keeping durable disk state *)
Crash ==
    /\ gc_phase /= "Idle"
    /\ gc_phase' = "HorizonPublished"
    /\ UNCHANGED <<live_recipes, packs_on_disk>>

Next ==
    \/ PublishHorizon
    \/ WriteCompactedPack
    \/ \E r \in Recipes : DeleteDeadRecipe(r)
    \/ RemoveOldPartialPack
    \/ FinishGc
    \/ Crash
    \/ UNCHANGED vars

Spec == Init /\ [][Next]_vars

(* Safety invariants *)
AllRetainedRecipesPresent ==
    RetainedRecipes \subseteq live_recipes

AllLiveChunksAlwaysReadable ==
    LiveChunks \subseteq AvailableChunks

SharedChunkSurvivesPruning ==
    "C_shared" \in AvailableChunks

=============================================================================
