//! Native `git2 mv` with journaled, undoable renames.
//!
//! A move keeps every index entry (mode, object id, flags) and only changes its path; the
//! worktree entry is removed from the source and written from the captured CAS content at the
//! destination. Every non-ignored untracked file below a moved directory travels with it. Git
//! renames ignored files too, but recovery views do not capture them, so such a directory is
//! refused instead of moving bytes that `git2 undo` could not restore.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use bstr::{BString, ByteSlice};
use gix::ignore::glob::pattern::Case;

use crate::paths::{CheckedRoot, PathEntryKind};
use crate::pathspec::resolve_literal_args;
use crate::recovery::{CapturePolicy, ContentId, FileRecord, RecoveryStore, View};
use crate::repository::{LocalRepository, decode_index, known_cas_for_view, validate_index};
use crate::reset::persist_target_view;
use crate::restore::{
    IgnoreProfile, capture_newly_unignored_files, decode_view_index_readonly,
    ensure_no_foreign_locks, file_map, is_gitignore_path, join_rel, mark_ancestors,
};
use crate::transaction::{self, Action, EntryState, Failpoint, MutationPlan, escape_path_bytes};
use crate::{Error, Result};

const MAX_COMMAND_BYTES: usize = 4096;

/// Options controlling a `git2 mv` operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MvOptions {
    /// `-f`: overwrite an existing non-directory destination.
    pub force: bool,
    /// `-k`: skip sources that would fail and move the rest.
    pub keep_going: bool,
    /// `-n`: only report what would happen. [`apply`] must not be called with this set.
    pub dry_run: bool,
    /// Sources followed by the destination, relative to the current directory.
    pub paths: Vec<OsString>,
}

/// One source/destination pair as printed by `git mv`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MvMove {
    /// Repository-relative source bytes.
    pub source: BString,
    /// Repository-relative destination bytes.
    pub destination: BString,
}

/// Read-only preview of a move, including its journal plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MvPlan {
    /// `Checking rename of ...` lines Git would put on standard output, in order.
    pub checked: Vec<MvMove>,
    /// `Renaming ...` lines for the moves that would actually execute, in order.
    pub renamed: Vec<MvMove>,
    /// Git-style refusal text when the command would fail, or `None` when it can proceed.
    ///
    /// With `-k`, individually refused sources are omitted and leave this empty.
    pub issue: Option<BString>,
    /// The pending-journal plan that [`apply`] would execute.
    pub mutation: MutationPlan,
    /// Whether at least one source would be moved.
    pub changed: bool,
}

/// Durable result of a `git2 mv` application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MvOutcome {
    /// Selected operation ID, or the previous HEAD when nothing changed.
    pub operation_id: ContentId,
    /// View selected after the operation.
    pub after_view: ContentId,
    /// Moves actually executed, in Git's printed order.
    pub moves: Vec<MvMove>,
    /// Whether a new operation was appended.
    pub changed: bool,
}

/// Plan a move without acquiring the recovery lock, importing changes, or writing any state.
///
/// # Errors
///
/// Returns an error if a pending transaction exists, the repository is unsupported, a path
/// escapes the worktree, or the live view cannot be captured faithfully. Per-source Git
/// refusals are reported through [`MvPlan::issue`] instead.
pub fn plan(repo: &LocalRepository, cwd: &Path, options: &MvOptions) -> Result<MvPlan> {
    if !RecoveryStore::exists(repo.git_dir())? {
        return Err(Error::UnsupportedRepository(
            "run `git2 adopt` before moving files".to_owned(),
        ));
    }
    let store = RecoveryStore::open(repo.git_dir())?.with_format(repo.object_format());
    if store.has_pending()? {
        return Err(Error::UnsupportedRepository(
            "a pending transaction exists; reconcile or inspect it with `recover` first".to_owned(),
        ));
    }
    let expected_head = store.head()?;
    let policy = store.policy()?;
    let (live_view_id, live_view) = repo.capture_live_view_readonly(policy)?;
    build_plan(
        repo,
        cwd,
        options,
        &store,
        expected_head,
        live_view_id,
        &live_view,
        false,
    )
}

/// Apply a move through the pending transaction journal.
///
/// Callers must apply the CLI's `-n` rule before invoking this mutating API; use [`plan`] for
/// previews.
///
/// # Errors
///
/// Returns an error if planning refuses the operation, a foreign state change occurs, or the
/// durable transaction cannot complete.
pub fn apply(repo: &LocalRepository, cwd: &Path, options: &MvOptions) -> Result<MvOutcome> {
    apply_with_hook(repo, cwd, options, |_| Ok(()))
}

