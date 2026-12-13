---------------------- MODULE NativeMergeSequencer ----------------------
(* Formal safety specification of git2's native merge/cherry-pick/revert/rebase
   sequencer with multi-step pauses (Conflict, Edit, Break, ExecFailed),
   --continue, --skip, --abort, crash recovery, --update-refs atomic publication,
   and rr-cache preservation across rollback/undo.

   Guarantees:
     1. A pre-command view (`before_durable`) is always durable before any local
        ref, index, or worktree mutation begins.
     2. Multi-step pauses (Conflict, Edit, Break, ExecFailed) keep the single
        pending record active without emitting partial operations.
     3. `--update-refs` branch targets are only published on final completion;
        `--abort` / rollback restores ALL touched refs back to `Before`.
     4. A completed workflow appends at most one undoable operation.
     5. `.git/rr-cache/` entries (`rr_cache_intact`) are never destroyed by
        `--abort`, rollback, or crash recovery.
*)

EXTENDS Integers

States == {
    "Idle",
    "Running",
    "PausedConflict",
    "PausedEditOrBreak",
    "PausedExecFailed",
    "Aborted",
    "Committed"
}
RepoViews == {"Before", "Partial", "After"}

VARIABLES
    state,
    pending_present,
    before_durable,
    conflict_present,
    repo_view,
    refs_published,
    rr_cache_intact,
    ops_appended,
    steps_remaining

vars == <<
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

TypeOK ==
    /\ state \in States
    /\ pending_present \in BOOLEAN
    /\ before_durable \in BOOLEAN
    /\ conflict_present \in BOOLEAN
    /\ repo_view \in RepoViews
    /\ refs_published \in BOOLEAN
    /\ rr_cache_intact \in BOOLEAN
    /\ ops_appended \in 0..2
    /\ steps_remaining \in 0..3

Init ==
    /\ state = "Idle"
    /\ pending_present = FALSE
    /\ before_durable = TRUE
    /\ conflict_present = FALSE
    /\ repo_view = "Before"
    /\ refs_published = FALSE
    /\ rr_cache_intact = TRUE
    /\ ops_appended = 0
    /\ steps_remaining = 3

StartSequencer ==
    /\ state = "Idle"
    /\ ~pending_present
    /\ before_durable
    /\ ops_appended = 0
    /\ state' = "Running"
    /\ pending_present' = TRUE
    /\ UNCHANGED <<before_durable, conflict_present, repo_view, refs_published, rr_cache_intact, ops_appended, steps_remaining>>

StepClean ==
    /\ state = "Running"
    /\ pending_present
    /\ steps_remaining > 1
    /\ repo_view' = "Partial"
    /\ steps_remaining' = steps_remaining - 1
    /\ UNCHANGED <<state, pending_present, before_durable, conflict_present, refs_published, rr_cache_intact, ops_appended>>

PauseConflict ==
    /\ state = "Running"
    /\ pending_present
    /\ steps_remaining > 0
    /\ state' = "PausedConflict"
    /\ repo_view' = "Partial"
    /\ conflict_present' = TRUE
    /\ UNCHANGED <<pending_present, before_durable, refs_published, rr_cache_intact, ops_appended, steps_remaining>>

PauseEditOrBreak ==
    /\ state = "Running"
    /\ pending_present
    /\ steps_remaining > 0
    /\ state' = "PausedEditOrBreak"
    /\ repo_view' = "Partial"
    /\ conflict_present' = FALSE
    /\ UNCHANGED <<pending_present, before_durable, refs_published, rr_cache_intact, ops_appended, steps_remaining>>

PauseExecFailed ==
    /\ state = "Running"
    /\ pending_present
    /\ steps_remaining > 0
    /\ state' = "PausedExecFailed"
    /\ repo_view' = "Partial"
    /\ conflict_present' = FALSE
    /\ UNCHANGED <<pending_present, before_durable, refs_published, rr_cache_intact, ops_appended, steps_remaining>>

ResolveConflict ==
    /\ state = "PausedConflict"
    /\ pending_present
    /\ conflict_present
    /\ conflict_present' = FALSE
    /\ UNCHANGED <<state, pending_present, before_durable, repo_view, refs_published, rr_cache_intact, ops_appended, steps_remaining>>

ContinueFromPause ==
    /\ state \in {"PausedConflict", "PausedEditOrBreak", "PausedExecFailed"}
    /\ pending_present
    /\ ~conflict_present
    /\ state' = "Running"
    /\ UNCHANGED <<pending_present, before_durable, conflict_present, repo_view, refs_published, rr_cache_intact, ops_appended, steps_remaining>>

SkipCurrentStep ==
    /\ state \in {"PausedConflict", "PausedEditOrBreak", "PausedExecFailed"}
    /\ pending_present
    /\ steps_remaining > 0
    /\ state' = "Running"
    /\ conflict_present' = FALSE
    /\ steps_remaining' = steps_remaining - 1
    /\ UNCHANGED <<pending_present, before_durable, repo_view, refs_published, rr_cache_intact, ops_appended>>

CompleteAndPublishRefs ==
    /\ state = "Running"
    /\ pending_present
    /\ ~conflict_present
    /\ steps_remaining <= 1
    /\ state' = "Committed"
    /\ repo_view' = "After"
    /\ refs_published' = TRUE
    /\ pending_present' = FALSE
    /\ steps_remaining' = 0
    /\ ops_appended' = ops_appended + 1
    /\ UNCHANGED <<before_durable, conflict_present, rr_cache_intact>>

AbortOrRollback ==
    /\ state \in {"Running", "PausedConflict", "PausedEditOrBreak", "PausedExecFailed"}
    /\ pending_present
    /\ before_durable
    /\ state' = "Aborted"
    /\ repo_view' = "Before"
    /\ conflict_present' = FALSE
    /\ refs_published' = FALSE
    /\ pending_present' = FALSE
    /\ UNCHANGED <<before_durable, rr_cache_intact, ops_appended, steps_remaining>>

CrashDuringRun ==
    /\ state = "Running"
    /\ pending_present
    /\ state' = "PausedConflict"
    /\ repo_view' = "Partial"
    /\ UNCHANGED <<pending_present, before_durable, conflict_present, refs_published, rr_cache_intact, ops_appended, steps_remaining>>

DoneStutter ==
    /\ state \in {"Idle", "Aborted", "Committed"}
    /\ ~pending_present
    /\ UNCHANGED vars

Next ==
    \/ StartSequencer
    \/ StepClean
    \/ PauseConflict
    \/ PauseEditOrBreak
    \/ PauseExecFailed
    \/ ResolveConflict
    \/ ContinueFromPause
    \/ SkipCurrentStep
    \/ CompleteAndPublishRefs
    \/ AbortOrRollback
    \/ CrashDuringRun
    \/ DoneStutter

Spec == Init /\ [][Next]_vars

(* Safety invariants *)
BeforeViewProtected ==
    pending_present => before_durable

UpdateRefsOnlyOnCommit ==
    refs_published <=> (state = "Committed")

SingleOpOnCompletion ==
    /\ ops_appended <= 1
    /\ ((ops_appended = 1) => (state = "Committed" /\ repo_view = "After" /\ ~pending_present /\ refs_published))

AbortRestoresAllState ==
    (state = "Aborted") => (repo_view = "Before" /\ ~pending_present /\ ~conflict_present /\ ~refs_published /\ ops_appended = 0)

RrCacheNeverDestroyed ==
    rr_cache_intact = TRUE

=============================================================================
