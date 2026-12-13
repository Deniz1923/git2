//! Verified 4-phase pending-transaction state machine and native sequencer FSM.
//!
//! This module is the single source of truth for [`PendingPhase`], recovery/rollback
//! reconciliation decisions (`decide_recovery`, `decide_rollback`, `transition_phase`),
//! and native merge/rebase sequencer state-machine invariants.

#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

use crate::error::{k_corrupt, k_unsupported, KernelError, KernelResult};

/// The persisted phases of a pending transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PendingPhase {
    Prepared = 1,
    Applying = 2,
    Finalizing = 3,
    Committed = 4,
    Delegated = 5,
}

/// Relationship between current recovery `HEAD` and a pending transaction record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadRelation {
    /// Recovery `HEAD` already points to the pending transaction's expected operation ID.
    MatchesExpectedOp,
    /// Recovery `HEAD` still points to the pending transaction's parent operation ID.
    MatchesParent,
    /// Recovery `HEAD` matches neither the parent nor the expected operation ID.
    Diverged,
}

/// Deterministic reconciliation plan chosen by `git2 recover`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryDecision {
    /// `HEAD` already moved to the transaction's operation; release locks and clean pending files.
    FinalizeCleanupOnly,
    /// Transaction crashed before modifying Git/worktree state; verify `before_view` and abort.
    AbortPrepared,
    /// Resume remaining actions from `next_action`, verify `target_view`, write op, publish `HEAD`.
    ResumeAndFinalize,
}

/// Deterministic rollback plan chosen by `git2 recover --rollback` / `--abort`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RollbackDecision {
    /// Transaction never mutated Git/worktree state; verify `before_view` and remove pending state.
    AbortPrepared,
    /// Reverse completed actions in descending order back to durable `before_view`.
    ReverseActions,
}

/// Abstract state of a pending transaction journal for idempotence verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct JournalSnapshot {
    pub phase: PendingPhase,
    pub pending_present: bool,
    pub head_updated: bool,
    pub op_written: bool,
    pub before_durable: bool,
}

/// States of the native ORT merge / cherry-pick / revert / rebase sequencer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SequencerState {
    Idle,
    Running,
    PausedConflict,
    PausedEditOrBreak,
    PausedExecFailed,
    Aborted,
    Committed,
}

/// Abstract repository view status during a sequencer run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SequencerRepoView {
    Before,
    Partial,
    After,
}

/// Abstract sequencer protocol snapshot mirroring `spec/tla/NativeMergeSequencer.tla`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct SequencerSnapshot {
    pub state: SequencerState,
    pub pending_present: bool,
    pub before_durable: bool,
    pub conflict_present: bool,
    pub repo_view: SequencerRepoView,
    pub refs_published: bool,
    pub rr_cache_intact: bool,
    pub ops_appended: u8,
    pub steps_remaining: u8,
}

/// Protocol transitions for the native merge/rebase sequencer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SequencerEvent {
    Start,
    StepClean,
    PauseConflict,
    PauseEditOrBreak,
    PauseExecFailed,
    ResolveConflict,
    ContinueFromPause,
    SkipCurrentStep,
    CompleteAndPublishRefs,
    AbortOrRollback,
    CrashDuringRun,
}

