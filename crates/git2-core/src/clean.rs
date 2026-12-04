//! Native `git2 clean` with captured, undoable removal of untracked worktree entries.
//!
//! Planning computes the set of in-scope non-ignored untracked paths from the live recovery
//! view, then builds a target view that omits those entries. Execution removes them through
//! the 4-phase pending journal so `git2 undo` restores every captured file byte-for-byte.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use bstr::{BString, ByteSlice};
use gix::ignore::glob::pattern::Case;

use crate::paths::{CheckedRoot, PathEntryKind};
use crate::pathspec::Pathspec;
use crate::recovery::{ContentId, FileRecord, RecoveryStore, View};
use crate::repository::{LocalRepository, known_cas_for_view};
use crate::restore::{
    IgnoreProfile, capture_newly_unignored_files, component_count, decode_view_index_readonly,
    file_map, gitlink_set, is_gitignore_path, join_rel, mark_ancestors, tracked_set,
};
use crate::transaction::{self, Action, Failpoint, MutationPlan};
use crate::{Error, Result};

/// Options controlling a `git2 clean` operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanOptions {
    /// Equivalent to `-n`: preview only, even when `force` is also set.
    pub dry_run: bool,
    /// `-f`: actually remove entries; without it clean is always a dry run.
    pub force: bool,
    /// `-d`: include wholly-untracked directories.
    pub dirs: bool,
    /// CWD-relative Git pathspecs restricting scope (empty means the current directory).
    pub paths: Vec<OsString>,
}

/// One path git would report from a `clean` operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanEntry {
    /// Repository-relative path bytes (without a trailing slash for directories).
    pub path: BString,
    /// Whether this entry is a directory (printed with a trailing `/` by Git).
    pub is_dir: bool,
}

/// Read-only preview of a clean operation, including its journal plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanPlan {
    /// Paths Git would report, sorted repository-relative.
    pub entries: Vec<CleanEntry>,
    /// The pending-journal mutation plan that would be executed by [`apply`].
    pub mutation: MutationPlan,
}

/// Durable result of a `git2 clean` application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanOutcome {
    /// Selected operation ID, or the previous HEAD when nothing changed.
    pub operation_id: ContentId,
    /// View selected after the operation.
    pub after_view: ContentId,
    /// Paths actually reported by the command.
    pub entries: Vec<CleanEntry>,
    /// Whether a new operation was appended.
    pub changed: bool,
}

/// Return the current directory as canonical repository-relative bytes.
///
/// # Errors
///
/// Returns an error if the repository or current directory cannot be resolved or the current
/// directory lies outside the repository worktree.
pub fn cwd_relative(repo: &LocalRepository, cwd: &Path) -> Result<BString> {
    let root = repo.workdir().canonicalize()?;
    let rel = crate::pathspec::cwd_prefix(&root, cwd)?;
    Ok(BString::from(rel.as_os_str().as_bytes()))
}

/// Format one `git clean`-style line with a Git-compatible quoted path relative to `cwd_rel`.
#[must_use]
pub fn format_clean_line(prefix: &str, entry: &CleanEntry, cwd_rel: &[u8]) -> String {
    let rel = relative_to_cwd(entry.path.as_slice(), cwd_rel);
    let mut out = String::from(prefix);
    out.push_str(&quote_git_path(rel.as_slice()));
    if entry.is_dir {
        out.push('/');
    }
    out
}

