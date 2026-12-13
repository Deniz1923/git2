//! Delegated Git-subprocess transaction wrapper, conflict detection, and rollback.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use bstr::BString;
use sha1::{Digest, Sha1};
use sha2::Sha256;

use super::codec::{
    DelegatedRecord, Failpoint, PseudoFile, PseudoState, RecoveryOutcome, command_matches_kind,
};
use super::{
    ACTIVE_RECORD, Action, CreatedKind, CreatedPath, DELEGATED_RECORD, EntryState,
    RecoveryRepository, TxContext, apply_unlocked_action, cleanup_orphan_pending,
    cleanup_worktree_temps, foreign_lock_error, metadata_spec, rollback_locked_metadata,
    worktree_temp_name,
};
use crate::object::ObjectFormat;
use crate::paths::{CheckedRoot, PathEntryKind};
use crate::recovery::{
    ContentId, FileKind, FileRecord, MAX_CAS_BYTES, MAX_OPERATION_BYTES, Operation, OperationKind,
    RecoveryStore,
};
use crate::repository::{
    GitLayout, LocalRepository, current_timestamp_seconds, decode_index_in, known_cas_for_view,
    validate_index,
};
use crate::{Error, Result};

/// Outcome returned by a caller-supplied delegated Git subprocess inside [`run_delegated_with_hook`].
pub(crate) enum DelegatedExit {
    Success,
    Failed(String),
}

/// Summary returned after completing a delegated transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DelegatedOutcome {
    pub(crate) operation_id: Option<ContentId>,
    pub(crate) before_view: ContentId,
    pub(crate) after_view: ContentId,
    /// Git stopped successfully at an interactive `edit`/`break` with no conflicts.
    pub(crate) stopped_clean: bool,
}

/// Git-dir files whose exact pre-command bytes recovery views do not capture.
///
/// The list is bounded and fixed; a later delegation only restores what it captured here.
const PSEUDO_STATE_FILES: [&[u8]; 12] = [
    b"ORIG_HEAD",
    b"FETCH_HEAD",
    b"BISECT_START",
    b"BISECT_LOG",
    b"BISECT_NAMES",
    b"BISECT_TERMS",
    b"BISECT_EXPECTED_REV",
    b"BISECT_ANCESTORS_OK",
    b"BISECT_HEAD",
    b"BISECT_FIRST_PARENT",
    b"BISECT_RUN",
    b"BISECT_RESET_WHEN_FOUND",
];

/// Capture the exact bytes of Git pseudo-state files that are absent from recovery views.
///
/// Every file is optional; a present-but-unsafe entry is refused before the pending record
/// exists, so no Git state has been touched when this fails.
pub(crate) fn capture_pseudo_state(
    git_meta: &CheckedRoot,
    ref_storage: crate::recovery::RefStorage,
) -> Result<PseudoState> {
    let mut files = Vec::with_capacity(PSEUDO_STATE_FILES.len());
    for name in PSEUDO_STATE_FILES {
        // ORIG_HEAD and BISECT_HEAD are reftable records in a reftable repository; the captured
        // view restores them through the stack, so duplicate raw files must never be created.
        if ref_storage == crate::recovery::RefStorage::Reftable
            && (name == b"ORIG_HEAD" || name == b"BISECT_HEAD")
        {
            continue;
        }
        files.push(PseudoFile {
            name: BString::from(name),
            bytes: git_meta
                .read_file_raw(name, MAX_CAS_BYTES as u64)?
                .map(BString::from),
        });
    }
    Ok(PseudoState { files })
}

/// Run a delegated external Git mutation (such as `fetch`, `pull`, `push`, or `remote remove`)
/// inside a durable `pending/delegated` record so interruption or conflicts stay recoverable.
pub(crate) fn run_delegated_with_hook(
    repo: &LocalRepository,
    command: BString,
    allow_conflict_rollback: bool,
    created_paths: Vec<CreatedPath>,
    hook: impl FnMut(Failpoint) -> Result<()>,
    op: impl FnOnce() -> Result<DelegatedExit>,
) -> Result<DelegatedOutcome> {
    run_delegated_with_hook_and_admins(
        repo,
        command,
        allow_conflict_rollback,
        created_paths,
        Vec::new(),
        hook,
        op,
    )
}

/// Like [`run_delegated_with_hook`], also recording the admin ids that already exist.
///
/// `worktree add` uses this so crash rollback can prove a new admin directory was created by
/// this command rather than by the user after an interruption.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_delegated_with_hook_and_admins(
    repo: &LocalRepository,
    command: BString,
    allow_conflict_rollback: bool,
    created_paths: Vec<CreatedPath>,
    existing_worktree_admins: Vec<BString>,
    mut hook: impl FnMut(Failpoint) -> Result<()>,
    op: impl FnOnce() -> Result<DelegatedExit>,
) -> Result<DelegatedOutcome> {
    let store = RecoveryStore::open(repo.git_dir())?.with_format(repo.object_format());
    let lock = store.try_lock()?;
    if store.has_pending()? {
        return Err(Error::UnsupportedRepository(
            "a pending transaction exists; reconcile or inspect it with `recover` first".to_owned(),
        ));
    }

    repo.import_external_changes_locked(&store, &lock)?;
    let parent = store.head()?;
    let before_view = store.current_view()?;
    let before = store.read_view(before_view)?;
    let known_cas = known_cas_for_view(&before);
    let pseudo_state = capture_pseudo_state(&repo.meta_root()?, repo.ref_storage())?;
    let timestamp_seconds = current_timestamp_seconds();

    let mut tx_input = Vec::new();
    tx_input.extend_from_slice(parent.as_bytes());
    tx_input.extend_from_slice(before_view.as_bytes());
    tx_input.extend_from_slice(&timestamp_seconds.to_le_bytes());
    tx_input.extend_from_slice(command.as_ref());
    let tx_id = ContentId::for_bytes(&tx_input);

    let pending_dir = store.pending_dir()?;
    cleanup_orphan_pending(&store, &pending_dir)?;
    let record = DelegatedRecord {
        tx_id,
        parent,
        before_view,
        timestamp_seconds,
        command,
        allow_conflict_rollback,
        pseudo_state,
        created_paths,
        existing_worktree_admins,
        object_format: repo.object_format(),
    };
    hook(Failpoint::BeforePendingWrite)?;
    pending_dir.write_pointer(DELEGATED_RECORD, &record.encode()?)?;
    emit_delegated("prepare", "Running", true, false);
    hook(Failpoint::AfterPrepare)?;

    match op() {
        Ok(DelegatedExit::Success) => {
            finalize_delegated_success(repo, &store, &record, &known_cas, &mut hook)
        }
        Ok(DelegatedExit::Failed(reason)) => {
            handle_delegated_failure(repo, &store, &record, &Error::UnsupportedRepository(reason))
        }
        Err(error) => handle_delegated_failure(repo, &store, &record, &error),
    }
}

