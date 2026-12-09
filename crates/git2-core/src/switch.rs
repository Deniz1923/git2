//! Native `git2 switch` branch/HEAD switching with dirty-worktree overwrite protection.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;

use bstr::{BString, ByteSlice};
use gix::ignore::glob::pattern::Case;
use gix::index::entry::{Flags, Mode, Stat};

use crate::commit;
use crate::hooks::{self, HookOptions};
use crate::object::{Commit, GitOid, ObjectFormat, ObjectKind, hash_object_in};
use crate::paths::{CheckedRoot, PathEntryKind};
use crate::recovery::{
    CapturePolicy, ContentId, FileKind, FileRecord, MAX_CAS_BYTES, RecoveryStore, View,
};
use crate::reflog;
use crate::refs;
use crate::repository::{LocalRepository, known_cas_for_view};
use crate::reset::{flatten_tree, persist_target_view, rebuild_refs, trim_newline};
use crate::restore::{
    IgnoreProfile, MAX_SYMLINK_TARGET_BYTES, ancestor_dir_set, check_nested_git_dir,
    component_count, decode_view_index_readonly, ensure_no_foreign_locks, file_map,
    has_ancestor_in, is_gitignore_path, join_rel, mark_ancestors, mark_kept_dir,
    push_dir_lifecycle_actions, split_refs,
};
use crate::retention::MAX_OBJECT_BYTES;
use crate::stage::RepoFilter;
use crate::store::{BoundedReader, ObjectStore};
use crate::transaction::{self, Action, EntryState, Failpoint, MutationPlan, escape_path_bytes};
use crate::{Error, Result};

/// Target specification for `git2 switch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchTarget {
    /// Switch to an existing local branch (`refs/heads/<name>`).
    Branch(String),
    /// Create (or reset when `force = true`) `<name>` at `start_point` (default `HEAD`) and switch to it.
    Create {
        name: String,
        start_point: Option<String>,
        force: bool,
    },
    /// Detach `HEAD` at `commit` (default `HEAD`).
    Detach { commit: Option<String> },
}

/// Summary returned after a durable `git2 switch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchOutcome {
    pub operation_id: ContentId,
    pub after_view: ContentId,
    pub target_commit: GitOid,
    pub detached: bool,
    pub branch: Option<BString>,
    pub changed: bool,
    /// Warnings from post-checkout hooks that failed without aborting the switch.
    pub warnings: Vec<String>,
}

/// A tree entry that switch may update in the index. Gitlinks are index-only: their worktree
/// directories are opaque and never materialized, removed, or inspected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SwitchEntryKind {
    File(FileKind),
    Gitlink,
}

#[derive(Clone, Copy)]
struct IndexEntryInfo {
    kind: SwitchEntryKind,
    mode: Mode,
    oid: GitOid,
    flags: Flags,
    stat: Stat,
    is_intent_to_add: bool,
}

struct TargetPlan {
    target_commit: GitOid,
    new_head: BString,
    new_refs: Vec<(BString, BString)>,
    ref_action: Option<Action>,
    detached: bool,
    branch: Option<BString>,
    command: String,
    no_op: bool,
    /// Label Git uses on the right-hand side of `checkout: moving from ... to ...`.
    checkout_label: String,
    /// `(full ref, message)` for a branch created or reset by `-c` / `-C`.
    branch_log: Option<(BString, BString)>,
}

/// Switch branches or detach `HEAD`, preserving clean/non-conflicting local edits and refusing
/// before mutation if any local change or untracked file would be overwritten.
///
/// # Errors
///
/// Returns an error if the repository is not adopted, has a pending transaction, the target
/// branch/revision is invalid or missing, local staged/unstaged/untracked/ignored state would be
/// overwritten, a foreign Git lock exists, or durable execution fails.
pub fn apply(repo: &LocalRepository, target: &SwitchTarget) -> Result<SwitchOutcome> {
    apply_with_options(repo, target, HookOptions::resolve(repo, false, false)?)
}

/// Switch branches or detach `HEAD` with an explicit hook opt-in policy.
///
/// # Errors
///
/// Returns the same target, dirty-worktree, lock, and durability errors as [`apply`].
pub fn apply_with_options(
    repo: &LocalRepository,
    target: &SwitchTarget,
    options: HookOptions,
) -> Result<SwitchOutcome> {
    apply_with_options_with_hook(repo, target, options, |_| Ok(()))
}

