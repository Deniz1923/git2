//! Delegated Git-subprocess transaction wrapper, conflict detection, and rollback.

use std::path::Path;

use bstr::BString;
use sha1::{Digest, Sha1};
use sha2::Sha256;

use super::codec::{
    DelegatedRecord, Failpoint, PseudoFile, PseudoState, RecoveryOutcome, command_matches_kind,
};
use super::{
    ACTIVE_RECORD, DELEGATED_RECORD, RecoveryRepository, TxContext, apply_unlocked_action,
    cleanup_orphan_pending, cleanup_worktree_temps, foreign_lock_error, metadata_spec,
    rollback_locked_metadata, worktree_temp_name,
};
use crate::object::ObjectFormat;
use crate::paths::{CheckedRoot, PathEntryKind};
use crate::recovery::{
    ContentId, FileKind, MAX_CAS_BYTES, MAX_FIELD_BYTES, MAX_OPERATION_BYTES, Operation,
    OperationKind, RecoveryStore,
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
fn capture_pseudo_state(git_meta: &CheckedRoot) -> Result<PseudoState> {
    let mut files = Vec::with_capacity(PSEUDO_STATE_FILES.len());
    for name in PSEUDO_STATE_FILES {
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
    let pseudo_state = capture_pseudo_state(&repo.meta_root()?)?;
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
            "{error}\n`{cmd}` modified or conflicted the working tree; finish resolving in Git and run `git2 recover`, or run `git2 recover --rollback` to restore view {}",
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
    mut hook: impl FnMut(Failpoint) -> Result<()>,
    op: impl FnOnce() -> Result<()>,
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
    let op_result = op();
    if has_git_conflict_state(repo.git_dir(), record.object_format)? {
        emit_delegated("continue_conflict", "Conflicted", true, true);
        return Ok(DelegatedContinueOutcome {
            command: record.command,
            before_view: record.before_view,
            operation_id: None,
            after_view: record.before_view,
            still_conflicted: true,
        });
    }
    if let Err(error) = op_result {
        return Err(Error::UnsupportedRepository(format!(
            "{error}\n`{}` did not finish; resolve any remaining conflicts in Git and run the matching `git2 ... --continue` or `--skip` again, or run `git2 ... --abort` to restore view {}",
            String::from_utf8_lossy(record.command.as_slice()),
            record.before_view
        )));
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
        }),
        RecoveryOutcome::Aborted { before_view } | RecoveryOutcome::RolledBack { before_view } => {
            Ok(DelegatedContinueOutcome {
                command: record.command,
                before_view,
                operation_id: None,
                after_view: before_view,
                still_conflicted: false,
            })
        }
        RecoveryOutcome::Clean => Err(Error::CorruptRecovery(
            "delegated continue completed without a pending record".to_owned(),
        )),
    }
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
            "repository has unresolved merge/rebase conflicts from `{}`; resolve them in Git and re-run `git2 recover`, or abort and restore view {} with `git2 recover --rollback`",
            String::from_utf8_lossy(record.command.as_slice()),
            record.before_view
        )));
    }
    normalize_delegated_index(&git_meta, record.tx_id, record.object_format)?;
    let live_repo = LocalRepository::discover(repo.workdir())?;
    let before = store.read_view(record.before_view)?;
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

