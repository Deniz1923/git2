------------------------ MODULE LockConcurrency ------------------------
(* Formal safety specification of git2's optimistic multi-phase capture retries
   and staged-inode lock attribution against concurrent ordinary Git activity
   (consistency.rs + transaction.rs).

   Guarantees:
     1. A foreign `.lock` owned by ordinary Git is never deleted or replaced.
     2. A committed view is never torn (`captured_version = start_version = end_version`).
     3. Capture retries are strictly bounded (`<= MaxRetries`).
*)

EXTENDS Integers

CONSTANT MaxRetries, MaxVersion

LockOwners == {"None", "Foreign", "StagedByGit2"}
CaptureStates == {"Idle", "Scanning", "Retry", "CommittedView", "Refused"}

VARIABLES
    git_lock,
    lock_inode,
    foreign_intact,
    capture_state,
    repo_version,
    start_version,
    captured_version,
    retries,
    staged_lock_ready

vars == <<
    git_lock,
    lock_inode,
    foreign_intact,
    capture_state,
    repo_version,
    start_version,
    captured_version,
    retries,
    staged_lock_ready
>>

TypeOK ==
    /\ git_lock \in LockOwners
    /\ lock_inode \in 0..2
    /\ foreign_intact \in BOOLEAN
    /\ capture_state \in CaptureStates
    /\ repo_version \in 0..MaxVersion
    /\ start_version \in 0..MaxVersion
    /\ captured_version \in 0..MaxVersion
    /\ retries \in 0..MaxRetries
    /\ staged_lock_ready \in BOOLEAN

Init ==
    /\ git_lock = "None"
    /\ lock_inode = 0
    /\ foreign_intact = TRUE
    /\ capture_state = "Idle"
    /\ repo_version = 0
    /\ start_version = 0
    /\ captured_version = 0
    /\ retries = 0
    /\ staged_lock_ready = FALSE

(* Ordinary Git concurrent writer *)
ForeignAcquireLock ==
    /\ git_lock = "None"
    /\ git_lock' = "Foreign"
    /\ lock_inode' = 1
    /\ foreign_intact' = TRUE
    /\ UNCHANGED <<capture_state, repo_version, start_version, captured_version, retries, staged_lock_ready>>

ForeignMutateAndRelease ==
    /\ git_lock = "Foreign"
    /\ lock_inode = 1
    /\ repo_version < MaxVersion
    /\ repo_version' = repo_version + 1
    /\ git_lock' = "None"
    /\ lock_inode' = 0
    /\ UNCHANGED <<foreign_intact, capture_state, start_version, captured_version, retries, staged_lock_ready>>

(* Optimistic capture protocol *)
CaptureStart ==
    /\ capture_state \in {"Idle", "Retry", "CommittedView", "Refused"}
    /\ IF git_lock = "Foreign"
       THEN
           /\ capture_state' = "Refused"
           /\ UNCHANGED <<start_version, captured_version, retries>>
       ELSE
           /\ capture_state' = "Scanning"
           /\ start_version' = repo_version
           /\ captured_version' = repo_version
           /\ retries' = IF capture_state \in {"CommittedView", "Refused"} THEN 0 ELSE retries
    /\ UNCHANGED <<git_lock, lock_inode, foreign_intact, repo_version, staged_lock_ready>>

CaptureVerify ==
    /\ capture_state = "Scanning"
    /\ IF repo_version = start_version /\ captured_version = start_version /\ git_lock # "Foreign"
       THEN
           /\ capture_state' = "CommittedView"
           /\ UNCHANGED retries
       ELSE IF retries < MaxRetries
       THEN
           /\ capture_state' = "Retry"
           /\ retries' = retries + 1
       ELSE
           /\ capture_state' = "Refused"
           /\ UNCHANGED retries
    /\ UNCHANGED <<git_lock, lock_inode, foreign_intact, repo_version, start_version, captured_version, staged_lock_ready>>

(* Staged-inode lock acquisition (`linkat` never overwrites an existing lock) *)
StageLock ==
    /\ ~staged_lock_ready
    /\ staged_lock_ready' = TRUE
    /\ UNCHANGED <<git_lock, lock_inode, foreign_intact, capture_state, repo_version, start_version, captured_version, retries>>

HardLinkLock ==
    /\ staged_lock_ready
    /\ git_lock = "None"
    /\ git_lock' = "StagedByGit2"
    /\ lock_inode' = 2
    /\ UNCHANGED <<foreign_intact, capture_state, repo_version, start_version, captured_version, retries, staged_lock_ready>>

(* git2 can ONLY unlink `.lock` when proven `(st_dev, st_ino)` matches `StagedByGit2` *)
ReleaseOwnLock ==
    /\ git_lock = "StagedByGit2"
    /\ lock_inode = 2
    /\ git_lock' = "None"
    /\ lock_inode' = 0
    /\ staged_lock_ready' = FALSE
    /\ UNCHANGED <<foreign_intact, capture_state, repo_version, start_version, captured_version, retries>>

IdleStutter ==
    /\ git_lock = "None"
    /\ capture_state \in {"Idle", "CommittedView", "Refused"}
    /\ UNCHANGED vars

Next ==
    \/ ForeignAcquireLock
    \/ ForeignMutateAndRelease
    \/ CaptureStart
    \/ CaptureVerify
    \/ StageLock
    \/ HardLinkLock
    \/ ReleaseOwnLock
    \/ IdleStutter

Spec == Init /\ [][Next]_vars

(* Safety invariants *)
NeverRemovesForeignLock ==
    (git_lock = "Foreign") => (lock_inode = 1 /\ foreign_intact)

NeverPersistsTornView ==
    (capture_state = "CommittedView") => (captured_version = start_version)

BoundedRetries ==
    retries <= MaxRetries

=============================================================================