#[doc(hidden)]
pub fn apply_with_hook(
    repo: &LocalRepository,
    target: &SwitchTarget,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<SwitchOutcome> {
    apply_with_options_with_hook(
        repo,
        target,
        HookOptions::resolve(repo, false, false)?,
        hook,
    )
}

#[doc(hidden)]
pub fn apply_with_options_with_hook(
    repo: &LocalRepository,
    target: &SwitchTarget,
    options: HookOptions,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<SwitchOutcome> {
    let store = RecoveryStore::open(repo.git_dir())?.with_format(repo.object_format());
    let lock = store.try_lock()?;
    if store.has_pending()? {
        return Err(Error::UnsupportedRepository(
            "a pending transaction exists; reconcile or inspect it with `recover` first".to_owned(),
        ));
    }

    repo.import_external_changes_locked(&store, &lock)?;
    let expected_head = store.head()?;
    let policy = store.policy()?;
    let (live_view_id, live_view) = repo.capture_live_view_readonly(policy)?;
    let live_index = decode_view_index_readonly(repo.git_dir(), &live_view)?;

    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let old_commit = refs::resolve_revision_oid_with_reader(repo, &mut reader, "HEAD", true)
        .unwrap_or_else(|_| ObjectFormat::Sha1.zero());

    let resolved = resolve_switch_target(repo, &mut reader, &live_view, target)?;
    if resolved.no_op {
        let outcome = SwitchOutcome {
            operation_id: expected_head,
            after_view: live_view_id,
            target_commit: resolved.target_commit,
            detached: resolved.detached,
            branch: resolved.branch,
            changed: false,
            warnings: Vec::new(),
        };
        drop(lock);
        return finish_switch(outcome, repo, options, old_commit);
    }

    let source_tree = read_current_head_tree(&mut reader, &live_view)?;
    let (target_head_tree, target_tree) = read_commit_tree(&mut reader, resolved.target_commit)?;
    let known_cas = known_cas_for_view(&live_view);

    let committer = reflog::committer(repo)?;
    let (actions, target_view_id) = build_switch_plan(
        repo,
        &store,
        &objects,
        &mut reader,
        &known_cas,
        &source_tree,
        &target_tree,
        target_head_tree,
        &live_view,
        live_index.as_ref(),
        &resolved,
        policy,
        &committer,
    )?;

    if actions.is_empty() && target_view_id == live_view_id {
        let outcome = SwitchOutcome {
            operation_id: expected_head,
            after_view: live_view_id,
            target_commit: resolved.target_commit,
            detached: resolved.detached,
            branch: resolved.branch,
            changed: false,
            warnings: Vec::new(),
        };
        drop(lock);
        return finish_switch(outcome, repo, options, old_commit);
    }

    let changes = MutationPlan::changes_for_actions(&actions);
    let plan = MutationPlan {
        expected_head,
        before_view: live_view_id,
        target_view: target_view_id,
        command: BString::from(resolved.command),
        actions,
        changes,
    };
    let operation_id = transaction::run_locked_with_hook(repo, &store, &lock, &plan, hook)?;
    let outcome = SwitchOutcome {
        operation_id,
        after_view: target_view_id,
        target_commit: resolved.target_commit,
        detached: resolved.detached,
        branch: resolved.branch,
        changed: true,
        warnings: Vec::new(),
    };
    drop(lock);
    finish_switch(outcome, repo, options, old_commit)
}

fn finish_switch(
    mut outcome: SwitchOutcome,
    repo: &LocalRepository,
    options: HookOptions,
    old_commit: GitOid,
) -> Result<SwitchOutcome> {
    if options.enabled() {
        let args = [
            OsString::from(old_commit.to_hex()),
            OsString::from(outcome.target_commit.to_hex()),
            OsString::from("1"),
        ];
        if let Some(warning) = hooks::run_post_hook(repo, "post-checkout", &args, false)? {
            outcome.warnings.push(warning);
        }
    }
    Ok(outcome)
}

pub(crate) struct PreparedCheckout {
    pub(crate) actions: Vec<Action>,
    pub(crate) target_index_bytes: Option<Vec<u8>>,
    pub(crate) target_files: Vec<FileRecord>,
    pub(crate) cas_writes: Vec<Vec<u8>>,
    pub(crate) trees_equal: bool,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_checkout_only(
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    live_view: &View,
    live_index: Option<&gix::index::State>,
    target_commit: GitOid,
    policy: CapturePolicy,
) -> Result<PreparedCheckout> {
    let source_tree = read_current_head_tree(reader, live_view)?;
    let (target_head_tree, target_tree) = read_commit_tree(reader, target_commit)?;
    if source_tree == target_tree {
        return Ok(PreparedCheckout {
            actions: Vec::new(),
            target_index_bytes: None,
            target_files: live_view.files.clone(),
            cas_writes: Vec::new(),
            trees_equal: true,
        });
    }
    let prepared = prepare_two_tree_checkout(
        repo,
        reader,
        &source_tree,
        &target_tree,
        target_head_tree,
        live_view,
        live_index,
        policy,
    )?;
    Ok(PreparedCheckout {
        actions: prepared.actions,
        target_index_bytes: prepared.target_index_bytes,
        target_files: prepared.target_files,
        cas_writes: prepared.cas_writes,
        trees_equal: false,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_switch_plan(
    repo: &LocalRepository,
    store: &RecoveryStore,
    objects: &ObjectStore,
    reader: &mut BoundedReader,
    known_cas: &BTreeSet<ContentId>,
    source_tree: &BTreeMap<BString, (SwitchEntryKind, GitOid)>,
    target_tree: &BTreeMap<BString, (SwitchEntryKind, GitOid)>,
    target_head_tree: GitOid,
    live_view: &View,
    live_index: Option<&gix::index::State>,
    resolved: &TargetPlan,
    policy: CapturePolicy,
    committer: &crate::object::Signature,
) -> Result<(Vec<Action>, ContentId)> {
    let (branch_log, head_log) = switch_reflog_actions(repo, live_view, resolved, committer)?;

    if source_tree == target_tree {
        let mut actions = Vec::new();
        actions.extend(branch_log);
        if let Some(action) = &resolved.ref_action {
            actions.push(action.clone());
        }
        actions.extend(head_log);
        if live_view.head != resolved.new_head {
            actions.push(Action::WriteHead {
                expected_before: live_view.head.clone(),
                target: resolved.new_head.clone(),
            });
        }
        ensure_no_foreign_locks(&repo.meta_root()?, &actions)?;
        let view_id = commit::persist_commit_view(
            store,
            objects,
            known_cas,
            live_view,
            live_index,
            resolved.new_head.clone(),
            resolved.new_refs.clone(),
            &BTreeMap::new(),
        )?;
        return Ok((actions, view_id));
    }

    let prepared = prepare_two_tree_checkout(
        repo,
        reader,
        source_tree,
        target_tree,
        target_head_tree,
        live_view,
        live_index,
        policy,
    )?;
    let mut actions = prepared.actions;
    actions.extend(branch_log);
    if let Some(action) = &resolved.ref_action {
        actions.push(action.clone());
    }
    actions.extend(head_log);
    if live_view.head != resolved.new_head {
        actions.push(Action::WriteHead {
            expected_before: live_view.head.clone(),
            target: resolved.new_head.clone(),
        });
    }
    ensure_no_foreign_locks(&repo.meta_root()?, &actions)?;
    let view_id = persist_target_view(
        store,
        objects,
        known_cas,
        resolved.new_head.clone(),
        resolved.new_refs.clone(),
        prepared.target_index_bytes.as_deref(),
        prepared.target_files,
        prepared.cas_writes,
        live_view.ref_storage,
        &live_view.shallow_oids,
    )?;
    Ok((actions, view_id))
}

fn switch_reflog_actions(
    repo: &LocalRepository,
    live_view: &View,
    resolved: &TargetPlan,
    committer: &crate::object::Signature,
) -> Result<(Option<Action>, Option<Action>)> {
    let old_oid = reflog::head_oid(live_view)?;
    let from_label = refs::view_head_target_ref(live_view)?
        .and_then(|target| {
            target
                .as_slice()
                .strip_prefix(b"refs/heads/")
                .map(BString::from)
        })
        .unwrap_or_else(|| BString::from(old_oid.to_hex()));
    let mut message = BString::from(b"checkout: moving from ".to_vec());
    message.extend_from_slice(from_label.as_slice());
    message.extend_from_slice(b" to ");
    message.extend_from_slice(resolved.checkout_label.as_bytes());
    let head_log = reflog::append_action_for_ref(
        repo,
        b"HEAD",
        old_oid,
        resolved.target_commit,
        message.as_slice(),
        committer,
    )?;
    let branch_log = match &resolved.branch_log {
        Some((full_ref, branch_message)) => reflog::append_action_for_ref(
            repo,
            full_ref.as_slice(),
            reflog::zero_oid_in(repo.object_format()),
            resolved.target_commit,
            branch_message.as_slice(),
            committer,
        )?,
        None => None,
    };
    Ok((branch_log, head_log))
}

#[allow(clippy::too_many_lines)]
fn resolve_switch_target(
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    live_view: &View,
    target: &SwitchTarget,
) -> Result<TargetPlan> {
    let (packed, mut loose) = split_refs(&live_view.refs);
    match target {
        SwitchTarget::Branch(name) => {
            let full_ref = refs::validate_short_ref_name("branch", name, "refs/heads/")?;
            let lookup = refs::lookup_ref_in_view(live_view, full_ref.as_slice())?;
            let oid = lookup.resolved_oid.ok_or_else(|| {
                Error::UnsupportedRepository(format!(
                    "unknown local branch {name:?}; pass `-c {name}` to create it or `--detach` for tags/commits"
                ))
            })?;
            let target_commit = refs::peel_to_commit(reader, oid)?;
            let new_head = BString::from(format!("ref: refs/heads/{name}\n"));
            let no_op = live_view.head == new_head;
            Ok(TargetPlan {
                target_commit,
                new_head,
                new_refs: rebuild_refs(packed, loose),
                ref_action: None,
                detached: false,
                branch: Some(BString::from(name.as_str())),
                command: format!("switch {name}"),
                no_op,
                checkout_label: name.clone(),
                branch_log: None,
            })
        }
        SwitchTarget::Create {
            name,
            start_point,
            force,
        } => {
            let full_ref = refs::validate_short_ref_name("branch", name, "refs/heads/")?;
            let lookup = refs::lookup_ref_in_view(live_view, full_ref.as_slice())?;
            if !*force && (lookup.resolved_oid.is_some() || lookup.loose_bytes.is_some()) {
                return Err(Error::UnsupportedRepository(format!(
                    "branch {name:?} already exists; use `-C {name}` to force reset it"
                )));
            }
            let existing_names = refs::collect_view_ref_names(live_view)?;
            refs::check_ref_df_conflict(
                &existing_names,
                full_ref.as_slice(),
                force.then_some(full_ref.as_slice()),
            )?;

            let rev = start_point.as_deref().unwrap_or("HEAD");
            let target_commit = refs::resolve_revision_oid_with_reader(repo, reader, rev, true)?;
            let oid_line = BString::from(format!("{target_commit}\n"));
            let new_head = BString::from(format!("ref: refs/heads/{name}\n"));

            let mut branch_message = BString::from(if *force && lookup.resolved_oid.is_some() {
                b"branch: Reset to ".to_vec()
            } else {
                b"branch: Created from ".to_vec()
            });
            branch_message.extend_from_slice(rev.as_bytes());
            let branch_log = Some((full_ref.clone(), branch_message));

            let ref_action = if lookup.loose_bytes.as_ref() == Some(&oid_line)
                && lookup.resolved_oid == Some(target_commit)
            {
                None
            } else {
                loose.insert(full_ref.clone(), oid_line.clone());
                Some(Action::WriteRef {
                    name: full_ref,
                    expected_before: lookup.loose_bytes,
                    target: oid_line,
                })
            };
            let no_op = ref_action.is_none() && live_view.head == new_head;
            let command = match (force, start_point) {
                (false, None) => format!("switch -c {name}"),
                (false, Some(start)) => format!("switch -c {name} {start}"),
                (true, None) => format!("switch -C {name}"),
                (true, Some(start)) => format!("switch -C {name} {start}"),
            };
            Ok(TargetPlan {
                target_commit,
                new_head,
                new_refs: rebuild_refs(packed, loose),
                ref_action,
                detached: false,
                branch: Some(BString::from(name.as_str())),
                command,
                no_op,
                checkout_label: name.clone(),
                branch_log,
            })
        }
        SwitchTarget::Detach { commit } => {
            let rev = commit.as_deref().unwrap_or("HEAD");
            let target_commit = refs::resolve_revision_oid_with_reader(repo, reader, rev, true)?;
            let new_head = BString::from(format!("{target_commit}\n"));
            let no_op = live_view.head == new_head;
            let command = match commit {
                Some(rev_arg) => format!("switch --detach {rev_arg}"),
                None => "switch --detach".to_owned(),
            };
            Ok(TargetPlan {
                target_commit,
                new_head,
                new_refs: rebuild_refs(packed, loose),
                ref_action: None,
                detached: true,
                branch: None,
                command,
                no_op,
                checkout_label: rev.to_owned(),
                branch_log: None,
            })
        }
    }
}

fn read_current_head_tree(
    reader: &mut BoundedReader,
    live_view: &View,
) -> Result<BTreeMap<BString, (SwitchEntryKind, GitOid)>> {
    let trimmed = trim_newline(live_view.head.as_slice());
    let head_commit = if let Some(target_ref) = trimmed.strip_prefix(b"ref: ") {
        let (_, oid) = refs::resolve_view_ref(live_view, target_ref)?;
        match oid {
            Some(oid) => refs::peel_to_commit(reader, oid)?,
            None => return Ok(BTreeMap::new()),
        }
    } else {
        let oid = GitOid::from_hex(trimmed)?;
        refs::peel_to_commit(reader, oid)?
    };
    Ok(read_commit_tree(reader, head_commit)?.1)
}

#[allow(clippy::type_complexity)]
fn read_commit_tree(
    reader: &mut BoundedReader,
    commit_oid: GitOid,
) -> Result<(GitOid, BTreeMap<BString, (SwitchEntryKind, GitOid)>)> {
    let obj = reader.read(commit_oid)?;
    if obj.kind != ObjectKind::Commit {
        return Err(Error::CorruptObject(format!(
            "object {commit_oid} is a {}, expected commit",
            obj.kind
        )));
    }
    let commit = Commit::parse(&obj.data)?;
    let mut files = BTreeMap::new();
    let mut gitlinks = BTreeMap::new();
    flatten_tree(reader, commit.tree, b"", &mut files, &mut gitlinks)?;
    let mut tree_entries: BTreeMap<BString, (SwitchEntryKind, GitOid)> = files
        .into_iter()
        .map(|(path, (kind, oid))| (path, (SwitchEntryKind::File(kind), oid)))
        .collect();
    tree_entries.extend(
        gitlinks
            .into_iter()
            .map(|(path, oid)| (path, (SwitchEntryKind::Gitlink, oid))),
    );
    Ok((commit.tree, tree_entries))
}

struct PreparedSwitch {
    actions: Vec<Action>,
    target_index_bytes: Option<Vec<u8>>,
    target_files: Vec<FileRecord>,
    cas_writes: Vec<Vec<u8>>,
}

struct TwoTreePlan {
    remove_paths: BTreeSet<BString>,
    write_targets: BTreeMap<BString, (SwitchEntryKind, GitOid)>,
    new_index_entries: BTreeMap<BString, IndexEntryInfo>,
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn prepare_two_tree_checkout(
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    source_tree: &BTreeMap<BString, (SwitchEntryKind, GitOid)>,
    target_tree: &BTreeMap<BString, (SwitchEntryKind, GitOid)>,
    target_head_tree: GitOid,
    live_view: &View,
    live_index: Option<&gix::index::State>,
    policy: CapturePolicy,
) -> Result<PreparedSwitch> {
    let empty_index = gix::index::State::new(repo.object_format().to_gix());
    let base_index = live_index.unwrap_or(&empty_index);
    let current_index_map = extract_index_map(base_index, repo.object_format())?;
    let worktree = CheckedRoot::open(repo.workdir())?;
    let mut clean_filter = RepoFilter::new_clean(repo, base_index)?;

    let skip_worktree =
        crate::sparse::effective_skip_paths(repo, Some(base_index), target_tree.keys().cloned())?;
    let two_tree = plan_two_tree_paths(
        &worktree,
        &mut clean_filter,
        base_index,
        source_tree,
        target_tree,
        &current_index_map,
        &skip_worktree,
        policy,
    )?;

    let new_index_bytes =
        serialize_switch_index(repo, &two_tree.new_index_entries, target_head_tree)?;
    let new_index_raw = crate::repository::decode_index(&new_index_bytes)?;
    crate::repository::validate_index(&new_index_raw)?;
    let new_index = crate::repository::expand_index_from_git_dir(repo.git_dir(), &new_index_raw)?;
    let new_index_id = ContentId::for_bytes(&new_index_bytes);

    let mut cas_writes = Vec::new();
    if live_view.index != Some(new_index_id) {
        cas_writes.push(new_index_bytes.clone());
    }

    let live_map = file_map(live_view);
    let mut smudge_filter = RepoFilter::new_smudge(repo, &new_index)?;
    let (write_blobs, mut blob_cas_writes, mut target_gitignores) = materialize_written_blobs(
        reader,
        &mut smudge_filter,
        &live_map,
        &two_tree.write_targets,
        policy,
    )?;
    cas_writes.append(&mut blob_cas_writes);

    let excludes_file = repo.global_excludes_file()?;
    let case = if repo.ignore_case() {
        Case::Fold
    } else {
        Case::Sensitive
    };
    let current_profile = IgnoreProfile::for_live(
        repo.common_dir(),
        repo.workdir(),
        &worktree,
        excludes_file.clone(),
        case,
        live_index,
        Some(&new_index),
        policy,
    )?;

    let write_file_set: BTreeSet<&[u8]> = write_blobs.keys().map(|p| p.as_slice()).collect();
    let write_dirs = ancestor_dir_set(write_blobs.keys().map(|p| p.as_slice()));
    let kept_tracked: BTreeSet<BString> = two_tree
        .new_index_entries
        .keys()
        .filter(|path| !write_blobs.contains_key(*path))
        .cloned()
        .collect();
    for path in live_map.keys() {
        if !two_tree.remove_paths.contains(path)
            && !write_blobs.contains_key(path)
            && !write_dirs.contains(path)
            && !has_ancestor_in(path.as_slice(), &write_file_set)
            && is_gitignore_path(path.as_slice())
            && let Some(captured) = worktree.read_entry(path.as_slice(), policy.max_file_bytes)?
            && captured.kind != FileKind::Symlink
        {
            target_gitignores.push((path.clone(), captured.bytes));
        }
    }

    let target_profile = IgnoreProfile::from_gitignore_blobs(
        repo.common_dir(),
        repo.workdir(),
        excludes_file,
        case,
        Some(&new_index),
        target_gitignores,
    )?;

    let scan = inspect_switch_worktree(
        &worktree,
        policy,
        &live_map,
        &two_tree.remove_paths,
        &kept_tracked,
        &write_blobs,
        &write_dirs,
        &write_file_set,
        &current_profile,
        &target_profile,
    )?;

    let actions = build_switch_actions(
        &live_map,
        &two_tree.remove_paths,
        &write_blobs,
        &write_dirs,
        &write_file_set,
        live_view.index,
        new_index_id,
        &scan,
    );

    let target_files = build_target_files(
        &live_map,
        &two_tree.remove_paths,
        &kept_tracked,
        &write_blobs,
        &target_profile,
        &scan.newly_exposed_ignored,
        &mut cas_writes,
    );

    Ok(PreparedSwitch {
        actions,
        target_index_bytes: Some(new_index_bytes),
        target_files,
        cas_writes,
    })
}

fn extract_index_map(
    index: &gix::index::State,
    format: ObjectFormat,
) -> Result<BTreeMap<BString, IndexEntryInfo>> {
    let mut map = BTreeMap::new();
    for entry in index.entries() {
        let path = BString::from(entry.path(index).as_bytes());
        let kind = match entry.mode {
            Mode::FILE => SwitchEntryKind::File(FileKind::Regular),
            Mode::FILE_EXECUTABLE => SwitchEntryKind::File(FileKind::Executable),
            Mode::SYMLINK => SwitchEntryKind::File(FileKind::Symlink),
            Mode::COMMIT => SwitchEntryKind::Gitlink,
            _ => {
                return Err(Error::UnsupportedRepository(format!(
                    "unsupported staged entry mode {:?} for {}",
                    entry.mode,
                    escape_path_bytes(path.as_slice())
                )));
            }
        };
        let oid = GitOid::from_raw(entry.id.as_slice(), format)?;
        map.insert(
            path,
            IndexEntryInfo {
                kind,
                mode: entry.mode,
                oid,
                flags: entry.flags,
                stat: entry.stat,
                is_intent_to_add: entry.flags.contains(Flags::INTENT_TO_ADD),
            },
        );
    }
    Ok(map)
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn plan_two_tree_paths(
    worktree: &CheckedRoot,
    clean_filter: &mut RepoFilter<'_>,
    base_index: &gix::index::State,
    source_tree: &BTreeMap<BString, (SwitchEntryKind, GitOid)>,
    target_tree: &BTreeMap<BString, (SwitchEntryKind, GitOid)>,
    current_index: &BTreeMap<BString, IndexEntryInfo>,
    skip_worktree: &BTreeSet<BString>,
    policy: CapturePolicy,
) -> Result<TwoTreePlan> {
    let mut all_paths: BTreeSet<&BString> = BTreeSet::new();
    all_paths.extend(source_tree.keys());
    all_paths.extend(target_tree.keys());

    let mut new_index_entries = current_index.clone();
    let mut remove_paths = BTreeSet::new();
    let mut write_targets = BTreeMap::new();

    for path in all_paths {
        let o = source_tree.get(path).copied();
        let t = target_tree.get(path).copied();
        if o == t {
            continue;
        }
        let i = current_index.get(path).copied();
        if matches!(o, Some((SwitchEntryKind::Gitlink, _)))
            || matches!(t, Some((SwitchEntryKind::Gitlink, _)))
        {
            // Submodule directories stay exactly as they are; only the pinned index entry moves.
            let old_oid = match o {
                Some((SwitchEntryKind::Gitlink, oid)) => Some(oid),
                None => None,
                _ => {
                    return Err(Error::UnsupportedRepository(format!(
                        "file/directory conflict at {} blocks switch",
                        escape_path_bytes(path.as_slice())
                    )));
                }
            };
            let target_oid = match t {
                Some((SwitchEntryKind::Gitlink, oid)) => Some(oid),
                None => None,
                _ => {
                    return Err(Error::UnsupportedRepository(format!(
                        "file/directory conflict at {} blocks switch",
                        escape_path_bytes(path.as_slice())
                    )));
                }
            };
            if target_oid.is_some()
                && !matches!(
                    worktree.entry_kind(path.as_slice()),
                    Ok(Some(PathEntryKind::Directory))
                )
            {
                return Err(Error::UnsupportedRepository(format!(
                    "submodule {} is not checked out; git2 switch never creates or populates submodule worktrees",
                    escape_path_bytes(path.as_slice())
                )));
            }
            match i {
                Some(idx) if idx.kind == SwitchEntryKind::Gitlink => {
                    if old_oid.is_none_or(|oid| idx.oid != oid)
                        && target_oid.is_none_or(|oid| idx.oid != oid)
                    {
                        return Err(Error::UnsupportedRepository(format!(
                            "local staged changes to {} would be overwritten by switch",
                            escape_path_bytes(path.as_slice())
                        )));
                    }
                    match target_oid {
                        Some(oid) => {
                            new_index_entries.insert(
                                path.clone(),
                                new_index_entry(SwitchEntryKind::Gitlink, oid, idx.flags),
                            );
                        }
                        None => {
                            new_index_entries.remove(path);
                        }
                    }
                }
                Some(_) => {
                    return Err(Error::UnsupportedRepository(format!(
                        "file/directory conflict at {} blocks switch",
                        escape_path_bytes(path.as_slice())
                    )));
                }
                None if target_oid.is_some() => {
                    // Git leaves an unpopulated submodule directory to the caller; so do we.
                    let oid = target_oid.expect("checked above");
                    new_index_entries.insert(
                        path.clone(),
                        new_index_entry(SwitchEntryKind::Gitlink, oid, Flags::empty()),
                    );
                }
                None => {}
            }
            continue;
        }
        match (o, t) {
            (Some(old_entry), None) => match i {
                Some(idx_entry)
                    if !idx_entry.is_intent_to_add
                        && (idx_entry.kind, idx_entry.oid) == old_entry =>
                {
                    if let Some(disk) =
                        worktree.read_entry(path.as_slice(), policy.max_file_bytes)?
                    {
                        if !disk_entry_matches(
                            path.as_slice(),
                            &disk,
                            idx_entry.kind,
                            idx_entry.oid,
                            clean_filter,
                            base_index,
                        )? {
                            return Err(Error::UnsupportedRepository(format!(
                                "local changes to {} would be overwritten by switch",
                                escape_path_bytes(path.as_slice())
                            )));
                        }
                    } else if worktree.entry_kind(path.as_slice())?.is_some() {
                        return Err(Error::UnsupportedRepository(format!(
                            "local entry at {} would be overwritten by switch",
                            escape_path_bytes(path.as_slice())
                        )));
                    }
                    new_index_entries.remove(path);
                    remove_paths.insert(path.clone());
                }
                Some(_) => {
                    return Err(Error::UnsupportedRepository(format!(
                        "local staged changes to {} would be overwritten by switch",
                        escape_path_bytes(path.as_slice())
                    )));
                }
                None => {
                    if matches!(
                        worktree.entry_kind(path.as_slice())?,
                        Some(kind) if kind != PathEntryKind::Directory
                    ) {
                        return Err(Error::UnsupportedRepository(format!(
                            "local changes to {} would be overwritten by switch",
                            escape_path_bytes(path.as_slice())
                        )));
                    }
                }
            },
            (None, Some(new_entry)) => {
                if let Some(idx_entry) = i {
                    if idx_entry.flags.contains(Flags::SKIP_WORKTREE) && !idx_entry.is_intent_to_add
                    {
                        if (idx_entry.kind, idx_entry.oid) != new_entry {
                            return Err(staged_switch_conflict(path));
                        }
                        new_index_entries.insert(
                            path.clone(),
                            new_index_entry(new_entry.0, new_entry.1, idx_entry.flags),
                        );
                        continue;
                    }
                    if !idx_entry.is_intent_to_add
                        && (idx_entry.kind, idx_entry.oid) == new_entry
                        && let Some(disk) =
                            worktree.read_entry(path.as_slice(), policy.max_file_bytes)?
                        && disk_entry_matches(
                            path.as_slice(),
                            &disk,
                            idx_entry.kind,
                            idx_entry.oid,
                            clean_filter,
                            base_index,
                        )?
                    {
                        continue;
                    }
                    return Err(Error::UnsupportedRepository(format!(
                        "local changes to {} would be overwritten by switch",
                        escape_path_bytes(path.as_slice())
                    )));
                }
                if matches!(
                    optional_entry_kind(worktree, path.as_slice(), &remove_paths)?,
                    Some(kind) if kind != PathEntryKind::Directory
                ) {
                    return Err(Error::UnsupportedRepository(format!(
                        "untracked file {} would be overwritten by switch",
                        escape_path_bytes(path.as_slice())
                    )));
                }
                if skip_worktree.contains(path) {
                    // A path newly added outside the sparse cone stays absent and keeps the
                    // skip-worktree flag, exactly as Git's two-tree checkout does.
                    new_index_entries.insert(
                        path.clone(),
                        new_index_entry(
                            new_entry.0,
                            new_entry.1,
                            Flags::EXTENDED | Flags::SKIP_WORKTREE,
                        ),
                    );
                    continue;
                }
                new_index_entries.insert(
                    path.clone(),
                    new_index_entry(new_entry.0, new_entry.1, Flags::empty()),
                );
                write_targets.insert(path.clone(), new_entry);
            }
            (Some(old_entry), Some(new_entry)) => {
                if let Some(idx_entry) = i {
                    if idx_entry.flags.contains(Flags::SKIP_WORKTREE) && !idx_entry.is_intent_to_add
                    {
                        let staged = (idx_entry.kind, idx_entry.oid);
                        if staged != old_entry && staged != new_entry {
                            return Err(staged_switch_conflict(path));
                        }
                        new_index_entries.insert(
                            path.clone(),
                            new_index_entry(new_entry.0, new_entry.1, idx_entry.flags),
                        );
                        continue;
                    }
                    if !idx_entry.is_intent_to_add
                        && (idx_entry.kind, idx_entry.oid) == new_entry
                        && let Some(disk) =
                            worktree.read_entry(path.as_slice(), policy.max_file_bytes)?
                        && disk_entry_matches(
                            path.as_slice(),
                            &disk,
                            idx_entry.kind,
                            idx_entry.oid,
                            clean_filter,
                            base_index,
                        )?
                    {
                        continue;
                    }
                    if idx_entry.is_intent_to_add || (idx_entry.kind, idx_entry.oid) != old_entry {
                        return Err(Error::UnsupportedRepository(format!(
                            "local staged changes to {} would be overwritten by switch",
                            escape_path_bytes(path.as_slice())
                        )));
                    }
                    let disk = worktree
                        .read_entry(path.as_slice(), policy.max_file_bytes)?
                        .ok_or_else(|| {
                            Error::UnsupportedRepository(format!(
                                "local deletion of {} would be overwritten by switch",
                                escape_path_bytes(path.as_slice())
                            ))
                        })?;
                    if !disk_entry_matches(
                        path.as_slice(),
                        &disk,
                        old_entry.0,
                        old_entry.1,
                        clean_filter,
                        base_index,
                    )? {
                        return Err(Error::UnsupportedRepository(format!(
                            "local changes to {} would be overwritten by switch",
                            escape_path_bytes(path.as_slice())
                        )));
                    }
                    new_index_entries.insert(
                        path.clone(),
                        new_index_entry(new_entry.0, new_entry.1, idx_entry.flags),
                    );
                    write_targets.insert(path.clone(), new_entry);
                } else {
                    return Err(Error::UnsupportedRepository(format!(
                        "local deletion of {} would be overwritten by switch",
                        escape_path_bytes(path.as_slice())
                    )));
                }
            }
            (None, None) => {}
        }
    }

    Ok(TwoTreePlan {
        remove_paths,
        write_targets,
        new_index_entries,
    })
}

fn staged_switch_conflict(path: &[u8]) -> Error {
    Error::UnsupportedRepository(format!(
        "local staged changes to {} would be overwritten by switch",
        escape_path_bytes(path)
    ))
}

fn optional_entry_kind(
    worktree: &CheckedRoot,
    path: &[u8],
    remove_paths: &BTreeSet<BString>,
) -> Result<Option<PathEntryKind>> {
    match worktree.entry_kind(path) {
        Ok(kind) => Ok(kind),
        Err(Error::Io(error))
            if error.raw_os_error() == Some(rustix::io::Errno::NOTDIR.raw_os_error()) =>
        {
            let removed_set: BTreeSet<&[u8]> = remove_paths.iter().map(|p| p.as_slice()).collect();
            if has_ancestor_in(path, &removed_set) {
                Ok(None)
            } else {
                Err(Error::UnsupportedRepository(format!(
                    "local file blocks target directory for {}",
                    escape_path_bytes(path)
                )))
            }
        }
        Err(error) => Err(error),
    }
}

fn new_index_entry(kind: SwitchEntryKind, oid: GitOid, flags: Flags) -> IndexEntryInfo {
    let mode = match kind {
        SwitchEntryKind::File(FileKind::Regular) => Mode::FILE,
        SwitchEntryKind::File(FileKind::Executable) => Mode::FILE_EXECUTABLE,
        SwitchEntryKind::File(FileKind::Symlink) => Mode::SYMLINK,
        SwitchEntryKind::Gitlink => Mode::COMMIT,
    };
    IndexEntryInfo {
        kind,
        mode,
        oid,
        flags,
        stat: Stat::default(),
        is_intent_to_add: flags.contains(Flags::INTENT_TO_ADD),
    }
}

fn disk_entry_matches(
    path: &[u8],
    disk: &crate::paths::CapturedEntry,
    expected_kind: SwitchEntryKind,
    expected_oid: GitOid,
    clean_filter: &mut RepoFilter<'_>,
    base_index: &gix::index::State,
) -> Result<bool> {
    let SwitchEntryKind::File(expected_kind) = expected_kind else {
        // A submodule worktree is opaque; its checked-out commit is not a blob in this store.
        return Ok(false);
    };
    if disk.kind != expected_kind {
        return Ok(false);
    }
    let git_bytes = if disk.kind == FileKind::Symlink {
        disk.bytes.clone()
    } else {
        clean_filter.convert_to_git(path, &disk.bytes, base_index)?
    };
    Ok(hash_object_in(ObjectKind::Blob, &git_bytes, expected_oid.format()) == expected_oid)
}

fn serialize_switch_index(
    repo: &LocalRepository,
    entries: &BTreeMap<BString, IndexEntryInfo>,
    target_head_tree: GitOid,
) -> Result<Vec<u8>> {
    let mut state = gix::index::State::new(repo.object_format().to_gix());
    for (path, info) in entries {
        let gix_oid = gix::ObjectId::from_bytes_or_panic(info.oid.as_slice());
        state.dangerously_push_entry(info.stat, gix_oid, info.flags, info.mode, path.as_bstr());
    }
    crate::reset::serialize_index_for(repo, &mut state, Some(target_head_tree))
}

#[allow(clippy::type_complexity)]
fn materialize_written_blobs(
    reader: &mut BoundedReader,
    filter: &mut RepoFilter<'_>,
    live_map: &BTreeMap<BString, EntryState>,
    write_targets: &BTreeMap<BString, (SwitchEntryKind, GitOid)>,
    policy: CapturePolicy,
) -> Result<(
    BTreeMap<BString, (EntryState, Vec<u8>)>,
    Vec<Vec<u8>>,
    Vec<(BString, Vec<u8>)>,
)> {
    let max_file = usize::try_from(policy.max_file_bytes)
        .unwrap_or(usize::MAX)
        .min(MAX_CAS_BYTES);
    let mut out = BTreeMap::new();
    let mut cas_writes = Vec::new();
    let mut gitignores = Vec::new();
    for (path, (kind, oid)) in write_targets {
        let file_kind = match kind {
            SwitchEntryKind::File(kind) => *kind,
            // Gitlinks are index-only; their worktree directories are not materialized.
            SwitchEntryKind::Gitlink => continue,
        };
        let obj = reader.read(*oid)?;
        if obj.kind != ObjectKind::Blob {
            return Err(Error::CorruptObject(format!(
                "tree entry {} points to {}, expected blob",
                escape_path_bytes(path.as_slice()),
                obj.kind
            )));
        }
        let worktree_bytes = if file_kind == FileKind::Symlink {
            if obj.data.len() > MAX_SYMLINK_TARGET_BYTES {
                return Err(Error::UnsupportedRepository(format!(
                    "target symlink {} exceeds maximum target length",
                    escape_path_bytes(path.as_slice())
                )));
            }
            obj.data
        } else {
            filter.convert_to_worktree(path.as_slice(), &obj.data, max_file)?
        };
        if worktree_bytes.len() > max_file {
            return Err(Error::UnsupportedRepository(format!(
                "target file {} exceeds persisted size limit",
                escape_path_bytes(path.as_slice())
            )));
        }
        let state = EntryState {
            kind: file_kind,
            content: ContentId::for_bytes(&worktree_bytes),
            mode: None,
        };
        if file_kind != FileKind::Symlink && is_gitignore_path(path.as_slice()) {
            gitignores.push((path.clone(), worktree_bytes.clone()));
        }
        if live_map.get(path) != Some(&state) {
            cas_writes.push(worktree_bytes.clone());
        }
        out.insert(path.clone(), (state, worktree_bytes));
    }
    Ok((out, cas_writes, gitignores))
}

struct SwitchWorktreeScan {
    existing_dirs: BTreeSet<BString>,
    dirs_with_kept_entries: BTreeSet<BString>,
    newly_exposed_ignored: Vec<(BString, EntryState, Vec<u8>)>,
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn inspect_switch_worktree(
    worktree: &CheckedRoot,
    policy: CapturePolicy,
    live_map: &BTreeMap<BString, EntryState>,
    remove_paths: &BTreeSet<BString>,
    kept_tracked: &BTreeSet<BString>,
    write_blobs: &BTreeMap<BString, (EntryState, Vec<u8>)>,
    write_dirs: &BTreeSet<BString>,
    write_file_set: &BTreeSet<&[u8]>,
    current_profile: &IgnoreProfile,
    target_profile: &IgnoreProfile,
) -> Result<SwitchWorktreeScan> {
    let live_dirs = ancestor_dir_set(live_map.keys().map(|p| p.as_slice()));
    let mut scan = SwitchWorktreeScan {
        existing_dirs: BTreeSet::new(),
        dirs_with_kept_entries: BTreeSet::new(),
        newly_exposed_ignored: Vec::new(),
    };
    let mut queue = VecDeque::new();
    queue.push_back(BString::default());

    while let Some(dir) = queue.pop_front() {
        for (name, kind) in worktree.list_dir_entries(dir.as_slice())? {
            if dir.is_empty() && name.as_slice() == b".git" {
                continue;
            }
            let rel = join_rel(dir.as_slice(), name.as_slice());
            let under_write_file = has_ancestor_in(rel.as_slice(), write_file_set);
            match kind {
                PathEntryKind::Directory => {
                    if current_profile.is_opaque(rel.as_slice())
                        || target_profile.is_opaque(rel.as_slice())
                    {
                        // Submodule worktrees are opaque during switch.
                        continue;
                    }
                    if name.as_slice() == b".git" && !dir.is_empty() {
                        check_nested_git_dir(
                            dir.as_slice(),
                            under_write_file,
                            write_dirs.contains(&dir),
                            target_profile,
                            "switch",
                        )?;
                        continue;
                    }
                    scan.existing_dirs.insert(rel.clone());
                    let must_descend = write_blobs.contains_key(&rel)
                        || under_write_file
                        || write_dirs.contains(&rel)
                        || live_dirs.contains(&rel)
                        || !current_profile.is_ignored(rel.as_slice(), true)
                        || !target_profile.is_ignored(rel.as_slice(), true);
                    if must_descend {
                        queue.push_back(rel);
                    } else {
                        // Ignored in both profiles and never captured: keep the directory
                        // itself so no `RemoveEmptyDir` action is planned for it.
                        mark_kept_dir(rel.as_slice(), &mut scan.dirs_with_kept_entries);
                    }
                }
                PathEntryKind::Other => {
                    if under_write_file
                        || write_blobs.contains_key(&rel)
                        || write_dirs.contains(&rel)
                        || live_map.contains_key(&rel)
                        || !current_profile.is_ignored(rel.as_slice(), false)
                        || !target_profile.is_ignored(rel.as_slice(), false)
                    {
                        return Err(Error::UnsupportedRepository(format!(
                            "unsupported worktree entry at {} blocks switch",
                            escape_path_bytes(rel.as_slice())
                        )));
                    }
                    mark_ancestors(rel.as_slice(), &mut scan.dirs_with_kept_entries);
                }
                PathEntryKind::Regular | PathEntryKind::Executable | PathEntryKind::Symlink => {
                    if live_map.contains_key(&rel) {
                        if remove_paths.contains(&rel) || write_blobs.contains_key(&rel) {
                            continue;
                        }
                        if under_write_file {
                            return Err(Error::UnsupportedRepository(format!(
                                "local entry {} blocks replacement by switch",
                                escape_path_bytes(rel.as_slice())
                            )));
                        }
                        if write_dirs.contains(&rel) {
                            return Err(Error::UnsupportedRepository(format!(
                                "local entry {} blocks target directory in switch",
                                escape_path_bytes(rel.as_slice())
                            )));
                        }
                        if kept_tracked.contains(&rel)
                            || !target_profile.is_ignored(rel.as_slice(), false)
                        {
                            mark_ancestors(rel.as_slice(), &mut scan.dirs_with_kept_entries);
                        }
                        continue;
                    }
                    if under_write_file {
                        return Err(Error::UnsupportedRepository(format!(
                            "ignored entry {} blocks directory replacement",
                            escape_path_bytes(rel.as_slice())
                        )));
                    }
                    if write_blobs.contains_key(&rel) {
                        return Err(Error::UnsupportedRepository(format!(
                            "ignored entry {} would be overwritten by switch",
                            escape_path_bytes(rel.as_slice())
                        )));
                    }
                    if write_dirs.contains(&rel) {
                        return Err(Error::UnsupportedRepository(format!(
                            "ignored entry {} blocks target directory",
                            escape_path_bytes(rel.as_slice())
                        )));
                    }
                    if !target_profile.is_ignored(rel.as_slice(), false) {
                        let captured = worktree
                            .read_entry(rel.as_slice(), policy.max_file_bytes)?
                            .ok_or_else(|| {
                                Error::UnsupportedRepository(format!(
                                    "entry {} disappeared during switch planning",
                                    escape_path_bytes(rel.as_slice())
                                ))
                            })?;
                        let disk_state = EntryState {
                            kind: captured.kind,
                            content: ContentId::for_bytes(&captured.bytes),
                            mode: None,
                        };
                        scan.newly_exposed_ignored
                            .push((rel.clone(), disk_state, captured.bytes));
                    }
                    mark_ancestors(rel.as_slice(), &mut scan.dirs_with_kept_entries);
                }
            }
        }
    }

    Ok(scan)
}

#[allow(clippy::too_many_arguments)]
fn build_switch_actions(
    live_map: &BTreeMap<BString, EntryState>,
    remove_paths: &BTreeSet<BString>,
    write_blobs: &BTreeMap<BString, (EntryState, Vec<u8>)>,
    write_dirs: &BTreeSet<BString>,
    write_file_set: &BTreeSet<&[u8]>,
    live_index_id: Option<ContentId>,
    new_index_id: ContentId,
    scan: &SwitchWorktreeScan,
) -> Vec<Action> {
    let mut actions = Vec::new();
    let mut removed_on_disk = BTreeSet::new();
    let mut remove_actions = Vec::new();

    for path in remove_paths {
        if let Some(before) = live_map.get(path) {
            removed_on_disk.insert(path.clone());
            remove_actions.push((
                path.clone(),
                Action::RemoveWorktreeEntry {
                    path: path.clone(),
                    expected_before: *before,
                },
            ));
        }
    }
    remove_actions.sort_by(|left, right| {
        Reverse(component_count(left.0.as_slice()))
            .cmp(&Reverse(component_count(right.0.as_slice())))
            .then_with(|| Reverse(&left.0).cmp(&Reverse(&right.0)))
    });
    for (_, action) in remove_actions {
        actions.push(action);
    }

    push_dir_lifecycle_actions(
        &mut actions,
        &scan.existing_dirs,
        write_dirs,
        write_file_set,
        &scan.dirs_with_kept_entries,
        &removed_on_disk,
    );

    for (path, (target, _)) in write_blobs {
        if live_map.get(path) == Some(target) {
            continue;
        }
        actions.push(Action::WriteWorktreeEntry {
            path: path.clone(),
            expected_before: live_map.get(path).copied(),
            target: *target,
        });
    }

    if live_index_id != Some(new_index_id) {
        actions.push(Action::WriteIndex {
            expected_before: live_index_id,
            target: new_index_id,
        });
    }

    actions
}

fn build_target_files(
    live_map: &BTreeMap<BString, EntryState>,
    remove_paths: &BTreeSet<BString>,
    kept_tracked: &BTreeSet<BString>,
    write_blobs: &BTreeMap<BString, (EntryState, Vec<u8>)>,
    target_profile: &IgnoreProfile,
    newly_exposed_ignored: &[(BString, EntryState, Vec<u8>)],
    cas_writes: &mut Vec<Vec<u8>>,
) -> Vec<FileRecord> {
    let mut target_files = BTreeMap::new();
    for (path, state) in live_map {
        if remove_paths.contains(path) || write_blobs.contains_key(path) {
            continue;
        }
        if kept_tracked.contains(path) || !target_profile.is_ignored(path.as_slice(), false) {
            target_files.insert(
                path.clone(),
                FileRecord {
                    path: path.clone(),
                    kind: state.kind,
                    content: state.content,
                },
            );
        }
    }
    for (path, (state, _)) in write_blobs {
        target_files.insert(
            path.clone(),
            FileRecord {
                path: path.clone(),
                kind: state.kind,
                content: state.content,
            },
        );
    }
    for (path, state, bytes) in newly_exposed_ignored {
        cas_writes.push(bytes.clone());
        target_files.insert(
            path.clone(),
            FileRecord {
                path: path.clone(),
                kind: state.kind,
                content: state.content,
            },
        );
    }
    target_files.into_values().collect()
}
