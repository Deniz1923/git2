//! Constrained 4-phase mutation transaction journal and crash recovery.
//!
//! Every mutating `git2` operation records a durable pre-operation view and an
//! immutable action plan under `.git/git2/pending/` before touching ordinary Git
//! state. Metadata locks are staged inside `pending/` first and hard-linked
//! without replacement so recovery can prove ownership by `(st_dev, st_ino)` and
//! never modifies an unknown lock.

use std::ffi::OsStr;
use std::fs;
use std::io::Read as _;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use bstr::{BString, ByteSlice};
use rustix::fs::{AtFlags, Mode, fsync, renameat, unlinkat};
use rustix::io::Errno;

use crate::consistency;
use crate::object::{GitOid, ObjectFormat, ObjectHasher};
use crate::paths::{CheckedRoot, PathEntryKind, checked_split};
use crate::recovery::{
    CapturePolicy, ContentId, FileKind, MAX_CAS_BYTES, MAX_FIELD_BYTES, MAX_OPERATION_BYTES,
    MAX_VIEW_BYTES, Operation, OperationKind, RecoveryLock, RecoveryStore,
};
use crate::repository::{
    GitLayout, LocalRepository, common_dir_from_git_dir, current_timestamp_seconds,
    decode_index_in, known_cas_for_view,
};
use crate::retention::MAX_OBJECT_BYTES;
use crate::store::{BoundedReader, ObjectStore};
use crate::{Error, PendingDetails, Result};

mod codec;
mod delegated;

pub use self::codec::{
    Action, Change, ChangeKind, ChangeScope, EntryState, Failpoint, MutationPlan, PendingPhase,
    PendingSummary, RecoveryOutcome, escape_path_bytes, format_change_line,
};
pub(crate) use self::codec::{
    CreatedKind, CreatedPath, DelegatedRecord, MAX_WORKTREE_ADMINS, PendingRecord, PseudoState,
    command_matches_kind, decode_plan,
};
use self::codec::{LockOwner, encode_plan};
pub(crate) use self::delegated::{
    DelegatedExit, capture_pseudo_state, has_git_conflict_state, run_delegated_continue_with_hook,
    run_delegated_step_with_hook, run_delegated_with_hook, run_delegated_with_hook_and_admins,
    write_pseudo_state,
};
use self::delegated::{recover_delegated, rollback_delegated};

const ACTIVE_RECORD: &str = "active";
const DELEGATED_RECORD: &str = "delegated";
const PLAN_RECORD: &str = "plan";

/// A validated sidecar and repository anchor that does not require a valid index or complete worktree.
#[derive(Debug, Clone)]
pub struct RecoveryRepository {
    git_dir: PathBuf,
    common_dir: PathBuf,
    workdir: PathBuf,
    store: RecoveryStore,
    ref_storage: crate::recovery::RefStorage,
}

impl RecoveryRepository {
    /// Open an adopted repository by walking upward from `path` to its worktree metadata.
    ///
    /// Unlike [`LocalRepository::discover`], this succeeds even if an interrupted mutation left
    /// the index or working tree incomplete. Both a `.git` directory and a `gitdir:` file (linked
    /// worktrees and `--separate-git-dir`) are supported; the recovery sidecar is per worktree.
    ///
    /// # Errors
    ///
    /// Returns an error if no supported Git metadata is found or the private recovery store is
    /// absent, unsafe, legacy, or corrupt.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        // With --git-dir/GIT_DIR in effect, locate the worktree the same way native commands do,
        // but without their in-progress-state refusals: recovery must work mid-conflict.
        let start = if crate::repository::discovery_override_active() {
            let repository = crate::repository::discover_gix(path.as_ref())?;
            let workdir = repository.workdir().ok_or_else(|| {
                Error::UnsupportedRepository("bare repositories are not supported".to_owned())
            })?;
            fs::canonicalize(workdir)?
        } else {
            fs::canonicalize(path.as_ref())?
        };
        for candidate_workdir in start.ancestors() {
            let Some(layout) = GitLayout::discover_from_workdir(candidate_workdir)? else {
                continue;
            };
            let store = RecoveryStore::open(layout.git_dir())?;
            let ref_storage = crate::repository::ref_storage_from_config(layout.common_dir())?;
            return Ok(Self {
                git_dir: layout.git_dir().to_path_buf(),
                common_dir: layout.common_dir().to_path_buf(),
                workdir: candidate_workdir.to_path_buf(),
                store,
                ref_storage,
            });
        }
        Err(Error::UnsupportedRepository(
            "could not find a supported Git repository".to_owned(),
        ))
    }

    /// Open an adopted worktree directly from its Git directory.
    ///
    /// Unlike [`Self::open`], this succeeds when the worktree directory no longer
    /// exists, which is the state `git2 worktree prune` archives before Git removes
    /// the admin directory.
    ///
    /// # Errors
    ///
    /// Returns an error if the Git directory cannot be resolved, its common
    /// directory is invalid, or the private recovery store is absent or corrupt.
    pub(crate) fn open_git_dir(git_dir: impl AsRef<Path>) -> Result<Self> {
        let git_dir = fs::canonicalize(git_dir.as_ref()).map_err(|_| {
            Error::UnsupportedRepository(format!(
                "Git metadata directory {} cannot be resolved",
                git_dir.as_ref().display()
            ))
        })?;
        let common_dir = common_dir_from_git_dir(&git_dir)?;
        let store = RecoveryStore::open(&git_dir)?;
        let workdir = worktree_path_from_git_dir(&git_dir);
        let ref_storage = crate::repository::ref_storage_from_config(&common_dir)?;
        Ok(Self {
            git_dir,
            common_dir,
            workdir,
            store,
            ref_storage,
        })
    }

    /// Return this worktree's Git directory (`$GIT_DIR`).
    #[must_use]
    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// Return the object format recorded by the selected recovery view.
    ///
    /// # Errors
    ///
    /// Returns an error if the selected operation or its view is unavailable or corrupt.
    pub fn object_format(&self) -> Result<ObjectFormat> {
        let operation = self.store.read_operation(self.store.head()?)?;
        Ok(self.store.read_view(operation.after)?.object_format)
    }

    /// Return the reference backend this repository uses.
    #[must_use]
    pub fn ref_storage(&self) -> crate::recovery::RefStorage {
        self.ref_storage
    }

    /// Read the live `HEAD` bytes through this repository's reference backend.
    fn logical_head_bytes(&self) -> Result<BString> {
        match self.ref_storage {
            crate::recovery::RefStorage::Files => self
                .meta_root()?
                .read_file_raw(b"HEAD", MAX_FIELD_BYTES as u64)?
                .map(BString::from)
                .ok_or_else(|| Error::UnsupportedRepository("Git HEAD is missing".to_owned())),
            crate::recovery::RefStorage::Reftable => {
                let stack = crate::reftable::read_stack_scoped(&self.git_dir, &self.common_dir)?;
                crate::reftable::synthesize_head(&stack)
                    .ok_or_else(|| Error::UnsupportedRepository("Git HEAD is missing".to_owned()))
            }
        }
    }

    /// Return the shared Git common directory (`$GIT_COMMON_DIR`).
    #[must_use]
    pub fn common_dir(&self) -> &Path {
        &self.common_dir
    }

    /// Return this worktree's directory layout.
    #[must_use]
    pub(crate) fn layout(&self) -> GitLayout {
        GitLayout::new(self.git_dir.clone(), self.common_dir.clone())
    }

    /// Open a checked Git-metadata root that resolves shared paths in the common directory.
    pub(crate) fn meta_root(&self) -> Result<CheckedRoot> {
        self.layout().meta_root()
    }

    /// Return the working-tree root directory.
    #[must_use]
    pub fn workdir(&self) -> &Path {
        &self.workdir
    }

    /// Return the open private recovery store.
    #[must_use]
    pub fn store(&self) -> &RecoveryStore {
        &self.store
    }
}

/// Read the worktree path recorded by a linked worktree's `gitdir` file.
fn worktree_path_from_git_dir(git_dir: &Path) -> PathBuf {
    let Ok(bytes) = fs::read(git_dir.join("gitdir")) else {
        return git_dir.to_path_buf();
    };
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
    if bytes.is_empty() {
        return git_dir.to_path_buf();
    }
    let path = PathBuf::from(OsStr::from_bytes(bytes));
    path.parent()
        .map_or_else(|| git_dir.to_path_buf(), Path::to_path_buf)
}

/// Inspect any pending transaction without taking the lock or modifying repository state.
///
/// # Errors
///
/// Returns an error if the pending record or plan is unreadable, corrupt, or fails verification.
pub fn pending(repo: &RecoveryRepository) -> Result<Option<PendingSummary>> {
    let dir = repo.store().pending_dir()?;
    if !dir.exists(ACTIVE_RECORD)? {
        if !dir.exists(DELEGATED_RECORD)? {
            return Ok(None);
        }
        let record = DelegatedRecord::decode(&dir.read(DELEGATED_RECORD, MAX_OPERATION_BYTES)?)?;
        record.ensure_format(repo.object_format()?)?;
        let conflict_state = has_git_conflict_state(repo.git_dir(), repo.object_format()?)?;
        return Ok(Some(PendingSummary {
            tx_id: record.tx_id,
            parent: record.parent,
            before_view: record.before_view,
            target_view: record.before_view,
            plan_id: record.tx_id,
            command: record.command,
            phase: PendingPhase::Delegated,
            next_action: 0,
            total_actions: 0,
            operation_id: record.tx_id,
            conflict_state,
        }));
    }
    let record = PendingRecord::decode(&dir.read(ACTIVE_RECORD, MAX_OPERATION_BYTES)?)?;
    let plan_bytes = dir.read(PLAN_RECORD, MAX_VIEW_BYTES).map_err(|error| {
        if matches!(&error, Error::Io(cause) if cause.kind() == std::io::ErrorKind::NotFound) {
            Error::CorruptRecovery("pending transaction is missing its plan record".to_owned())
        } else {
            error
        }
    })?;
    if ContentId::for_bytes(&plan_bytes) != record.plan_id {
        return Err(Error::CorruptRecovery(
            "pending plan does not match the active pending transaction".to_owned(),
        ));
    }
    let actions = decode_plan(&plan_bytes)?;
    if record.next_action > actions.len() {
        return Err(Error::CorruptRecovery(
            "pending action index exceeds total plan actions".to_owned(),
        ));
    }
    let operation_id = record.operation_id()?;
    Ok(Some(PendingSummary {
        tx_id: record.tx_id,
        parent: record.parent,
        before_view: record.before_view,
        target_view: record.target_view,
        plan_id: record.plan_id,
        command: record.command,
        phase: record.phase,
        next_action: record.next_action,
        total_actions: actions.len(),
        operation_id,
        conflict_state: false,
    }))
}

/// Read currently unmerged conflict paths directly from `.git/index` without invoking `git`.
///
/// # Errors
///
/// Returns an error if `.git/index` is unsafe or corrupt.
pub fn unmerged_paths(repo: &RecoveryRepository) -> Result<Vec<BString>> {
    let Some(bytes) = repo
        .meta_root()?
        .read_file_raw(b"index", MAX_CAS_BYTES as u64)?
    else {
        return Ok(Vec::new());
    };
    let state = decode_index_in(&bytes, repo.object_format()?)?;
    let mut paths = std::collections::BTreeSet::new();
    for entry in state.entries() {
        if entry.stage_raw() != 0 {
            paths.insert(BString::from(entry.path(&state).to_vec()));
        }
    }
    Ok(paths.into_iter().collect())
}

/// Return the recovery views referenced by any active pending record.
///
/// Storage reporting uses this to count pending roots as reachable; garbage
/// collection refuses a non-empty `pending/` before it deletes anything.
///
/// # Errors
///
/// Returns an error if a pending record is present but unreadable or corrupt.
pub fn pending_view_ids(store: &RecoveryStore) -> Result<Vec<ContentId>> {
    let dir = store.pending_dir()?;
    if !dir.exists(ACTIVE_RECORD)? {
        if dir.exists(DELEGATED_RECORD)? {
            let record =
                DelegatedRecord::decode(&dir.read(DELEGATED_RECORD, MAX_OPERATION_BYTES)?)?;
            if let Some(format) = store.format() {
                record.ensure_format(format)?;
            }
            return Ok(vec![record.before_view]);
        }
        return Ok(Vec::new());
    }
    let record = PendingRecord::decode(&dir.read(ACTIVE_RECORD, MAX_OPERATION_BYTES)?)?;
    if record.before_view == record.target_view {
        Ok(vec![record.before_view])
    } else {
        Ok(vec![record.before_view, record.target_view])
    }
}