#[cfg(verus_keep_ghost)]
verus! {

#[verifier::external_type_specification]
pub struct ExPendingPhase(crate::journal_fsm::PendingPhase);

#[verifier::external_type_specification]
pub struct ExHeadRelation(crate::journal_fsm::HeadRelation);

#[verifier::external_type_specification]
pub struct ExRecoveryDecision(crate::journal_fsm::RecoveryDecision);

#[verifier::external_type_specification]
pub struct ExRollbackDecision(crate::journal_fsm::RollbackDecision);

#[verifier::external_type_specification]
pub struct ExJournalSnapshot(crate::journal_fsm::JournalSnapshot);

#[verifier::external_type_specification]
pub struct ExSequencerState(crate::journal_fsm::SequencerState);

#[verifier::external_type_specification]
pub struct ExSequencerRepoView(crate::journal_fsm::SequencerRepoView);

#[verifier::external_type_specification]
pub struct ExSequencerSnapshot(crate::journal_fsm::SequencerSnapshot);

#[verifier::external_type_specification]
pub struct ExSequencerEvent(crate::journal_fsm::SequencerEvent);

pub open spec fn spec_phase_rank(phase: PendingPhase) -> nat {
    match phase {
        PendingPhase::Prepared => 1,
        PendingPhase::Applying => 2,
        PendingPhase::Finalizing => 3,
        PendingPhase::Committed => 4,
        PendingPhase::Delegated => 5,
    }
}

pub open spec fn spec_valid_phase_step(from: PendingPhase, to: PendingPhase) -> bool {
    match (from, to) {
        (PendingPhase::Prepared, PendingPhase::Applying)
        | (PendingPhase::Prepared, PendingPhase::Finalizing)
        | (PendingPhase::Applying, PendingPhase::Applying)
        | (PendingPhase::Applying, PendingPhase::Finalizing)
        | (PendingPhase::Finalizing, PendingPhase::Finalizing)
        | (PendingPhase::Finalizing, PendingPhase::Committed) => true,
        _ => false,
    }
}

pub open spec fn spec_journal_wf(s: JournalSnapshot) -> bool {
    s.before_durable
        && (s.head_updated ==> s.op_written)
        && (!s.pending_present ==> (s.phase == PendingPhase::Committed || !s.head_updated))
        && (s.phase == PendingPhase::Committed ==> (s.head_updated && s.op_written))
}

pub open spec fn spec_sequencer_invariant(s: SequencerSnapshot) -> bool {
    (s.pending_present ==> s.before_durable)
        && (s.refs_published <==> (s.state == SequencerState::Committed))
        && (s.ops_appended <= 1)
        && ((s.ops_appended == 1) ==> (
            s.state == SequencerState::Committed
            && s.repo_view == SequencerRepoView::After
            && !s.pending_present
            && s.refs_published
        ))
        && ((s.state == SequencerState::Aborted) ==> (
            s.repo_view == SequencerRepoView::Before
            && !s.pending_present
            && !s.conflict_present
            && !s.refs_published
            && s.ops_appended == 0
        ))
        && s.rr_cache_intact
        && ((s.state == SequencerState::Idle) ==> (!s.pending_present && !s.refs_published && s.ops_appended == 0))
        && ((s.state == SequencerState::Committed) ==> (!s.pending_present && s.refs_published && s.ops_appended == 1))
}

pub proof fn lemma_committed_never_transitions_backward(to: PendingPhase)
    ensures
        !spec_valid_phase_step(PendingPhase::Committed, to),
{
}

pub proof fn lemma_phase_step_monotonic(from: PendingPhase, to: PendingPhase)
    requires
        spec_valid_phase_step(from, to),
    ensures
        spec_phase_rank(from) <= spec_phase_rank(to),
        to != PendingPhase::Prepared,
{
}

pub proof fn lemma_journal_recovery_idempotent(s: JournalSnapshot)
    requires
        spec_journal_wf(s),
    ensures
        spec_journal_wf(spec_reconcile_journal(s)),
        spec_reconcile_journal(spec_reconcile_journal(s)) == spec_reconcile_journal(s),
        spec_reconcile_journal(s).before_durable,
        !spec_reconcile_journal(s).pending_present,
        s.head_updated ==> spec_reconcile_journal(s).head_updated,
        s.phase == PendingPhase::Committed ==> spec_reconcile_journal(s).phase == PendingPhase::Committed,
{
}

pub open spec fn spec_reconcile_journal(s: JournalSnapshot) -> JournalSnapshot {
    if !s.pending_present {
        s
    } else if s.head_updated || s.phase == PendingPhase::Committed {
        JournalSnapshot {
            phase: PendingPhase::Committed,
            pending_present: false,
            head_updated: true,
            op_written: true,
            before_durable: s.before_durable,
        }
    } else if s.phase == PendingPhase::Prepared {
        JournalSnapshot {
            phase: PendingPhase::Prepared,
            pending_present: false,
            head_updated: false,
            op_written: false,
            before_durable: s.before_durable,
        }
    } else {
        JournalSnapshot {
            phase: PendingPhase::Committed,
            pending_present: false,
            head_updated: true,
            op_written: true,
            before_durable: s.before_durable,
        }
    }
}

} // verus!