/// Plan a clean without acquiring the recovery lock, importing changes, or writing any state.
///
/// # Errors
///
/// Returns an error if a pending transaction exists, the repository is unsupported, a literal
/// path escapes the worktree, or the live view cannot be captured faithfully.
pub fn plan(repo: &LocalRepository, cwd: &Path, options: &CleanOptions) -> Result<CleanPlan> {
    if !RecoveryStore::exists(repo.git_dir())? {
        return Err(Error::UnsupportedRepository(
            "run `git2 adopt` before cleaning untracked files".to_owned(),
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

/// Apply a clean through the pending transaction journal.
///
/// Callers must apply the CLI's default-dry-run rule before invoking this mutating API; use
/// [`plan`] for previews.
///
/// # Errors
///
/// Returns an error if planning refuses the operation, a foreign state change occurs, or the
/// durable transaction cannot complete.
pub fn apply(repo: &LocalRepository, cwd: &Path, options: &CleanOptions) -> Result<CleanOutcome> {
    apply_with_hook(repo, cwd, options, |_| Ok(()))
}

#[doc(hidden)]
pub fn apply_with_hook(
    repo: &LocalRepository,
    cwd: &Path,
    options: &CleanOptions,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<CleanOutcome> {
    if !RecoveryStore::exists(repo.git_dir())? {
        return Err(Error::UnsupportedRepository(
            "run `git2 adopt` before cleaning untracked files".to_owned(),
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
    if plan.entries.is_empty() {
        return Ok(CleanOutcome {
            operation_id: expected_head,
            after_view: live_view_id,
            entries: Vec::new(),
            changed: false,
        });
    }
    let operation_id =
        transaction::run_locked_with_hook(repo, &store, &lock, &plan.mutation, hook)?;
    Ok(CleanOutcome {
        operation_id,
        after_view: plan.mutation.target_view,
        entries: plan.entries,
        changed: true,
    })
}

struct CleanScope {
    cwd_rel: BString,
    pathspec: Option<Pathspec>,
    recursive: bool,
    explicit: bool,
}

impl CleanScope {
    fn contains(&self, path: &[u8]) -> bool {
        match &self.pathspec {
            Some(pathspec) => pathspec.matches(path, false),
            None => is_under(path, self.cwd_rel.as_slice()),
        }
    }

    fn contains_dir(&self, path: &[u8]) -> bool {
        match &self.pathspec {
            Some(pathspec) => pathspec.matches(path, true),
            None => is_under(path, self.cwd_rel.as_slice()),
        }
    }
}

struct WorktreeScan {
    existing_dirs: BTreeSet<BString>,
    disk_files: BTreeSet<BString>,
}

#[allow(clippy::too_many_arguments)]
fn build_plan(
    repo: &LocalRepository,
    cwd: &Path,
    options: &CleanOptions,
    store: &RecoveryStore,
    expected_head: ContentId,
    live_view_id: ContentId,
    live_view: &View,
    persist_target: bool,
) -> Result<CleanPlan> {
    let live_index = decode_view_index_readonly(repo.git_dir(), live_view)?;
    let tracked = tracked_set(live_index.as_ref());
    let gitlinks = gitlink_set(live_index.as_ref());
    let live_files = file_map(live_view);
    let worktree = CheckedRoot::open(repo.workdir())?;
    let scan = scan_worktree(&worktree, &gitlinks)?;
    let scope = resolve_scope(repo, cwd, options, &scan)?;
    // Git never cleans ignored directories, including empty ones and ones named explicitly
    // as pathspecs. The live view deliberately omits ignored paths, so classify directory
    // targets with the *on-disk* ignore profile rather than only the captured file set.
    let case = if repo.ignore_case() {
        Case::Fold
    } else {
        Case::Sensitive
    };
    let profile = IgnoreProfile::for_live(
        repo.common_dir(),
        repo.workdir(),
        &worktree,
        repo.global_excludes_file()?,
        case,
        live_index.as_ref(),
        live_index.as_ref(),
        store.policy()?,
    )?;
    let classes = classify_dirs(&tracked, &gitlinks, &live_files, &scan, &profile);
    let dir_targets = collect_dir_targets(&classes, &scope, &cwd_relative(repo, cwd)?, &profile)?;
    let removed_files =
        collect_removed_files(&live_files, &tracked, &scope, &dir_targets, &classes);
    let entries = build_entries(&removed_files, &dir_targets);
    let actions = build_actions(removed_files, &dir_targets, &scan, scope.recursive);

    let removed_paths: BTreeSet<BString> = actions
        .iter()
        .filter_map(|action| match action {
            Action::RemoveWorktreeEntry { path, .. } => Some(path.clone()),
            _ => None,
        })
        .collect();
    let mut target_files: BTreeMap<BString, FileRecord> = live_view
        .files
        .iter()
        .map(|file| (file.path.clone(), file.clone()))
        .collect();
    target_files.retain(|path, _| !removed_paths.contains(path));
    if removed_paths
        .iter()
        .any(|path| is_gitignore_path(path.as_slice()))
    {
        let target_index = live_index
            .clone()
            .unwrap_or_else(|| gix::index::State::new(repo.object_format().to_gix()));
        let payloads = capture_newly_unignored_files(
            repo,
            store,
            &worktree,
            live_view,
            live_index.as_ref(),
            &mut target_files,
            &target_index,
            store.policy()?,
            None,
        )?;
        if persist_target {
            let known = known_cas_for_view(live_view);
            for payload in &payloads {
                crate::retention::persist_cas_with_known(store, payload, &known)?;
            }
        }
    }
    let mut target_view = live_view.clone();
    target_view.files = target_files.into_values().collect();
    // A preview computes the same deterministic ID without persisting a new view.
    let target_view_id = if persist_target {
        store.put_view(&target_view)?
    } else {
        ContentId::for_bytes(&target_view.encode()?)
    };

    let mutation = MutationPlan {
        expected_head,
        before_view: live_view_id,
        target_view: target_view_id,
        command: BString::from("clean"),
        changes: MutationPlan::changes_for_actions(&actions),
        actions,
    };
    Ok(CleanPlan { entries, mutation })
}

struct DirectoryClasses<'a> {
    wholly: BTreeSet<&'a [u8]>,
    removable: BTreeSet<&'a [u8]>,
}

/// A directory is untracked for clean's purposes when no tracked path lives under it. Without
/// `-d`, Git skips such directories entirely (even when they also hold ignored files). With
/// `-d`, a directory containing an ignored/special entry cannot be removed as a whole, so Git
/// cleans its untracked files one by one instead.
fn classify_dirs<'a>(
    tracked: &BTreeSet<BString>,
    gitlinks: &BTreeSet<BString>,
    live_files: &'a BTreeMap<BString, transaction::EntryState>,
    scan: &'a WorktreeScan,
    profile: &IgnoreProfile,
) -> DirectoryClasses<'a> {
    let mut dirs_with_tracked = BTreeSet::new();
    for path in tracked {
        mark_ancestors(path, &mut dirs_with_tracked);
    }
    // A gitlink's directory holds a submodule worktree that clean must never remove.
    dirs_with_tracked.extend(gitlinks.iter().cloned());
    let wholly: BTreeSet<&[u8]> = scan
        .existing_dirs
        .iter()
        .filter(|dir| !dirs_with_tracked.contains(dir.as_slice()))
        .map(|dir| dir.as_slice())
        .collect();
    let mut with_kept = BTreeSet::new();
    for path in scan
        .disk_files
        .iter()
        .filter(|path| !live_files.contains_key(*path))
    {
        mark_ancestors(path, &mut with_kept);
    }
    // An ignored directory (even an empty one) keeps its ancestors from being removed as a
    // whole untracked directory: Git then cleans only the non-ignored files inside them.
    for dir in &scan.existing_dirs {
        if profile.is_ignored(dir.as_slice(), true) {
            mark_ancestors(dir.as_slice(), &mut with_kept);
        }
    }
    let removable = wholly
        .iter()
        .copied()
        .filter(|dir| !with_kept.contains(*dir))
        .collect();
    DirectoryClasses { wholly, removable }
}

fn collect_dir_targets(
    classes: &DirectoryClasses<'_>,
    scope: &CleanScope,
    cwd_rel: &BString,
    profile: &IgnoreProfile,
) -> Result<Vec<BString>> {
    let mut targets = Vec::new();
    if !scope.recursive {
        return Ok(targets);
    }
    for dir in &classes.removable {
        if profile.is_ignored(dir, true) {
            continue;
        }
        let parent = dir.rfind_byte(b'/').map(|slash| &dir[..slash]);
        if parent.is_some_and(|parent| classes.removable.contains(parent)) {
            continue;
        }
        if !scope.contains_dir(dir) {
            continue;
        }
        if !scope.explicit && *dir == cwd_rel.as_slice() {
            return Err(Error::UnsupportedRepository(
                "refusing to remove current working directory with `clean -d`".to_owned(),
            ));
        }
        targets.push(BString::from(*dir));
    }
    Ok(targets)
}

fn collect_removed_files(
    live_files: &BTreeMap<BString, transaction::EntryState>,
    tracked: &BTreeSet<BString>,
    scope: &CleanScope,
    dir_targets: &[BString],
    classes: &DirectoryClasses<'_>,
) -> Vec<(BString, transaction::EntryState)> {
    let mut out = Vec::new();
    for (path, state) in live_files {
        if tracked.contains(path) || !scope.contains(path.as_slice()) {
            continue;
        }
        let covered = dir_targets
            .iter()
            .any(|dir| is_under(path.as_slice(), dir.as_slice()));
        let inside_wholly = classes
            .wholly
            .iter()
            .any(|dir| is_under(path.as_slice(), dir));
        if inside_wholly && !covered && !scope.recursive && !scope.explicit {
            continue;
        }
        out.push((path.clone(), *state));
    }
    out
}

/// A removed directory is reported as one line, but every captured file inside it is still
/// removed and omitted from the target view.
fn build_entries(
    removed_files: &[(BString, transaction::EntryState)],
    dir_targets: &[BString],
) -> Vec<CleanEntry> {
    let covered: BTreeSet<&[u8]> = removed_files
        .iter()
        .filter(|(path, _)| {
            dir_targets
                .iter()
                .any(|dir| is_under(path.as_slice(), dir.as_slice()))
        })
        .map(|(path, _)| path.as_slice())
        .collect();
    let mut out: Vec<CleanEntry> = removed_files
        .iter()
        .filter(|(path, _)| !covered.contains(path.as_slice()))
        .map(|(path, _)| CleanEntry {
            path: path.clone(),
            is_dir: false,
        })
        .collect();
    out.extend(dir_targets.iter().map(|path| CleanEntry {
        path: path.clone(),
        is_dir: true,
    }));
    out.sort_by(|left, right| left.path.cmp(&right.path));
    out
}

fn build_actions(
    mut removed_files: Vec<(BString, transaction::EntryState)>,
    dir_targets: &[BString],
    scan: &WorktreeScan,
    recursive: bool,
) -> Vec<Action> {
    removed_files.sort_by(|left, right| {
        Reverse(component_count(left.0.as_slice()))
            .cmp(&Reverse(component_count(right.0.as_slice())))
            .then_with(|| Reverse(&left.0).cmp(&Reverse(&right.0)))
    });
    let mut actions: Vec<Action> = removed_files
        .into_iter()
        .map(|(path, expected_before)| Action::RemoveWorktreeEntry {
            path,
            expected_before,
        })
        .collect();
    if !recursive {
        return actions;
    }
    let mut dir_removals: Vec<BString> = Vec::new();
    for target in dir_targets {
        dir_removals.push(target.clone());
        dir_removals.extend(
            scan.existing_dirs
                .iter()
                .filter(|dir| is_under(dir.as_slice(), target.as_slice()))
                .cloned(),
        );
    }
    dir_removals.sort();
    dir_removals.dedup();
    dir_removals.sort_by(|left, right| {
        Reverse(component_count(left.as_slice()))
            .cmp(&Reverse(component_count(right.as_slice())))
            .then_with(|| Reverse(left).cmp(&Reverse(right)))
    });
    actions.extend(
        dir_removals
            .into_iter()
            .map(|path| Action::RemoveEmptyDir { path, mode: None }),
    );
    actions
}

fn resolve_scope(
    repo: &LocalRepository,
    cwd: &Path,
    options: &CleanOptions,
    scan: &WorktreeScan,
) -> Result<CleanScope> {
    let cwd_rel = cwd_relative(repo, cwd)?;
    if options.paths.is_empty() {
        return Ok(CleanScope {
            cwd_rel,
            pathspec: None,
            recursive: options.dirs,
            explicit: false,
        });
    }
    let pathspec = Pathspec::parse(repo.workdir(), cwd, &options.paths)?;
    let matches_directory = scan
        .existing_dirs
        .iter()
        .any(|dir| pathspec.matches(dir.as_slice(), true));
    Ok(CleanScope {
        cwd_rel,
        pathspec: Some(pathspec),
        recursive: options.dirs || matches_directory,
        explicit: true,
    })
}

fn scan_worktree(root: &CheckedRoot, gitlinks: &BTreeSet<BString>) -> Result<WorktreeScan> {
    let mut existing_dirs = BTreeSet::new();
    let mut disk_files = BTreeSet::new();
    let mut queue = VecDeque::new();
    queue.push_back(BString::default());
    while let Some(dir) = queue.pop_front() {
        for (name, kind) in root.list_dir_entries(dir.as_slice())? {
            if dir.is_empty() && name.as_slice() == b".git" {
                continue;
            }
            let rel = join_rel(dir.as_slice(), name.as_slice());
            if gitlinks.contains(&rel) {
                continue;
            }
            match kind {
                PathEntryKind::Directory => {
                    existing_dirs.insert(rel.clone());
                    queue.push_back(rel);
                }
                PathEntryKind::Other
                | PathEntryKind::Regular
                | PathEntryKind::Executable
                | PathEntryKind::Symlink => {
                    disk_files.insert(rel);
                }
            }
        }
    }
    Ok(WorktreeScan {
        existing_dirs,
        disk_files,
    })
}

fn is_under(path: &[u8], dir: &[u8]) -> bool {
    if dir.is_empty() {
        return true;
    }
    path == dir || (path.starts_with(dir) && path.get(dir.len()) == Some(&b'/'))
}

fn relative_to_cwd(path: &[u8], cwd: &[u8]) -> BString {
    if cwd.is_empty() {
        return BString::from(path);
    }
    if path == cwd {
        return BString::from(b".".to_vec());
    }
    if let Some(rest) = path
        .strip_prefix(cwd)
        .and_then(|rest| rest.strip_prefix(b"/"))
    {
        return BString::from(rest);
    }
    let path_parts: Vec<&[u8]> = path
        .split(|&byte| byte == b'/')
        .filter(|p| !p.is_empty())
        .collect();
    let cwd_parts: Vec<&[u8]> = cwd
        .split(|&byte| byte == b'/')
        .filter(|p| !p.is_empty())
        .collect();
    let mut common = 0;
    while common < path_parts.len()
        && common < cwd_parts.len()
        && path_parts[common] == cwd_parts[common]
    {
        common += 1;
    }
    let mut out = Vec::new();
    for _ in common..cwd_parts.len() {
        out.extend_from_slice(b"../");
    }
    for part in &path_parts[common..] {
        out.extend_from_slice(part);
        out.push(b'/');
    }
    out.pop();
    BString::from(out)
}

fn quote_git_path(path: &[u8]) -> String {
    let needs_quotes = path
        .iter()
        .any(|&byte| byte < 0x20 || byte == 0x7f || byte >= 0x80 || byte == b'\\' || byte == b'"');
    if !needs_quotes {
        return String::from_utf8(path.to_vec()).unwrap_or_default();
    }
    let mut out = String::with_capacity(path.len() + 2);
    out.push('"');
    for &byte in path {
        match byte {
            0x07 => out.push_str("\\a"),
            0x08 => out.push_str("\\b"),
            b'\t' => out.push_str("\\t"),
            b'\n' => out.push_str("\\n"),
            0x0b => out.push_str("\\v"),
            0x0c => out.push_str("\\f"),
            b'\r' => out.push_str("\\r"),
            b'\\' => out.push_str("\\\\"),
            b'"' => out.push_str("\\\""),
            0x20..=0x7e => out.push(char::from(byte)),
            other => {
                let _ = write!(out, "\\{other:03o}");
            }
        }
    }
    out.push('"');
    out
}
