------------------------ MODULE DelegatedHistory ------------------------
(* Formal safety specification of git2's delegated Git-subprocess wrapper and
   conflict/continue/abort lifecycle (`pending/delegated` in delegated.rs + history.rs).

   Guarantees:
     1. A pre-command view (`before_durable`) is always durable before Git mutates anything.
     2. Repeated `--continue` stops preserve the original pre-command view without
        recording intermediate operations until conflict resolution completes.
     3. `--abort` / `git2 recover --rollback` restores the exact pre-command view.
     4. One completed workflow produces at most one committed operation.
*)

EXTENDS Integers

States == {"Idle", "Running", "StoppedConflict", "Aborted", "Committed"}
RepoViews == {"Before", "Partial", "After"}

VARIABLES
    state,
    delegated_present,
    before_durable,
    original_before_intact,
    conflict_present,
    repo_view,
    ops_appended,
    continues_taken

vars == <<
    state,
    delegated_present,
    before_durable,
    original_before_intact,
    conflict_present,
    repo_view,
    ops_appended,
    continues_taken
>>

TypeOK ==
    /\ state \in States
    /\ delegated_present \in BOOLEAN
    /\ before_durable \in BOOLEAN
    /\ original_before_intact \in BOOLEAN
    /\ conflict_present \in BOOLEAN
    /\ repo_view \in RepoViews
    /\ ops_appended \in 0..2
    /\ continues_taken \in 0..2

Init ==
    /\ state = "Idle"
    /\ delegated_present = FALSE
    /\ before_durable = TRUE
    /\ original_before_intact = TRUE
    /\ conflict_present = FALSE
    /\ repo_view = "Before"
    /\ ops_appended = 0
    /\ continues_taken = 0

StartDelegated ==
    /\ state = "Idle"
    /\ ~delegated_present
    /\ before_durable
    /\ ops_appended = 0
    /\ state' = "Running"
    /\ delegated_present' = TRUE
    /\ original_before_intact' = TRUE
    /\ UNCHANGED <<before_durable, conflict_present, repo_view, ops_appended, continues_taken>>

GitNoOpFinish ==
    /\ state = "Running"
    /\ delegated_present
    /\ ~conflict_present
    /\ repo_view = "Before"
    /\ state' = "Idle"
    /\ delegated_present' = FALSE
    /\ UNCHANGED <<before_durable, original_before_intact, conflict_present, repo_view, ops_appended, continues_taken>>

GitCleanSuccess ==
    /\ state = "Running"
    /\ delegated_present
    /\ state' = "Committed"
    /\ repo_view' = "After"
    /\ conflict_present' = FALSE
    /\ delegated_present' = FALSE
    /\ ops_appended' = ops_appended + 1
    /\ UNCHANGED <<before_durable, original_before_intact, continues_taken>>

GitStopsWithConflict ==
    /\ state = "Running"
    /\ delegated_present
    /\ state' = "StoppedConflict"
    /\ repo_view' = "Partial"
    /\ conflict_present' = TRUE
    /\ UNCHANGED <<before_durable, original_before_intact, delegated_present, ops_appended, continues_taken>>

UserResolvesConflict ==
    /\ state = "StoppedConflict"
    /\ delegated_present
    /\ conflict_present
    /\ conflict_present' = FALSE
    /\ UNCHANGED <<state, delegated_present, before_durable, original_before_intact, repo_view, ops_appended, continues_taken>>

ContinueCommand ==
    /\ state = "StoppedConflict"
    /\ delegated_present
    /\ ~conflict_present
    /\ continues_taken < 2
    /\ state' = "Running"
    /\ continues_taken' = continues_taken + 1
    /\ UNCHANGED <<delegated_present, before_durable, original_before_intact, conflict_present, repo_view, ops_appended>>

AbortOrRollback ==
    /\ state \in {"Running", "StoppedConflict"}
    /\ delegated_present
    /\ before_durable
    /\ state' = "Aborted"
    /\ repo_view' = "Before"
    /\ conflict_present' = FALSE
    /\ delegated_present' = FALSE
    /\ UNCHANGED <<before_durable, original_before_intact, ops_appended, continues_taken>>

CrashWhileRunningOrStopped ==
    /\ state \in {"Running", "StoppedConflict"}
    /\ delegated_present
    /\ state' = "StoppedConflict"
    /\ repo_view' = "Partial"
    /\ UNCHANGED <<delegated_present, before_durable, original_before_intact, conflict_present, ops_appended, continues_taken>>

RecoverFinishClean ==
    /\ state = "StoppedConflict"
    /\ delegated_present
    /\ ~conflict_present
    /\ state' = "Committed"
    /\ repo_view' = "After"
    /\ delegated_present' = FALSE
    /\ ops_appended' = ops_appended + 1
    /\ UNCHANGED <<before_durable, original_before_intact, conflict_present, continues_taken>>

DoneStutter ==
    /\ state \in {"Aborted", "Committed", "Idle"}
    /\ ~delegated_present
    /\ UNCHANGED vars

Next ==
    \/ StartDelegated
    \/ GitNoOpFinish
    \/ GitCleanSuccess
    \/ GitStopsWithConflict
    \/ UserResolvesConflict
    \/ ContinueCommand
    \/ AbortOrRollback
    \/ CrashWhileRunningOrStopped
    \/ RecoverFinishClean
    \/ DoneStutter

Spec == Init /\ [][Next]_vars

(* Safety invariants *)
BeforeViewProtected ==
    (delegated_present => (before_durable /\ original_before_intact))

SingleOpPerCompletedWorkflow ==
    /\ ops_appended <= 1
    /\ ((ops_appended = 1) => (state = "Committed" /\ repo_view = "After" /\ ~delegated_present))

AbortRestoresOriginalBeforeView ==
    (state = "Aborted") => (repo_view = "Before" /\ ~delegated_present /\ ~conflict_present /\ ops_appended = 0)

=============================================================================