impl PendingPhase {
    /// Return the stable on-disk phase byte.
    #[must_use]
    pub const fn code(self) -> u8 {
        self as u8
    }

    /// Decode a persisted phase byte.
    ///
    /// # Errors
    ///
    /// Returns [`KernelError::Corrupt`] if `code` is outside `1..=5`.
    pub fn from_code(code: u8) -> KernelResult<Self> {
        phase_from_code(code)
    }

    /// Return the canonical TLA+ / trace label for this phase.
    #[must_use]
    pub const fn trace_name(self) -> &'static str {
        match self {
            Self::Prepared => "Prepared",
            Self::Applying => "Applying",
            Self::Finalizing => "Finalizing",
            Self::Committed | Self::Delegated => "Committed",
        }
    }
}

/// Decode a persisted pending phase byte (verified directly by Verus).
///
/// # Errors
///
/// Returns [`KernelError::Corrupt`] if `code` is outside `1..=5`.
#[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
        ensures
            match ret {
                Ok(p) => spec_phase_rank(p) == code as nat && 1 <= code <= 5,
                Err(_) => code < 1 || code > 5,
            }
    )
)]
pub fn phase_from_code(code: u8) -> KernelResult<PendingPhase> {
    match code {
        1 => Ok(PendingPhase::Prepared),
        2 => Ok(PendingPhase::Applying),
        3 => Ok(PendingPhase::Finalizing),
        4 => Ok(PendingPhase::Committed),
        5 => Ok(PendingPhase::Delegated),
        _ => Err(unknown_phase_error(code)),
    }
}

#[cfg_attr(verus_keep_ghost, verifier::external_body)]
fn unknown_phase_error(code: u8) -> KernelError {
    k_corrupt!("unknown pending transaction phase {code}")
}

/// Validate a forward phase transition in the 4-phase pending journal.
///
/// # Errors
///
/// Returns [`KernelError::Unsupported`] if the transition would move backwards or leave
/// `Committed` / `Delegated`.
#[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
        ensures
            match ret {
                Ok(next) =>
                    next == to
                    && spec_valid_phase_step(from, to)
                    && spec_phase_rank(from) <= spec_phase_rank(to),
                Err(_) => !spec_valid_phase_step(from, to),
            }
    )
)]
pub fn transition_phase(from: PendingPhase, to: PendingPhase) -> KernelResult<PendingPhase> {
    match (from, to) {
        (
            PendingPhase::Prepared | PendingPhase::Applying,
            PendingPhase::Applying | PendingPhase::Finalizing,
        )
        | (PendingPhase::Finalizing, PendingPhase::Finalizing | PendingPhase::Committed) => Ok(to),
        _ => Err(invalid_transition_error(from, to)),
    }
}

#[cfg_attr(verus_keep_ghost, verifier::external_body)]
fn invalid_transition_error(from: PendingPhase, to: PendingPhase) -> KernelError {
    k_unsupported!("invalid pending transaction phase transition {from:?} -> {to:?}")
}

