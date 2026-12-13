//! Non-destructive `git2 undo` with semantic index comparison.
//!
//! `undo` restores the `before` view of the latest eligible completed `git2`
//! mutation by appending a new `git2:undo` operation (undoing an undo redoes
//! the mutation). Plain read-only Git commands such as `git status` that only
//! refresh index stat-cache fields or `TREE` extensions do not block `undo`,
//! whereas any staged entry path, stage, mode, OID, flag, worktree, ref, or
//! HEAD divergence is refused.

use std::collections::BTreeSet;

use bstr::BString;
use gix::index::entry::Flags;

use crate::recovery::{
    ContentId, MAX_CAS_BYTES, Operation, OperationKind, RecoveryStore, SHORT_PREFIX_HEX_LEN, View,
};
use crate::repository::{LocalRepository, decode_index, decode_index_in, validate_index_with};
use crate::restore;
use crate::transaction::{self, Failpoint, MutationPlan, PseudoState};
use crate::{DivergedDetails, Error, HorizonDetails, PendingDetails, Result};

/// Summary returned after a durable `git2 undo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UndoOutcome {
    pub operation_id: ContentId,
    pub restored_view: ContentId,
    /// Kept `.git/modules/<name>` directories for an undone `submodule add`.
    pub kept_submodule_modules: Vec<BString>,
}

/// Plan a read-only preview for `git2 undo` without modifying Git or sidecar state.
///
/// # Errors
///
/// Returns an error if a pending transaction exists, the latest eligible operation is
/// not undoable (e.g. `adopt`, `checkpoint`, or an outside Git mutation), or the live
/// state diverged semantically from that operation's recorded `after` view.
pub fn plan(repo: &LocalRepository) -> Result<MutationPlan> {
    plan_for(repo, false)
}

pub(crate) fn plan_for(repo: &LocalRepository, reapply: bool) -> Result<MutationPlan> {
    let store = RecoveryStore::open(repo.git_dir())?.with_format(repo.object_format());
    reject_pending(&store)?;
    Ok(plan_with_store(repo, &store, reapply, || Ok(()))?.0)
}

fn reject_pending(store: &RecoveryStore) -> Result<()> {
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
    Ok(())
}

fn plan_with_store(
    repo: &LocalRepository,
    store: &RecoveryStore,
    reapply: bool,
    before_plan: impl FnOnce() -> Result<()>,
) -> Result<(
    MutationPlan,
    ContentId,
    Option<PseudoState>,
    BTreeSet<BString>,
)> {
    let head = store.head()?;
    let (live_view_id, live_view) = repo.capture_live_view_readonly(store.policy()?)?;
    let live_index_bytes = repo
        .meta_root()?
        .read_file_raw(b"index", MAX_CAS_BYTES as u64)?;
    if live_index_bytes.as_deref().map(ContentId::for_bytes) != live_view.index {
        return Err(crate::consistency::retry_error());
    }
    let selected = select_eligible_operation(
        store,
        head,
        live_view_id,
        &live_view,
        live_index_bytes.as_deref(),
    );
    let (cursor, operation) = if reapply {
        require_undo_for_redo(selected)?
    } else {
        selected?
    };
    let command = if reapply { "redo" } else { "undo" };
    let message = format!(
        "git2: {command} {}",
        &cursor.to_hex()[..crate::reflog::REFLOG_ID_HEX_LEN]
    );
    before_plan()?;
    let pseudo = store
        .read_pseudo_snapshot(cursor)?
        .map(|bytes| PseudoState::decode(&bytes))
        .transpose()?;
    // A stopped operation may have created untracked files while conflicts were resolved. Undo
    // keeps them, exactly like `--abort`, instead of deleting data that no view ever tracked.
    // Redo targets the after-view that already contains them, so it needs no preservation.
    let mut kept = if reapply || !preserves_conflict_untracked(&operation.kind) {
        BTreeSet::new()
    } else {
        untracked_created_paths(store, &operation)?
    };
    if !kept.is_empty() {
        drop_ignored_in_target(repo, store, operation.before, &mut kept)?;
    }
    let mut plan = restore::plan_with_store(
        repo,
        store,
        operation.before,
        BString::from(command),
        Some(message.as_bytes()),
    )?
    .require_source(head, live_view_id)?;
    if !kept.is_empty() {
        plan.actions = restore::preserve_untracked_actions(plan.actions, &kept);
        plan.changes = MutationPlan::changes_for_actions(&plan.actions);
    }
    Ok((plan, cursor, pseudo, kept))
}