fn finalize_delegated_success(
    repo: &LocalRepository,
    store: &RecoveryStore,
    record: &DelegatedRecord,
    known_cas: &std::collections::BTreeSet<ContentId>,
    hook: &mut impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegatedOutcome> {
    hook(Failpoint::BeforeFinalize)?;
    // An interactive rebase exits 0 when it stops at `edit` or `break`, but it is not finished.
    // Keep the pending record and report a clean stop; only an exec failure reaches the error
    // path below.
    let git_meta = repo.meta_root()?;
    if has_git_operation_markers(&git_meta)? {
        let unmerged = index_has_unmerged(&git_meta, record.object_format)?;
        return Ok(DelegatedOutcome {
            operation_id: None,
            before_view: record.before_view,
            after_view: record.before_view,
            stopped_clean: !unmerged,
        });
    }
    let Ok(live_repo) = LocalRepository::discover(repo.workdir()) else {
        return Err(Error::UnsupportedRepository(format!(
            "`{}` left the repository in a state git2 cannot adopt automatically; run `git2 recover --rollback` to restore the pre-operation view {}",
            String::from_utf8_lossy(record.command.as_slice()),
            record.before_view
        )));
    };
    let after_view = live_repo.capture_and_persist_view_with_known(store, known_cas)?;
    if after_view == record.before_view {
        store.pending_dir()?.remove_if_exists(DELEGATED_RECORD)?;
        emit_delegated("noop_finish", "None", false, false);
        return Ok(DelegatedOutcome {
            operation_id: None,
            before_view: record.before_view,
            after_view,
            stopped_clean: false,
        });
    }
    let operation = Operation {
        parent: Some(record.parent),
        before: record.before_view,
        after: after_view,
        kind: OperationKind::Git2(record.command.clone()),
        timestamp_seconds: record.timestamp_seconds,
        message: None,
    };
    let operation_id = store.put_operation(&operation)?;
    // Always keep the pre-command pseudo-state snapshot: an empty snapshot is how undo knows to
    // remove files such as BISECT_* or ORIG_HEAD that this operation created.
    store.put_pseudo_snapshot(operation_id, &record.pseudo_state.encode()?)?;
    hook(Failpoint::AfterOperationWrite)?;
    store.set_head(operation_id)?;
    emit_delegated("commit", "Committed", true, false);
    hook(Failpoint::AfterHeadSelection)?;
    hook(Failpoint::BeforePendingCleanup)?;
    store.pending_dir()?.remove_if_exists(DELEGATED_RECORD)?;
    emit_delegated("cleanup", "None", false, false);
    Ok(DelegatedOutcome {
        operation_id: Some(operation_id),
        before_view: record.before_view,
        after_view,
        stopped_clean: false,
    })
}

fn handle_delegated_failure(
    repo: &LocalRepository,
    store: &RecoveryStore,
    record: &DelegatedRecord,
    error: &Error,
) -> Result<DelegatedOutcome> {
    let policy = store.policy()?;
    if !has_git_conflict_state(repo.git_dir(), record.object_format)?
        && let Ok(live) = LocalRepository::discover(repo.workdir())
    {
        if live
            .compute_live_view_readonly(policy)
            .is_ok_and(|live_id| live_id == record.before_view)
        {
            store.pending_dir()?.remove_if_exists(DELEGATED_RECORD)?;
            emit_delegated("abort_clean", "None", false, false);
            return Err(Error::UnsupportedRepository(error.to_string()));
        }
        if !record.allow_conflict_rollback && record.command.starts_with(b"pull --ff-only") {
            let before = store.read_view(record.before_view)?;
            let known = known_cas_for_view(&before);
            let after_view = live.capture_and_persist_view_with_known(store, &known)?;
            let ext = Operation {
                parent: Some(record.parent),
                before: record.before_view,
                after: after_view,
                kind: OperationKind::ExternalGit,
                timestamp_seconds: current_timestamp_seconds(),
                message: None,
            };
            let ext_id = store.put_operation(&ext)?;
            store.set_head(ext_id)?;
            store.pending_dir()?.remove_if_exists(DELEGATED_RECORD)?;
            emit_delegated("abort_clean", "None", false, false);
            return Err(Error::UnsupportedRepository(error.to_string()));
        }
    }
    let cmd = String::from_utf8_lossy(record.command.as_slice());
    if has_git_conflict_state(repo.git_dir(), record.object_format)? {
        emit_delegated("git_conflict", "Conflicted", true, true);
    }
    if record.allow_conflict_rollback
        || has_git_conflict_state(repo.git_dir(), record.object_format)?
    {
        Err(Error::UnsupportedRepository(format!(
            "{error}\n`{cmd}` modified or conflicted the working tree; stage resolutions with `git2 add <path>`, then run `git2 merge --continue` or `git2 rebase --continue` (`git2 recover` when neither is in progress), or run `git2 recover --rollback` to restore view {}",
            record.before_view
        )))
    } else {
        Err(Error::UnsupportedRepository(format!(
            "{error}\n`{cmd}` exited after partial local changes; run `git2 recover` to record them or `git2 recover --rollback` to restore view {}",
            record.before_view
        )))
    }
}

/// Outcome of resuming an existing delegated record with `git <cmd> --continue`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DelegatedContinueOutcome {
    pub(crate) command: BString,
    pub(crate) before_view: ContentId,
    pub(crate) operation_id: Option<ContentId>,
    pub(crate) after_view: ContentId,
    pub(crate) still_conflicted: bool,
    /// Git stopped successfully at an interactive `edit`/`break` with no conflicts.
    pub(crate) stopped_clean: bool,
}