/// Pure reconciliation decision for `git2 recover`.
///
/// # Errors
///
/// Returns [`KernelError::Corrupt`] when `before_durable` is false or `HEAD` diverged from both
/// the pending parent and expected operation ID.
#[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
        ensures
            match ret {
                Ok(RecoveryDecision::FinalizeCleanupOnly) =>
                    before_durable && head == HeadRelation::MatchesExpectedOp,
                Ok(RecoveryDecision::AbortPrepared) =>
                    before_durable
                    && head == HeadRelation::MatchesParent
                    && phase == PendingPhase::Prepared,
                Ok(RecoveryDecision::ResumeAndFinalize) =>
                    before_durable
                    && head == HeadRelation::MatchesParent
                    && phase != PendingPhase::Prepared,
                Err(_) => !before_durable || head == HeadRelation::Diverged,
            }
    )
)]
pub fn decide_recovery(
    phase: PendingPhase,
    head: HeadRelation,
    before_durable: bool,
) -> KernelResult<RecoveryDecision> {
    if !before_durable {
        return Err(missing_before_view_error());
    }
    match head {
        HeadRelation::MatchesExpectedOp => Ok(RecoveryDecision::FinalizeCleanupOnly),
        HeadRelation::Diverged => Err(diverged_head_error()),
        HeadRelation::MatchesParent => {
            if matches!(phase, PendingPhase::Prepared) {
                Ok(RecoveryDecision::AbortPrepared)
            } else {
                Ok(RecoveryDecision::ResumeAndFinalize)
            }
        }
    }
}

/// Pure rollback decision for `git2 recover --rollback` / `--abort`.
///
/// # Errors
///
/// Returns [`KernelError::Unsupported`] if `HEAD` already selected the transaction (or the phase
/// is already `Committed`), and [`KernelError::Corrupt`] if `before_durable` is false or `HEAD`
/// diverged from the pending parent.
#[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
        ensures
            match ret {
                Ok(RollbackDecision::AbortPrepared) =>
                    before_durable
                    && head == HeadRelation::MatchesParent
                    && phase == PendingPhase::Prepared,
                Ok(RollbackDecision::ReverseActions) =>
                    before_durable
                    && head == HeadRelation::MatchesParent
                    && phase != PendingPhase::Prepared
                    && phase != PendingPhase::Committed,
                Err(_) =>
                    !before_durable
                    || head != HeadRelation::MatchesParent
                    || phase == PendingPhase::Committed,
            }
    )
)]
pub fn decide_rollback(
    phase: PendingPhase,
    head: HeadRelation,
    before_durable: bool,
) -> KernelResult<RollbackDecision> {
    if !before_durable {
        return Err(missing_before_view_error());
    }
    match head {
        HeadRelation::MatchesExpectedOp => Err(already_selected_head_error()),
        HeadRelation::Diverged => Err(diverged_head_error()),
        HeadRelation::MatchesParent => match phase {
            PendingPhase::Committed => Err(already_selected_head_error()),
            PendingPhase::Prepared => Ok(RollbackDecision::AbortPrepared),
            PendingPhase::Applying | PendingPhase::Finalizing | PendingPhase::Delegated => {
                Ok(RollbackDecision::ReverseActions)
            }
        },
    }
}

/// Apply one idempotent recovery reconciliation step to an abstract [`JournalSnapshot`].
#[must_use]
#[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
        requires spec_journal_wf(s),
        ensures
            ret == spec_reconcile_journal(s),
            spec_journal_wf(ret),
            !ret.pending_present,
            ret.before_durable,
            s.head_updated ==> ret.head_updated,
            s.phase == PendingPhase::Committed ==> ret.phase == PendingPhase::Committed,
    )
)]
pub fn reconcile_journal_snapshot(s: JournalSnapshot) -> JournalSnapshot {
    if !s.pending_present {
        return s;
    }
    if s.head_updated || matches!(s.phase, PendingPhase::Committed) {
        JournalSnapshot {
            phase: PendingPhase::Committed,
            pending_present: false,
            head_updated: true,
            op_written: true,
            before_durable: s.before_durable,
        }
    } else if matches!(s.phase, PendingPhase::Prepared) {
        JournalSnapshot {
            phase: PendingPhase::Prepared,
            pending_present: false,
            head_updated: false,
            op_written: false,
            before_durable: s.before_durable,
        }
    } else {
        JournalSnapshot {
            phase: PendingPhase::Committed,
            pending_present: false,
            head_updated: true,
            op_written: true,
            before_durable: s.before_durable,
        }
    }
}