/// Return CAS identifiers referenced directly by an active pending plan.
///
/// Storage reporting treats these as reachable roots because a recovery may
/// still need them even when no view names them.
///
/// # Errors
///
/// Returns an error if the pending record or plan is missing or corrupt.
pub fn pending_content_ids(store: &RecoveryStore) -> Result<Vec<ContentId>> {
    let dir = store.pending_dir()?;
    if !dir.exists(ACTIVE_RECORD)? {
        return Ok(Vec::new());
    }
    let record = PendingRecord::decode(&dir.read(ACTIVE_RECORD, MAX_OPERATION_BYTES)?)?;
    let plan_bytes = dir.read(PLAN_RECORD, MAX_VIEW_BYTES).map_err(|error| {
        if matches!(&error, Error::Io(cause) if cause.kind() == std::io::ErrorKind::NotFound) {
            Error::CorruptRecovery("pending transaction is missing its plan record".to_owned())
        } else {
            error
        }
    })?;
    if ContentId::for_bytes(&plan_bytes) != record.plan_id {
        return Err(Error::CorruptRecovery(
            "pending plan does not match the active pending transaction".to_owned(),
        ));
    }
    let mut ids = Vec::new();
    for action in decode_plan(&plan_bytes)? {
        match action {
            Action::RehydrateObject { content, .. }
            | Action::RemoveIndex {
                expected_before: content,
            } => ids.push(content),
            Action::WriteIndex {
                expected_before,
                target,
            } => {
                if let Some(content) = expected_before {
                    ids.push(content);
                }
                ids.push(target);
            }
            Action::WriteWorktreeEntry {
                expected_before,
                target,
                ..
            } => {
                if let Some(state) = expected_before {
                    ids.push(state.content);
                }
                ids.push(target.content);
            }
            Action::RemoveWorktreeEntry {
                expected_before, ..
            } => ids.push(expected_before.content),
            // Reflog actions (tags 12 and 13) carry only paths, lines and
            // bytes; like the remaining actions here they name no CAS records.
            Action::AppendReflog { .. }
            | Action::RemoveReflog { .. }
            | Action::EnsureDir { .. }
            | Action::RemoveEmptyDir { .. }
            | Action::WriteRef { .. }
            | Action::RemoveRef { .. }
            | Action::WritePackedRefs { .. }
            | Action::WriteHead { .. }
            | Action::WriteShallow { .. }
            | Action::WritePseudoFile { .. } => {}
        }
    }
    Ok(ids)
}

/// Execute a validated mutation plan atomically and record one new recovery operation.
///
/// # Errors
///
/// Returns an error if another writer holds the lock, a pending transaction already exists,
/// the plan is stale, an action or foreign lock conflicts with live state, or durability fails.
pub fn run(repo: &LocalRepository, plan: &MutationPlan) -> Result<ContentId> {
    run_with_hook(repo, plan, |_| Ok(()))
}

