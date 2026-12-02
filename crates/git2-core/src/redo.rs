//! Explicit `git2 redo` for re-applying the most recently undone view.
//!
//! Redo uses the same eligibility cursor as [`crate::undo`]: semantically empty
//! `external-git` imports are skipped, and the first remaining operation must
//! be a `git2:undo`. Its `before` view is re-applied as a new append-only
//! `git2:redo` operation through the same verified restore planner and journal.

use bstr::BString;

use crate::recovery::{ContentId, MAX_CAS_BYTES, OperationKind, RecoveryStore, View};
use crate::repository::LocalRepository;
use crate::restore;
use crate::transaction::{Failpoint, MutationPlan};
use crate::undo;
use crate::{Error, PendingDetails, Result};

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
    let store = RecoveryStore::open(repo.git_dir())?.with_format(repo.object_format());
    if store.has_pending()? {
        return Err(Error::PendingTransaction(Box::new(PendingDetails {
            message: "a pending transaction exists; reconcile or inspect it with `recover` first"
                .to_owned(),
            tx_id: None,
            phase: None,
            before_view: None,
            conflict_state: false,
        })));
    }
    let policy = store.policy()?;
    let (live_view_id, live_view) = repo.capture_live_view_readonly(policy)?;
    let live_index_bytes = repo
        .meta_root()?
        .read_file_raw(b"index", MAX_CAS_BYTES as u64)?;
    let (cursor, target_view) = resolve_redo_target(
        &store,
        live_view_id,
        &live_view,
        live_index_bytes.as_deref(),
    )?;
    let message = format!(
        "git2: redo {}",
        &cursor.to_hex()[..crate::reflog::REFLOG_ID_HEX_LEN]
    );
    restore::plan_with_command_and_reflog(
        repo,
        target_view,
        BString::from("redo"),
        Some(message.as_bytes()),
    )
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
    let store = RecoveryStore::open(repo.git_dir())?.with_format(repo.object_format());
    if store.has_pending()? {
        return Err(Error::PendingTransaction(Box::new(PendingDetails {
            message: "a pending transaction exists; reconcile or inspect it with `recover` first"
                .to_owned(),
            tx_id: None,
            phase: None,
            before_view: None,
            conflict_state: false,
        })));
    }
    repo.import_external_changes()?;
    let policy = store.policy()?;
    let (live_view_id, live_view) = repo.capture_live_view_readonly(policy)?;
    let live_index_bytes = repo
        .meta_root()?
        .read_file_raw(b"index", MAX_CAS_BYTES as u64)?;
    let (cursor, restored_view) = resolve_redo_target(
        &store,
        live_view_id,
        &live_view,
        live_index_bytes.as_deref(),
    )?;
    let message = format!(
        "git2: redo {}",
        &cursor.to_hex()[..crate::reflog::REFLOG_ID_HEX_LEN]
    );
    let operation_id = restore::apply_with_command_and_reflog(
        repo,
        restored_view,
        BString::from("redo"),
        Some(message.as_bytes()),
        hook,
    )?;
    Ok(RedoOutcome {
        operation_id,
        restored_view,
    })
}

fn resolve_redo_target(
    store: &RecoveryStore,
    live_view_id: ContentId,
    live_view: &View,
    live_index_bytes: Option<&[u8]>,
) -> Result<(ContentId, ContentId)> {
    let (cursor, operation) =
        undo::select_eligible_operation(store, live_view_id, live_view, live_index_bytes).map_err(
            |error| match error {
                Error::PendingTransaction(mut details) => {
                    details.message = format!("nothing to redo: {}", details.message);
                    Error::PendingTransaction(details)
                }
                Error::Diverged(mut details) => {
                    details.message = format!("nothing to redo: {}", details.message);
                    Error::Diverged(details)
                }
                Error::HorizonReached(mut details) => {
                    details.message = format!("nothing to redo: {}", details.message);
                    Error::HorizonReached(details)
                }
                other => Error::UnsupportedRepository(format!("nothing to redo: {other}")),
            },
        )?;
    if matches!(&operation.kind, OperationKind::Git2(command) if command.as_slice() == b"undo") {
        return Ok((cursor, operation.before));
    }
    Err(Error::UnsupportedRepository(format!(
        "nothing to redo: latest eligible operation {} is {}; redo requires a `git2:undo` at recovery HEAD",
        cursor,
        crate::oplog::kind_label(&operation.kind)
    )))
}