/// Initial state for a native merge/cherry-pick/revert/rebase sequencer run.
#[must_use]
#[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
        ensures spec_sequencer_invariant(ret)
    )
)]
pub fn initial_sequencer_snapshot(steps_remaining: u8) -> SequencerSnapshot {
    SequencerSnapshot {
        state: SequencerState::Idle,
        pending_present: false,
        before_durable: true,
        conflict_present: false,
        repo_view: SequencerRepoView::Before,
        refs_published: false,
        rr_cache_intact: true,
        ops_appended: 0,
        steps_remaining,
    }
}

/// Execute one guarded transition of the native merge/rebase sequencer FSM.
///
/// Every accepted transition preserves all five `NativeMergeSequencer.tla` safety invariants:
/// `BeforeViewProtected`, `UpdateRefsOnlyOnCommit`, `SingleOpOnCompletion`,
/// `AbortRestoresAllState`, and `RrCacheNeverDestroyed`.
///
/// # Errors
///
/// Returns [`KernelError::Unsupported`] if the event is disallowed in the current state.
#[allow(clippy::too_many_lines)]
#[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
        requires spec_sequencer_invariant(s),
        ensures
            match ret {
                Ok(next) =>
                    spec_sequencer_invariant(next)
                    && next.rr_cache_intact == s.rr_cache_intact,
                Err(_) => true,
            }
    )
)]
pub fn sequencer_step(
    s: SequencerSnapshot,
    event: SequencerEvent,
) -> KernelResult<SequencerSnapshot> {
    match event {
        SequencerEvent::Start => {
            if matches!(s.state, SequencerState::Idle)
                && !s.pending_present
                && s.before_durable
                && s.ops_appended == 0
            {
                Ok(SequencerSnapshot {
                    state: SequencerState::Running,
                    pending_present: true,
                    ..s
                })
            } else {
                Err(invalid_sequencer_error(s.state, event))
            }
        }
        SequencerEvent::StepClean => {
            if matches!(s.state, SequencerState::Running)
                && s.pending_present
                && s.steps_remaining > 1
            {
                Ok(SequencerSnapshot {
                    repo_view: SequencerRepoView::Partial,
                    steps_remaining: s.steps_remaining - 1,
                    ..s
                })
            } else {
                Err(invalid_sequencer_error(s.state, event))
            }
        }
        SequencerEvent::PauseConflict => {
            if matches!(s.state, SequencerState::Running)
                && s.pending_present
                && s.steps_remaining > 0
            {
                Ok(SequencerSnapshot {
                    state: SequencerState::PausedConflict,
                    repo_view: SequencerRepoView::Partial,
                    conflict_present: true,
                    ..s
                })
            } else {
                Err(invalid_sequencer_error(s.state, event))
            }
        }
        SequencerEvent::PauseEditOrBreak => {
            if matches!(s.state, SequencerState::Running)
                && s.pending_present
                && s.steps_remaining > 0
            {
                Ok(SequencerSnapshot {
                    state: SequencerState::PausedEditOrBreak,
                    repo_view: SequencerRepoView::Partial,
                    conflict_present: false,
                    ..s
                })
            } else {
                Err(invalid_sequencer_error(s.state, event))
            }
        }
        SequencerEvent::PauseExecFailed => {
            if matches!(s.state, SequencerState::Running)
                && s.pending_present
                && s.steps_remaining > 0
            {
                Ok(SequencerSnapshot {
                    state: SequencerState::PausedExecFailed,
                    repo_view: SequencerRepoView::Partial,
                    conflict_present: false,
                    ..s
                })
            } else {
                Err(invalid_sequencer_error(s.state, event))
            }
        }
        SequencerEvent::ResolveConflict => {
            if matches!(s.state, SequencerState::PausedConflict)
                && s.pending_present
                && s.conflict_present
            {
                Ok(SequencerSnapshot {
                    conflict_present: false,
                    ..s
                })
            } else {
                Err(invalid_sequencer_error(s.state, event))
            }
        }
        SequencerEvent::ContinueFromPause => {
            if matches!(
                s.state,
                SequencerState::PausedConflict
                    | SequencerState::PausedEditOrBreak
                    | SequencerState::PausedExecFailed
            ) && s.pending_present
                && !s.conflict_present
            {
                Ok(SequencerSnapshot {
                    state: SequencerState::Running,
                    ..s
                })
            } else {
                Err(invalid_sequencer_error(s.state, event))
            }
        }
        SequencerEvent::SkipCurrentStep => {
            if matches!(
                s.state,
                SequencerState::PausedConflict
                    | SequencerState::PausedEditOrBreak
                    | SequencerState::PausedExecFailed
            ) && s.pending_present
                && s.steps_remaining > 0
            {
                Ok(SequencerSnapshot {
                    state: SequencerState::Running,
                    conflict_present: false,
                    steps_remaining: s.steps_remaining - 1,
                    ..s
                })
            } else {
                Err(invalid_sequencer_error(s.state, event))
            }
        }
        SequencerEvent::CompleteAndPublishRefs => {
            if matches!(s.state, SequencerState::Running)
                && s.pending_present
                && !s.conflict_present
                && s.steps_remaining <= 1
                && s.ops_appended == 0
            {
                Ok(SequencerSnapshot {
                    state: SequencerState::Committed,
                    repo_view: SequencerRepoView::After,
                    refs_published: true,
                    pending_present: false,
                    steps_remaining: 0,
                    ops_appended: 1,
                    ..s
                })
            } else {
                Err(invalid_sequencer_error(s.state, event))
            }
        }
        SequencerEvent::AbortOrRollback => {
            if matches!(
                s.state,
                SequencerState::Running
                    | SequencerState::PausedConflict
                    | SequencerState::PausedEditOrBreak
                    | SequencerState::PausedExecFailed
            ) && s.pending_present
                && s.before_durable
            {
                Ok(SequencerSnapshot {
                    state: SequencerState::Aborted,
                    repo_view: SequencerRepoView::Before,
                    conflict_present: false,
                    refs_published: false,
                    pending_present: false,
                    ops_appended: 0,
                    ..s
                })
            } else {
                Err(invalid_sequencer_error(s.state, event))
            }
        }
        SequencerEvent::CrashDuringRun => {
            if matches!(s.state, SequencerState::Running) && s.pending_present {
                Ok(SequencerSnapshot {
                    state: SequencerState::PausedConflict,
                    repo_view: SequencerRepoView::Partial,
                    ..s
                })
            } else {
                Err(invalid_sequencer_error(s.state, event))
            }
        }
    }
}

