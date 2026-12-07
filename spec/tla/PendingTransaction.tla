------------------------ MODULE PendingTransaction ------------------------
(* Formal safety specification of git2's 4-phase pending transaction journal
   implemented in crates/git2-core/src/transaction.rs (action tags 1..15,
   including tag 14 WriteShallow and tag 15 WritePseudoFile).

   Phases on disk:
     Prepared -> Applying -> Finalizing -> Committed

   Crash/recovery semantics:
     - Prepared: recover aborts cleanly back to Before (no operation appended).
     - Applying (0 applied actions & repo == Before): recover may abort cleanly.
     - Applying (partial or complete) / Finalizing: recover finishes actions,
       writes deterministic Operation, publishes HEAD, sets Committed, cleans pending.
     - Committed (or HEAD already == expected_op): recover cleans pending without
       duplicating the operation.
     - Rollback: allowed whenever ~head_updated; reverses applied actions back
       to Before and cleans pending.
*)

EXTENDS Integers

CONSTANT MaxActions

ASSUME MaxActions \in Nat /\ MaxActions >= 1

Phases == {"None", "Prepared", "Applying", "Finalizing", "Committed"}

VARIABLES
    phase,
    next_action,
    total_actions,
    applied_count,
    head_updated,
    op_written,
    pending_present,
    before_durable,
    tx_round

vars == <<
    phase,
    next_action,
    total_actions,
    applied_count,
    head_updated,
    op_written,
    pending_present,
    before_durable,
    tx_round
>>

StateMode ==
    IF applied_count = 0 THEN "Before"
    ELSE IF applied_count = total_actions THEN "Target"
    ELSE "Partial"

TypeOK ==
    /\ phase \in Phases
    /\ next_action \in 0..MaxActions
    /\ total_actions \in 1..MaxActions
    /\ applied_count \in 0..MaxActions
    /\ applied_count <= total_actions
    /\ next_action <= total_actions
    /\ head_updated \in BOOLEAN
    /\ op_written \in BOOLEAN
    /\ pending_present \in BOOLEAN
    /\ before_durable \in BOOLEAN
    /\ tx_round \in 0..2

Init ==
    /\ phase = "None"
    /\ next_action = 0
    /\ total_actions = MaxActions
    /\ applied_count = 0
    /\ head_updated = FALSE
    /\ op_written = FALSE
    /\ pending_present = FALSE
    /\ before_durable = TRUE
    /\ tx_round = 0

(* Normal forward execution *)
Prepare(n) ==
    /\ n \in 1..MaxActions
    /\ ~pending_present
    /\ phase = "None"
    /\ before_durable
    /\ tx_round < 2
    /\ phase' = "Prepared"
    /\ total_actions' = n
    /\ next_action' = 0
    /\ applied_count' = 0
    /\ head_updated' = FALSE
    /\ op_written' = FALSE
    /\ pending_present' = TRUE
    /\ before_durable' = TRUE
    /\ tx_round' = tx_round + 1

EnterApplying ==
    /\ pending_present
    /\ phase = "Prepared"
    /\ phase' = "Applying"
    /\ UNCHANGED <<next_action, total_actions, applied_count, head_updated, op_written, pending_present, before_durable, tx_round>>

ApplyStep ==
    /\ pending_present
    /\ phase = "Applying"
    /\ next_action < total_actions
    /\ applied_count' = IF applied_count = next_action THEN applied_count + 1 ELSE applied_count
    /\ next_action' = next_action + 1
    /\ UNCHANGED <<phase, total_actions, head_updated, op_written, pending_present, before_durable, tx_round>>

EnterFinalizing ==
    /\ pending_present
    /\ phase = "Applying"
    /\ next_action = total_actions
    /\ applied_count = total_actions
    /\ phase' = "Finalizing"
    /\ UNCHANGED <<next_action, total_actions, applied_count, head_updated, op_written, pending_present, before_durable, tx_round>>

WriteOperation ==
    /\ pending_present
    /\ phase = "Finalizing"
    /\ applied_count = total_actions
    /\ ~op_written
    /\ op_written' = TRUE
    /\ UNCHANGED <<phase, next_action, total_actions, applied_count, head_updated, pending_present, before_durable, tx_round>>

PublishHead ==
    /\ pending_present
    /\ phase = "Finalizing"
    /\ applied_count = total_actions
    /\ op_written
    /\ ~head_updated
    /\ head_updated' = TRUE
    /\ UNCHANGED <<phase, next_action, total_actions, applied_count, op_written, pending_present, before_durable, tx_round>>