#[doc(hidden)]
pub fn apply_with_hook(
    repo: &LocalRepository,
    cwd: &Path,
    options: &MvOptions,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<MvOutcome> {
    if !RecoveryStore::exists(repo.git_dir())? {
        return Err(Error::UnsupportedRepository(
            "run `git2 adopt` before moving files".to_owned(),
        ));
    }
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
    let plan = build_plan(
        repo,
        cwd,
        options,
        &store,
        expected_head,
        live_view_id,
        &live_view,
        true,
    )?;
    if let Some(issue) = &plan.issue {
        return Err(Error::UnsupportedRepository(
            issue.to_str_lossy().into_owned(),
        ));
    }
    if !plan.changed {
        return Ok(MvOutcome {
            operation_id: expected_head,
            after_view: live_view_id,
            moves: Vec::new(),
            changed: false,
        });
    }
    let operation_id =
        transaction::run_locked_with_hook(repo, &store, &lock, &plan.mutation, hook)?;
    Ok(MvOutcome {
        operation_id,
        after_view: plan.mutation.target_view,
        moves: plan.renamed,
        changed: true,
    })
}

struct MoveUnit {
    target: BString,
    is_dir: bool,
    /// Source and destination of every index entry moved by this unit.
    index_moves: Vec<(BString, BString)>,
    /// Source, destination, and captured state of every worktree entry to move.
    worktree_moves: Vec<(BString, BString, EntryState)>,
    /// Source directories removed when the directory itself moves.
    source_dirs: Vec<(BString, Option<u32>)>,
    /// Destination directories created when the directory itself moves.
    target_dirs: Vec<(BString, Option<u32>)>,
    /// Destination path overwritten by `-f`, with its captured pre-move state.
    overwrite: Option<(BString, EntryState)>,
    /// Existing index entry at the destination that the moved entry replaces.
    replace_index: Option<BString>,
    /// Index descendants removed because a file now occupies their parent path.
    remove_index: Vec<BString>,
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_lines)]
fn build_plan(
    repo: &LocalRepository,
    cwd: &Path,
    options: &MvOptions,
    store: &RecoveryStore,
    expected_head: ContentId,
    live_view_id: ContentId,
    live_view: &View,
    persist_target: bool,
) -> Result<MvPlan> {
    let mut plan = MvPlan {
        checked: Vec::new(),
        renamed: Vec::new(),
        issue: None,
        mutation: MutationPlan {
            expected_head,
            before_view: live_view_id,
            target_view: live_view_id,
            command: format_mv_command(options),
            changes: Vec::new(),
            actions: Vec::new(),
        },
        changed: false,
    };
    if options.paths.len() < 2 {
        plan.issue = Some(BString::from(
            "mv requires at least one source and a destination",
        ));
        return Ok(plan);
    }

    let resolved = resolve_literal_args(repo.workdir(), cwd, &options.paths)?;
    let destination_had_separator = options
        .paths
        .last()
        .is_some_and(|path| path.as_bytes().ends_with(b"/"));
    let Some((destination, sources)) = resolved.split_last() else {
        return Ok(plan);
    };
    if sources.is_empty() {
        return Ok(plan);
    }
    let base_index = decode_view_index_readonly(repo.git_dir(), live_view)?
        .unwrap_or_else(|| gix::index::State::new(repo.object_format().to_gix()));
    let lookup = IndexLookup::new(&base_index);
    let live_map = file_map(live_view);
    let worktree = CheckedRoot::open(repo.workdir())?;
    let dest_is_dir = match lookup_kind(&worktree, repo.workdir(), destination)? {
        KindLookup::Kind(Some(PathEntryKind::Directory)) => true,
        KindLookup::Kind(_) => false,
        KindLookup::BeyondSymlink { .. } => {
            plan.issue = Some(destination_beyond_symlink(
                sources.first().expect("sources checked non-empty"),
                destination,
            ));
            return Ok(plan);
        }
    };
    let destination_with_separator = if destination_had_separator {
        let mut padded = destination.clone();
        padded.push(b'/');
        Some(padded)
    } else {
        None
    };

    if destination_had_separator && !dest_is_dir && sources.len() > 1 {
        plan.issue = Some(destination_not_directory(
            destination_with_separator
                .as_ref()
                .expect("separator present"),
        ));
        return Ok(plan);
    }

    if sources.len() > 1 && !dest_is_dir {
        plan.issue = Some(destination_not_directory(destination));
        return Ok(plan);
    }

    let policy = store.policy()?;
    let mut units: Vec<MoveUnit> = Vec::new();
    let mut claimed_targets: BTreeSet<BString> = BTreeSet::new();
    let mut previous_sources: Vec<BString> = Vec::new();

    for source in sources {
        if basename(source).is_none() {
            plan.issue = Some(build_message(
                b"bad source, source=",
                source,
                b", destination=",
                destination,
            ));
            return Ok(plan);
        }
        let target = if dest_is_dir {
            join_rel(
                destination,
                basename(source).expect("checked non-empty source"),
            )
        } else {
            BString::from(destination.to_vec())
        };
        let lines = checked_lines(source, &target, &lookup);
        plan.checked.extend(lines.iter().cloned());

        if let Some((child, parent)) = overlapping_source(source, &previous_sources) {
            plan.issue = Some(cannot_move_both(child.as_slice(), parent.as_slice()));
            return Ok(plan);
        }
        previous_sources.push(source.clone());

        let built = validate_and_build(
            repo,
            source,
            &target,
            &worktree,
            &live_map,
            &lookup,
            options,
            &mut claimed_targets,
            policy,
            destination_with_separator.as_ref(),
        )?;
        match built {
            Ok(unit) => {
                plan.renamed.extend(lines);
                units.push(unit);
            }
            Err(issue) => {
                if options.keep_going {
                    continue;
                }
                plan.issue = Some(issue);
                return Ok(plan);
            }
        }
    }

    if units.is_empty() {
        return Ok(plan);
    }

    let all_index_moves: Vec<(BString, BString)> = units
        .iter()
        .flat_map(|unit| unit.index_moves.iter().cloned())
        .collect();
    let mut removed_index_paths: BTreeSet<BString> = all_index_moves
        .iter()
        .map(|(source, _)| source.clone())
        .collect();
    removed_index_paths.extend(all_index_moves.iter().map(|(_, target)| target.clone()));
    for unit in &units {
        if let Some(target) = &unit.replace_index {
            removed_index_paths.insert(target.clone());
        }
        removed_index_paths.extend(unit.remove_index.iter().cloned());
    }
    let new_index_bytes = rebuild_index(repo, &base_index, &all_index_moves, &removed_index_paths)?;
    let new_index = decode_index(&new_index_bytes)?;
    validate_index(&new_index)?;
    let new_index = crate::repository::expand_index_from_git_dir(repo.git_dir(), &new_index)?;
    let new_index_id = ContentId::for_bytes(&new_index_bytes);

    let mut target_files: BTreeMap<BString, FileRecord> = live_view
        .files
        .iter()
        .map(|file| {
            (
                file.path.clone(),
                FileRecord {
                    path: file.path.clone(),
                    kind: file.kind,
                    content: file.content,
                },
            )
        })
        .collect();
    for unit in &units {
        for (source, _, _) in &unit.worktree_moves {
            target_files.remove(source);
        }
        if let Some((target, _)) = &unit.overwrite {
            target_files.remove(target);
        }
    }
    for unit in &units {
        for (_, target, state) in &unit.worktree_moves {
            target_files.insert(
                target.clone(),
                FileRecord {
                    path: target.clone(),
                    kind: state.kind,
                    content: state.content,
                },
            );
        }
    }

    let actions = build_actions(&units, &worktree, live_view.index, new_index_id)?;
    ensure_no_foreign_locks(&repo.meta_root()?, &actions)?;

    let mut cas_writes = Vec::new();
    if persist_target
        && units.iter().any(|unit| {
            unit.worktree_moves.iter().any(|(source, target, _)| {
                is_gitignore_path(source.as_slice()) || is_gitignore_path(target.as_slice())
            })
        })
    {
        cas_writes = capture_newly_unignored_files(
            repo,
            store,
            &worktree,
            live_view,
            Some(&base_index),
            &mut target_files,
            &new_index,
            policy,
            None,
        )?;
    }

    let target_view_id = if persist_target {
        let objects = crate::store::ObjectStore::open(repo.git_dir())?;
        let known = known_cas_for_view(live_view);
        persist_target_view(
            store,
            &objects,
            &known,
            live_view.head.clone(),
            live_view.refs.clone(),
            Some(&new_index_bytes),
            target_files.into_values().collect(),
            cas_writes,
            live_view.ref_storage,
            &live_view.shallow_oids,
        )?
    } else {
        let view = View {
            head: live_view.head.clone(),
            refs: live_view.refs.clone(),
            index: Some(new_index_id),
            files: target_files.into_values().collect(),
            retained_objects: live_view.retained_objects.clone(),
            object_format: live_view.object_format,
            ref_storage: live_view.ref_storage,
            shallow_oids: live_view.shallow_oids.clone(),
            conflict_pseudo: Vec::new(),
        };
        ContentId::for_bytes(&view.encode()?)
    };

    plan.changed = true;
    plan.mutation = MutationPlan {
        expected_head,
        before_view: live_view_id,
        target_view: target_view_id,
        command: format_mv_command(options),
        changes: MutationPlan::changes_for_actions(&actions),
        actions,
    };
    Ok(plan)
}