/// Run a delegated Git `--continue` step inside the original `pending/delegated` record.
///
/// Unlike [`run_delegated_with_hook`], this reuses the durable record written by the original
/// command, so the eventual operation keeps the original `before_view` and command text. When Git
/// stops again (for example a second conflicting commit in a rebase) the pending record stays
/// active and `still_conflicted` is true.
pub(crate) fn run_delegated_continue_with_hook(
    repo: &RecoveryRepository,
    kind: &[u8],
    hook: impl FnMut(Failpoint) -> Result<()>,
    op: impl FnOnce() -> Result<()>,
) -> Result<DelegatedContinueOutcome> {
    resume_delegated(repo, kind, hook, op, true)
}

/// Run one resolution command (`git add`, `git rm`, or `git commit`) inside a stopped record.
///
/// Unlike a `--continue`, a non-zero child exit is always a real failure even when conflict
/// markers remain; callers must be able to report that `git commit` refused an unresolved index.
pub(crate) fn run_delegated_step_with_hook(
    repo: &RecoveryRepository,
    kind: &[u8],
    hook: impl FnMut(Failpoint) -> Result<()>,
    op: impl FnOnce() -> Result<()>,
) -> Result<DelegatedContinueOutcome> {
    resume_delegated(repo, kind, hook, op, false)
}

fn resume_delegated(
    repo: &RecoveryRepository,
    kind: &[u8],
    mut hook: impl FnMut(Failpoint) -> Result<()>,
    op: impl FnOnce() -> Result<()>,
    stop_is_success: bool,
) -> Result<DelegatedContinueOutcome> {
    let store = RecoveryStore::open(repo.git_dir())?.with_format(repo.object_format()?);
    let _lock = store.try_lock()?;
    let pending_dir = store.pending_dir()?;
    if pending_dir.exists(ACTIVE_RECORD)? {
        return Err(Error::UnsupportedRepository(
            "a native pending transaction exists; reconcile it with `git2 recover` first"
                .to_owned(),
        ));
    }
    let record =
        DelegatedRecord::decode(&pending_dir.read(DELEGATED_RECORD, MAX_OPERATION_BYTES)?)?;
    record.ensure_format(repo.object_format()?)?;
    if !command_matches_kind(&record.command, kind) {
        return Err(Error::UnsupportedRepository(format!(
            "pending delegated command `{}` does not match this continue command",
            String::from_utf8_lossy(record.command.as_slice())
        )));
    }
    let current_head = store.head()?;
    if current_head != record.parent {
        return Err(Error::CorruptRecovery(format!(
            "recovery HEAD {current_head} does not match delegated pending parent {}",
            record.parent
        )));
    }
    hook(Failpoint::AfterPrepare)?;
    // `git rebase --continue` and `git cherry-pick --continue` exit non-zero when a later commit
    // stops again. That is a normal partial result, not a failed continuation: keep the original
    // record active and report the new conflicts.
    let op_result = match op() {
        Ok(()) => Ok(()),
        Err(Error::UnsupportedRepository(msg))
            if msg.contains("git executable not found")
                || msg.contains("require installed Git") =>
        {
            return Err(Error::UnsupportedRepository(msg));
        }
        Err(err) => Err(err),
    };
    let git_meta = repo.meta_root()?;
    let unmerged = index_has_unmerged(&git_meta, record.object_format)?;
    // `apply --3way` leaves conflict stages without any marker file.
    if unmerged || has_git_operation_markers(&git_meta)? {
        if unmerged {
            if let Err(error) = op_result
                && !stop_is_success
            {
                return Err(step_failure(&record, &error));
            }
            emit_delegated("continue_conflict", "Conflicted", true, true);
            return Ok(DelegatedContinueOutcome {
                command: record.command,
                before_view: record.before_view,
                operation_id: None,
                after_view: record.before_view,
                still_conflicted: true,
                stopped_clean: false,
            });
        }
        if op_result.is_ok() {
            return Ok(DelegatedContinueOutcome {
                command: record.command,
                before_view: record.before_view,
                operation_id: None,
                after_view: record.before_view,
                still_conflicted: false,
                stopped_clean: true,
            });
        }
    }
    if let Err(error) = op_result {
        return Err(step_failure(&record, &error));
    }
    match finish_delegated(repo, &store, &pending_dir, &record, &mut hook)? {
        RecoveryOutcome::Finalized {
            operation_id,
            after_view,
        } => Ok(DelegatedContinueOutcome {
            command: record.command,
            before_view: record.before_view,
            operation_id: Some(operation_id),
            after_view,
            still_conflicted: false,
            stopped_clean: false,
        }),
        RecoveryOutcome::Aborted { before_view }
        | RecoveryOutcome::RolledBack { before_view, .. } => Ok(DelegatedContinueOutcome {
            command: record.command,
            before_view,
            operation_id: None,
            after_view: before_view,
            still_conflicted: false,
            stopped_clean: false,
        }),
        RecoveryOutcome::Clean => Err(Error::CorruptRecovery(
            "delegated continue completed without a pending record".to_owned(),
        )),
    }
}

fn step_failure(record: &DelegatedRecord, error: &Error) -> Error {
    Error::UnsupportedRepository(format!(
        "{error}\n`{}` did not finish; stage any remaining resolutions with `git2 add <path>` and run the matching `git2 ... --continue` or `--skip` again, or run `git2 ... --abort` to restore view {}",
        String::from_utf8_lossy(record.command.as_slice()),
        record.before_view
    ))
}