#[doc(hidden)]
pub fn run_with_hook(
    repo: &LocalRepository,
    plan: &MutationPlan,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<ContentId> {
    let store = RecoveryStore::open(repo.git_dir())?.with_format(repo.object_format());
    let lock = store.try_lock()?;
    run_locked_with_hook(repo, &store, &lock, plan, hook)
}

#[allow(clippy::too_many_lines)]
pub(crate) fn run_locked_with_hook(
    repo: &LocalRepository,
    store: &RecoveryStore,
    _lock: &RecoveryLock,
    plan: &MutationPlan,
    mut hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<ContentId> {
    if store.has_pending()? {
        return Err(Error::UnsupportedRepository(
            "a pending transaction exists; reconcile it with `recover` first".to_owned(),
        ));
    }
    if store.pending_dir()?.exists("migrate")? {
        return Err(Error::PendingTransaction(Box::new(PendingDetails {
            message: "an interrupted sidecar migration marker exists; run `git2 sidecar migrate` to finish cleanup".to_owned(),
            tx_id: None,
            phase: None,
            before_view: None,
            conflict_state: false,
        })));
    }
    let observed_head = store.head()?;
    if observed_head != plan.expected_head {
        return Err(Error::UnsupportedRepository(format!(
            "stale mutation plan: expected recovery HEAD {}, found {observed_head}",
            plan.expected_head
        )));
    }

    let policy = store.policy()?;
    let target_view = store.read_view(plan.target_view)?;
    let before_view = store.read_view(plan.before_view)?;
    repo.ensure_view_ref_storage(&before_view)?;
    repo.ensure_view_ref_storage(&target_view)?;
    if repo.ref_storage() == crate::recovery::RefStorage::Reftable
        && plan
            .actions
            .iter()
            .any(|action| matches!(action, Action::WritePackedRefs { .. }))
    {
        return Err(Error::CorruptRecovery(
            "a reftable repository cannot execute a packed-refs plan".to_owned(),
        ));
    }
    let mut known_cas = known_cas_for_view(&before_view);
    known_cas.extend(known_cas_for_view(&target_view));
    validate_plan_inputs(store, repo.object_format(), &plan.actions)?;
    ensure_no_other_worktree_branch(
        &repo.layout(),
        repo.object_format(),
        repo.ref_storage(),
        &plan.actions,
    )?;
    let plan_bytes = encode_plan(&plan.actions, repo.object_format())?;
    let plan_id = ContentId::for_bytes(&plan_bytes);

    let live_view = if before_view.has_conflicts() {
        repo.capture_conflict_view_with_known(store, &known_cas)?
    } else {
        repo.capture_and_persist_view_with_known(store, &known_cas)?
    };
    if live_view != plan.before_view {
        return Err(Error::UnsupportedRepository(format!(
            "stale mutation plan: expected live view {}, found {live_view}",
            plan.before_view
        )));
    }
    let parent = publish_external_if_needed(store, observed_head, live_view)?;
    let timestamp_seconds = current_timestamp_seconds();

    let mut pending_input = Vec::new();
    pending_input.extend_from_slice(parent.as_bytes());
    pending_input.extend_from_slice(plan.before_view.as_bytes());
    pending_input.extend_from_slice(plan.target_view.as_bytes());
    pending_input.extend_from_slice(plan_id.as_bytes());
    pending_input.extend_from_slice(&timestamp_seconds.to_le_bytes());
    pending_input.extend_from_slice(plan.command.as_ref());
    let tx_id = ContentId::for_bytes(&pending_input);

    let pending_dir = store.pending_dir()?;
    cleanup_orphan_pending(store, &pending_dir)?;
    pending_dir.write_pointer(PLAN_RECORD, &plan_bytes)?;

    let mut record = PendingRecord {
        tx_id,
        parent,
        before_view: plan.before_view,
        target_view: plan.target_view,
        plan_id,
        timestamp_seconds,
        command: plan.command.clone(),
        phase: PendingPhase::Prepared,
        next_action: 0,
        lock_owner: None,
        object_format: repo.object_format(),
    };
    hook(Failpoint::BeforePendingWrite)?;
    pending_dir.write_pointer(ACTIVE_RECORD, &record.encode()?)?;
    crate::trace::tx_prepare(plan.actions.len());
    hook(Failpoint::AfterPrepare)?;

    // Re-verify the worktree paths this plan is about to touch immediately before entering
    // `Applying`. Ref/index state is already compare-and-swapped by the primitive actions;
    // this closes the remaining window where ordinary Git could rewrite a file after the
    // pre-operation view was captured. No Git state has been touched yet, so a refusal can
    // drop the prepared record cleanly.
    if let Err(error) = consistency::verify_worktree_preconditions(
        repo.workdir(),
        &before_view,
        &plan.actions,
        policy.max_file_bytes,
    ) {
        let _ = pending_dir.remove_if_exists(ACTIVE_RECORD);
        let _ = pending_dir.remove_if_exists(PLAN_RECORD);
        crate::trace::tx_recover_abort_prepared(plan.actions.len());
        return Err(error);
    }
    // A plan may affect files that are not explicit worktree actions (for example the file
    // whose bytes `add` stages), so re-capture the whole live view with the warm cache. This
    // also re-checks HEAD, refs, and index bytes one last time.
    let rechecked = if before_view.has_conflicts() {
        repo.capture_conflict_view_with_known(store, &known_cas)?
    } else {
        repo.capture_and_persist_view_with_known(store, &known_cas)?
    };
    if rechecked != plan.before_view {
        let _ = pending_dir.remove_if_exists(ACTIVE_RECORD);
        let _ = pending_dir.remove_if_exists(PLAN_RECORD);
        crate::trace::tx_recover_abort_prepared(plan.actions.len());
        return Err(consistency::retry_error());
    }

    let mut context = TxContext::new(
        &repo.layout(),
        repo.workdir(),
        store,
        policy,
        tx_id,
        repo.object_format(),
        repo.ref_storage(),
    )?;
    apply_actions(&mut context, &mut record, &plan.actions, &mut hook, false)?;
    finalize_locked_transaction(
        repo,
        store,
        &pending_dir,
        &context,
        &mut record,
        plan,
        &known_cas,
        &mut hook,
    )
}

#[allow(clippy::too_many_arguments)]
fn finalize_locked_transaction(
    repo: &LocalRepository,
    store: &RecoveryStore,
    pending_dir: &crate::recovery::disk::Directory,
    context: &TxContext<'_>,
    record: &mut PendingRecord,
    plan: &MutationPlan,
    known_cas: &std::collections::BTreeSet<ContentId>,
    hook: &mut impl FnMut(Failpoint) -> Result<()>,
) -> Result<ContentId> {
    record.phase =
        git2_kernel::journal_fsm::transition_phase(record.phase, PendingPhase::Finalizing)?;
    record.lock_owner = None;
    pending_dir.write_pointer(ACTIVE_RECORD, &record.encode()?)?;
    crate::trace::tx_enter_finalizing(plan.actions.len());
    hook(Failpoint::BeforeFinalize)?;

    let target_has_conflicts = store.read_view(plan.target_view)?.has_conflicts();
    let actual_after = if target_has_conflicts {
        repo.capture_conflict_view_with_known(store, known_cas)?
    } else {
        repo.capture_and_persist_view_with_known(store, known_cas)?
    };
    if actual_after != plan.target_view {
        return Err(Error::CorruptRecovery(format!(
            "post-mutation state hashes to view {actual_after}, expected {}",
            plan.target_view
        )));
    }
    let operation = record.operation();
    let operation_id = store.put_operation(&operation)?;
    crate::trace::tx_write_operation(plan.actions.len());
    hook(Failpoint::AfterOperationWrite)?;
    store.set_head(operation_id)?;
    crate::trace::tx_publish_head(plan.actions.len());
    hook(Failpoint::AfterHeadSelection)?;

    record.phase =
        git2_kernel::journal_fsm::transition_phase(record.phase, PendingPhase::Committed)?;
    pending_dir.write_pointer(ACTIVE_RECORD, &record.encode()?)?;
    crate::trace::tx_mark_committed(plan.actions.len());
    hook(Failpoint::BeforePendingCleanup)?;
    cleanup_pending_state(context, &plan.actions)?;
    crate::trace::tx_cleanup_pending(plan.actions.len());
    Ok(operation_id)
}

/// Idempotently reconcile a pending transaction after interruption or crash.
///
/// # Errors
///
/// Returns an error if the lock is held, pending metadata is corrupt, an unknown lock blocks
/// progress, or live state diverged from both expected before and after outcomes.
pub fn recover(repo: &RecoveryRepository) -> Result<RecoveryOutcome> {
    recover_with_hook(repo, |_| Ok(()))
}

#[doc(hidden)]
#[allow(clippy::too_many_lines)]
pub fn recover_with_hook(
    repo: &RecoveryRepository,
    mut hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<RecoveryOutcome> {
    let store = repo.store();
    let _lock = store.try_lock()?;
    let pending_dir = store.pending_dir()?;
    if !pending_dir.exists(ACTIVE_RECORD)? {
        if pending_dir.exists(DELEGATED_RECORD)? {
            return recover_delegated(repo, store, &pending_dir, &mut hook);
        }
        if pending_dir.exists("migrate")? {
            return Err(Error::PendingTransaction(Box::new(PendingDetails {
                message: "an interrupted sidecar migration marker exists; run `git2 sidecar migrate` to finish cleanup".to_owned(),
                tx_id: None,
                phase: None,
                before_view: None,
                conflict_state: false,
            })));
        }
        cleanup_orphan_pending(store, &pending_dir)?;
        return Ok(RecoveryOutcome::Clean);
    }

    let (mut record, actions) = load_verified_pending(store)?;
    let policy = store.policy()?;
    let mut context = TxContext::new(
        &repo.layout(),
        repo.workdir(),
        store,
        policy,
        record.tx_id,
        record.object_format,
        repo.ref_storage(),
    )?;
    let expected_op_id = record.operation_id()?;
    let current_head = store.head()?;
    let head_rel = if current_head == expected_op_id {
        git2_kernel::journal_fsm::HeadRelation::MatchesExpectedOp
    } else if current_head == record.parent {
        git2_kernel::journal_fsm::HeadRelation::MatchesParent
    } else {
        git2_kernel::journal_fsm::HeadRelation::Diverged
    };
    let decision = git2_kernel::journal_fsm::decide_recovery(record.phase, head_rel, true)?;

    if decision == git2_kernel::journal_fsm::RecoveryDecision::FinalizeCleanupOnly {
        if let Some(owner) = &record.lock_owner {
            release_owned_lock(&context, owner)?;
        }
        cleanup_pending_state(&context, &actions)?;
        crate::trace::tx_recover_cleanup_head(actions.len());
        return Ok(RecoveryOutcome::Finalized {
            operation_id: expected_op_id,
            after_view: record.target_view,
        });
    }
    if let Some(owner) = &record.lock_owner {
        verify_lock_if_present(&context.git_meta, owner)?;
    }

    if decision == git2_kernel::journal_fsm::RecoveryDecision::AbortPrepared {
        let live_repo = LocalRepository::discover_allowing_in_progress(repo.workdir())?;
        let actual_before = live_repo.compute_live_view_readonly(policy)?;
        if actual_before != record.before_view {
            return Err(Error::CorruptRecovery(format!(
                "prepared state hashes to view {actual_before}, expected {}",
                record.before_view
            )));
        }
        cleanup_pending_state(&context, &actions)?;
        crate::trace::tx_recover_abort_prepared(actions.len());
        return Ok(RecoveryOutcome::Aborted {
            before_view: record.before_view,
        });
    }

    let mut noop = |_| Ok(());
    if let Err(error) = apply_actions(&mut context, &mut record, &actions, &mut noop, true) {
        // When the very first action cannot be applied and no view state has changed, the
        // transaction never took effect. Abort cleanly instead of replaying the same failing
        // action on every recovery attempt.
        if record.next_action == 0 {
            if let Some(owner) = &record.lock_owner {
                release_owned_lock(&context, owner)?;
            }
            let live_repo = LocalRepository::discover_allowing_in_progress(repo.workdir())?;
            if live_repo.compute_live_view_readonly(policy)? == record.before_view {
                cleanup_pending_state(&context, &actions)?;
                crate::trace::tx_recover_abort_unapplied(actions.len());
                return Ok(RecoveryOutcome::Aborted {
                    before_view: record.before_view,
                });
            }
        }
        return Err(error);
    }

    if record.phase != PendingPhase::Finalizing {
        crate::trace::tx_enter_finalizing(actions.len());
    }
    record.phase =
        git2_kernel::journal_fsm::transition_phase(record.phase, PendingPhase::Finalizing)?;
    record.lock_owner = None;
    pending_dir.write_pointer(ACTIVE_RECORD, &record.encode()?)?;

    let live_repo = LocalRepository::discover_allowing_in_progress(repo.workdir())?;
    let actual_after = if store.read_view(record.target_view)?.has_conflicts() {
        live_repo.capture_conflict_view(store)?
    } else {
        live_repo.capture_and_persist_view(store)?
    };
    if actual_after != record.target_view {
        return Err(Error::CorruptRecovery(format!(
            "recovered state hashes to view {actual_after}, expected {}",
            record.target_view
        )));
    }
    let operation_id = store.put_operation(&record.operation())?;
    crate::trace::tx_write_operation(actions.len());
    hook(Failpoint::RecoverAfterOperationWrite)?;
    store.set_head(operation_id)?;
    crate::trace::tx_publish_head(actions.len());
    hook(Failpoint::RecoverAfterHeadSelection)?;

    record.phase =
        git2_kernel::journal_fsm::transition_phase(record.phase, PendingPhase::Committed)?;
    pending_dir.write_pointer(ACTIVE_RECORD, &record.encode()?)?;
    crate::trace::tx_mark_committed(actions.len());
    cleanup_pending_state(&context, &actions)?;
    crate::trace::tx_cleanup_pending(actions.len());
    Ok(RecoveryOutcome::Finalized {
        operation_id,
        after_view: record.target_view,
    })
}

/// Roll back an un-selected pending transaction back to its durable `before_view`.
///
/// # Errors
///
/// Returns an error if the transaction already moved recovery `HEAD`, a foreign lock exists,
/// live state diverged from both expected outcomes, or restoration fails.
pub fn rollback(repo: &RecoveryRepository) -> Result<RecoveryOutcome> {
    rollback_with(repo, false)
}

/// Roll back an explicit `--abort` while keeping untracked files the user created.
pub(crate) fn rollback_preserving_untracked(repo: &RecoveryRepository) -> Result<RecoveryOutcome> {
    rollback_with(repo, true)
}

fn rollback_with(repo: &RecoveryRepository, preserve_untracked: bool) -> Result<RecoveryOutcome> {
    let store = repo.store();
    let _lock = store.try_lock()?;
    let pending_dir = store.pending_dir()?;
    if !pending_dir.exists(ACTIVE_RECORD)? {
        if pending_dir.exists(DELEGATED_RECORD)? {
            return rollback_delegated(repo, store, &pending_dir, preserve_untracked);
        }
        cleanup_orphan_pending(store, &pending_dir)?;
        return Ok(RecoveryOutcome::Clean);
    }

    let (record, actions) = load_verified_pending(store)?;
    let policy = store.policy()?;
    let context = TxContext::new(
        &repo.layout(),
        repo.workdir(),
        store,
        policy,
        record.tx_id,
        record.object_format,
        repo.ref_storage(),
    )?;
    let expected_op_id = record.operation_id()?;
    let current_head = store.head()?;
    let head_rel = if current_head == expected_op_id {
        git2_kernel::journal_fsm::HeadRelation::MatchesExpectedOp
    } else if current_head == record.parent {
        git2_kernel::journal_fsm::HeadRelation::MatchesParent
    } else {
        git2_kernel::journal_fsm::HeadRelation::Diverged
    };
    let rb_decision = git2_kernel::journal_fsm::decide_rollback(record.phase, head_rel, true)?;
    if rb_decision == git2_kernel::journal_fsm::RollbackDecision::AbortPrepared {
        let live_repo = LocalRepository::discover_allowing_in_progress(repo.workdir())?;
        let actual_before = live_repo.compute_live_view_readonly(policy)?;
        if actual_before != record.before_view {
            return Err(Error::CorruptRecovery(format!(
                "prepared state hashes to view {actual_before}, expected {}",
                record.before_view
            )));
        }
        cleanup_pending_state(&context, &actions)?;
        crate::trace::tx_rollback_finish(actions.len());
        return Ok(RecoveryOutcome::RolledBack {
            before_view: record.before_view,
            rescue_view: None,
        });
    }
    if let Some(owner) = &record.lock_owner {
        release_owned_lock(&context, owner)?;
    }
    cleanup_worktree_temps(&context, &actions)?;

    let phase_str = record.phase.trace_name();
    if !actions.is_empty() {
        let last = record.next_action.min(actions.len() - 1);
        for (idx, action) in actions.iter().enumerate().take(last + 1).rev() {
            if !action_completed(&context, &record, idx, action)? {
                continue;
            }
            rollback_action(&context, idx, action)?;
            crate::trace::tx_rollback_reverse(phase_str, record.next_action, actions.len());
        }
    }

    let live_repo = LocalRepository::discover_allowing_in_progress(repo.workdir())?;
    let actual_before = if store.read_view(record.before_view)?.has_conflicts() {
        live_repo.capture_conflict_view(store)?
    } else {
        live_repo.capture_and_persist_view(store)?
    };
    if actual_before != record.before_view {
        return Err(Error::CorruptRecovery(format!(
            "rolled-back state hashes to view {actual_before}, expected {}",
            record.before_view
        )));
    }
    cleanup_pending_state(&context, &actions)?;
    crate::trace::tx_rollback_finish(actions.len());
    Ok(RecoveryOutcome::RolledBack {
        before_view: record.before_view,
        rescue_view: None,
    })
}

struct TxContext<'a> {
    git_dir: PathBuf,
    common_dir: PathBuf,
    object_format: ObjectFormat,
    ref_storage: crate::recovery::RefStorage,
    store: &'a RecoveryStore,
    policy: CapturePolicy,
    tx_id: ContentId,
    git_meta: CheckedRoot,
    worktree: CheckedRoot,
    objects: Option<ObjectStore>,
    reader: Option<BoundedReader>,
}

impl<'a> TxContext<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        layout: &GitLayout,
        workdir: &Path,
        store: &'a RecoveryStore,
        policy: CapturePolicy,
        tx_id: ContentId,
        object_format: ObjectFormat,
        ref_storage: crate::recovery::RefStorage,
    ) -> Result<Self> {
        Ok(Self {
            git_dir: layout.git_dir().to_path_buf(),
            common_dir: layout.common_dir().to_path_buf(),
            object_format,
            ref_storage,
            store,
            policy,
            tx_id,
            git_meta: layout.meta_root()?,
            worktree: CheckedRoot::open(workdir)?,
            objects: None,
            reader: None,
        })
    }

    fn object_store_and_reader(&mut self) -> Result<(&ObjectStore, &mut BoundedReader)> {
        if self.objects.is_none() {
            let objects = ObjectStore::open(&self.git_dir)?;
            let reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
            self.objects = Some(objects);
            self.reader = Some(reader);
        }
        Ok((
            self.objects.as_ref().expect("initialized above"),
            self.reader.as_mut().expect("initialized above"),
        ))
    }
}

pub(super) fn publish_external_if_needed(
    store: &RecoveryStore,
    observed_head: ContentId,
    live_view: ContentId,
) -> Result<ContentId> {
    let current_view = store.current_view()?;
    if live_view == current_view {
        return Ok(observed_head);
    }
    let ext = Operation {
        parent: Some(observed_head),
        before: current_view,
        after: live_view,
        kind: OperationKind::ExternalGit,
        timestamp_seconds: current_timestamp_seconds(),
        message: None,
    };
    let ext_id = store.put_operation(&ext)?;
    store.set_head(ext_id)?;
    Ok(ext_id)
}

/// Refuse to move or delete a branch that `HEAD` holds in another worktree of this repository.
pub(crate) fn ensure_no_other_worktree_branch(
    layout: &GitLayout,
    format: ObjectFormat,
    ref_storage: crate::recovery::RefStorage,
    actions: &[Action],
) -> Result<()> {
    let mut targets: Vec<BString> = Vec::new();
    for action in actions {
        match action {
            Action::WriteRef { name, .. } | Action::RemoveRef { name, .. } => {
                if name.starts_with(b"refs/heads/") {
                    targets.push(name.clone());
                }
            }
            Action::WriteHead { target, .. } => {
                let trimmed = crate::reset::trim_newline(target.as_slice());
                if let Some(branch) = trimmed.strip_prefix(b"ref: ")
                    && branch.starts_with(b"refs/heads/")
                {
                    targets.push(BString::from(branch.to_vec()));
                }
            }
            Action::WritePackedRefs {
                expected_before,
                target,
            } => {
                // A packed-only branch can be deleted, renamed, or rewound without any
                // WriteRef/RemoveRef action, so diff the packed buffers as well.
                targets.extend(crate::refs::packed_refs_changed_heads(
                    expected_before.as_deref().map(std::vec::Vec::as_slice),
                    target.as_deref().map(std::vec::Vec::as_slice),
                    format,
                )?);
            }
            _ => {}
        }
    }
    if !targets.is_empty()
        && let Some(name) = layout
            .other_worktree_heads(ref_storage)?
            .iter()
            .find(|head| targets.contains(head))
    {
        return Err(Error::UnsupportedRepository(format!(
            "branch {} is checked out in another worktree",
            escape_path_bytes(name.as_slice())
        )));
    }
    Ok(())
}