/// Index membership sets for a decoded index, including unmerged stages.
struct IndexLookup {
    index: gix::index::State,
    paths: BTreeSet<Vec<u8>>,
    conflicted: BTreeSet<Vec<u8>>,
    gitlinks: BTreeSet<Vec<u8>>,
    skipped: BTreeSet<Vec<u8>>,
}

impl IndexLookup {
    fn new(index: &gix::index::State) -> Self {
        let mut paths = BTreeSet::new();
        let mut conflicted = BTreeSet::new();
        let mut gitlinks = BTreeSet::new();
        let mut skipped = BTreeSet::new();
        for entry in index.entries() {
            let path = entry.path(index).to_vec();
            if entry.stage_raw() != 0 {
                conflicted.insert(path.clone());
            }
            if entry.mode == gix::index::entry::Mode::COMMIT {
                gitlinks.insert(path.clone());
            }
            if entry
                .flags
                .contains(gix::index::entry::Flags::SKIP_WORKTREE)
            {
                skipped.insert(path.clone());
            }
            paths.insert(path);
        }
        Self {
            index: index.clone(),
            paths,
            conflicted,
            gitlinks,
            skipped,
        }
    }

    fn contains(&self, path: &[u8]) -> bool {
        self.paths.contains(path)
    }

    fn tracked_under(&self, dir: &[u8]) -> Vec<BString> {
        let mut prefix = dir.to_vec();
        prefix.push(b'/');
        self.paths
            .range::<[u8], _>((std::ops::Bound::Included(dir), std::ops::Bound::Unbounded))
            .take_while(|path| path.starts_with(dir))
            .filter(|path| path.as_slice() == dir || path.starts_with(prefix.as_slice()))
            .map(|path| BString::from(path.clone()))
            .collect()
    }
}