#[cfg_attr(verus_keep_ghost, verifier::external_body)]
fn missing_before_view_error() -> KernelError {
    KernelError::Corrupt("pending transaction is missing durable before_view".into())
}

#[cfg_attr(verus_keep_ghost, verifier::external_body)]
fn diverged_head_error() -> KernelError {
    KernelError::Corrupt(
        "recovery HEAD matches neither pending parent nor expected operation".into(),
    )
}

#[cfg_attr(verus_keep_ghost, verifier::external_body)]
fn already_selected_head_error() -> KernelError {
    KernelError::Unsupported(
        "pending transaction already selected recovery HEAD; run `recover` instead".into(),
    )
}

#[cfg_attr(verus_keep_ghost, verifier::external_body)]
fn invalid_sequencer_error(state: SequencerState, event: SequencerEvent) -> KernelError {
    k_unsupported!("invalid sequencer transition {event:?} in state {state:?}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_phase_round_trip_and_monotonicity() {
        for code in 1..=5 {
            let phase = PendingPhase::from_code(code).unwrap();
            assert_eq!(phase.code(), code);
        }
        assert!(PendingPhase::from_code(0).is_err());
        assert!(PendingPhase::from_code(6).is_err());

        assert_eq!(
            transition_phase(PendingPhase::Prepared, PendingPhase::Applying).unwrap(),
            PendingPhase::Applying
        );
        assert_eq!(
            transition_phase(PendingPhase::Applying, PendingPhase::Finalizing).unwrap(),
            PendingPhase::Finalizing
        );
        assert_eq!(
            transition_phase(PendingPhase::Finalizing, PendingPhase::Committed).unwrap(),
            PendingPhase::Committed
        );
        assert!(transition_phase(PendingPhase::Committed, PendingPhase::Applying).is_err());
        assert!(transition_phase(PendingPhase::Finalizing, PendingPhase::Prepared).is_err());
    }

    #[test]
    fn recovery_and_rollback_decisions_cover_all_phases() {
        assert_eq!(
            decide_recovery(PendingPhase::Prepared, HeadRelation::MatchesParent, true).unwrap(),
            RecoveryDecision::AbortPrepared
        );
        assert_eq!(
            decide_recovery(PendingPhase::Applying, HeadRelation::MatchesParent, true).unwrap(),
            RecoveryDecision::ResumeAndFinalize
        );
        assert_eq!(
            decide_recovery(
                PendingPhase::Finalizing,
                HeadRelation::MatchesExpectedOp,
                true
            )
            .unwrap(),
            RecoveryDecision::FinalizeCleanupOnly
        );
        assert!(decide_recovery(PendingPhase::Applying, HeadRelation::Diverged, true).is_err());
        assert!(
            decide_rollback(PendingPhase::Committed, HeadRelation::MatchesParent, true).is_err()
        );
        assert!(decide_rollback(
            PendingPhase::Finalizing,
            HeadRelation::MatchesExpectedOp,
            true
        )
        .is_err());
        assert_eq!(
            decide_rollback(PendingPhase::Applying, HeadRelation::MatchesParent, true).unwrap(),
            RollbackDecision::ReverseActions
        );
    }

    #[test]
    fn sequencer_conflict_resolve_commit_and_abort_paths() {
        let s0 = initial_sequencer_snapshot(2);
        let s1 = sequencer_step(s0, SequencerEvent::Start).unwrap();
        let s2 = sequencer_step(s1, SequencerEvent::PauseConflict).unwrap();
        assert!(sequencer_step(s2, SequencerEvent::ContinueFromPause).is_err());
        let s3 = sequencer_step(s2, SequencerEvent::ResolveConflict).unwrap();
        let s4 = sequencer_step(s3, SequencerEvent::ContinueFromPause).unwrap();
        let s5 = sequencer_step(s4, SequencerEvent::StepClean).unwrap();
        let s6 = sequencer_step(s5, SequencerEvent::CompleteAndPublishRefs).unwrap();
        assert_eq!(s6.state, SequencerState::Committed);
        assert!(s6.refs_published);
        assert_eq!(s6.ops_appended, 1);
        assert!(s6.rr_cache_intact);

        let aborted = sequencer_step(s2, SequencerEvent::AbortOrRollback).unwrap();
        assert_eq!(aborted.state, SequencerState::Aborted);
        assert!(!aborted.refs_published);
        assert_eq!(aborted.ops_appended, 0);
        assert!(aborted.rr_cache_intact);
    }
}