fn validate_plan_inputs(
    store: &RecoveryStore,
    format: ObjectFormat,
    actions: &[Action],
) -> Result<()> {
    for action in actions {
        match action {
            Action::RehydrateObject { oid, content } => {
                verify_retained_object(store, *oid, *content)?;
            }
            Action::WriteWorktreeEntry { path, .. } | Action::RemoveWorktreeEntry { path, .. } => {
                // Path safety is checked here; CAS payloads are verified once before
                // the transaction is prepared (restore::verify_target_view) and again
                // incrementally by the streaming writer before publication.
                checked_split(path.as_slice())?;
            }
            Action::EnsureDir { path, .. } | Action::RemoveEmptyDir { path, .. } => {
                checked_split(path.as_slice())?;
            }
            Action::WriteIndex {
                expected_before,
                target,
            } => {
                if let Some(before) = expected_before {
                    store.read_content(*before)?;
                }
                store.read_content(*target)?;
            }
            Action::RemoveIndex { expected_before } => {
                store.read_content(*expected_before)?;
            }
            Action::WriteRef { name, .. } | Action::RemoveRef { name, .. } => {
                validate_ref_name(name.as_slice())?;
            }
            Action::WritePackedRefs { .. } | Action::WriteHead { .. } => {}
            Action::WriteShallow {
                expected_before,
                target,
            } => {
                if let Some(before) = expected_before {
                    crate::shallow::parse_shallow_bytes(before.as_slice(), format)?;
                }
                if let Some(after) = target {
                    crate::shallow::parse_shallow_bytes(after.as_slice(), format)?;
                }
            }
            Action::WritePseudoFile { path, .. } => {
                validate_pseudo_file_path(path.as_slice())?;
            }
            Action::AppendReflog {
                path,
                line,
                move_from,
            } => crate::reflog::validate_action(
                path.as_slice(),
                line.as_slice(),
                move_from.as_ref().map(|from| from.as_slice()),
            )?,
            Action::RemoveReflog { path } => {
                crate::reflog::validate_path(path.as_slice())?;
            }
        }
    }
    Ok(())
}

/// Verify a retained Git object by hashing its canonical bytes incrementally.
fn verify_retained_object(store: &RecoveryStore, oid: GitOid, content: ContentId) -> Result<()> {
    let mut reader = store.content_reader(content, MAX_OBJECT_BYTES + 32)?;
    let mut hasher = ObjectHasher::new(oid.format());
    let mut chunk = vec![0_u8; 64 * 1024];
    loop {
        let read = reader.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        hasher.update(&chunk[..read]);
    }
    let actual = hasher.finish();
    if actual != oid {
        return Err(Error::CorruptRecovery(format!(
            "retained object {content} hashes to {actual}, expected {oid}"
        )));
    }
    Ok(())
}

fn validate_ref_name(name: &[u8]) -> Result<()> {
    checked_split(name)?;
    // The stash reflog is captured verbatim in views under this one reserved name and is
    // written to `.git/logs/refs/stash` with the same staged-lock discipline as a ref.
    if name == b"logs/refs/stash" || crate::refs::is_pseudo_ref(name) {
        return Ok(());
    }
    if !name.starts_with(b"refs/") {
        return Err(Error::UnsupportedRepository(format!(
            "ref {:?} must start with refs/",
            BString::from(name)
        )));
    }
    gix::validate::reference::name(name.as_bstr())
        .map_err(|error| Error::UnsupportedRepository(format!("invalid ref name: {error}")))?;
    Ok(())
}

fn load_verified_pending(store: &RecoveryStore) -> Result<(PendingRecord, Vec<Action>)> {
    let dir = store.pending_dir()?;
    let record = PendingRecord::decode(&dir.read(ACTIVE_RECORD, MAX_OPERATION_BYTES)?)?;
    let plan_bytes = dir.read(PLAN_RECORD, MAX_VIEW_BYTES).map_err(|error| {
        if matches!(&error, Error::Io(cause) if cause.kind() == std::io::ErrorKind::NotFound) {
            Error::CorruptRecovery("pending transaction is missing its plan record".to_owned())
        } else {
            error
        }
    })?;
    if ContentId::for_bytes(&plan_bytes) != record.plan_id {
        return Err(Error::CorruptRecovery(
            "pending plan does not match the active pending transaction".to_owned(),
        ));
    }
    let actions = decode_plan(&plan_bytes)?;
    if record.next_action > actions.len() {
        return Err(Error::CorruptRecovery(
            "pending action index exceeds total plan actions".to_owned(),
        ));
    }
    store.read_operation(record.parent)?;
    store.read_view(record.before_view)?;
    if record.target_view != record.before_view {
        store.read_view(record.target_view)?;
    }
    Ok((record, actions))
}

fn apply_actions(
    ctx: &mut TxContext<'_>,
    record: &mut PendingRecord,
    actions: &[Action],
    hook: &mut impl FnMut(Failpoint) -> Result<()>,
    resuming: bool,
) -> Result<()> {
    let pending_dir = ctx.store.pending_dir()?;
    let start = if record
        .lock_owner
        .as_ref()
        .is_some_and(|o| o.action_index < record.next_action)
    {
        return Err(Error::CorruptRecovery(
            "pending lock owner precedes next action cursor".to_owned(),
        ));
    } else {
        record.next_action
    };

    if !resuming && !actions.is_empty() && record.phase == PendingPhase::Prepared {
        crate::trace::tx_enter_applying(actions.len());
    }

    for (idx, action) in actions.iter().enumerate().skip(start) {
        if let Some(meta) = metadata_spec(ctx.store, action)? {
            apply_locked_metadata(ctx, record, &pending_dir, idx, &meta, hook)?;
        } else {
            record.phase = PendingPhase::Applying;
            record.next_action = idx;
            record.lock_owner = None;
            pending_dir.write_pointer(ACTIVE_RECORD, &record.encode()?)?;
            hook(Failpoint::BeforeAction(idx))?;
            // Only the action the pending cursor still points at can have been attempted
            // before the crash. Later actions are fresh even during recovery, so a reflog
            // append must not skip a byte-identical line left by an earlier operation.
            apply_unlocked_action(ctx, idx, action, resuming && idx == start)?;
        }
        record.phase = PendingPhase::Applying;
        record.next_action = idx + 1;
        record.lock_owner = None;
        pending_dir.write_pointer(ACTIVE_RECORD, &record.encode()?)?;
        crate::trace::tx_apply_step(idx + 1, actions.len());
        hook(Failpoint::AfterAction(idx))?;
    }
    Ok(())
}

struct MetadataActionSpec {
    rel_path: BString,
    lock_rel_path: BString,
    create_parents: bool,
    is_pseudo_file: bool,
    expected_before: Option<Vec<u8>>,
    target: Option<Vec<u8>>,
}