/// Undo the latest eligible completed `git2` operation cleanly without failure injection.
///
/// # Errors
///
/// Returns an error if planning fails, concurrent state diverges, a foreign Git lock exists,
/// or durable execution fails.
pub fn apply(repo: &LocalRepository) -> Result<UndoOutcome> {
    apply_with_hook(repo, |_| Ok(()))
}

#[doc(hidden)]
pub fn apply_with_hook(
    repo: &LocalRepository,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<UndoOutcome> {
    let (operation_id, restored_view, kept_submodule_modules) = apply_for(repo, false, hook)?;
    Ok(UndoOutcome {
        operation_id,
        restored_view,
        kept_submodule_modules,
    })
}

pub(crate) fn apply_for(
    repo: &LocalRepository,
    reapply: bool,
    mut hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<(ContentId, ContentId, Vec<BString>)> {
    let store = RecoveryStore::open(repo.git_dir())?.with_format(repo.object_format());
    let lock = store.try_lock()?;
    reject_pending(&store)?;
    repo.import_external_changes_locked(&store, &lock)?;
    let (mut plan, cursor, target_pseudo, kept) =
        plan_with_store(repo, &store, reapply, || hook(Failpoint::BeforeRestorePlan))?;
    if !kept.is_empty() {
        // The filtered plan leaves the preserved files on disk, so the post-mutation view is the
        // original target plus exactly those files. Persist that honest view; otherwise the
        // transaction runner would reject its own successful result as a target mismatch.
        let operation = store.read_operation(cursor)?;
        plan.target_view =
            target_view_with_preserved(&store, plan.target_view, operation.after, &kept)?;
    }
    restore::ensure_no_foreign_locks(&repo.meta_root()?, &plan.actions)?;
    // Undoing a `submodule add` must also remove the nested worktree that the delegated Git
    // command created. Nested contents are outside recovery views but a leftover populated
    // directory would become an untracked nested repository that post-undo capture refuses.
    // Refuse dirty submodules first so this cleanup never discards uncommitted work.
    let mut kept_submodule_modules = Vec::new();
    if !reapply {
        let created = submodule_cleanup_paths(&store)?;
        if !created.is_empty() {
            let artifacts = crate::submodule::module_locations(repo.workdir(), &created);
            // Prove the absorbed layout before touching anything: a non-absorbed worktree keeps
            // its only copy of nested history, and `.git/modules/<name>` is always kept.
            crate::submodule::ensure_removable_submodule_worktrees(
                repo.workdir(),
                repo.common_dir(),
                &artifacts,
            )?;
            crate::submodule::ensure_submodules_clean(repo.workdir(), &created)?;
            crate::submodule::remove_created_submodule_worktrees(
                repo.workdir(),
                repo.common_dir(),
                &artifacts,
            )?;
            kept_submodule_modules = artifacts.iter().map(|(_, name)| name.clone()).collect();
        }
    }
    let current_pseudo = if target_pseudo.is_some() {
        Some(transaction::capture_pseudo_state(
            &repo.meta_root()?,
            repo.ref_storage(),
        )?)
    } else {
        None
    };
    let operation = transaction::run_locked_with_hook(repo, &store, &lock, &plan, hook)?;
    if let Some(state) = current_pseudo {
        // An empty snapshot is meaningful: redo must remove pseudo files that undo restored.
        store.put_pseudo_snapshot(operation, &state.encode()?)?;
    }
    if let Some(state) = target_pseudo {
        transaction::write_pseudo_state(&repo.meta_root()?, &state, operation, repo.ref_storage())?;
    }
    Ok((operation, plan.target_view, kept_submodule_modules))
}

/// Only history commands can stop for conflict resolution, where users create scratch files.
///
/// Other operations (hooks, restore, switch, reset, clean, stash, ...) own their worktree result:
/// undo must remove a file they created, so they never take this preservation path.
fn preserves_conflict_untracked(kind: &OperationKind) -> bool {
    let OperationKind::Git2(command) = kind else {
        return false;
    };
    let word = command
        .split(|byte| *byte == b' ')
        .next()
        .unwrap_or(command);
    matches!(
        word,
        b"merge"
            | b"rebase"
            | b"cherry-pick"
            | b"revert"
            | b"pull"
            | b"absorb"
            | b"restack"
            | b"split"
            | b"squash"
    )
}

/// Worktree paths the operation created that were never tracked in either view.
///
/// These are resolution artifacts such as a note written while resolving a merge. They are not
/// part of either index, so undo must leave them in place instead of treating them as removed
/// tracked state.
fn untracked_created_paths(
    store: &RecoveryStore,
    operation: &Operation,
) -> Result<BTreeSet<BString>> {
    let before = store.read_view(operation.before)?;
    let after = store.read_view(operation.after)?;
    let before_paths: BTreeSet<&[u8]> = before
        .files
        .iter()
        .map(|file| file.path.as_slice())
        .collect();
    let before_tracked = view_tracked_paths(store, &before)?;
    let after_tracked = view_tracked_paths(store, &after)?;
    Ok(after
        .files
        .iter()
        .filter(|file| {
            !before_paths.contains(file.path.as_slice())
                && !before_tracked.contains(&file.path)
                && !after_tracked.contains(&file.path)
        })
        .map(|file| file.path.clone())
        .collect())
}

/// Return a view equal to `target` plus the preserved files copied from `source`.
fn target_view_with_preserved(
    store: &RecoveryStore,
    target: ContentId,
    source: ContentId,
    kept: &BTreeSet<BString>,
) -> Result<ContentId> {
    let mut view = store.read_view(target)?;
    let source = store.read_view(source)?;
    let by_path: std::collections::BTreeMap<&[u8], &crate::recovery::FileRecord> = source
        .files
        .iter()
        .map(|file| (file.path.as_slice(), file))
        .collect();
    for path in kept {
        if let Some(file) = by_path.get(path.as_slice()) {
            view.files.push((*file).clone());
        }
    }
    view.files.sort_by(|left, right| left.path.cmp(&right.path));
    store.put_view(&view)
}

fn view_tracked_paths(store: &RecoveryStore, view: &View) -> Result<BTreeSet<BString>> {
    Ok(restore::tracked_set(view_index(store, view)?.as_ref()))
}

fn view_index(store: &RecoveryStore, view: &View) -> Result<Option<gix::index::State>> {
    let Some(index_id) = view.index else {
        return Ok(None);
    };
    let bytes = store.read_content_bounded(index_id, MAX_CAS_BYTES)?;
    let index = decode_index_in(&bytes, view.object_format)?;
    Ok(Some(crate::repository::expand_index_from_view(
        store, view, &index,
    )?))
}

/// Drop preserved files that the target state ignores, because a view of that state would omit
/// them anyway; the restore planner already keeps such files on disk.
fn drop_ignored_in_target(
    repo: &LocalRepository,
    store: &RecoveryStore,
    target: ContentId,
    kept: &mut BTreeSet<BString>,
) -> Result<()> {
    let target_view = store.read_view(target)?;
    let target_index = view_index(store, &target_view)?;
    let case = if repo.ignore_case() {
        gix::ignore::glob::pattern::Case::Fold
    } else {
        gix::ignore::glob::pattern::Case::Sensitive
    };
    let profile = restore::IgnoreProfile::for_target(
        repo.common_dir(),
        repo.workdir(),
        repo.global_excludes_file()?,
        case,
        target_index.as_ref(),
        &target_view,
        store,
        store.policy()?,
        None,
    )?;
    kept.retain(|path| !profile.is_ignored(path.as_slice(), false));
    Ok(())
}

/// Gitlink paths created by the selected `submodule add` operation, if it is one.
fn submodule_cleanup_paths(store: &RecoveryStore) -> Result<Vec<BString>> {
    let operation = store.read_operation(store.head()?)?;
    let OperationKind::Git2(command) = &operation.kind else {
        return Ok(Vec::new());
    };
    if command.as_slice() != b"submodule add" && !command.starts_with(b"submodule add ") {
        return Ok(Vec::new());
    }
    crate::submodule::added_gitlinks(store, operation.before, operation.after)
}

/// Pick the operation an `undo`-family command acts on.
///
/// Both `undo` and `redo` use the same cursor rule: semantically empty
/// `external-git` imports are skipped, while adoption, checkpoints, pushes,
/// and substantive outside changes are refused before any mutation.
fn select_eligible_operation(
    store: &RecoveryStore,
    mut cursor: ContentId,
    live_view_id: ContentId,
    live_view: &View,
    live_index_bytes: Option<&[u8]>,
) -> Result<(ContentId, Operation)> {
    let horizon = store.horizon()?;
    loop {
        let operation = store.read_operation(cursor)?;
        match &operation.kind {
            OperationKind::ExternalGit => {
                let before_view = store.read_view(operation.before)?;
                let after_view = store.read_view(operation.after)?;
                if views_semantically_equal(
                    store,
                    operation.before,
                    &before_view,
                    None,
                    operation.after,
                    &after_view,
                    None,
                )? {
                    let Some(parent) = operation.parent else {
                        return Err(Error::UnsupportedRepository(format!(
                            "latest operation {} has no undoable git2 parent; use `git2 restore --view {}`",
                            cursor, operation.before
                        )));
                    };
                    if horizon == Some(cursor) {
                        return Err(Error::HorizonReached(Box::new(HorizonDetails {
                            message: format!(
                                "operation {cursor} is the retention horizon written by `git2 gc`; undo cannot cross removed history (use `git2 restore --view {}` instead)",
                                operation.before
                            ),
                            operation_id: cursor.to_hex(),
                            restore_view: operation.before.to_hex(),
                        })));
                    }
                    cursor = parent;
                    continue;
                }
                let scopes = diverged_scopes(store, &before_view, None, &after_view, None)?;
                return Err(Error::Diverged(Box::new(DivergedDetails {
                    message: format!(
                        "latest history entry {} is an outside change (`external-git`) that changed {}; restore the state before it with `git2 restore --view {}` (full view id {})",
                        cursor,
                        describe_scopes(&scopes),
                        short_prefix(operation.before),
                        operation.before
                    ),
                    operation_id: cursor.to_hex(),
                    expected_view: None,
                    restore_view: operation.before.to_hex(),
                    scopes: scopes.into_iter().map(str::to_owned).collect(),
                    external_git: true,
                })));
            }
            OperationKind::Adopt => {
                return Err(Error::UnsupportedRepository(
                    "cannot undo initial repository adoption".to_owned(),
                ));
            }
            OperationKind::Git2(command) if command.as_slice() == b"checkpoint" => {
                return Err(Error::UnsupportedRepository(format!(
                    "latest operation {} is a checkpoint snapshot, not a mutation; use `git2 restore --view {}`",
                    cursor, operation.before
                )));
            }
            OperationKind::Git2(command)
                if command.as_slice() == b"push" || command.starts_with(b"push ") =>
            {
                return Err(Error::UnsupportedRepository(format!(
                    "latest operation {} is a remote push (`git2:{}`); commits sent to a remote cannot be undone locally (use `git2 restore --view {}` only if you want to restore local repository state)",
                    cursor,
                    String::from_utf8_lossy(command.as_ref()),
                    operation.before
                )));
            }
            OperationKind::Git2(_) | OperationKind::Watch => {
                let expected_after = store.read_view(operation.after)?;
                if !views_semantically_equal(
                    store,
                    live_view_id,
                    live_view,
                    live_index_bytes,
                    operation.after,
                    &expected_after,
                    None,
                )? {
                    return Err(diverged_operation_error(
                        store,
                        cursor,
                        &operation,
                        live_view,
                        live_index_bytes,
                        &expected_after,
                    )?);
                }
                return Ok((cursor, operation));
            }
        }
    }
}

fn require_undo_for_redo(
    selected: Result<(ContentId, Operation)>,
) -> Result<(ContentId, Operation)> {
    let (cursor, operation) = selected.map_err(|error| match error {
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
    })?;
    if matches!(&operation.kind, OperationKind::Git2(command) if command.as_slice() == b"undo") {
        return Ok((cursor, operation));
    }
    Err(Error::UnsupportedRepository(format!(
        "nothing to redo: latest eligible operation {} is {}; redo requires a `git2:undo` at recovery HEAD",
        cursor,
        crate::oplog::kind_label(&operation.kind)
    )))
}

fn diverged_operation_error(
    store: &RecoveryStore,
    cursor: ContentId,
    operation: &Operation,
    live_view: &View,
    live_index_bytes: Option<&[u8]>,
    expected_after: &View,
) -> Result<Error> {
    let scopes = diverged_scopes(store, live_view, live_index_bytes, expected_after, None)?;
    Ok(Error::Diverged(Box::new(DivergedDetails {
        message: format!(
            "current repository state diverged from operation {}'s recorded after-view {} (diverging scope: {}); restore the target state explicitly with `git2 restore --view {}` (full view id {})",
            cursor,
            operation.after,
            describe_scopes(&scopes),
            short_prefix(operation.before),
            operation.before
        ),
        operation_id: cursor.to_hex(),
        expected_view: Some(operation.after.to_hex()),
        restore_view: operation.before.to_hex(),
        scopes: scopes.into_iter().map(str::to_owned).collect(),
        external_git: false,
    })))
}

fn short_prefix(id: ContentId) -> String {
    id.to_hex()[..SHORT_PREFIX_HEX_LEN].to_owned()
}

fn describe_scopes(scopes: &[&str]) -> String {
    if scopes.is_empty() {
        "unrecognized scope".to_owned()
    } else {
        scopes.join(", ")
    }
}

/// Name the modeled scopes that differ between two views, ignoring index stat-cache noise.
fn diverged_scopes(
    store: &RecoveryStore,
    left: &View,
    left_index_override: Option<&[u8]>,
    right: &View,
    right_index_override: Option<&[u8]>,
) -> Result<Vec<&'static str>> {
    let mut scopes = Vec::new();
    if left.head != right.head {
        scopes.push("HEAD");
    }
    if left.refs != right.refs {
        scopes.push("refs");
    }
    let index_changed = match (left.index, right.index) {
        (None, None) => false,
        (Some(left_id), Some(right_id)) if left_id == right_id => false,
        (Some(left_id), Some(right_id)) => {
            let left_bytes = load_index_bytes(store, left_id, left_index_override)?;
            let right_bytes = load_index_bytes(store, right_id, right_index_override)?;
            semantic_index_entries(store, left, &left_bytes)?
                != semantic_index_entries(store, right, &right_bytes)?
        }
        _ => true,
    };
    if index_changed {
        scopes.push("index");
    }
    if left.files != right.files {
        scopes.push("worktree");
    }
    if left.shallow_oids != right.shallow_oids {
        scopes.push("shallow");
    }
    if left.conflict_pseudo != right.conflict_pseudo {
        scopes.push("conflict-state");
    }
    Ok(scopes)
}

/// Compare two views semantically, allowing raw index stat-cache differences while
/// requiring identical `HEAD`, refs, captured files, shallow grafts, conflict
/// pseudo-files, and staged index entry tuples (path, stage, mode, OID, and semantic flags).
pub(crate) fn views_semantically_equal(
    store: &RecoveryStore,
    left_id: ContentId,
    left: &View,
    left_index_override: Option<&[u8]>,
    right_id: ContentId,
    right: &View,
    right_index_override: Option<&[u8]>,
) -> Result<bool> {
    if left_id == right_id {
        return Ok(true);
    }
    if left.head != right.head
        || left.refs != right.refs
        || left.files != right.files
        || left.shallow_oids != right.shallow_oids
        || left.conflict_pseudo != right.conflict_pseudo
    {
        return Ok(false);
    }
    match (left.index, right.index) {
        (None, None) => Ok(true),
        (Some(_), None) | (None, Some(_)) => Ok(false),
        (Some(left_idx_id), Some(right_idx_id)) if left_idx_id == right_idx_id => Ok(true),
        (Some(left_idx_id), Some(right_idx_id)) => {
            let left_bytes = load_index_bytes(store, left_idx_id, left_index_override)?;
            let right_bytes = load_index_bytes(store, right_idx_id, right_index_override)?;
            let left_semantic = semantic_index_entries(store, left, &left_bytes)?;
            let right_semantic = semantic_index_entries(store, right, &right_bytes)?;
            Ok(left_semantic == right_semantic)
        }
    }
}

fn load_index_bytes(
    store: &RecoveryStore,
    id: ContentId,
    override_bytes: Option<&[u8]>,
) -> Result<Vec<u8>> {
    if let Some(bytes) = override_bytes
        && ContentId::for_bytes(bytes) == id
    {
        return Ok(bytes.to_vec());
    }
    store.read_content_bounded(id, MAX_CAS_BYTES)
}

#[derive(PartialEq, Eq)]
struct SemanticIndexEntry {
    path: Vec<u8>,
    stage: u32,
    mode: gix::index::entry::Mode,
    id: gix::ObjectId,
    flags: Flags,
}

fn semantic_index_entries(
    store: &RecoveryStore,
    view: &View,
    bytes: &[u8],
) -> Result<Vec<SemanticIndexEntry>> {
    let state = decode_index(bytes)?;
    validate_index_with(&state, view.has_conflicts())?;
    let state = crate::repository::expand_index_from_view(store, view, &state)?;
    let mask =
        Flags::STAGE_MASK | Flags::ASSUME_VALID | Flags::INTENT_TO_ADD | Flags::SKIP_WORKTREE;
    Ok(state
        .entries()
        .iter()
        .map(|entry| SemanticIndexEntry {
            path: entry.path(&state).to_vec(),
            stage: entry.stage_raw(),
            mode: entry.mode,
            id: entry.id,
            flags: entry.flags & mask,
        })
        .collect())
}