// Files removed by `git merge --abort` / `git rebase --abort` (verified against Git 2.56).
// Pseudo-state files (ORIG_HEAD, FETCH_HEAD, and the BISECT_* set) are restored from the
// delegated record instead. Nothing below `rr-cache/` is ever removed: rerere preimages are
// user data that ordinary Git keeps across an abort.
const TRANSIENT_GIT_FILES: [&[u8]; 10] = [
    b"MERGE_HEAD",
    b"MERGE_MSG",
    b"MERGE_MODE",
    b"AUTO_MERGE",
    b"CHERRY_PICK_HEAD",
    b"REVERT_HEAD",
    b"REBASE_HEAD",
    b"MERGE_AUTOSTASH",
    b"SQUASH_MSG",
    b"MERGE_RR",
];

const CONFLICT_GIT_FILES: [&[u8]; 3] = [b"MERGE_HEAD", b"CHERRY_PICK_HEAD", b"REVERT_HEAD"];

const TRANSIENT_GIT_DIRS: [&[u8]; 3] = [b"rebase-merge", b"rebase-apply", b"sequencer"];

/// Report whether `.git/` currently holds in-progress merge/rebase state or unmerged index stages.
pub(crate) fn has_git_conflict_state(git_dir: &Path, format: ObjectFormat) -> Result<bool> {
    let git_meta = CheckedRoot::open(git_dir)?;
    if has_git_operation_markers(&git_meta)? {
        return Ok(true);
    }
    if let Some(index_bytes) = git_meta.read_file_raw(b"index", MAX_CAS_BYTES as u64)? {
        match decode_index_in(&index_bytes, format) {
            Ok(index) => {
                if index.entries().iter().any(|entry| entry.stage_raw() != 0) {
                    return Ok(true);
                }
            }
            Err(_) => return Ok(true),
        }
    }
    Ok(false)
}

fn index_has_unmerged(git_meta: &CheckedRoot, format: ObjectFormat) -> Result<bool> {
    let Some(index_bytes) = git_meta.read_file_raw(b"index", MAX_CAS_BYTES as u64)? else {
        return Ok(false);
    };
    let Ok(index) = decode_index_in(&index_bytes, format) else {
        return Ok(true);
    };
    Ok(index.entries().iter().any(|entry| entry.stage_raw() != 0))
}

