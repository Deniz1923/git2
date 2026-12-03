//! Explicit `git2 redo` for re-applying the most recently undone view.
//!
//! Redo uses the same eligibility cursor as [`crate::undo`]: semantically empty
//! `external-git` imports are skipped, and the first remaining operation must
//! be a `git2:undo`. Its `before` view is re-applied as a new append-only
//! `git2:redo` operation through the same verified restore planner and journal.

use crate::Result;
use crate::recovery::ContentId;
use crate::repository::LocalRepository;
use crate::transaction::{Failpoint, MutationPlan};
use crate::undo;

/// Summary returned after a durable `git2 redo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedoOutcome {
    /// Identifier of the newly appended `git2:redo` operation.
    pub operation_id: ContentId,
    /// The re-applied view.
    pub restored_view: ContentId,
}

/// Plan a read-only preview for `git2 redo` without modifying Git or sidecar state.
///
/// # Errors
///
/// Returns an error if a pending transaction exists, the latest eligible operation
/// is not a `git2:undo`, or the live state diverged from that undo's recorded
/// `after` view.
pub fn plan(repo: &LocalRepository) -> Result<MutationPlan> {
    undo::plan_for(repo, true)
}

/// Redo the latest eligible `git2:undo` cleanly without failure injection.
///
/// # Errors
///
/// Returns an error if planning fails, there is no eligible undo, the live state
/// diverged, a foreign Git lock exists, or durable execution fails.
pub fn apply(repo: &LocalRepository) -> Result<RedoOutcome> {
    apply_with_hook(repo, |_| Ok(()))
}

#[doc(hidden)]
pub fn apply_with_hook(
    repo: &LocalRepository,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<RedoOutcome> {
    let (operation_id, restored_view, _) = undo::apply_for(repo, true, hook)?;
    Ok(RedoOutcome {
        operation_id,
        restored_view,
    })
}