fn basename(source: &[u8]) -> Option<&[u8]> {
    if source.is_empty() {
        return None;
    }
    source
        .rsplit(|byte| *byte == b'/')
        .find(|part| !part.is_empty())
}

fn checked_lines(source: &BString, target: &BString, lookup: &IndexLookup) -> Vec<MvMove> {
    let mut out = vec![MvMove {
        source: source.clone(),
        destination: target.clone(),
    }];
    for child in lookup.tracked_under(source.as_slice()) {
        if child == *source {
            continue;
        }
        out.push(MvMove {
            source: child.clone(),
            destination: relocate(&child, source.as_slice(), target.as_slice()),
        });
    }
    out
}

fn overlapping_source(source: &[u8], previous: &[BString]) -> Option<(BString, BString)> {
    for other in previous {
        if source == other.as_slice() {
            continue;
        }
        if is_ancestor_dir(other.as_slice(), source) {
            return Some((BString::from(source.to_vec()), other.clone()));
        }
        if is_ancestor_dir(source, other.as_slice()) {
            return Some((other.clone(), BString::from(source.to_vec())));
        }
    }
    None
}

fn is_ancestor_dir(parent: &[u8], child: &[u8]) -> bool {
    !parent.is_empty()
        && child.len() > parent.len()
        && child.starts_with(parent)
        && child.get(parent.len()) == Some(&b'/')
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_lines)]
fn validate_and_build(
    repo: &LocalRepository,
    source: &BString,
    target: &BString,
    worktree: &CheckedRoot,
    live_map: &BTreeMap<BString, EntryState>,
    lookup: &IndexLookup,
    options: &MvOptions,
    claimed_targets: &mut BTreeSet<BString>,
    policy: CapturePolicy,
    destination_with_separator: Option<&BString>,
) -> Result<std::result::Result<MoveUnit, BString>> {
    if source.is_empty() {
        return Ok(Err(build_message(
            b"bad source, source=",
            source,
            b", destination=",
            target,
        )));
    }
    let source_kind = match lookup_kind(worktree, repo.workdir(), source.as_slice())? {
        KindLookup::Kind(kind) => kind,
        KindLookup::BeyondSymlink { leaf_exists: true } => {
            return Ok(Err(build_message(
                b"source is beyond a symbolic link, source=",
                source,
                b", destination=",
                target,
            )));
        }
        KindLookup::BeyondSymlink { leaf_exists: false } => None,
    };
    let Some(source_kind) = source_kind else {
        return Ok(Err(build_message(
            b"bad source, source=",
            source,
            b", destination=",
            target,
        )));
    };

    if target == source || is_ancestor_dir(source, target) {
        return Ok(Err(build_message(
            b"can not move directory into itself, source=",
            source,
            b", destination=",
            target,
        )));
    }

    let mut unit = if source_kind == PathEntryKind::Directory {
        let mut tracked = lookup.tracked_under(source.as_slice());
        tracked.retain(|path| path != source);
        if tracked.is_empty() {
            return Ok(Err(build_message(
                b"source directory is empty, source=",
                source,
                b", destination=",
                target,
            )));
        }
        if let Some(conflicted) = tracked
            .iter()
            .find(|path| lookup.conflicted.contains(path.as_slice()))
        {
            return Ok(Err(build_message(
                b"conflicted, source=",
                conflicted,
                b", destination=",
                target,
            )));
        }
        if let Some(gitlink) = tracked
            .iter()
            .find(|path| lookup.gitlinks.contains(path.as_slice()))
        {
            return Ok(Err(custom_refusal(format!(
                "cannot move submodule {} without editing .gitmodules",
                escape_path_bytes(gitlink.as_slice())
            ))));
        }
        if let Some(skipped) = tracked
            .iter()
            .find(|path| lookup.skipped.contains(path.as_slice()))
        {
            return Ok(Err(custom_refusal(format!(
                "path {} is skip-worktree/sparse and cannot be moved",
                escape_path_bytes(skipped.as_slice())
            ))));
        }
        for child in &tracked {
            if !live_map.contains_key(child) {
                return Ok(Err(build_message(
                    b"bad source, source=",
                    child,
                    b", destination=",
                    &relocate(child, source.as_slice(), target.as_slice()),
                )));
            }
        }
        let scan = scan_directory(worktree, source)?;
        let profile = ignore_profile(repo, worktree, &lookup.index, policy)?;
        for (path, kind) in &scan.files {
            if live_map.contains_key(path) {
                continue;
            }
            if *kind == PathEntryKind::Other {
                return Ok(Err(custom_refusal(format!(
                    "unsupported special entry {} inside moved directory",
                    escape_path_bytes(path.as_slice())
                ))));
            }
            if profile.is_ignored(path.as_slice(), false) {
                return Ok(Err(custom_refusal(format!(
                    "ignored file {} inside moved directory cannot be moved; git2 recovery does not capture ignored files",
                    escape_path_bytes(path.as_slice())
                ))));
            }
            return Ok(Err(custom_refusal(format!(
                "file {} inside moved directory is not captured by git2 recovery",
                escape_path_bytes(path.as_slice())
            ))));
        }
        let index_moves = tracked
            .iter()
            .map(|child| {
                (
                    child.clone(),
                    relocate(child, source.as_slice(), target.as_slice()),
                )
            })
            .collect();
        let worktree_moves = scan
            .files
            .iter()
            .filter_map(|(path, _)| {
                live_map.get(path).map(|state| {
                    let mut state = *state;
                    state.mode = entry_permissions(worktree, path)?;
                    Ok((
                        path.clone(),
                        relocate(path, source.as_slice(), target.as_slice()),
                        state,
                    ))
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let source_dirs = scan.dirs;
        let target_dirs = source_dirs
            .iter()
            .map(|(dir, mode)| (relocate(dir, source.as_slice(), target.as_slice()), *mode))
            .collect();
        MoveUnit {
            target: target.clone(),
            is_dir: true,
            index_moves,
            worktree_moves,
            source_dirs,
            target_dirs,
            overwrite: None,
            replace_index: None,
            remove_index: Vec::new(),
        }
    } else {
        if lookup.conflicted.contains(source.as_slice()) {
            return Ok(Err(build_message(
                b"conflicted, source=",
                source,
                b", destination=",
                target,
            )));
        }
        let Some(entry) = lookup.index.entry_by_path(source.as_bstr()) else {
            return Ok(Err(build_message(
                b"not under version control, source=",
                source,
                b", destination=",
                target,
            )));
        };
        if entry.mode == gix::index::entry::Mode::COMMIT {
            return Ok(Err(custom_refusal(format!(
                "cannot move submodule {} without editing .gitmodules",
                escape_path_bytes(source.as_slice())
            ))));
        }
        if entry
            .flags
            .contains(gix::index::entry::Flags::SKIP_WORKTREE)
        {
            return Ok(Err(custom_refusal(format!(
                "path {} is skip-worktree/sparse and cannot be moved",
                escape_path_bytes(source.as_slice())
            ))));
        }
        let Some(mut state) = live_map.get(source).copied() else {
            return Ok(Err(build_message(
                b"bad source, source=",
                source,
                b", destination=",
                target,
            )));
        };
        state.mode = entry_permissions(worktree, source)?;
        MoveUnit {
            target: target.clone(),
            is_dir: false,
            index_moves: vec![(source.clone(), target.clone())],
            worktree_moves: vec![(source.clone(), target.clone(), state)],
            source_dirs: Vec::new(),
            target_dirs: Vec::new(),
            overwrite: None,
            replace_index: None,
            remove_index: Vec::new(),
        }
    };

    if claimed_targets.contains(target) {
        return Ok(Err(build_message(
            b"multiple sources for the same target, source=",
            source,
            b", destination=",
            target,
        )));
    }
    claimed_targets.insert(target.clone());

    if unit.is_dir {
        match lookup_kind(worktree, repo.workdir(), target.as_slice())? {
            KindLookup::Kind(Some(_)) => {
                return Ok(Err(build_message(
                    b"destination already exists, source=",
                    source,
                    b", destination=",
                    target,
                )));
            }
            KindLookup::Kind(None) => {}
            KindLookup::BeyondSymlink { .. } => {
                return Ok(Err(destination_beyond_symlink(source, target)));
            }
        }
        if let Some(parent) = parent_path(target).filter(|parent| !parent.is_empty()) {
            match lookup_kind(worktree, repo.workdir(), parent)? {
                KindLookup::Kind(Some(PathEntryKind::Directory)) => {}
                KindLookup::Kind(None) => {
                    return Ok(Err(rename_failed(
                        source,
                        target,
                        "No such file or directory",
                    )));
                }
                KindLookup::Kind(Some(_)) => {
                    return Ok(Err(rename_failed(source, target, "Not a directory")));
                }
                KindLookup::BeyondSymlink { .. } => {
                    return Ok(Err(destination_beyond_symlink(source, target)));
                }
            }
        }
        if lookup.contains(target) {
            if lookup.gitlinks.contains(target.as_slice()) {
                return Ok(Err(custom_refusal(format!(
                    "cannot overwrite submodule index entry {} without editing .gitmodules",
                    escape_path_bytes(target.as_slice())
                ))));
            }
            // The destination worktree entry is gone, so the directory replaces a stale
            // index entry at the same path. Tracked descendants stay valid below it.
            unit.replace_index = Some(target.clone());
        }
        return Ok(Ok(unit));
    }

    // A single file or symlink source.
    let destination_kind = match lookup_kind(worktree, repo.workdir(), target.as_slice())? {
        KindLookup::Kind(kind) => kind,
        KindLookup::BeyondSymlink { .. } => {
            return Ok(Err(destination_beyond_symlink(source, target)));
        }
    };
    if let Some(display) = destination_with_separator
        && destination_kind != Some(PathEntryKind::Directory)
    {
        return Ok(Err(build_message(
            b"destination directory does not exist, source=",
            source,
            b", destination=",
            display,
        )));
    }
    let had_index_entry = lookup.contains(target.as_slice());
    unit.overwrite = match destination_kind {
        Some(PathEntryKind::Directory) => {
            if options.force {
                return Ok(Err(build_message(
                    b"Cannot overwrite, source=",
                    source,
                    b", destination=",
                    target,
                )));
            }
            return Ok(Err(build_message(
                b"destination exists, source=",
                source,
                b", destination=",
                target,
            )));
        }
        Some(_) => {
            if !options.force {
                return Ok(Err(build_message(
                    b"destination exists, source=",
                    source,
                    b", destination=",
                    target,
                )));
            }
            match live_map.get(target) {
                Some(state) => {
                    let mut state = *state;
                    state.mode = entry_permissions(worktree, target)?;
                    Some((target.clone(), state))
                }
                None => {
                    return Ok(Err(custom_refusal(format!(
                        "ignored destination {} cannot be overwritten; git2 recovery does not capture ignored files",
                        escape_path_bytes(target.as_slice())
                    ))));
                }
            }
        }
        None => {
            if let Some(parent) = parent_path(target).filter(|parent| !parent.is_empty()) {
                match lookup_kind(worktree, repo.workdir(), parent)? {
                    KindLookup::Kind(Some(PathEntryKind::Directory)) => {}
                    KindLookup::Kind(None) => {
                        return Ok(Err(build_message(
                            b"destination directory does not exist, source=",
                            source,
                            b", destination=",
                            target,
                        )));
                    }
                    KindLookup::Kind(Some(_)) => {
                        return Ok(Err(build_message(
                            b"destination is not a directory, source=",
                            source,
                            b", destination=",
                            target,
                        )));
                    }
                    KindLookup::BeyondSymlink { .. } => {
                        return Ok(Err(destination_beyond_symlink(source, target)));
                    }
                }
            }
            // The destination worktree entry is absent. Any tracked descendants cannot
            // exist on disk, so Git replaces them: a file now occupies their parent.
            unit.remove_index = lookup
                .tracked_under(target.as_slice())
                .into_iter()
                .filter(|path| path.as_slice() != target.as_slice())
                .collect();
            None
        }
    };
    if had_index_entry && lookup.gitlinks.contains(target.as_slice()) {
        return Ok(Err(custom_refusal(format!(
            "cannot overwrite submodule index entry {} without editing .gitmodules",
            escape_path_bytes(target.as_slice())
        ))));
    }
    if had_index_entry {
        unit.replace_index = Some(target.clone());
    }
    Ok(Ok(unit))
}

fn build_actions(
    units: &[MoveUnit],
    worktree: &CheckedRoot,
    live_index: Option<ContentId>,
    new_index: ContentId,
) -> Result<Vec<Action>> {
    let mut actions = Vec::new();
    let mut removals: Vec<(BString, EntryState)> = units
        .iter()
        .flat_map(|unit| {
            unit.worktree_moves
                .iter()
                .map(|(source, _, state)| (source.clone(), *state))
        })
        .collect();
    removals.sort_by(|left, right| reverse_path_order(&left.0, &right.0));
    for (path, expected_before) in removals {
        actions.push(Action::RemoveWorktreeEntry {
            path,
            expected_before,
        });
    }

    let mut source_dirs: BTreeMap<BString, Option<u32>> = BTreeMap::new();
    for unit in units {
        for (path, mode) in &unit.source_dirs {
            source_dirs.insert(path.clone(), *mode);
        }
    }
    let mut source_dirs: Vec<(BString, Option<u32>)> = source_dirs.into_iter().collect();
    source_dirs.sort_by(|left, right| reverse_path_order(&left.0, &right.0));
    actions.extend(
        source_dirs
            .into_iter()
            .map(|(path, mode)| Action::RemoveEmptyDir { path, mode }),
    );

    let mut target_dirs: BTreeMap<BString, Option<u32>> = BTreeMap::new();
    for unit in units {
        if unit.is_dir {
            for (path, mode) in &unit.target_dirs {
                target_dirs.insert(path.clone(), *mode);
            }
        } else {
            let mut ancestors = BTreeSet::new();
            mark_ancestors(&unit.target, &mut ancestors);
            for path in ancestors {
                target_dirs.entry(path).or_insert(None);
            }
        }
    }
    let mut target_dirs: Vec<(BString, Option<u32>)> = target_dirs.into_iter().collect();
    target_dirs.sort_by(|left, right| {
        component_count(left.0.as_slice())
            .cmp(&component_count(right.0.as_slice()))
            .then_with(|| left.0.cmp(&right.0))
    });
    for (path, mode) in target_dirs {
        if entry_kind(worktree, path.as_slice())? != Some(PathEntryKind::Directory) {
            actions.push(Action::EnsureDir { path, mode });
        }
    }

    let mut writes: Vec<(BString, Option<EntryState>, EntryState)> = Vec::new();
    for unit in units {
        let expected = unit.overwrite.as_ref().map(|(_, state)| *state);
        for (_, target, state) in &unit.worktree_moves {
            writes.push((target.clone(), expected, *state));
        }
    }
    writes.sort_by(|left, right| left.0.cmp(&right.0));
    for (path, expected_before, target) in writes {
        actions.push(Action::WriteWorktreeEntry {
            path,
            expected_before,
            target,
        });
    }
    if live_index != Some(new_index) {
        actions.push(Action::WriteIndex {
            expected_before: live_index,
            target: new_index,
        });
    }
    Ok(actions)
}

fn reverse_path_order(left: &[u8], right: &[u8]) -> std::cmp::Ordering {
    component_count(right)
        .cmp(&component_count(left))
        .then_with(|| right.cmp(left))
}

fn component_count(path: &[u8]) -> usize {
    path.split(|byte| *byte == b'/').count()
}

fn rebuild_index(
    repo: &LocalRepository,
    base: &gix::index::State,
    moves: &[(BString, BString)],
    removed: &BTreeSet<BString>,
) -> Result<Vec<u8>> {
    let map: BTreeMap<&[u8], &BString> = moves
        .iter()
        .map(|(source, target)| (source.as_slice(), target))
        .collect();
    let mut state = gix::index::State::new(repo.object_format().to_gix());
    for entry in base.entries() {
        let path = entry.path(base).to_vec();
        if let Some(target) = map.get(path.as_slice()) {
            state.dangerously_push_entry(
                entry.stat,
                entry.id,
                entry.flags,
                entry.mode,
                target.as_bstr(),
            );
            continue;
        }
        if removed.contains(path.as_bstr()) {
            continue;
        }
        state.dangerously_push_entry(
            entry.stat,
            entry.id,
            entry.flags,
            entry.mode,
            path.as_bstr(),
        );
    }
    crate::reset::serialize_index_for(repo, &mut state, None)
}

struct DirectoryScan {
    dirs: Vec<(BString, Option<u32>)>,
    files: Vec<(BString, PathEntryKind)>,
}

fn scan_directory(worktree: &CheckedRoot, source: &[u8]) -> Result<DirectoryScan> {
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    let mut queue = VecDeque::new();
    queue.push_back(BString::from(source.to_vec()));
    while let Some(dir) = queue.pop_front() {
        let mode = entry_permissions(worktree, dir.as_slice())?;
        dirs.push((dir.clone(), mode));
        for (name, kind) in worktree.list_dir_entries(dir.as_slice())? {
            let path = join_rel(dir.as_slice(), name.as_slice());
            if name.as_slice() == b".git" {
                return Err(Error::UnsupportedRepository(format!(
                    "nested Git metadata directory {} cannot be moved",
                    escape_path_bytes(path.as_slice())
                )));
            }
            match kind {
                PathEntryKind::Directory => queue.push_back(path),
                other => files.push((path, other)),
            }
        }
    }
    dirs.sort_by(|left, right| reverse_path_order(&left.0, &right.0));
    files.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(DirectoryScan { dirs, files })
}

fn entry_permissions(worktree: &CheckedRoot, path: &[u8]) -> Result<Option<u32>> {
    worktree.entry_permissions(path)
}

fn ignore_profile<'a>(
    repo: &'a LocalRepository,
    worktree: &CheckedRoot,
    index: &'a gix::index::State,
    policy: CapturePolicy,
) -> Result<IgnoreProfile> {
    let case = if repo.ignore_case() {
        Case::Fold
    } else {
        Case::Sensitive
    };
    IgnoreProfile::for_live(
        repo.common_dir(),
        repo.workdir(),
        worktree,
        repo.global_excludes_file()?,
        case,
        Some(index),
        Some(index),
        policy,
    )
}

/// A source or destination lookup that distinguishes a real entry from one reached only by
/// traversing a symlinked parent directory.
enum KindLookup {
    Kind(Option<PathEntryKind>),
    BeyondSymlink { leaf_exists: bool },
}

fn lookup_kind(worktree: &CheckedRoot, workdir: &Path, path: &[u8]) -> Result<KindLookup> {
    match entry_kind(worktree, path) {
        Ok(kind) => Ok(KindLookup::Kind(kind)),
        Err(Error::UnsupportedRepository(message)) if message.contains("crosses a symlink") => {
            let leaf_exists = match fs::symlink_metadata(workdir.join(OsStr::from_bytes(path))) {
                Ok(_) => true,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    false
                }
                Err(error) => return Err(error.into()),
            };
            Ok(KindLookup::BeyondSymlink { leaf_exists })
        }
        Err(error) => Err(error),
    }
}

fn entry_kind(worktree: &CheckedRoot, path: &[u8]) -> Result<Option<PathEntryKind>> {
    if path.is_empty() {
        return Ok(Some(PathEntryKind::Directory));
    }
    match worktree.entry_kind(path) {
        Ok(kind) => Ok(kind),
        Err(Error::Io(error))
            if error.raw_os_error() == Some(rustix::io::Errno::NOTDIR.raw_os_error()) =>
        {
            Ok(None)
        }
        Err(Error::UnsupportedRepository(message))
            if message.contains("has a non-directory parent") =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn parent_path(path: &[u8]) -> Option<&[u8]> {
    path.rfind_byte(b'/').map(|slash| &path[..slash])
}

fn relocate(path: &[u8], source: &[u8], target: &[u8]) -> BString {
    let suffix = &path[source.len()..];
    let mut out = Vec::with_capacity(target.len() + suffix.len());
    out.extend_from_slice(target);
    out.extend_from_slice(suffix);
    BString::from(out)
}

fn destination_beyond_symlink(source: &[u8], target: &[u8]) -> BString {
    build_message(
        b"destination is beyond a symbolic link, source=",
        source,
        b", destination=",
        target,
    )
}

fn build_message(prefix: &[u8], source: &[u8], middle: &[u8], destination: &[u8]) -> BString {
    let mut out =
        Vec::with_capacity(prefix.len() + source.len() + middle.len() + destination.len());
    out.extend_from_slice(prefix);
    out.extend_from_slice(source);
    out.extend_from_slice(middle);
    out.extend_from_slice(destination);
    BString::from(out)
}

fn destination_not_directory(destination: &[u8]) -> BString {
    let mut out = Vec::with_capacity(destination.len() + 32);
    out.extend_from_slice(b"destination '");
    out.extend_from_slice(destination);
    out.extend_from_slice(b"' is not a directory");
    BString::from(out)
}

fn cannot_move_both(child: &[u8], parent: &[u8]) -> BString {
    let mut out = Vec::new();
    out.extend_from_slice(b"cannot move both '");
    out.extend_from_slice(child);
    out.extend_from_slice(b"' and its parent directory '");
    out.extend_from_slice(parent);
    out.push(b'\'');
    BString::from(out)
}

fn rename_failed(source: &[u8], target: &[u8], reason: &str) -> BString {
    let mut out = Vec::new();
    out.extend_from_slice(b"renaming '");
    out.extend_from_slice(source);
    out.extend_from_slice(b"' to '");
    out.extend_from_slice(target);
    out.extend_from_slice(b"' failed: ");
    out.extend_from_slice(reason.as_bytes());
    BString::from(out)
}

fn custom_refusal(message: String) -> BString {
    BString::from(message.into_bytes())
}

fn format_mv_command(options: &MvOptions) -> BString {
    let mut out = String::from("mv");
    if options.force {
        out.push_str(" -f");
    }
    if options.keep_going {
        out.push_str(" -k");
    }
    if options.dry_run {
        out.push_str(" -n");
    }
    for path in &options.paths {
        let escaped = escape_path_bytes(path.as_os_str().as_bytes());
        if out.len() + 1 + escaped.len() > MAX_COMMAND_BYTES {
            out.push_str(" ...");
            break;
        }
        out.push(' ');
        out.push_str(&escaped);
    }
    BString::from(out)
}