/// Validate that a relative metadata path targets an allowlisted pseudo-state file inside `git_dir`.
pub(crate) fn validate_pseudo_file_path(path: &[u8]) -> Result<()> {
    if path.is_empty()
        || path.starts_with(b"/")
        || path.ends_with(b"/")
        || path.ends_with(b".lock")
        || path.contains(&0)
    {
        return Err(Error::CorruptRecovery(format!(
            "invalid pseudo-state path {:?}",
            BString::from(path)
        )));
    }
    let parts: Vec<&[u8]> = path.split(|&b| b == b'/').collect();
    for &part in &parts {
        if part.is_empty() || part == b"." || part == b".." || part.eq_ignore_ascii_case(b".git") {
            return Err(Error::CorruptRecovery(format!(
                "unsafe pseudo-state path component {:?}",
                BString::from(path)
            )));
        }
    }
    let allowed = match parts.as_slice() {
        [single] => {
            matches!(
                *single,
                b"MERGE_HEAD"
                    | b"MERGE_MSG"
                    | b"MERGE_MODE"
                    | b"SQUASH_MSG"
                    | b"AUTO_MERGE"
                    | b"CHERRY_PICK_HEAD"
                    | b"REVERT_HEAD"
                    | b"ORIG_HEAD"
            ) || (single.starts_with(b"BISECT_") && *single != b"BISECT_HEAD")
        }
        [dir, ..] => *dir == b"rebase-apply" || *dir == b"rebase-merge" || *dir == b"sequencer",
        [] => false,
    };
    if !allowed {
        return Err(Error::CorruptRecovery(format!(
            "pseudo-state path {:?} is outside allowlist",
            BString::from(path)
        )));
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn metadata_spec(store: &RecoveryStore, action: &Action) -> Result<Option<MetadataActionSpec>> {
    let spec = match action {
        Action::WriteIndex {
            expected_before,
            target,
        } => MetadataActionSpec {
            rel_path: BString::from(b"index".to_vec()),
            lock_rel_path: BString::from(b"index.lock".to_vec()),
            create_parents: false,
            is_pseudo_file: false,
            expected_before: expected_before
                .map(|id| store.read_content(id))
                .transpose()?,
            target: Some(store.read_content(*target)?),
        },
        Action::RemoveIndex { expected_before } => MetadataActionSpec {
            rel_path: BString::from(b"index".to_vec()),
            lock_rel_path: BString::from(b"index.lock".to_vec()),
            create_parents: false,
            is_pseudo_file: false,
            expected_before: Some(store.read_content(*expected_before)?),
            target: None,
        },
        Action::WriteRef {
            name,
            expected_before,
            target,
        } => {
            validate_ref_name(name.as_slice())?;
            let mut lock_rel = name.clone();
            lock_rel.extend_from_slice(b".lock");
            MetadataActionSpec {
                rel_path: name.clone(),
                lock_rel_path: lock_rel,
                create_parents: true,
                is_pseudo_file: false,
                expected_before: expected_before.as_ref().map(|b| b.to_vec()),
                target: Some(target.to_vec()),
            }
        }
        Action::RemoveRef {
            name,
            expected_before,
        } => {
            validate_ref_name(name.as_slice())?;
            let mut lock_rel = name.clone();
            lock_rel.extend_from_slice(b".lock");
            MetadataActionSpec {
                rel_path: name.clone(),
                lock_rel_path: lock_rel,
                create_parents: false,
                is_pseudo_file: false,
                expected_before: Some(expected_before.to_vec()),
                target: None,
            }
        }
        Action::WritePackedRefs {
            expected_before,
            target,
        } => MetadataActionSpec {
            rel_path: BString::from(b"packed-refs".to_vec()),
            lock_rel_path: BString::from(b"packed-refs.lock".to_vec()),
            create_parents: false,
            is_pseudo_file: false,
            expected_before: expected_before.as_ref().map(|b| b.to_vec()),
            target: target.as_ref().map(|b| b.to_vec()),
        },
        Action::WriteHead {
            expected_before,
            target,
        } => MetadataActionSpec {
            rel_path: BString::from(b"HEAD".to_vec()),
            lock_rel_path: BString::from(b"HEAD.lock".to_vec()),
            create_parents: false,
            is_pseudo_file: false,
            expected_before: Some(expected_before.to_vec()),
            target: Some(target.to_vec()),
        },
        Action::WriteShallow {
            expected_before,
            target,
        } => MetadataActionSpec {
            rel_path: BString::from(b"shallow".to_vec()),
            lock_rel_path: BString::from(b"shallow.lock".to_vec()),
            create_parents: false,
            is_pseudo_file: false,
            expected_before: expected_before.as_ref().map(|b| b.to_vec()),
            target: target.as_ref().map(|b| b.to_vec()),
        },
        Action::WritePseudoFile {
            path,
            expected_before,
            target,
        } => {
            validate_pseudo_file_path(path.as_slice())?;
            let mut lock_rel = path.clone();
            lock_rel.extend_from_slice(b".lock");
            MetadataActionSpec {
                rel_path: path.clone(),
                lock_rel_path: lock_rel,
                create_parents: target.is_some(),
                is_pseudo_file: true,
                expected_before: expected_before.as_ref().map(|b| b.to_vec()),
                target: target.as_ref().map(|b| b.to_vec()),
            }
        }
        _ => return Ok(None),
    };
    Ok(Some(spec))
}

fn is_reftable_metadata(ctx: &TxContext<'_>, spec: &MetadataActionSpec) -> bool {
    !spec.is_pseudo_file
        && ctx.ref_storage == crate::recovery::RefStorage::Reftable
        && (spec.rel_path == b"HEAD"
            || spec.rel_path.starts_with(b"refs/")
            || spec.rel_path.starts_with(b"logs/")
            || crate::refs::is_pseudo_ref(spec.rel_path.as_slice()))
}

fn reftable_logical_value(ctx: &TxContext<'_>, path: &[u8]) -> Result<Option<Vec<u8>>> {
    let stack = crate::reftable::read_stack_scoped(&ctx.git_dir, &ctx.common_dir)?;
    if path == b"HEAD" {
        return Ok(crate::reftable::synthesize_head(&stack).map(|bytes| bytes.to_vec()));
    }
    if let Some(refname) = path.strip_prefix(b"logs/") {
        return Ok(crate::reftable::synthesize_log(&stack, refname).map(|bytes| bytes.to_vec()));
    }
    Ok(stack
        .refs
        .get(path)
        .map(|value| crate::reftable::synthesize_ref_value(value).to_vec()))
}

fn parse_reftable_ref_value(
    bytes: &[u8],
    format: ObjectFormat,
) -> Result<crate::reftable::RefValue> {
    let trimmed = crate::reset::trim_newline(bytes);
    if let Some(target) = trimmed.strip_prefix(b"ref: ") {
        return Ok(crate::reftable::RefValue::Symref(BString::from(target)));
    }
    Ok(crate::reftable::RefValue::Oid {
        oid: GitOid::from_hex_for(trimmed, format)?,
        peeled: None,
    })
}

fn apply_reftable_values(
    ctx: &TxContext<'_>,
    path: &[u8],
    expected_before: Option<&[u8]>,
    target: Option<&[u8]>,
) -> Result<()> {
    let actual = reftable_logical_value(ctx, path)?;
    if actual.as_deref() == target {
        return Ok(());
    }
    if actual.as_deref() != expected_before {
        return Err(divergence_error(path));
    }
    if path == b"packed-refs" {
        return Err(Error::CorruptRecovery(
            "a reftable repository cannot write packed-refs".to_owned(),
        ));
    }
    let format = ctx.object_format;
    if let Some(refname) = path.strip_prefix(b"logs/") {
        let desired = match target {
            None => Vec::new(),
            Some(bytes) => parse_reftable_log(bytes)?,
        };
        let stack = crate::reftable::read_stack_scoped(&ctx.git_dir, &ctx.common_dir)?;
        let mut logs = Vec::new();
        if let Some(entries) = stack.logs.get(refname) {
            for entry in entries {
                logs.push(crate::reftable::LogRecord {
                    refname: BString::from(refname),
                    update_index: entry.update_index,
                    value: crate::reftable::LogValue::Deletion,
                });
            }
        }
        for value in desired {
            logs.push(crate::reftable::LogRecord {
                refname: BString::from(refname),
                update_index: 0,
                value,
            });
        }
        if logs.is_empty() {
            return Ok(());
        }
        let expected = [(BString::from(path), expected_before.map(BString::from))];
        crate::reftable::append_updates_scoped(
            &ctx.git_dir,
            &ctx.common_dir,
            format,
            &expected,
            &[],
            &logs,
        )?;
        return Ok(());
    }
    let value = target
        .map(|bytes| parse_reftable_ref_value(bytes, format))
        .transpose()?;
    let expected = [(BString::from(path), expected_before.map(BString::from))];
    crate::reftable::append_updates_scoped(
        &ctx.git_dir,
        &ctx.common_dir,
        format,
        &expected,
        &[crate::reftable::RefUpdate {
            name: BString::from(path),
            value,
        }],
        &[],
    )?;
    Ok(())
}

fn parse_reftable_log(bytes: &[u8]) -> Result<Vec<crate::reftable::LogValue>> {
    let mut values = Vec::new();
    let mut offset = 0;
    while offset < bytes.len() {
        let relative_end = bytes[offset..]
            .iter()
            .position(|&byte| byte == b'\n')
            .ok_or_else(|| {
                Error::CorruptRecovery(
                    "reflog bytes restored from a view end with an incomplete line".to_owned(),
                )
            })?;
        let end = offset + relative_end;
        values.push(crate::reftable::parse_reflog_line(&bytes[offset..=end])?);
        offset = end + 1;
    }
    Ok(values)
}

fn apply_reftable_metadata(
    ctx: &TxContext<'_>,
    record: &mut PendingRecord,
    idx: usize,
    spec: &MetadataActionSpec,
    hook: &mut impl FnMut(Failpoint) -> Result<()>,
) -> Result<()> {
    let actual = reftable_logical_value(ctx, spec.rel_path.as_slice())?;
    if actual.as_deref() == spec.target.as_deref() {
        if let Some(owner) = record.lock_owner.clone()
            && owner.action_index == idx
        {
            record.lock_owner = None;
            ctx.store
                .pending_dir()?
                .remove_if_exists(stage_name_str(&owner.stage_name)?)?;
        }
        return Ok(());
    }
    if actual.as_deref() != spec.expected_before.as_deref() {
        return Err(divergence_error(spec.rel_path.as_slice()));
    }
    record.phase = PendingPhase::Applying;
    record.next_action = idx;
    record.lock_owner = None;
    ctx.store
        .pending_dir()?
        .write_pointer(ACTIVE_RECORD, &record.encode()?)?;
    hook(Failpoint::BeforeLockPublish(idx))?;
    apply_reftable_values(
        ctx,
        spec.rel_path.as_slice(),
        spec.expected_before.as_deref(),
        spec.target.as_deref(),
    )?;
    hook(Failpoint::AfterLockPublish(idx))?;
    Ok(())
}

fn apply_locked_metadata(
    ctx: &TxContext<'_>,
    record: &mut PendingRecord,
    pending_dir: &crate::recovery::disk::Directory,
    idx: usize,
    spec: &MetadataActionSpec,
    hook: &mut impl FnMut(Failpoint) -> Result<()>,
) -> Result<()> {
    if spec.rel_path == b"packed-refs" && ctx.ref_storage == crate::recovery::RefStorage::Reftable {
        return Err(Error::CorruptRecovery(
            "a reftable repository cannot write packed-refs".to_owned(),
        ));
    }
    if is_reftable_metadata(ctx, spec) {
        return apply_reftable_metadata(ctx, record, idx, spec, hook);
    }
    let git_meta = &ctx.git_meta;
    let actual = git_meta.read_file_raw(spec.rel_path.as_slice(), MAX_CAS_BYTES as u64)?;
    let resumed_owner = record
        .lock_owner
        .clone()
        .filter(|owner| owner.action_index == idx);

    if let Some(owner) = resumed_owner {
        if owner.lock_rel_path != spec.lock_rel_path {
            return Err(Error::CorruptRecovery(
                "pending lock owner path disagrees with plan action".to_owned(),
            ));
        }
        let stage_name = stage_name_str(&owner.stage_name)?;
        if let Some((dev, ino)) = git_meta.stat_regular_dev_ino(owner.lock_rel_path.as_slice())? {
            if (dev, ino) != (owner.dev, owner.ino) {
                return Err(foreign_lock_error(owner.lock_rel_path.as_slice()));
            }
            if actual == spec.target {
                let (parent, lock_leaf) =
                    git_meta.open_parent_dir(owner.lock_rel_path.as_slice(), false)?;
                let _ = unlinkat(
                    parent.as_fd(),
                    OsStr::from_bytes(&lock_leaf),
                    AtFlags::empty(),
                );
                fsync(parent.as_fd()).map_err(std::io::Error::from)?;
                pending_dir.remove_if_exists(stage_name)?;
                return Ok(());
            }
            if actual != spec.expected_before {
                return Err(divergence_error(spec.rel_path.as_slice()));
            }
            commit_locked_metadata(git_meta, spec)?;
            pending_dir.remove_if_exists(stage_name)?;
            return Ok(());
        }
    }

    if actual == spec.target {
        if let Some(owner) = &record.lock_owner
            && owner.action_index == idx
        {
            pending_dir.remove_if_exists(stage_name_str(&owner.stage_name)?)?;
        }
        return Ok(());
    }
    if actual != spec.expected_before {
        return Err(divergence_error(spec.rel_path.as_slice()));
    }

    let stage_name = stage_file_name(ctx.tx_id, idx);
    let stage_bytes = spec.target.as_deref().unwrap_or(&[]);
    let (dev, ino) = pending_dir.create_stage_file(&stage_name, stage_bytes)?;
    record.phase = PendingPhase::Applying;
    record.next_action = idx;
    record.lock_owner = Some(LockOwner {
        action_index: idx,
        dev,
        ino,
        lock_rel_path: spec.lock_rel_path.clone(),
        stage_name: BString::from(stage_name.as_str()),
    });
    pending_dir.write_pointer(ACTIVE_RECORD, &record.encode()?)?;
    hook(Failpoint::BeforeLockPublish(idx))?;

    let (parent, lock_leaf) =
        git_meta.open_parent_dir(spec.lock_rel_path.as_slice(), spec.create_parents)?;
    let linked = pending_dir.link_to(&stage_name, parent.as_fd(), OsStr::from_bytes(&lock_leaf))?;
    if !linked {
        let existing = git_meta.stat_regular_dev_ino(spec.lock_rel_path.as_slice())?;
        if existing != Some((dev, ino)) {
            let _ = pending_dir.remove_if_exists(&stage_name);
            return Err(foreign_lock_error(spec.lock_rel_path.as_slice()));
        }
    }
    fsync(parent.as_fd()).map_err(std::io::Error::from)?;
    hook(Failpoint::AfterLockPublish(idx))?;

    let rechecked = git_meta.read_file_raw(spec.rel_path.as_slice(), MAX_CAS_BYTES as u64)?;
    if rechecked != spec.expected_before {
        if git_meta.stat_regular_dev_ino(spec.lock_rel_path.as_slice())? == Some((dev, ino)) {
            let _ = unlinkat(
                parent.as_fd(),
                OsStr::from_bytes(&lock_leaf),
                AtFlags::empty(),
            );
            let _ = fsync(parent.as_fd());
        }
        let _ = pending_dir.remove_if_exists(&stage_name);
        return Err(divergence_error(spec.rel_path.as_slice()));
    }

    commit_locked_metadata(git_meta, spec)?;
    pending_dir.remove_if_exists(&stage_name)?;
    Ok(())
}

fn commit_locked_metadata(git_meta: &CheckedRoot, spec: &MetadataActionSpec) -> Result<()> {
    let (parent, target_leaf) =
        git_meta.open_parent_dir(spec.rel_path.as_slice(), spec.create_parents)?;
    let (_, lock_leaf) = git_meta.open_parent_dir(spec.lock_rel_path.as_slice(), false)?;
    let target_os = OsStr::from_bytes(&target_leaf);
    let lock_os = OsStr::from_bytes(&lock_leaf);
    if spec.target.is_some() {
        renameat(parent.as_fd(), lock_os, parent.as_fd(), target_os)
            .map_err(std::io::Error::from)?;
        fsync(parent.as_fd()).map_err(std::io::Error::from)?;
    } else {
        match unlinkat(parent.as_fd(), target_os, AtFlags::empty()) {
            Ok(()) | Err(rustix::io::Errno::NOENT) => {}
            Err(error) => return Err(std::io::Error::from(error).into()),
        }
        fsync(parent.as_fd()).map_err(std::io::Error::from)?;
        match unlinkat(parent.as_fd(), lock_os, AtFlags::empty()) {
            Ok(()) | Err(rustix::io::Errno::NOENT) => {}
            Err(error) => return Err(std::io::Error::from(error).into()),
        }
        fsync(parent.as_fd()).map_err(std::io::Error::from)?;
        if spec.rel_path.starts_with(b"refs/") {
            prune_empty_ref_ancestors(git_meta, spec.rel_path.as_slice())?;
        } else if spec.is_pseudo_file {
            prune_empty_pseudo_ancestors(git_meta, spec.rel_path.as_slice())?;
        }
    }
    Ok(())
}

fn prune_empty_pseudo_ancestors(git_meta: &CheckedRoot, pseudo_path: &[u8]) -> Result<()> {
    let mut current = pseudo_path;
    while let Some(slash) = current.rfind_byte(b'/') {
        current = &current[..slash];
        if current.is_empty() {
            break;
        }
        match git_meta.remove_empty_dir(current) {
            Ok(()) => {}
            Err(Error::Io(error))
                if error.kind() == std::io::ErrorKind::DirectoryNotEmpty
                    || error.raw_os_error() == Some(Errno::NOTEMPTY.raw_os_error())
                    || error.raw_os_error() == Some(Errno::EXIST.raw_os_error()) =>
            {
                break;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn prune_empty_ref_ancestors(git_meta: &CheckedRoot, ref_path: &[u8]) -> Result<()> {
    let mut current = ref_path;
    while let Some(slash) = current.rfind_byte(b'/') {
        current = &current[..slash];
        if current == b"refs" || current == b"refs/heads" || current == b"refs/tags" {
            break;
        }
        match git_meta.remove_empty_dir(current) {
            Ok(()) => {}
            Err(Error::Io(error))
                if error.kind() == std::io::ErrorKind::DirectoryNotEmpty
                    || error.raw_os_error() == Some(Errno::NOTEMPTY.raw_os_error())
                    || error.raw_os_error() == Some(Errno::EXIST.raw_os_error()) =>
            {
                break;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn reftable_refname_from_log(path: &[u8]) -> Result<&[u8]> {
    path.strip_prefix(b"logs/").ok_or_else(|| {
        Error::CorruptRecovery(format!("invalid reflog path {:?}", BString::from(path)))
    })
}

fn reftable_newest_log_matches(
    ctx: &TxContext<'_>,
    refname: &[u8],
    value: &crate::reftable::LogValue,
) -> Result<bool> {
    let stack = crate::reftable::read_stack_scoped(&ctx.git_dir, &ctx.common_dir)?;
    Ok(stack
        .logs
        .get(refname)
        .and_then(|entries| entries.first())
        .is_some_and(|entry| entry.value == *value))
}

fn apply_reftable_append_reflog(
    ctx: &TxContext<'_>,
    path: &[u8],
    line: &[u8],
    move_from: Option<&[u8]>,
    replay: bool,
) -> Result<()> {
    let destination = reftable_refname_from_log(path)?;
    let value = crate::reftable::parse_reflog_line(line)?;
    let mut logs = Vec::new();
    let mut target = destination;
    let mut rename = false;
    if let Some(source) = move_from {
        let source = reftable_refname_from_log(source)?;
        // Mirror the files backend: a D/F rename leaves the old log in place and appends there.
        if destination.len() > source.len()
            && destination.starts_with(source)
            && destination[source.len()] == b'/'
        {
            target = source;
        } else {
            rename = true;
            let stack = crate::reftable::read_stack_scoped(&ctx.git_dir, &ctx.common_dir)?;
            if let Some(entries) = stack.logs.get(source) {
                for entry in entries {
                    if !matches!(entry.value, crate::reftable::LogValue::Update { .. }) {
                        continue;
                    }
                    logs.push(crate::reftable::LogRecord {
                        refname: BString::from(source),
                        update_index: entry.update_index,
                        value: crate::reftable::LogValue::Deletion,
                    });
                    logs.push(crate::reftable::LogRecord {
                        refname: BString::from(destination),
                        update_index: entry.update_index,
                        value: entry.value.clone(),
                    });
                }
            }
        }
    }
    if rename {
        // Git encodes a rename as a zero-new-oid deletion followed by a zero-old-oid creation,
        // both under the new name, so `@{N}` numbering matches the files backend.
        let (deletion, creation) = rename_log_values(&value)?;
        if replay && reftable_newest_log_matches(ctx, target, &creation)? {
            return Ok(());
        }
        logs.push(crate::reftable::LogRecord {
            refname: BString::from(target),
            update_index: 0,
            value: deletion,
        });
        logs.push(crate::reftable::LogRecord {
            refname: BString::from(target),
            update_index: 0,
            value: creation,
        });
    } else {
        if replay && reftable_newest_log_matches(ctx, target, &value)? {
            return Ok(());
        }
        logs.push(crate::reftable::LogRecord {
            refname: BString::from(target),
            update_index: 0,
            value,
        });
    }
    let target_path = if target == destination {
        path
    } else {
        move_from.unwrap_or(path)
    };
    let mut expected = vec![(
        BString::from(target_path),
        reftable_logical_value(ctx, target_path)?.map(BString::from),
    )];
    if let Some(source) = move_from
        && source != target_path
    {
        expected.push((
            BString::from(source),
            reftable_logical_value(ctx, source)?.map(BString::from),
        ));
    }
    crate::reftable::append_updates_scoped(
        &ctx.git_dir,
        &ctx.common_dir,
        ctx.object_format,
        &expected,
        &[],
        &logs,
    )?;
    Ok(())
}

/// Turn a files-format rename line into Git's reftable deletion/creation pair.
fn rename_log_values(
    value: &crate::reftable::LogValue,
) -> Result<(crate::reftable::LogValue, crate::reftable::LogValue)> {
    let crate::reftable::LogValue::Update {
        old_oid,
        new_oid,
        name,
        email,
        time,
        tz_offset,
        message,
    } = value
    else {
        return Err(Error::CorruptRecovery(
            "rename reflog entry is not an update".to_owned(),
        ));
    };
    let oid = if new_oid.is_zero() {
        *old_oid
    } else {
        *new_oid
    };
    let zero = oid.format().zero();
    let deletion = crate::reftable::LogValue::Update {
        old_oid: oid,
        new_oid: zero,
        name: name.clone(),
        email: email.clone(),
        time: *time,
        tz_offset: *tz_offset,
        message: message.clone(),
    };
    let creation = crate::reftable::LogValue::Update {
        old_oid: zero,
        new_oid: oid,
        name: name.clone(),
        email: email.clone(),
        time: *time,
        tz_offset: *tz_offset,
        message: message.clone(),
    };
    Ok((deletion, creation))
}

fn apply_reftable_remove_reflog(ctx: &TxContext<'_>, path: &[u8]) -> Result<()> {
    let refname = reftable_refname_from_log(path)?;
    let stack = crate::reftable::read_stack_scoped(&ctx.git_dir, &ctx.common_dir)?;
    let mut logs = Vec::new();
    if let Some(entries) = stack.logs.get(refname) {
        for entry in entries {
            logs.push(crate::reftable::LogRecord {
                refname: BString::from(refname),
                update_index: entry.update_index,
                value: crate::reftable::LogValue::Deletion,
            });
        }
    }
    if !logs.is_empty() {
        let expected = [(
            BString::from(path),
            reftable_logical_value(ctx, path)?.map(BString::from),
        )];
        crate::reftable::append_updates_scoped(
            &ctx.git_dir,
            &ctx.common_dir,
            ctx.object_format,
            &expected,
            &[],
            &logs,
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn apply_unlocked_action(
    ctx: &mut TxContext<'_>,
    idx: usize,
    action: &Action,
    replay: bool,
) -> Result<()> {
    match action {
        Action::RehydrateObject { oid, content } => {
            let store = ctx.store;
            let (objects, reader) = ctx.object_store_and_reader()?;
            match reader.read_physical(*oid) {
                Ok(_) => Ok(()),
                Err(Error::ObjectNotFound(_)) => {
                    let canonical = store.content_reader(*content, MAX_OBJECT_BYTES + 32)?;
                    objects.write_canonical_from_reader(*oid, canonical, MAX_OBJECT_BYTES + 32)
                }
                Err(error) => Err(error),
            }
        }
        Action::WriteWorktreeEntry {
            path,
            expected_before,
            target,
        } => {
            let actual =
                read_entry_state(&ctx.worktree, path.as_slice(), ctx.policy.max_file_bytes)?;
            if actual == Some(*target) {
                return Ok(());
            }
            if actual != *expected_before {
                return Err(divergence_error(path.as_slice()));
            }
            let temp_name = worktree_temp_name(ctx.tx_id, idx);
            write_entry_from_cas(
                &ctx.worktree,
                ctx.store,
                path.as_slice(),
                *target,
                &temp_name,
                usize::try_from(ctx.policy.max_file_bytes).unwrap_or(usize::MAX),
            )
        }
        Action::RemoveWorktreeEntry {
            path,
            expected_before,
        } => {
            let actual =
                read_entry_state(&ctx.worktree, path.as_slice(), ctx.policy.max_file_bytes)?;
            if actual.is_none() {
                return Ok(());
            }
            if actual != Some(*expected_before) {
                return Err(divergence_error(path.as_slice()));
            }
            ctx.worktree.remove_entry(path.as_slice())
        }
        Action::EnsureDir { path, mode } => match ctx.worktree.entry_kind(path.as_slice())? {
            Some(PathEntryKind::Directory) => {
                apply_dir_mode(ctx, path.as_slice(), *mode)?;
                Ok(())
            }
            None => {
                match mode {
                    Some(bits) => ctx
                        .worktree
                        .ensure_dir_with_mode(path.as_slice(), mode_bits(*bits))?,
                    None => ctx.worktree.ensure_dir(path.as_slice())?,
                }
                apply_dir_mode(ctx, path.as_slice(), *mode)
            }
            Some(_) => Err(divergence_error(path.as_slice())),
        },
        Action::RemoveEmptyDir { path, .. } => match ctx.worktree.entry_kind(path.as_slice())? {
            None => Ok(()),
            Some(PathEntryKind::Directory) => ctx.worktree.remove_empty_dir(path.as_slice()),
            Some(_) => Err(divergence_error(path.as_slice())),
        },
        Action::AppendReflog {
            path,
            line,
            move_from,
        } => {
            if ctx.ref_storage == crate::recovery::RefStorage::Reftable {
                apply_reftable_append_reflog(
                    ctx,
                    path.as_slice(),
                    line.as_slice(),
                    move_from.as_ref().map(|from| from.as_slice()),
                    replay,
                )
            } else {
                crate::reflog::apply_append(
                    &ctx.git_meta,
                    path.as_slice(),
                    line.as_slice(),
                    move_from.as_ref().map(|from| from.as_slice()),
                    replay,
                )
            }
        }
        Action::RemoveReflog { path } => {
            if ctx.ref_storage == crate::recovery::RefStorage::Reftable {
                apply_reftable_remove_reflog(ctx, path.as_slice())
            } else {
                crate::reflog::apply_remove(&ctx.git_meta, path.as_slice())
            }
        }
        Action::WriteIndex { .. }
        | Action::RemoveIndex { .. }
        | Action::WriteRef { .. }
        | Action::RemoveRef { .. }
        | Action::WritePackedRefs { .. }
        | Action::WriteHead { .. }
        | Action::WriteShallow { .. }
        | Action::WritePseudoFile { .. } => unreachable!("handled by locked metadata path"),
    }
}

/// Decide whether the action at the pending cursor had already taken effect when the
/// transaction was interrupted. Actions before the cursor are recorded as complete; the
/// cursor action itself may have committed just before the follow-up cursor write failed.
fn action_completed(
    ctx: &TxContext<'_>,
    record: &PendingRecord,
    idx: usize,
    action: &Action,
) -> Result<bool> {
    if idx < record.next_action {
        return Ok(true);
    }
    if idx > record.next_action {
        return Ok(false);
    }
    match action {
        Action::WriteWorktreeEntry { path, target, .. } => {
            match read_entry_state(&ctx.worktree, path.as_slice(), ctx.policy.max_file_bytes) {
                Ok(actual) => Ok(actual == Some(*target)),
                // A directory or special file can never be the target regular file, so an
                // in-flight write to it did not complete and must not be replayed backwards.
                Err(Error::UnsupportedRepository(_)) => Ok(false),
                Err(error) => Err(error),
            }
        }
        Action::RemoveWorktreeEntry { path, .. } => {
            Ok(
                read_entry_state(&ctx.worktree, path.as_slice(), ctx.policy.max_file_bytes)?
                    .is_none(),
            )
        }
        Action::EnsureDir { .. } => {
            // The action cursor has not advanced past this action, so the directory may
            // predate the transaction. Rollback must never remove a directory it cannot prove
            // it created; producers only emit this action for missing directories.
            Ok(false)
        }
        Action::RemoveEmptyDir { path, .. } => {
            Ok(ctx.worktree.entry_kind(path.as_slice())?.is_none())
        }
        Action::RehydrateObject { .. }
        | Action::AppendReflog { .. }
        | Action::RemoveReflog { .. } => Ok(false),
        _ => {
            let spec = metadata_spec(ctx.store, action)?.expect("metadata variant");
            if is_reftable_metadata(ctx, &spec) {
                return Ok(
                    reftable_logical_value(ctx, spec.rel_path.as_slice())?.as_deref()
                        == spec.target.as_deref(),
                );
            }
            if record
                .lock_owner
                .as_ref()
                .is_some_and(|owner| owner.action_index == idx)
                && ctx
                    .git_meta
                    .stat_regular_dev_ino(spec.lock_rel_path.as_slice())?
                    .is_some()
            {
                // The staged lock was published but the metadata was not renamed into place.
                return Ok(false);
            }
            let actual = ctx
                .git_meta
                .read_file_raw(spec.rel_path.as_slice(), MAX_CAS_BYTES as u64)?;
            Ok(actual.as_deref() == spec.target.as_deref())
        }
    }
}

fn rollback_action(ctx: &TxContext<'_>, idx: usize, action: &Action) -> Result<()> {
    match action {
        // Rehydrated objects and appended reflogs are append-only history: rollback never
        // rewinds them.
        Action::RehydrateObject { .. }
        | Action::AppendReflog { .. }
        | Action::RemoveReflog { .. } => Ok(()),
        Action::WriteWorktreeEntry {
            path,
            expected_before,
            target,
        } => {
            let actual =
                read_entry_state(&ctx.worktree, path.as_slice(), ctx.policy.max_file_bytes)?;
            if actual == *expected_before {
                return Ok(());
            }
            if actual != Some(*target) {
                return Err(divergence_error(path.as_slice()));
            }
            match expected_before {
                Some(before) => {
                    let temp_name = worktree_temp_name(ctx.tx_id, idx);
                    write_entry_from_cas(
                        &ctx.worktree,
                        ctx.store,
                        path.as_slice(),
                        *before,
                        &temp_name,
                        usize::try_from(ctx.policy.max_file_bytes).unwrap_or(usize::MAX),
                    )
                }
                None => ctx.worktree.remove_entry(path.as_slice()),
            }
        }
        Action::RemoveWorktreeEntry {
            path,
            expected_before,
        } => {
            let actual =
                read_entry_state(&ctx.worktree, path.as_slice(), ctx.policy.max_file_bytes)?;
            if actual == Some(*expected_before) {
                return Ok(());
            }
            if actual.is_some() {
                return Err(divergence_error(path.as_slice()));
            }
            let temp_name = worktree_temp_name(ctx.tx_id, idx);
            write_entry_from_cas(
                &ctx.worktree,
                ctx.store,
                path.as_slice(),
                *expected_before,
                &temp_name,
                usize::try_from(ctx.policy.max_file_bytes).unwrap_or(usize::MAX),
            )
        }
        Action::EnsureDir { path, .. } => match ctx.worktree.entry_kind(path.as_slice())? {
            None => Ok(()),
            Some(PathEntryKind::Directory) => {
                match ctx.worktree.remove_empty_dir(path.as_slice()) {
                    Ok(()) => Ok(()),
                    // A non-empty directory cannot be removed safely; leave it rather than
                    // failing the rollback (empty directories are outside recovery views).
                    Err(Error::Io(error))
                        if error.kind() == std::io::ErrorKind::DirectoryNotEmpty
                            || error.raw_os_error() == Some(Errno::NOTEMPTY.raw_os_error()) =>
                    {
                        Ok(())
                    }
                    Err(error) => Err(error),
                }
            }
            Some(_) => Err(divergence_error(path.as_slice())),
        },
        Action::RemoveEmptyDir { path, mode } => match ctx.worktree.entry_kind(path.as_slice())? {
            Some(PathEntryKind::Directory) => Ok(()),
            None => {
                match mode {
                    Some(bits) => ctx
                        .worktree
                        .ensure_dir_with_mode(path.as_slice(), mode_bits(*bits))?,
                    None => ctx.worktree.ensure_dir(path.as_slice())?,
                }
                apply_dir_mode(ctx, path.as_slice(), *mode)
            }
            Some(_) => Err(divergence_error(path.as_slice())),
        },
        _ => {
            let mut spec = metadata_spec(ctx.store, action)?.expect("metadata variant");
            spec.create_parents = spec.create_parents
                || (spec.expected_before.is_some()
                    && (spec.rel_path.starts_with(b"refs/") || spec.is_pseudo_file));
            let reversed = MetadataActionSpec {
                rel_path: spec.rel_path,
                lock_rel_path: spec.lock_rel_path,
                create_parents: spec.create_parents,
                is_pseudo_file: spec.is_pseudo_file,
                expected_before: spec.target,
                target: spec.expected_before,
            };
            rollback_locked_metadata(ctx, idx, &reversed)
        }
    }
}

fn rollback_locked_metadata(
    ctx: &TxContext<'_>,
    idx: usize,
    spec: &MetadataActionSpec,
) -> Result<()> {
    if is_reftable_metadata(ctx, spec) {
        return apply_reftable_values(
            ctx,
            spec.rel_path.as_slice(),
            spec.expected_before.as_deref(),
            spec.target.as_deref(),
        );
    }
    let git_meta = &ctx.git_meta;
    let actual = git_meta.read_file_raw(spec.rel_path.as_slice(), MAX_CAS_BYTES as u64)?;
    if actual == spec.target {
        return Ok(());
    }
    if actual != spec.expected_before {
        return Err(divergence_error(spec.rel_path.as_slice()));
    }
    let pending_dir = ctx.store.pending_dir()?;
    let stage_name = stage_file_name(ctx.tx_id, idx);
    let stage_bytes = spec.target.as_deref().unwrap_or(&[]);
    let (dev, ino) = pending_dir.create_stage_file(&stage_name, stage_bytes)?;
    let (parent, lock_leaf) =
        git_meta.open_parent_dir(spec.lock_rel_path.as_slice(), spec.create_parents)?;
    let linked = pending_dir.link_to(&stage_name, parent.as_fd(), OsStr::from_bytes(&lock_leaf))?;
    if !linked {
        let existing = git_meta.stat_regular_dev_ino(spec.lock_rel_path.as_slice())?;
        if existing != Some((dev, ino)) {
            let _ = pending_dir.remove_if_exists(&stage_name);
            return Err(foreign_lock_error(spec.lock_rel_path.as_slice()));
        }
    }
    fsync(parent.as_fd()).map_err(std::io::Error::from)?;
    commit_locked_metadata(git_meta, spec)?;
    pending_dir.remove_if_exists(&stage_name)?;
    Ok(())
}

fn read_entry_state(root: &CheckedRoot, path: &[u8], limit: u64) -> Result<Option<EntryState>> {
    Ok(root
        .hash_entry(path, limit)?
        .map(|(kind, content)| EntryState {
            kind,
            content,
            mode: None,
        }))
}

fn mode_bits(bits: u32) -> Mode {
    Mode::from_bits_truncate(bits & 0o7777)
}

fn apply_dir_mode(ctx: &TxContext<'_>, path: &[u8], mode: Option<u32>) -> Result<()> {
    match mode {
        Some(bits) => ctx.worktree.set_dir_mode(path, bits),
        None => Ok(()),
    }
}

/// Restore one worktree entry from the CAS without buffering its content in memory.
fn write_entry_from_cas(
    worktree: &CheckedRoot,
    store: &RecoveryStore,
    path: &[u8],
    target: EntryState,
    temp_name: &str,
    limit: usize,
) -> Result<()> {
    if target.kind == FileKind::Symlink {
        // Symlink targets are small, bounded records and stay in memory.
        let bytes = store.read_content_bounded(target.content, limit)?;
        return worktree.write_entry_atomic(path, target.kind, &bytes, temp_name);
    }
    worktree.write_regular_with(
        path,
        target.kind == FileKind::Executable,
        target.mode.map(mode_bits),
        temp_name,
        |file| {
            store
                .read_content_to_writer(target.content, file, limit)
                .map(|_| ())
        },
    )
}

fn verify_lock_if_present(git_meta: &CheckedRoot, owner: &LockOwner) -> Result<()> {
    if let Some((dev, ino)) = git_meta.stat_regular_dev_ino(owner.lock_rel_path.as_slice())?
        && (dev, ino) != (owner.dev, owner.ino)
    {
        return Err(foreign_lock_error(owner.lock_rel_path.as_slice()));
    }
    Ok(())
}

fn release_owned_lock(ctx: &TxContext<'_>, owner: &LockOwner) -> Result<()> {
    let git_meta = &ctx.git_meta;
    if let Some((dev, ino)) = git_meta.stat_regular_dev_ino(owner.lock_rel_path.as_slice())? {
        if (dev, ino) != (owner.dev, owner.ino) {
            return Err(foreign_lock_error(owner.lock_rel_path.as_slice()));
        }
        let (parent, lock_leaf) =
            git_meta.open_parent_dir(owner.lock_rel_path.as_slice(), false)?;
        match unlinkat(
            parent.as_fd(),
            OsStr::from_bytes(&lock_leaf),
            AtFlags::empty(),
        ) {
            Ok(()) | Err(rustix::io::Errno::NOENT) => {}
            Err(error) => return Err(std::io::Error::from(error).into()),
        }
        fsync(parent.as_fd()).map_err(std::io::Error::from)?;
    }
    ctx.store
        .pending_dir()?
        .remove_if_exists(stage_name_str(&owner.stage_name)?)?;
    Ok(())
}

fn stage_name_str(name: &BString) -> Result<&str> {
    std::str::from_utf8(name.as_slice())
        .map_err(|_| Error::CorruptRecovery("pending stage filename is not UTF-8".to_owned()))
}

fn cleanup_worktree_temps(ctx: &TxContext<'_>, actions: &[Action]) -> Result<()> {
    for (idx, action) in actions.iter().enumerate() {
        if let Action::WriteWorktreeEntry { path, .. } = action {
            ctx.worktree
                .cleanup_temp(path.as_slice(), &worktree_temp_name(ctx.tx_id, idx))?;
        }
    }
    Ok(())
}

fn cleanup_pending_state(ctx: &TxContext<'_>, actions: &[Action]) -> Result<()> {
    cleanup_worktree_temps(ctx, actions)?;
    let pending_dir = ctx.store.pending_dir()?;
    pending_dir.remove_if_exists(ACTIVE_RECORD)?;
    cleanup_orphan_pending(ctx.store, &pending_dir)?;
    Ok(())
}

fn cleanup_orphan_pending(
    store: &RecoveryStore,
    pending_dir: &crate::recovery::disk::Directory,
) -> Result<()> {
    pending_dir.remove_if_exists(PLAN_RECORD)?;
    let pending_path = store.root().join("pending");
    for entry in fs::read_dir(&pending_path)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("stage_") {
            pending_dir.remove_if_exists(&name)?;
        }
    }
    Ok(())
}

fn stage_file_name(tx_id: ContentId, idx: usize) -> String {
    let hex = tx_id.to_hex();
    format!("stage_{}_{idx}", &hex[..16])
}

pub(super) fn worktree_temp_name(tx_id: ContentId, idx: usize) -> String {
    let hex = tx_id.to_hex();
    format!(".git2-tmp-{}-{idx}", &hex[..16])
}

pub(super) fn foreign_lock_error(path: &[u8]) -> Error {
    Error::UnsupportedRepository(format!(
        "refusing unknown Git lock {:?}",
        BString::from(path)
    ))
}

fn divergence_error(path: &[u8]) -> Error {
    Error::UnsupportedRepository(format!(
        "repository state diverged at {:?}",
        BString::from(path)
    ))
}

#[cfg(test)]
mod tests {
    use super::codec::{
        CreatedKind, CreatedPath, DELEGATED_MAGIC_V6, MAX_CREATED_PATHS, MAX_PSEUDO_FILES,
        MAX_WORKTREE_ADMINS, PseudoFile, PseudoState,
    };
    use super::*;

    #[test]
    fn legacy_plan_without_reflog_actions_still_decodes() {
        let actions = vec![
            Action::WriteRef {
                name: BString::from(b"refs/heads/main".to_vec()),
                expected_before: None,
                target: BString::from(b"1111111111111111111111111111111111111111\n".to_vec()),
            },
            Action::WriteHead {
                expected_before: BString::from(b"ref: refs/heads/main\n".to_vec()),
                target: BString::from(b"ref: refs/heads/main\n".to_vec()),
            },
        ];
        let encoded = encode_plan(&actions, ObjectFormat::Sha1).unwrap();
        assert_eq!(decode_plan(&encoded).unwrap(), actions);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn pending_and_plan_records_round_trip_and_reject_corruption() {
        let actions = vec![
            Action::RehydrateObject {
                oid: GitOid::from_bytes([0x11; 20]),
                content: ContentId::for_bytes(b"obj"),
            },
            Action::WriteWorktreeEntry {
                path: BString::from(b"dir/file\xff".to_vec()),
                expected_before: None,
                target: EntryState {
                    kind: FileKind::Executable,
                    content: ContentId::for_bytes(b"exec"),
                    mode: None,
                },
            },
            Action::RemoveWorktreeEntry {
                path: BString::from(b"old".to_vec()),
                expected_before: EntryState {
                    kind: FileKind::Regular,
                    content: ContentId::for_bytes(b"old"),
                    mode: None,
                },
            },
            Action::EnsureDir {
                path: BString::from(b"dir".to_vec()),
                mode: None,
            },
            Action::RemoveEmptyDir {
                path: BString::from(b"gone".to_vec()),
                mode: None,
            },
            Action::WriteIndex {
                expected_before: Some(ContentId::for_bytes(b"idx1")),
                target: ContentId::for_bytes(b"idx2"),
            },
            Action::RemoveIndex {
                expected_before: ContentId::for_bytes(b"idx2"),
            },
            Action::WriteRef {
                name: BString::from(b"refs/heads/main".to_vec()),
                expected_before: None,
                target: BString::from(b"0000000000000000000000000000000000000000\n".to_vec()),
            },
            Action::RemoveRef {
                name: BString::from(b"refs/heads/tmp".to_vec()),
                expected_before: BString::from(
                    b"0000000000000000000000000000000000000000\n".to_vec(),
                ),
            },
            Action::WritePackedRefs {
                expected_before: None,
                target: Some(BString::from(b"# pack-refs\n".to_vec())),
            },
            Action::WriteHead {
                expected_before: BString::from(b"ref: refs/heads/main\n".to_vec()),
                target: BString::from(b"ref: refs/heads/other\n".to_vec()),
            },
            Action::AppendReflog {
                path: BString::from(b"logs/HEAD".to_vec()),
                line: BString::from(
                    b"0000000000000000000000000000000000000000 1111111111111111111111111111111111111111 Test <t@e> 1 +0000\tcommit: hi\n"
                        .to_vec(),
                ),
                move_from: Some(BString::from(b"logs/refs/heads/old".to_vec())),
            },
            Action::RemoveReflog {
                path: BString::from(b"logs/refs/heads/gone".to_vec()),
            },
            Action::WriteShallow {
                expected_before: Some(BString::from(
                    b"0000000000000000000000000000000000000000\n".to_vec(),
                )),
                target: None,
            },
            Action::WritePseudoFile {
                path: BString::from("rebase-apply/next"),
                expected_before: None,
                target: Some(BString::from("1\n")),
            },
        ];
        let encoded_plan = encode_plan(&actions, ObjectFormat::Sha1).unwrap();
        assert_eq!(decode_plan(&encoded_plan).unwrap(), actions);
        for end in 0..encoded_plan.len() {
            assert!(decode_plan(&encoded_plan[..end]).is_err());
        }
        let mut trailing_plan = encoded_plan.clone();
        trailing_plan.push(0);
        assert!(decode_plan(&trailing_plan).is_err());

        let record = PendingRecord {
            tx_id: ContentId::for_bytes(b"tx"),
            parent: ContentId::for_bytes(b"parent"),
            before_view: ContentId::for_bytes(b"before"),
            target_view: ContentId::for_bytes(b"after"),
            plan_id: ContentId::for_bytes(&encoded_plan),
            timestamp_seconds: -42,
            command: BString::from("synthetic"),
            phase: PendingPhase::Applying,
            next_action: 5,
            lock_owner: Some(LockOwner {
                action_index: 5,
                dev: 7,
                ino: 99,
                lock_rel_path: BString::from("index.lock"),
                stage_name: BString::from("stage_deadbeef_5"),
            }),
            object_format: ObjectFormat::Sha1,
        };
        let encoded_record = record.encode().unwrap();
        assert_eq!(PendingRecord::decode(&encoded_record).unwrap(), record);
        for end in 0..encoded_record.len() {
            assert!(PendingRecord::decode(&encoded_record[..end]).is_err());
        }
        let mut trailing_record = encoded_record;
        trailing_record.push(0);
        assert!(PendingRecord::decode(&trailing_record).is_err());
    }

    fn sample_delegated(format: ObjectFormat, pseudo_state: PseudoState) -> DelegatedRecord {
        DelegatedRecord {
            tx_id: ContentId::for_bytes(b"delegated-tx"),
            parent: ContentId::for_bytes(b"parent"),
            before_view: ContentId::for_bytes(b"before"),
            timestamp_seconds: 12345,
            command: BString::from("pull --merge origin"),
            allow_conflict_rollback: true,
            pseudo_state,
            created_paths: vec![
                CreatedPath {
                    path: BString::from(b"/tmp/linked \xff worktree".to_vec()),
                    absolute: true,
                    kind: CreatedKind::Worktree,
                    expected_head: Some(BString::from(b"ref: refs/heads/linked\n".to_vec())),
                },
                CreatedPath {
                    path: BString::from("nested/submodule"),
                    absolute: false,
                    kind: CreatedKind::SubmoduleWorktree,
                    expected_head: None,
                },
            ],
            existing_worktree_admins: vec![BString::from("old-admin")],
            object_format: format,
        }
    }

    fn sample_pseudo_state() -> PseudoState {
        PseudoState {
            files: vec![
                PseudoFile {
                    name: BString::from("ORIG_HEAD"),
                    bytes: Some(BString::from(b"old\xff-orig\n".to_vec())),
                },
                PseudoFile {
                    name: BString::from("BISECT_START"),
                    bytes: None,
                },
                PseudoFile {
                    name: BString::from("BISECT_NAMES"),
                    bytes: Some(BString::from(b"main\x00side\n".to_vec())),
                },
            ],
        }
    }

    #[test]
    fn delegated_record_round_trips_and_rejects_corruption() {
        let pseudo_state = sample_pseudo_state();
        for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
            let delegated = sample_delegated(format, pseudo_state.clone());
            let encoded = delegated.encode().unwrap();
            assert!(encoded.starts_with(DELEGATED_MAGIC_V6));
            assert_eq!(encoded[DELEGATED_MAGIC_V6.len()], format.code());
            let decoded = DelegatedRecord::decode(&encoded).unwrap();
            assert_eq!(decoded, delegated);
            assert_eq!(decoded.object_format, format);
            assert!(decoded.ensure_format(format).is_ok());
            let other = match format {
                ObjectFormat::Sha1 => ObjectFormat::Sha256,
                ObjectFormat::Sha256 => ObjectFormat::Sha1,
            };
            assert!(decoded.ensure_format(other).is_err());
            for end in 0..encoded.len() {
                assert!(DelegatedRecord::decode(&encoded[..end]).is_err());
            }
            let mut trailing = encoded;
            trailing.push(0);
            assert!(DelegatedRecord::decode(&trailing).is_err());
        }
    }

    #[test]
    fn delegated_record_refuses_unknown_versions_and_incompatible_formats() {
        let sha1 = sample_delegated(ObjectFormat::Sha1, sample_pseudo_state())
            .encode()
            .unwrap();
        let mut unknown_version = sha1.clone();
        unknown_version[DELEGATED_MAGIC_V6.len() - 1] = 0x09;
        assert!(DelegatedRecord::decode(&unknown_version).is_err());

        for version in [1_u8, 2, 3] {
            let mut old = sha1.clone();
            old[DELEGATED_MAGIC_V6.len() - 1] = version;
            assert!(
                DelegatedRecord::decode(&old).is_err(),
                "v{version} must be refused"
            );
        }

        let mut sha256 = sample_delegated(ObjectFormat::Sha256, sample_pseudo_state())
            .encode()
            .unwrap();
        sha256[DELEGATED_MAGIC_V6.len()] = 0x7f;
        assert!(DelegatedRecord::decode(&sha256).is_err());
    }

    #[test]
    fn delegated_record_pseudo_state_is_bounded_and_path_safe() {
        let mut too_many = sample_pseudo_state();
        too_many.files = (0..=MAX_PSEUDO_FILES)
            .map(|index| PseudoFile {
                name: BString::from(format!("BISECT_{index}")),
                bytes: None,
            })
            .collect();
        assert!(
            sample_delegated(ObjectFormat::Sha1, too_many)
                .encode()
                .is_err()
        );

        for name in [
            "../escape",
            "dir/file",
            "back\\slash",
            "..",
            "",
            "nul\0name",
        ] {
            let mut state = sample_pseudo_state();
            state.files[0].name = BString::from(name);
            assert!(
                sample_delegated(ObjectFormat::Sha1, state)
                    .encode()
                    .is_err(),
                "unsafe pseudo-state name {name:?} was accepted"
            );
        }
    }

    #[test]
    fn delegated_created_paths_are_bounded_and_path_safe() {
        let mut record = sample_delegated(ObjectFormat::Sha1, sample_pseudo_state());
        record.created_paths = (0..=MAX_CREATED_PATHS)
            .map(|index| CreatedPath {
                path: BString::from(format!("nested/{index}")),
                absolute: false,
                kind: CreatedKind::SubmoduleWorktree,
                expected_head: None,
            })
            .collect();
        assert!(record.encode().is_err());

        for (path, absolute, kind) in [
            ("../escape", false, CreatedKind::SubmoduleWorktree),
            ("/relative", false, CreatedKind::SubmoduleWorktree),
            ("relative", true, CreatedKind::SubmoduleWorktree),
            ("/absolute", false, CreatedKind::Worktree),
            ("/a//b", true, CreatedKind::Worktree),
            ("/a/../b", true, CreatedKind::Worktree),
            ("nul\0path", false, CreatedKind::SubmoduleWorktree),
        ] {
            let mut record = sample_delegated(ObjectFormat::Sha1, sample_pseudo_state());
            record.created_paths = vec![CreatedPath {
                path: BString::from(path),
                absolute,
                kind,
                expected_head: None,
            }];
            assert!(
                record.encode().is_err(),
                "unsafe created path {path:?} was accepted"
            );
        }

        let mut record = sample_delegated(ObjectFormat::Sha1, sample_pseudo_state());
        record.created_paths = vec![
            CreatedPath {
                path: BString::from(b"/tmp/linked \xff path".to_vec()),
                absolute: true,
                kind: CreatedKind::Worktree,
                expected_head: Some(BString::from(b"ref: refs/heads/linked\n".to_vec())),
            },
            CreatedPath {
                path: BString::from(b"- leading/sub".to_vec()),
                absolute: false,
                kind: CreatedKind::SubmoduleWorktree,
                expected_head: None,
            },
        ];
        let encoded = record.encode().unwrap();
        assert_eq!(DelegatedRecord::decode(&encoded).unwrap(), record);
    }

    #[test]
    fn delegated_existing_worktree_admins_are_bounded_and_path_safe() {
        let mut record = sample_delegated(ObjectFormat::Sha1, sample_pseudo_state());
        record.existing_worktree_admins = (0..=MAX_WORKTREE_ADMINS)
            .map(|index| BString::from(format!("admin-{index}")))
            .collect();
        assert!(record.encode().is_err());

        for id in ["", ".", "..", "dir/admin", "back\\slash", "nul\0id"] {
            let mut record = sample_delegated(ObjectFormat::Sha1, sample_pseudo_state());
            record.existing_worktree_admins = vec![BString::from(id)];
            assert!(
                record.encode().is_err(),
                "unsafe admin id {id:?} was accepted"
            );
        }
    }
}