pub(super) fn rollback_delegated(
    repo: &RecoveryRepository,
    store: &RecoveryStore,
    pending_dir: &crate::recovery::disk::Directory,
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
    crate::restore::verify_target_view(store, &before_view, policy)?;

    ensure_no_git_lock_files(&repo.layout())?;

    let git_meta = repo.meta_root()?;
    let created_submodules = delegated_submodule_cleanup(store, &record, &git_meta)?;
    let created_submodule_artifacts =
        crate::submodule::module_locations(repo.workdir(), &created_submodules);
    crate::submodule::ensure_removable_submodule_worktrees(
        repo.workdir(),
        repo.common_dir(),
        &created_submodule_artifacts,
    )?;
    crate::submodule::ensure_submodules_clean(repo.workdir(), &created_submodules)?;
    // Conflict state can prevent discovery, but ref checks must precede any rollback writes.
    let live_metadata = crate::recovery::View {
        object_format: record.object_format,
        head: git_meta
            .read_file_raw(b"HEAD", MAX_FIELD_BYTES as u64)?
            .ok_or_else(|| Error::UnsupportedRepository("Git HEAD is missing".to_owned()))?
            .into(),
        refs: crate::repository::capture_refs(&repo.layout())?,
        index: None,
        files: Vec::new(),
        retained_objects: Vec::new(),
    };
    let mut metadata_actions = Vec::new();
    crate::restore::append_metadata_actions(
        &mut metadata_actions,
        &live_metadata,
        &before_view,
        None,
    )?;
    super::ensure_no_other_worktree_branch(
        &repo.layout(),
        record.object_format,
        &metadata_actions,
    )?;

    // Restore an uncapturable index before clearing conflict state so normal discovery can
    // plan the rest of the rollback.
    if index_needs_restore(&git_meta, record.object_format)? {
        restore_index_from_view(&git_meta, store, &before_view, record.tx_id)?;
    }
    clean_git_in_progress_state(&git_meta)?;
    restore_pseudo_state(&git_meta, &record)?;

    // The planner verifies the live index by its CAS content id. An index written by an
    // interrupted or just-finished delegated child (a bisect checkout, `am` before finalization)
    // was never captured, so persist those exact bytes; `put_content` deduplicates.
    if let Some(index_bytes) = git_meta.read_file_raw(b"index", MAX_CAS_BYTES as u64)? {
        store.put_content(&index_bytes)?;
    }

    let live_repo = LocalRepository::discover(repo.workdir())?;
    let plan = crate::restore::plan_with_store(
        &live_repo,
        store,
        record.before_view,
        BString::from("recover --rollback"),
        None,
    )?;
    crate::restore::ensure_no_foreign_locks(&repo.meta_root()?, &plan.actions)?;

    let mut context = TxContext::new(&repo.layout(), repo.workdir(), store, policy, record.tx_id)?;
    for (idx, action) in plan.actions.iter().enumerate() {
        match metadata_spec(store, action)? {
            Some(spec) => rollback_locked_metadata(&context, idx, &spec)?,
            None => apply_unlocked_action(&mut context, idx, action, false)?,
        }
    }
    cleanup_worktree_temps(&context, &plan.actions)?;
    if !created_submodules.is_empty() {
        // Nested submodule contents are outside recovery views, but leaving a created worktree
        // behind after restoring the superproject would turn it into an uncapturable untracked
        // nested repository.
        crate::submodule::remove_created_submodule_worktrees(
            repo.workdir(),
            repo.common_dir(),
            &created_submodule_artifacts,
        )?;
    }

    let actual_before = live_repo.capture_and_persist_view(store)?;
    if actual_before != record.before_view {
        return Err(Error::CorruptRecovery(format!(
            "rolled-back state hashes to view {actual_before}, expected {}",
            record.before_view
        )));
    }
    pending_dir.remove_if_exists(DELEGATED_RECORD)?;
    emit_delegated("rollback_cleanup", "None", false, false);
    Ok(RecoveryOutcome::RolledBack {
        before_view: record.before_view,
    })
}

/// Gitlink paths that a pending `submodule add` created and rollback must remove.
fn delegated_submodule_cleanup(
    store: &RecoveryStore,
    record: &DelegatedRecord,
    git_meta: &CheckedRoot,
) -> Result<Vec<BString>> {
    if record.command.as_slice() != b"submodule add"
        && !record.command.starts_with(b"submodule add ")
    {
        return Ok(Vec::new());
    }
    let Some(bytes) = git_meta.read_file_raw(b"index", MAX_CAS_BYTES as u64)? else {
        return Ok(Vec::new());
    };
    let Ok(index) = decode_index_in(&bytes, record.object_format) else {
        return Ok(Vec::new());
    };
    crate::submodule::added_gitlinks_from_index(store, record.before_view, Some(&index))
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
    ensure_no_git_lock_files_in(&git_meta, b"refs")?;
    if layout.is_linked() {
        let common = CheckedRoot::open(layout.common_dir())?;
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
fn restore_pseudo_state(git_meta: &CheckedRoot, record: &DelegatedRecord) -> Result<()> {
    for (idx, file) in record.pseudo_state.files.iter().enumerate() {
        let path = file.name.as_slice();
        match &file.bytes {
            Some(bytes) => {
                if git_meta
                    .read_file_raw(path, MAX_CAS_BYTES as u64)?
                    .as_deref()
                    == Some(bytes.as_slice())
                {
                    continue;
                }
                let temp = worktree_temp_name(record.tx_id, usize::MAX - idx);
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