MarkCommitted ==
    /\ pending_present
    /\ phase = "Finalizing"
    /\ head_updated
    /\ phase' = "Committed"
    /\ UNCHANGED <<next_action, total_actions, applied_count, head_updated, op_written, pending_present, before_durable, tx_round>>

CleanupPending ==
    /\ pending_present
    /\ phase = "Committed"
    /\ head_updated
    /\ phase' = "None"
    /\ next_action' = 0
    /\ pending_present' = FALSE
    /\ UNCHANGED <<total_actions, applied_count, head_updated, op_written, before_durable, tx_round>>

(* Crash-recovery transitions triggered by `git2 recover` / `git2 recover --rollback` *)
RecoverAbortPrepared ==
    /\ pending_present
    /\ phase = "Prepared"
    /\ applied_count = 0
    /\ ~head_updated
    /\ phase' = "None"
    /\ next_action' = 0
    /\ pending_present' = FALSE
    /\ UNCHANGED <<total_actions, applied_count, head_updated, op_written, before_durable, tx_round>>

RecoverAbortUnappliedApplying ==
    /\ pending_present
    /\ phase = "Applying"
    /\ next_action = 0
    /\ applied_count = 0
    /\ ~head_updated
    /\ phase' = "None"
    /\ pending_present' = FALSE
    /\ UNCHANGED <<next_action, total_actions, applied_count, head_updated, op_written, before_durable, tx_round>>

RecoverResumeStep ==
    /\ pending_present
    /\ phase \in {"Applying", "Finalizing"}
    /\ ~head_updated
    /\ applied_count < total_actions
    /\ applied_count' = applied_count + 1
    /\ UNCHANGED <<phase, next_action, total_actions, head_updated, op_written, pending_present, before_durable, tx_round>>

RecoverCleanupAlreadySelectedHead ==
    /\ pending_present
    /\ head_updated
    /\ op_written
    /\ applied_count = total_actions
    /\ phase' = "None"
    /\ next_action' = 0
    /\ pending_present' = FALSE
    /\ UNCHANGED <<total_actions, applied_count, head_updated, op_written, before_durable, tx_round>>

RollbackReverseStep ==
    /\ pending_present
    /\ phase \in {"Applying", "Finalizing"}
    /\ ~head_updated
    /\ applied_count > 0
    /\ applied_count' = applied_count - 1
    /\ op_written' = FALSE
    /\ UNCHANGED <<phase, next_action, total_actions, head_updated, pending_present, before_durable, tx_round>>

RollbackFinish ==
    /\ pending_present
    /\ phase \in {"Prepared", "Applying", "Finalizing"}
    /\ ~head_updated
    /\ applied_count = 0
    /\ phase' = "None"
    /\ next_action' = 0
    /\ pending_present' = FALSE
    /\ op_written' = FALSE
    /\ UNCHANGED <<total_actions, applied_count, head_updated, before_durable, tx_round>>

(* Crash interruption or terminal quiescent state *)
CrashNoOp ==
    /\ pending_present
    /\ UNCHANGED vars

DoneStutter ==
    /\ ~pending_present
    /\ phase = "None"
    /\ tx_round = 2
    /\ UNCHANGED vars

Next ==
    \/ (\E n \in 1..MaxActions : Prepare(n))
    \/ EnterApplying
    \/ ApplyStep
    \/ EnterFinalizing
    \/ WriteOperation
    \/ PublishHead
    \/ MarkCommitted
    \/ CleanupPending
    \/ RecoverAbortPrepared
    \/ RecoverAbortUnappliedApplying
    \/ RecoverResumeStep
    \/ RecoverCleanupAlreadySelectedHead
    \/ RollbackReverseStep
    \/ RollbackFinish
    \/ CrashNoOp
    \/ DoneStutter

Spec == Init /\ [][Next]_vars

(* Safety invariants *)
BeforeViewAlwaysDurable ==
    pending_present => before_durable

HeadNeverPointsToUncommitted ==
    head_updated => (op_written /\ applied_count = total_actions)

PendingCleanImpliesConsistentRepo ==
    (~pending_present /\ ~head_updated) => (StateMode = "Before")

HeadUpdatedImpliesTargetRepo ==
    head_updated => (StateMode = "Target")

=============================================================================