fn has_git_operation_markers(git_meta: &CheckedRoot) -> Result<bool> {
    for rel in CONFLICT_GIT_FILES {
        if git_meta.entry_kind(rel)?.is_some() {
            return Ok(true);
        }
    }
    for rel in TRANSIENT_GIT_DIRS {
        if git_meta.entry_kind(rel)?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn recover_delegated(
    repo: &RecoveryRepository,
    store: &RecoveryStore,
    pending_dir: &crate::recovery::disk::Directory,
    hook: &mut impl FnMut(Failpoint) -> Result<()>,
) -> Result<RecoveryOutcome> {
    let record =
        DelegatedRecord::decode(&pending_dir.read(DELEGATED_RECORD, MAX_OPERATION_BYTES)?)?;
    record.ensure_format(repo.object_format()?)?;
    let current_head = store.head()?;
    if current_head != record.parent {
        let head_op = store.read_operation(current_head)?;
        if head_op.parent == Some(record.parent)
            && head_op.before == record.before_view
            && head_op.timestamp_seconds == record.timestamp_seconds
            && matches!(&head_op.kind, OperationKind::Git2(cmd) if cmd == &record.command)
        {
            pending_dir.remove_if_exists(DELEGATED_RECORD)?;
            emit_delegated("recover_cleanup", "None", false, false);
            return Ok(RecoveryOutcome::Finalized {
                operation_id: current_head,
                after_view: head_op.after,
            });
        }
        return Err(Error::CorruptRecovery(format!(
            "recovery HEAD {current_head} matches neither delegated parent {} nor its operation",
            record.parent
        )));
    }
    finish_delegated(repo, store, pending_dir, &record, hook)
}

/// Finalize a delegated record whose Git work is complete and whose conflicts are resolved.
///
/// Shared by `git2 recover` and by `--continue` for delegated history commands so both strip
/// `REUC`, capture one after-view, and append one undoable operation with the original before-view.
fn finish_delegated(
    repo: &RecoveryRepository,
    store: &RecoveryStore,
    pending_dir: &crate::recovery::disk::Directory,
    record: &DelegatedRecord,
    hook: &mut impl FnMut(Failpoint) -> Result<()>,
) -> Result<RecoveryOutcome> {
    let git_meta = repo.meta_root()?;
    if has_git_operation_markers(&git_meta)? {
        return Err(Error::UnsupportedRepository(format!(
            "repository has unresolved merge/rebase conflicts from `{}`; stage resolutions with `git2 add <path>` and run the matching `git2 ... --continue`, or abort and restore view {} with `git2 recover --rollback`",
            String::from_utf8_lossy(record.command.as_slice()),
            record.before_view
        )));
    }
    normalize_delegated_index(&git_meta, record.tx_id, record.object_format)?;
    let live_repo = LocalRepository::discover(repo.workdir())?;
    let before = store.read_view(record.before_view)?;
    live_repo.ensure_view_ref_storage(&before)?;
    let known = known_cas_for_view(&before);
    let after_view = live_repo.capture_and_persist_view_with_known(store, &known)?;
    if after_view == record.before_view {
        pending_dir.remove_if_exists(DELEGATED_RECORD)?;
        emit_delegated("noop_finish", "None", false, false);
        return Ok(RecoveryOutcome::Aborted {
            before_view: record.before_view,
        });
    }
    let operation = Operation {
        parent: Some(record.parent),
        before: record.before_view,
        after: after_view,
        kind: OperationKind::Git2(record.command.clone()),
        timestamp_seconds: record.timestamp_seconds,
        message: None,
    };
    let operation_id = store.put_operation(&operation)?;
    store.put_pseudo_snapshot(operation_id, &record.pseudo_state.encode()?)?;
    hook(Failpoint::RecoverAfterOperationWrite)?;
    store.set_head(operation_id)?;
    emit_delegated("commit", "Committed", true, false);
    hook(Failpoint::RecoverAfterHeadSelection)?;
    pending_dir.remove_if_exists(DELEGATED_RECORD)?;
    emit_delegated("cleanup", "None", false, false);
    Ok(RecoveryOutcome::Finalized {
        operation_id,
        after_view,
    })
}

#[allow(clippy::too_many_lines)]
pub(super) fn rollback_delegated(
    repo: &RecoveryRepository,
    store: &RecoveryStore,
    pending_dir: &crate::recovery::disk::Directory,
    preserve_untracked: bool,
) -> Result<RecoveryOutcome> {
    let record =
        DelegatedRecord::decode(&pending_dir.read(DELEGATED_RECORD, MAX_OPERATION_BYTES)?)?;
    record.ensure_format(repo.object_format()?)?;
    let current_head = store.head()?;
    if current_head != record.parent {
        return Err(Error::CorruptRecovery(format!(
            "recovery HEAD {current_head} does not match delegated pending parent {}",
            record.parent
        )));
    }
    let policy = store.policy()?;
    let before_view = store.read_view(record.before_view)?;
    if before_view.ref_storage != repo.ref_storage() {
        return Err(Error::UnsupportedRepository(format!(
            "cannot restore a {:?} reference view into a {:?} repository; \
             `git refs migrate` changed the reference backend",
            before_view.ref_storage,
            repo.ref_storage()
        )));
    }
    crate::restore::verify_target_view(store, &before_view, policy)?;

    ensure_no_git_lock_files(&repo.layout())?;

    let git_meta = repo.meta_root()?;
    // Capture every fallible piece of live state before the first mutation below. An explicit
    // `--abort` must refuse an uncapturable worktree, such as a nested repository created while
    // resolving, without first removing MERGE_HEAD or restoring the index.
    let live_tracked = if preserve_untracked {
        live_index_paths(&git_meta, record.object_format)?
    } else {
        BTreeSet::new()
    };
    let kept_untracked = if preserve_untracked {
        untracked_created_files(repo, store, &before_view, &live_tracked)?
    } else {
        PreservedUntracked::default()
    };
    // The record proves these paths did not exist before the child ran. Validate every one
    // before removing any, so a refusal leaves the whole live state intact.
    let mut worktree_removals = Vec::new();
    let mut submodule_removals = Vec::new();
    for created in &record.created_paths {
        match created.kind {
            CreatedKind::Worktree => {
                let target = PathBuf::from(OsStr::from_bytes(created.path.as_slice()));
                let preexisting: BTreeSet<OsString> = record
                    .existing_worktree_admins
                    .iter()
                    .map(|id| OsString::from(OsStr::from_bytes(id.as_slice())))
                    .collect();
                match crate::worktree::validate_created_worktree(
                    repo.workdir(),
                    repo.common_dir(),
                    &target,
                    &preexisting,
                    created
                        .expected_head
                        .as_deref()
                        .map(std::vec::Vec::as_slice),
                )? {
                    crate::worktree::WorktreeRollback::Missing => {}
                    crate::worktree::WorktreeRollback::Empty => {
                        worktree_removals.push((target, None));
                    }
                    crate::worktree::WorktreeRollback::Linked(id) => {
                        worktree_removals.push((target, Some(id)));
                    }
                }
            }
            CreatedKind::SubmoduleWorktree => {
                if crate::submodule::validate_created_submodule(
                    repo.workdir(),
                    repo.common_dir(),
                    &created.path,
                )? {
                    submodule_removals.push(created.path.clone());
                }
            }
        }
    }
    for (target, id) in &worktree_removals {
        crate::worktree::remove_created_worktree(repo.common_dir(), target, id.as_deref())?;
    }
    for path in &submodule_removals {
        crate::submodule::remove_created_submodule(repo.workdir(), path)?;
    }
    // Conflict state can prevent discovery, but ref checks must precede any rollback writes.
    let shallow_file = crate::shallow::read_shallow_file(repo.common_dir(), record.object_format)?;
    let live_shallow_raw = shallow_file
        .as_ref()
        .map(|(raw, _)| BString::from(raw.as_slice()));
    let shallow_oids = shallow_file.map(|(_, oids)| oids).unwrap_or_default();
    let live_metadata = crate::recovery::View {
        object_format: record.object_format,
        ref_storage: repo.ref_storage(),
        head: repo.logical_head_bytes()?,
        refs: crate::repository::capture_refs(&repo.layout(), repo.ref_storage())?,
        index: None,
        files: Vec::new(),
        retained_objects: Vec::new(),
        shallow_oids,
        conflict_pseudo: Vec::new(),
    };
    let mut metadata_actions = Vec::new();
    crate::restore::append_metadata_actions(
        &mut metadata_actions,
        &live_metadata,
        &before_view,
        None,
        live_shallow_raw,
    )?;
    super::ensure_no_other_worktree_branch(
        &repo.layout(),
        record.object_format,
        repo.ref_storage(),
        &metadata_actions,
    )?;

    // Restore an uncapturable index before clearing conflict state so normal discovery can plan
    // the rest of the rollback.
    if index_needs_restore(&git_meta, record.object_format)? {
        restore_index_from_view(&git_meta, store, &before_view, record.tx_id)?;
    }
    clean_git_in_progress_state(&git_meta)?;
    restore_pseudo_state(&git_meta, &record, repo.ref_storage())?;

    // The planner verifies the live index by its CAS content id. An index written by an
    // interrupted or just-finished delegated child (a bisect checkout, `am` before finalization)
    // was never captured, so persist those exact bytes; `put_content` deduplicates.
    if let Some(index_bytes) = git_meta.read_file_raw(b"index", MAX_CAS_BYTES as u64)? {
        store.put_content(&index_bytes)?;
    }

    let live_repo = LocalRepository::discover(repo.workdir())?;
    // A crash rollback may delete files that exist nowhere else. Persist the live view first and
    // pin it with a checkpoint tag so `git2 restore --view <id>` and `gc` keep it reachable.
    let rescue_view = if preserve_untracked {
        None
    } else {
        let live_id = live_repo.capture_and_persist_view(store)?;
        if live_id == record.before_view {
            None
        } else {
            let name = format!("rollback-{}", &record.tx_id.to_hex()[..16]);
            if let Some(existing) = store.read_tag(&name)? {
                Some(existing)
            } else {
                store.write_tag(&name, live_id, false)?;
                Some(live_id)
            }
        }
    };
    let plan = crate::restore::plan_with_store(
        &live_repo,
        store,
        record.before_view,
        BString::from("recover --rollback"),
        None,
    )?;
    crate::restore::ensure_no_foreign_locks(&repo.meta_root()?, &plan.actions)?;

    let mut preserved_paths = kept_untracked.paths.clone();
    for file in &kept_untracked.removed {
        preserved_paths.insert(file.path.clone());
    }
    let mut actions = crate::restore::preserve_untracked_actions(plan.actions, &preserved_paths);
    for file in &kept_untracked.removed {
        actions.push(Action::RemoveWorktreeEntry {
            path: file.path.clone(),
            expected_before: EntryState {
                kind: file.kind,
                content: file.content,
                mode: None,
            },
        });
    }
    let mut context = TxContext::new(
        &repo.layout(),
        repo.workdir(),
        store,
        policy,
        record.tx_id,
        record.object_format,
        repo.ref_storage(),
    )?;
    for (idx, action) in actions.iter().enumerate() {
        match metadata_spec(store, action)? {
            Some(spec) => rollback_locked_metadata(&context, idx, &spec)?,
            None => apply_unlocked_action(&mut context, idx, action, false)?,
        }
    }
    cleanup_worktree_temps(&context, &actions)?;

    let actual_before = live_repo.capture_and_persist_view(store)?;
    if preserve_untracked {
        let actual_view = store.read_view(actual_before)?;
        verify_preserved_untracked(&actual_view, &before_view, &preserved_paths)?;
    } else if actual_before != record.before_view {
        return Err(Error::CorruptRecovery(format!(
            "rolled-back state hashes to view {actual_before}, expected {}",
            record.before_view
        )));
    }
    pending_dir.remove_if_exists(DELEGATED_RECORD)?;
    emit_delegated("rollback_cleanup", "None", false, false);
    Ok(RecoveryOutcome::RolledBack {
        before_view: record.before_view,
        rescue_view,
    })
}

/// Untracked worktree paths an explicit `--abort` must leave untouched or remove.
#[derive(Default)]
struct PreservedUntracked {
    /// Paths abort must not rewrite or remove, whether or not they exist live.
    paths: BTreeSet<BString>,
    /// Pre-existing untracked files the user staged unchanged; `reset --merge` deletes these.
    removed: Vec<FileRecord>,
}

fn untracked_created_files(
    repo: &RecoveryRepository,
    store: &RecoveryStore,
    before_view: &crate::recovery::View,
    live_tracked: &BTreeSet<BString>,
) -> Result<PreservedUntracked> {
    // Stay read-only: the operation markers are still present, and the index may still carry
    // resolve-undo records from a staged conflict resolution.
    let live_repo = LocalRepository::discover_read_only(repo.workdir())?;
    let live_files = live_repo.capture_live_files_readonly(store.policy()?)?;
    let live_by_path: BTreeMap<&[u8], &FileRecord> = live_files
        .iter()
        .map(|file| (file.path.as_slice(), file))
        .collect();
    let before_tracked = view_tracked_paths(store, before_view)?;
    let before_map: BTreeMap<&[u8], &FileRecord> = before_view
        .files
        .iter()
        .map(|file| (file.path.as_slice(), file))
        .collect();
    let mut preserved = PreservedUntracked::default();
    let staged_untracked: BTreeSet<BString> = live_tracked
        .iter()
        .filter(|path| !before_tracked.contains(*path))
        .cloned()
        .collect();
    if !staged_untracked.is_empty() {
        let statuses = staged_untracked_statuses(&live_repo, &staged_untracked)?;
        for path in &staged_untracked {
            match statuses.get(path) {
                // Staged and unchanged: `reset --merge` drops the added entry and deletes the file.
                Some([b'A', b' ']) => {
                    let Some(file) = live_by_path.get(path.as_slice()) else {
                        return Err(Error::UnsupportedRepository(format!(
                            "refusing to abort: cannot capture staged untracked file {} to remove it safely; save what you need and retry",
                            crate::transaction::escape_path_bytes(path.as_slice())
                        )));
                    };
                    preserved.removed.push((*file).clone());
                }
                // Staged then deleted: Git keeps the deletion.
                Some([b'A', b'D']) => {
                    preserved.paths.insert(path.clone());
                }
                // Staged and edited afterwards: Git refuses this abort rather than overwrite it.
                Some([b'A', _]) => {
                    return Err(Error::UnsupportedRepository(format!(
                        "refusing to abort: staged untracked file {} has unstaged edits that the abort would overwrite; commit, stash, or restore the file, then retry",
                        crate::transaction::escape_path_bytes(path.as_slice())
                    )));
                }
                _ => {
                    // An unexpected index/worktree state cannot be proven safe. Keeping a deletion
                    // is harmless; anything still on disk stops the abort before any mutation.
                    if live_by_path.contains_key(path.as_slice()) {
                        return Err(Error::UnsupportedRepository(format!(
                            "refusing to abort: cannot determine whether staged untracked file {} has local edits; save what you need and retry",
                            crate::transaction::escape_path_bytes(path.as_slice())
                        )));
                    }
                    preserved.paths.insert(path.clone());
                }
            }
        }
    }
    for file in &live_files {
        // A path the live index tracks belongs to the stopped operation, not to a user edit.
        if live_tracked.contains(&file.path) {
            continue;
        }
        let existed_untracked = before_map
            .get(file.path.as_slice())
            .is_some_and(|_| !before_tracked.contains(&file.path));
        if existed_untracked || !before_map.contains_key(file.path.as_slice()) {
            preserved.paths.insert(file.path.clone());
        }
    }
    // Git leaves an untracked file the user deleted during the operation deleted. Dropping the
    // restore write keeps that deletion instead of resurrecting the before-view bytes.
    let live_paths: BTreeSet<&[u8]> = live_files.iter().map(|file| file.path.as_slice()).collect();
    for file in &before_view.files {
        if !before_tracked.contains(&file.path)
            && !live_tracked.contains(&file.path)
            && !live_paths.contains(file.path.as_slice())
        {
            preserved.paths.insert(file.path.clone());
        }
    }
    Ok(preserved)
}

/// Read the two-column porcelain state for staged-untracked paths without touching the index.
fn staged_untracked_statuses(
    repo: &crate::repository::ReadOnlyRepository,
    candidates: &BTreeSet<BString>,
) -> Result<BTreeMap<BString, [u8; 2]>> {
    let status = repo.status_with_options(crate::status::StatusOptions {
        find_renames: false,
        rename_threshold: None,
        untracked: crate::status::UntrackedMode::Normal,
        ignored: crate::status::IgnoreMode::No,
    })?;
    let porcelain = status.porcelain_v1(true);
    let mut statuses = BTreeMap::new();
    for record in porcelain
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
    {
        if record.len() < 4 || record[2] != b' ' {
            continue;
        }
        let path = BString::from(record[3..].to_vec());
        if candidates.contains(&path) {
            statuses.insert(path, [record[0], record[1]]);
        }
    }
    Ok(statuses)
}

fn view_tracked_paths(
    store: &RecoveryStore,
    view: &crate::recovery::View,
) -> Result<BTreeSet<BString>> {
    let Some(index_id) = view.index else {
        return Ok(BTreeSet::new());
    };
    let bytes = store.read_content_bounded(index_id, MAX_CAS_BYTES)?;
    let index = decode_index_in(&bytes, view.object_format)?;
    let index = crate::repository::expand_index_from_view(store, view, &index)?;
    Ok(crate::restore::tracked_set(Some(&index)))
}

fn live_index_paths(git_meta: &CheckedRoot, format: ObjectFormat) -> Result<BTreeSet<BString>> {
    let Some(bytes) = git_meta.read_file_raw(b"index", MAX_CAS_BYTES as u64)? else {
        return Ok(BTreeSet::new());
    };
    let Ok(index) = decode_index_in(&bytes, format) else {
        // An unreadable index means we cannot prove any extra file is tracked; keep them all.
        return Ok(BTreeSet::new());
    };
    Ok(index
        .entries()
        .iter()
        .map(|entry| BString::from(entry.path(&index).to_vec()))
        .collect())
}

fn verify_preserved_untracked(
    actual: &crate::recovery::View,
    before: &crate::recovery::View,
    preserved: &BTreeSet<BString>,
) -> Result<()> {
    if actual.head != before.head
        || actual.refs != before.refs
        || actual.index != before.index
        || actual.retained_objects != before.retained_objects
        || actual.object_format != before.object_format
    {
        return Err(Error::CorruptRecovery(
            "aborted state does not match the pre-command view outside kept untracked files"
                .to_owned(),
        ));
    }
    let before_map: BTreeMap<&[u8], &FileRecord> = before
        .files
        .iter()
        .map(|file| (file.path.as_slice(), file))
        .collect();
    let actual_map: BTreeMap<&[u8], &FileRecord> = actual
        .files
        .iter()
        .map(|file| (file.path.as_slice(), file))
        .collect();
    for (path, file) in &before_map {
        if preserved.contains(file.path.as_slice()) {
            // The user may have edited or removed a pre-existing untracked file; Git keeps that.
            continue;
        }
        if actual_map.get(path) != Some(file) {
            return Err(Error::CorruptRecovery(format!(
                "aborted state lost tracked path {}",
                crate::transaction::escape_path_bytes(path)
            )));
        }
    }
    for path in actual_map.keys() {
        if before_map.contains_key(path) || preserved.contains(*path) {
            continue;
        }
        return Err(Error::CorruptRecovery(format!(
            "aborted state gained unexpected path {}",
            crate::transaction::escape_path_bytes(path)
        )));
    }
    Ok(())
}

fn emit_delegated(
    event: &'static str,
    state: &'static str,
    delegated_present: bool,
    conflict_state: bool,
) {
    crate::trace::emit(|| crate::trace::TraceEvent::Delegated {
        event,
        state,
        delegated_present,
        conflict_state,
    });
}

pub(super) fn ensure_no_git_lock_files(layout: &GitLayout) -> Result<()> {
    let checks: [&[u8]; 3] = [b"index.lock", b"HEAD.lock", b"packed-refs.lock"];
    let git_meta = layout.meta_root()?;
    for name in checks {
        if git_meta.entry_kind(name)?.is_some() {
            return Err(foreign_lock_error(name));
        }
    }
    if git_meta.entry_kind(b"reftable")?.is_some()
        && git_meta.entry_kind(b"reftable/tables.list.lock")?.is_some()
    {
        return Err(foreign_lock_error(b"reftable/tables.list.lock"));
    }
    ensure_no_git_lock_files_in(&git_meta, b"refs")?;
    if layout.is_linked() {
        let common = CheckedRoot::open(layout.common_dir())?;
        if common.entry_kind(b"reftable")?.is_some()
            && common.entry_kind(b"reftable/tables.list.lock")?.is_some()
        {
            return Err(foreign_lock_error(b"reftable/tables.list.lock"));
        }
        ensure_no_git_lock_files_in(&common, b"refs")?;
    }
    Ok(())
}

fn ensure_no_git_lock_files_in(git_meta: &CheckedRoot, prefix: &[u8]) -> Result<()> {
    let checks: [&[u8]; 3] = [b"index.lock", b"HEAD.lock", b"packed-refs.lock"];
    if prefix.is_empty() {
        for name in checks {
            if git_meta.entry_kind(name)?.is_some() {
                return Err(foreign_lock_error(name));
            }
        }
        return ensure_no_git_lock_files_in(git_meta, b"refs");
    }
    for (name, kind) in git_meta.list_dir_entries(prefix)? {
        let mut child = prefix.to_vec();
        child.push(b'/');
        child.extend_from_slice(name.as_slice());
        if kind == PathEntryKind::Directory {
            ensure_no_git_lock_files_in(git_meta, &child)?;
        } else if name.ends_with(b".lock") {
            return Err(foreign_lock_error(&child));
        }
    }
    Ok(())
}

fn clean_git_in_progress_state(git_meta: &CheckedRoot) -> Result<()> {
    for rel in TRANSIENT_GIT_FILES {
        if git_meta.entry_kind(rel)?.is_some() {
            git_meta.remove_entry(rel)?;
        }
    }
    for rel in TRANSIENT_GIT_DIRS {
        if let Some(kind) = git_meta.entry_kind(rel)? {
            if kind == PathEntryKind::Directory {
                remove_checked_dir_recursive(git_meta, rel)?;
            } else {
                git_meta.remove_entry(rel)?;
            }
        }
    }
    Ok(())
}

fn remove_checked_dir_recursive(root: &CheckedRoot, dir_rel: &[u8]) -> Result<()> {
    for (name, kind) in root.list_dir_entries(dir_rel)? {
        let mut child = dir_rel.to_vec();
        child.push(b'/');
        child.extend_from_slice(name.as_slice());
        if kind == PathEntryKind::Directory {
            remove_checked_dir_recursive(root, &child)?;
        } else {
            root.remove_entry(&child)?;
        }
    }
    root.remove_empty_dir(dir_rel)
}

/// Return true when the live index cannot be captured: it is undecodable, has unsupported
/// semantics, or still carries a resolve-undo (REUC) extension from a staged conflict resolution.
fn index_needs_restore(git_meta: &CheckedRoot, format: ObjectFormat) -> Result<bool> {
    let Some(bytes) = git_meta.read_file_raw(b"index", MAX_CAS_BYTES as u64)? else {
        return Ok(false);
    };
    let Ok(index) = decode_index_in(&bytes, format) else {
        return Ok(true);
    };
    Ok(validate_index(&index).is_err() || index.resolve_undo().is_some())
}

/// Replace an uncapturable index with the exact raw index bytes from the durable before view.
pub(super) fn restore_index_from_view(
    git_meta: &CheckedRoot,
    store: &RecoveryStore,
    before_view: &crate::recovery::View,
    tx_id: ContentId,
) -> Result<()> {
    match before_view.index {
        Some(index_id) => {
            let bytes = store.read_content_bounded(index_id, MAX_CAS_BYTES)?;
            let temp = worktree_temp_name(tx_id, usize::MAX);
            git_meta.write_entry_atomic(b"index", FileKind::Regular, &bytes, &temp)?;
        }
        None => {
            git_meta.remove_entry(b"index")?;
        }
    }
    Ok(())
}

/// Restore the pseudo-state files that Git may have overwritten or created during delegation.
///
/// Captured bytes are written back atomically; a file absent before the command is removed.
fn restore_pseudo_state(
    git_meta: &CheckedRoot,
    record: &DelegatedRecord,
    ref_storage: crate::recovery::RefStorage,
) -> Result<()> {
    write_pseudo_state(git_meta, &record.pseudo_state, record.tx_id, ref_storage)
}

pub(crate) fn write_pseudo_state(
    git_meta: &CheckedRoot,
    state: &PseudoState,
    tx_id: ContentId,
    ref_storage: crate::recovery::RefStorage,
) -> Result<()> {
    for (idx, file) in state.files.iter().enumerate() {
        let path = file.name.as_slice();
        if ref_storage == crate::recovery::RefStorage::Reftable
            && (path == b"ORIG_HEAD" || path == b"BISECT_HEAD")
        {
            continue;
        }
        match &file.bytes {
            Some(bytes) => {
                if git_meta
                    .read_file_raw(path, MAX_CAS_BYTES as u64)?
                    .as_deref()
                    == Some(bytes.as_slice())
                {
                    continue;
                }
                let temp = worktree_temp_name(tx_id, usize::MAX - idx);
                git_meta.write_entry_atomic(path, FileKind::Regular, bytes.as_slice(), &temp)?;
            }
            None => {
                if git_meta.entry_kind(path)?.is_some() {
                    git_meta.remove_entry(path)?;
                }
            }
        }
    }
    Ok(())
}

fn normalize_delegated_index(
    git_meta: &CheckedRoot,
    tx_id: ContentId,
    format: ObjectFormat,
) -> Result<()> {
    let Some(bytes) = git_meta.read_file_raw(b"index", MAX_CAS_BYTES as u64)? else {
        return Ok(());
    };
    let (mut index, old_body) = match decode_index_in(&bytes, format) {
        Ok(index) => (index, None),
        Err(error) if format == ObjectFormat::Sha256 => {
            // Older git2 could finish Git's operation and write a SHA-1 footer on a SHA-256 index.
            let (body, footer) =
                bytes.split_at(bytes.len().saturating_sub(ObjectFormat::Sha1.raw_len()));
            if footer != Sha1::digest(body).as_slice() {
                return Err(error);
            }
            let repaired = [body, Sha256::digest(body).as_slice()].concat();
            (decode_index_in(&repaired, format)?, Some(body))
        }
        Err(error) => return Err(error),
    };
    validate_index(&index)?;
    if old_body.is_none() && index.resolve_undo().is_none() {
        return Ok(());
    }
    if git_meta.entry_kind(b"index.lock")?.is_some() {
        return Err(foreign_lock_error(b"index.lock"));
    }
    let clean_bytes = crate::reset::serialize_index(&mut index, format)?;
    if old_body.is_some_and(|body| body != &clean_bytes[..clean_bytes.len() - format.raw_len()]) {
        return Err(Error::CorruptRecovery(
            "index does not match the earlier git2 encoding".to_owned(),
        ));
    }
    let temp = worktree_temp_name(tx_id, usize::MAX);
    git_meta.write_entry_atomic(b"index", FileKind::Regular, &clean_bytes, &temp)
}
