//! Native `git2 add [--all] [--] [<path>...]` staging with built-in EOL filtering.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read as _};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use bstr::{BString, ByteSlice};
use gix::attrs::StateRef;
use gix::ignore::glob::pattern::Case;
use gix::prelude::Find;

use crate::object::{GitOid, ObjectKind, RawObject, hash_object_in};
use crate::paths::{CheckedRoot, PathEntryKind, checked_split};
use crate::pathspec::{Pathspec, looks_like_pathspec, resolve_literal_args};
use crate::recovery::{CapturePolicy, ContentId, FileKind, FileRecord, RecoveryStore, View};
use crate::repository::{LocalRepository, decode_index, known_cas_for_view, validate_index};
use crate::restore::{
    IgnoreProfile, MAX_SYMLINK_TARGET_BYTES, ancestor_dir_set, decode_view_index_readonly,
    ensure_no_foreign_locks, has_ancestor_in, join_rel, tracked_set,
};
use crate::retention::{self, MAX_OBJECT_BYTES};
use crate::store::{BoundedReader, ObjectStore};
use crate::transaction::{self, Action, Failpoint, MutationPlan, escape_path_bytes};
use crate::{Error, Result};

const MAX_COMMAND_BYTES: usize = 4096;

/// Summary returned after a durable `git2 add`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddOutcome {
    pub operation_id: ContentId,
    pub after_view: ContentId,
    pub staged_count: usize,
    pub removed_count: usize,
}

/// Stage literal files/directories (including deletions) or `--all` across the repository.
///
/// # Errors
///
/// Returns an error if a pending transaction exists, no paths/`--all` are given, an explicit
/// literal path is missing, ignored, escapes the repository, or triggers an unsupported active
/// external filter/encoding, or if durable execution fails.
pub fn apply(
    repo: &LocalRepository,
    cwd: &Path,
    all: bool,
    paths: &[OsString],
) -> Result<AddOutcome> {
    apply_with_hook(repo, cwd, all, paths, |_| Ok(()))
}

fn ensure_adopted(repo: &LocalRepository) -> Result<()> {
    if !RecoveryStore::exists(repo.git_dir())? {
        return Err(Error::UnsupportedRepository(
            "run `git2 adopt` before staging files".to_owned(),
        ));
    }
    Ok(())
}

#[doc(hidden)]
pub fn apply_with_hook(
    repo: &LocalRepository,
    cwd: &Path,
    all: bool,
    paths: &[OsString],
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<AddOutcome> {
    if !all && paths.is_empty() {
        return Err(Error::UnsupportedRepository(
            "nothing specified, nothing added; provide pathspecs or pass --all".to_owned(),
        ));
    }
    if all && !paths.is_empty() {
        return Err(Error::UnsupportedRepository(
            "--all cannot be combined with explicit paths".to_owned(),
        ));
    }
    ensure_adopted(repo)?;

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
    let base_index = live_index
        .clone()
        .unwrap_or_else(|| gix::index::State::new(repo.object_format().to_gix()));
    let targets = scan_stage_targets(repo, cwd, all, paths, &base_index, policy)?;

    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let mut filter_ctx = RepoFilter::new_clean(repo, &base_index)?;
    let worktree = CheckedRoot::open(repo.workdir())?;
    let staged_entries = convert_and_prepare_blobs(
        repo,
        &worktree,
        &mut reader,
        &base_index,
        &mut filter_ctx,
        &targets.staged,
        &targets.gitlinks,
        policy,
    )?;

    let staged_ancestors = ancestor_dir_set(staged_entries.keys().map(|p| p.as_slice()));
    let staged_set: BTreeSet<&[u8]> = staged_entries.keys().map(|p| p.as_slice()).collect();
    let index_differs = index_entries_differ(
        &base_index,
        &targets.removed,
        &staged_entries,
        &staged_ancestors,
        &staged_set,
    );
    let new_blobs = collect_missing_blobs(&staged_entries);
    if !index_differs && live_view.index.is_some() && new_blobs.is_empty() {
        return Ok(AddOutcome {
            operation_id: expected_head,
            after_view: live_view_id,
            staged_count: 0,
            removed_count: 0,
        });
    }

    let new_index_bytes = rebuild_staged_index(
        repo,
        &base_index,
        &targets.removed,
        &staged_entries,
        &staged_ancestors,
        &staged_set,
    )?;
    let decoded_new = decode_index(&new_index_bytes)?;
    validate_index(&decoded_new)?;
    let new_index_id = ContentId::for_bytes(&new_index_bytes);

    let actions = build_stage_actions(live_view.index, new_index_id, &new_blobs);
    ensure_no_foreign_locks(&repo.meta_root()?, &actions)?;

    let after_view = if actions.is_empty() {
        live_view_id
    } else {
        persist_stage_view(
            &store,
            &objects,
            &live_view,
            &new_index_bytes,
            &decoded_new,
            &new_blobs,
        )?
    };

    let plan = MutationPlan {
        expected_head,
        before_view: live_view_id,
        target_view: after_view,
        command: format_add_command(all, paths),
        changes: MutationPlan::changes_for_actions(&actions),
        actions,
    };
    let operation_id = transaction::run_locked_with_hook(repo, &store, &lock, &plan, hook)?;
    Ok(AddOutcome {
        operation_id,
        after_view,
        staged_count: staged_entries.len(),
        removed_count: targets.removed.len(),
    })
}

fn scan_stage_targets(
    repo: &LocalRepository,
    cwd: &Path,
    all: bool,
    paths: &[OsString],
    base_index: &gix::index::State,
    policy: CapturePolicy,
) -> Result<StageTargets> {
    let live_tracked = tracked_set(Some(base_index));
    let worktree = CheckedRoot::open(repo.workdir())?;
    let excludes_file = repo.global_excludes_file()?;
    let case = if repo.ignore_case() {
        Case::Fold
    } else {
        Case::Sensitive
    };
    let ignore_profile = IgnoreProfile::for_live(
        repo.common_dir(),
        repo.workdir(),
        &worktree,
        excludes_file,
        case,
        Some(base_index),
        None,
        policy,
    )?;
    let skip_worktree: BTreeSet<BString> = base_index
        .entries()
        .iter()
        .filter(|entry| {
            entry
                .flags
                .contains(gix::index::entry::Flags::SKIP_WORKTREE)
        })
        .map(|entry| BString::from(entry.path(base_index).to_vec()))
        .collect();
    let pathspec = if all {
        None
    } else {
        let pathspec = Pathspec::parse(repo.workdir(), cwd, paths)?;
        let matched_tracked: Vec<BString> = live_tracked
            .iter()
            .filter(|path| pathspec.matches(path.as_slice(), false))
            .cloned()
            .collect();
        refuse_outside_sparse_cone(repo, base_index, &matched_tracked)?;
        refuse_literal_ignored(repo, cwd, paths, &worktree, &ignore_profile, &live_tracked)?;
        Some(pathspec)
    };
    let targets = collect_stage_targets(
        repo,
        &worktree,
        &ignore_profile,
        &live_tracked,
        &skip_worktree,
        all,
        pathspec.as_ref(),
    )?;
    if let Some(pathspec) = &pathspec
        && let Some(unmatched) = pathspec.unmatched().next()
    {
        return Err(Error::UnsupportedRepository(format!(
            "pathspec {} did not match any files",
            escape_path_bytes(unmatched.as_slice())
        )));
    }
    let affected: Vec<BString> = targets
        .staged
        .iter()
        .chain(targets.removed.iter())
        .cloned()
        .collect();
    refuse_outside_sparse_cone(repo, base_index, &affected)?;
    Ok(targets)
}

/// Refuse explicitly named ignored files and directories without force, mirroring Git's
/// advice error while letting glob pathspecs skip ignored entries silently.
fn refuse_literal_ignored(
    repo: &LocalRepository,
    cwd: &Path,
    paths: &[OsString],
    worktree: &CheckedRoot,
    ignore_profile: &IgnoreProfile,
    live_tracked: &BTreeSet<BString>,
) -> Result<()> {
    for arg in paths {
        if looks_like_pathspec(arg) {
            continue;
        }
        let normalized = resolve_literal_args(repo.workdir(), cwd, std::slice::from_ref(arg))?;
        let Some(path) = normalized.first() else {
            continue;
        };
        if path.is_empty() {
            continue;
        }
        match entry_kind_or_absent(worktree, path.as_slice())? {
            Some(PathEntryKind::Directory) => {
                if is_populated_submodule(repo, path.as_slice())? {
                    continue;
                }
                let prefix = dir_prefix(path.as_slice());
                if ignore_profile.is_ignored(path.as_slice(), true)
                    && !has_tracked_prefix(live_tracked, prefix.as_slice())
                {
                    return Err(Error::UnsupportedRepository(format!(
                        "directory {} is ignored; forced addition is not supported",
                        escape_path_bytes(path.as_slice())
                    )));
                }
            }
            Some(PathEntryKind::Regular | PathEntryKind::Executable | PathEntryKind::Symlink) => {
                if !live_tracked.contains(path) && ignore_profile.is_ignored(path.as_slice(), false)
                {
                    return Err(Error::UnsupportedRepository(format!(
                        "path {} is ignored; forced addition is not supported",
                        escape_path_bytes(path.as_slice())
                    )));
                }
            }
            Some(PathEntryKind::Other) | None => {}
        }
    }
    Ok(())
}

/// Refuse explicit paths outside the sparse-checkout cone, matching Git's `git add` behaviour
/// without `--sparse` (which git2 does not implement).
fn refuse_outside_sparse_cone(
    repo: &LocalRepository,
    index: &gix::index::State,
    targets: &[BString],
) -> Result<()> {
    if repo.inner.config_snapshot().boolean("core.sparseCheckout") != Some(true) {
        return Ok(());
    }
    let sparse_file = repo.git_dir().join("info").join("sparse-checkout");
    let patterns = match fs::read(&sparse_file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let case = if repo.ignore_case() {
        Case::Fold
    } else {
        Case::Sensitive
    };
    let mut search = gix::ignore::Search::default();
    search.add_patterns_buffer(
        &patterns,
        &sparse_file,
        None,
        gix::ignore::search::Ignore::default(),
    );
    for path in targets {
        if index.entry_by_path(path.as_bstr()).is_some_and(|entry| {
            entry
                .flags
                .contains(gix::index::entry::Flags::SKIP_WORKTREE)
        }) {
            return Err(Error::UnsupportedRepository(format!(
                "path {} is outside the sparse checkout cone; git2 add requires paths inside the cone",
                escape_path_bytes(path.as_slice())
            )));
        }
        let outside = search
            .pattern_matching_relative_path(path.as_bstr(), None, case)
            .is_some_and(|matched| matched.pattern.is_negative());
        // Also check ancestor directories: cone patterns exclude whole directories.
        let ancestor_outside = {
            let mut cur = path.as_slice();
            let mut outside = false;
            while let Some(slash) = cur.rfind_byte(b'/') {
                cur = &cur[..slash];
                if search
                    .pattern_matching_relative_path(cur.as_bstr(), Some(true), case)
                    .is_some_and(|matched| matched.pattern.is_negative())
                {
                    outside = true;
                    break;
                }
            }
            outside
        };
        if outside || ancestor_outside {
            return Err(Error::UnsupportedRepository(format!(
                "path {} is outside the sparse checkout cone; git2 add requires paths inside the cone",
                escape_path_bytes(path.as_slice())
            )));
        }
    }
    Ok(())
}

struct StageTargets {
    staged: BTreeSet<BString>,
    /// Populated submodules whose current `HEAD` is staged as an opaque gitlink.
    gitlinks: BTreeMap<BString, GitOid>,
    removed: BTreeSet<BString>,
}

/// Return true when `rel` is a directory with a Git metadata marker of its own.
fn is_populated_submodule(repo: &LocalRepository, rel: &[u8]) -> Result<bool> {
    if rel.is_empty() {
        return Ok(false);
    }
    let marker = repo
        .workdir()
        .join(Path::new(OsStr::from_bytes(rel)))
        .join(".git");
    match fs::symlink_metadata(marker) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Resolve the commit pinned by a populated submodule worktree.
///
/// The submodule's own worktree and index are never modified or captured; only its `HEAD`
/// commit is read so it can be written as a gitlink in the superproject index.
fn submodule_head(repo: &LocalRepository, rel: &[u8]) -> Result<GitOid> {
    let sub_dir = repo.workdir().join(Path::new(OsStr::from_bytes(rel)));
    let git_marker = sub_dir.join(".git");
    fs::symlink_metadata(&git_marker).map_err(|_| {
        Error::UnsupportedRepository(format!(
            "submodule {} is not populated; initialize it before staging",
            escape_path_bytes(rel)
        ))
    })?;
    let sub_repo = gix::open(&sub_dir).map_err(|error| {
        Error::UnsupportedRepository(format!(
            "cannot open submodule {}: {error}",
            escape_path_bytes(rel)
        ))
    })?;
    let oid = sub_repo.head_id().map_err(|error| {
        Error::UnsupportedRepository(format!(
            "submodule {} has no checked-out commit: {error}",
            escape_path_bytes(rel)
        ))
    })?;
    GitOid::from_raw(oid.detach().as_slice(), repo.object_format())
}

fn stage_whole_worktree(
    repo: &LocalRepository,
    worktree: &CheckedRoot,
    ignore_profile: &IgnoreProfile,
    live_tracked: &BTreeSet<BString>,
    skip_worktree: &BTreeSet<BString>,
    out: &mut StageTargets,
) -> Result<()> {
    walk_directory_stage(
        repo,
        worktree,
        ignore_profile,
        live_tracked,
        b"",
        &mut out.staged,
        &mut out.gitlinks,
    )?;
    for tracked in live_tracked {
        if !skip_worktree.contains(tracked)
            && entry_kind_or_absent(worktree, tracked.as_slice())?.is_none()
        {
            out.removed.insert(tracked.clone());
        }
    }
    Ok(())
}

fn collect_stage_targets(
    repo: &LocalRepository,
    worktree: &CheckedRoot,
    ignore_profile: &IgnoreProfile,
    live_tracked: &BTreeSet<BString>,
    skip_worktree: &BTreeSet<BString>,
    all: bool,
    pathspec: Option<&Pathspec>,
) -> Result<StageTargets> {
    let mut out = StageTargets {
        staged: BTreeSet::new(),
        gitlinks: BTreeMap::new(),
        removed: BTreeSet::new(),
    };
    if all {
        stage_whole_worktree(
            repo,
            worktree,
            ignore_profile,
            live_tracked,
            skip_worktree,
            &mut out,
        )?;
        return Ok(out);
    }
    let Some(pathspec) = pathspec else {
        return Err(Error::UnsupportedRepository(
            "missing pathspec for explicit staging".to_owned(),
        ));
    };
    walk_matching_stage(
        repo,
        worktree,
        ignore_profile,
        live_tracked,
        b"",
        pathspec,
        &mut out,
    )?;
    for tracked in live_tracked {
        if skip_worktree.contains(tracked) {
            continue;
        }
        if pathspec.matches(tracked.as_slice(), false)
            && entry_kind_or_absent(worktree, tracked.as_slice())?.is_none()
        {
            out.removed.insert(tracked.clone());
        }
    }
    Ok(out)
}

fn has_tracked_prefix(live_tracked: &BTreeSet<BString>, prefix: &[u8]) -> bool {
    let start = BString::from(prefix);
    live_tracked
        .range(start..)
        .next()
        .is_some_and(|path| path.starts_with(prefix))
}

fn tracked_with_prefix<'a>(
    live_tracked: &'a BTreeSet<BString>,
    prefix: &'a [u8],
) -> impl Iterator<Item = &'a BString> {
    let start = BString::from(prefix);
    live_tracked
        .range(start..)
        .take_while(move |path| path.starts_with(prefix))
}

fn walk_directory_stage(
    repo: &LocalRepository,
    worktree: &CheckedRoot,
    ignore_profile: &IgnoreProfile,
    live_tracked: &BTreeSet<BString>,
    root_dir: &[u8],
    staged: &mut BTreeSet<BString>,
    gitlinks: &mut BTreeMap<BString, GitOid>,
) -> Result<()> {
    let mut queue = VecDeque::new();
    queue.push_back(BString::from(root_dir));
    while let Some(dir) = queue.pop_front() {
        for (name, kind) in worktree.list_dir_entries(dir.as_slice())? {
            if dir.is_empty() && name.as_slice() == b".git" {
                continue;
            }
            let rel = join_rel(dir.as_slice(), name.as_slice());
            match kind {
                PathEntryKind::Directory => {
                    if name.as_slice() == b".git" && !dir.is_empty() {
                        return Err(Error::UnsupportedRepository(format!(
                            "nested repository at {} cannot be staged",
                            escape_path_bytes(dir.as_slice())
                        )));
                    }
                    if is_populated_submodule(repo, rel.as_slice())? {
                        let oid = submodule_head(repo, rel.as_slice())?;
                        gitlinks.insert(rel, oid);
                        continue;
                    }
                    let prefix = dir_prefix(rel.as_slice());
                    let has_tracked_child = has_tracked_prefix(live_tracked, prefix.as_slice());
                    if !ignore_profile.is_ignored(rel.as_slice(), true) || has_tracked_child {
                        queue.push_back(rel);
                    }
                }
                PathEntryKind::Other => {
                    if !ignore_profile.is_ignored(rel.as_slice(), false) {
                        return Err(Error::UnsupportedRepository(format!(
                            "unsupported special entry at {}",
                            escape_path_bytes(rel.as_slice())
                        )));
                    }
                }
                PathEntryKind::Regular | PathEntryKind::Executable | PathEntryKind::Symlink => {
                    if live_tracked.contains(&rel)
                        || !ignore_profile.is_ignored(rel.as_slice(), false)
                    {
                        staged.insert(rel);
                    }
                }
            }
        }
    }
    Ok(())
}

fn walk_matching_stage(
    repo: &LocalRepository,
    worktree: &CheckedRoot,
    ignore_profile: &IgnoreProfile,
    live_tracked: &BTreeSet<BString>,
    root_dir: &[u8],
    pathspec: &Pathspec,
    out: &mut StageTargets,
) -> Result<()> {
    let mut queue = VecDeque::new();
    queue.push_back(BString::from(root_dir));
    while let Some(dir) = queue.pop_front() {
        for (name, kind) in worktree.list_dir_entries(dir.as_slice())? {
            if dir.is_empty() && name.as_slice() == b".git" {
                continue;
            }
            let rel = join_rel(dir.as_slice(), name.as_slice());
            match kind {
                PathEntryKind::Directory => {
                    if name.as_slice() == b".git" {
                        if pathspec.could_match_dir(rel.as_slice()) {
                            return Err(Error::UnsupportedRepository(format!(
                                "nested repository at {} cannot be staged",
                                escape_path_bytes(dir.as_slice())
                            )));
                        }
                        continue;
                    }
                    if is_populated_submodule(repo, rel.as_slice())? {
                        if pathspec.matches(rel.as_slice(), true) {
                            let oid = submodule_head(repo, rel.as_slice())?;
                            out.removed
                                .retain(|path| !path.starts_with(&dir_prefix(rel.as_slice())));
                            out.gitlinks.insert(rel, oid);
                        }
                        continue;
                    }
                    let prefix = dir_prefix(rel.as_slice());
                    let has_tracked_child = has_tracked_prefix(live_tracked, prefix.as_slice());
                    if ignore_profile.is_ignored(rel.as_slice(), true) && !has_tracked_child {
                        continue;
                    }
                    if pathspec.could_match_dir(rel.as_slice()) {
                        queue.push_back(rel);
                    }
                }
                PathEntryKind::Other => {
                    if pathspec.matches(rel.as_slice(), false)
                        && !ignore_profile.is_ignored(rel.as_slice(), false)
                    {
                        return Err(Error::UnsupportedRepository(format!(
                            "unsupported special entry at {}",
                            escape_path_bytes(rel.as_slice())
                        )));
                    }
                }
                PathEntryKind::Regular | PathEntryKind::Executable | PathEntryKind::Symlink => {
                    if pathspec.matches(rel.as_slice(), false)
                        && (live_tracked.contains(&rel)
                            || !ignore_profile.is_ignored(rel.as_slice(), false))
                    {
                        let prefix = dir_prefix(rel.as_slice());
                        for tracked in tracked_with_prefix(live_tracked, prefix.as_slice()) {
                            out.removed.insert(tracked.clone());
                        }
                        out.staged.insert(rel);
                    }
                }
            }
        }
    }
    Ok(())
}

fn entry_kind_or_absent(worktree: &CheckedRoot, path: &[u8]) -> Result<Option<PathEntryKind>> {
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

pub(crate) struct RepoFilter<'repo> {
    repo: &'repo gix::Repository,
    pipeline: gix::filter::plumbing::Pipeline,
    attr_stack: gix::worktree::Stack,
    active_drivers: BTreeSet<BString>,
    op_label: &'static str,
}

impl<'repo> RepoFilter<'repo> {
    pub(crate) fn new_clean(
        repo: &'repo LocalRepository,
        index: &gix::index::State,
    ) -> Result<Self> {
        Self::new_inner(
            repo,
            index,
            gix::worktree::stack::state::attributes::Source::WorktreeThenIdMapping,
            false,
        )
    }

    pub(crate) fn new_smudge(
        repo: &'repo LocalRepository,
        index: &gix::index::State,
    ) -> Result<Self> {
        Self::new_inner(
            repo,
            index,
            gix::worktree::stack::state::attributes::Source::IdMapping,
            true,
        )
    }

    fn new_inner(
        repo: &'repo LocalRepository,
        index: &gix::index::State,
        attr_source: gix::worktree::stack::state::attributes::Source,
        smudge: bool,
    ) -> Result<Self> {
        let mut options = gix::filter::Pipeline::options(&repo.inner)
            .map_err(|error| Error::UnsupportedRepository(error.to_string()))?;
        let mut active_drivers = BTreeSet::new();
        for driver in &options.drivers {
            let cmd = if smudge {
                driver.smudge.is_some()
            } else {
                driver.clean.is_some()
            };
            if cmd || driver.process.is_some() || driver.required {
                active_drivers.insert(driver.name.clone());
            }
        }
        // Never allow `gix` to execute external filter processes.
        options.drivers.clear();

        let command_ctx = repo
            .inner
            .command_context()
            .map_err(|error| Error::UnsupportedRepository(error.to_string()))?;
        let pipeline = gix::filter::plumbing::Pipeline::new(command_ctx, options);
        let attr_stack = repo
            .inner
            .attributes_only(index, attr_source)
            .map_err(|error| Error::UnsupportedRepository(error.to_string()))?
            .detach();
        Ok(Self {
            repo: &repo.inner,
            pipeline,
            attr_stack,
            active_drivers,
            op_label: if smudge { "smudge" } else { "clean" },
        })
    }

    fn check_platform_attrs(
        active_drivers: &BTreeSet<BString>,
        op_label: &'static str,
        path: &[u8],
        check: &gix::attrs::search::Outcome,
    ) -> Result<()> {
        for matched in check.iter_selected() {
            match matched.assignment.name.as_str() {
                "filter" => {
                    if let StateRef::Value(name) = matched.assignment.state
                        && active_drivers.contains(name.as_bstr())
                    {
                        return Err(Error::UnsupportedRepository(format!(
                            "external {op_label} filter {:?} applies to {}; external filters are not supported",
                            name.as_bstr(),
                            escape_path_bytes(path)
                        )));
                    }
                }
                "working-tree-encoding" => match matched.assignment.state {
                    StateRef::Set | StateRef::Unset => {
                        return Err(Error::UnsupportedRepository(format!(
                            "invalid working-tree-encoding attribute on {}",
                            escape_path_bytes(path)
                        )));
                    }
                    StateRef::Value(enc)
                        if !enc.as_bstr().eq_ignore_ascii_case(b"UTF-8")
                            && !enc.as_bstr().eq_ignore_ascii_case(b"utf8") =>
                    {
                        return Err(Error::UnsupportedRepository(format!(
                            "working-tree-encoding {:?} on {} is not supported",
                            enc.as_bstr(),
                            escape_path_bytes(path)
                        )));
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        Ok(())
    }

    pub(crate) fn convert_to_git(
        &mut self,
        path: &[u8],
        raw_bytes: &[u8],
        index: &gix::index::State,
    ) -> Result<Vec<u8>> {
        let rel_path = Path::new(OsStr::from_bytes(path));
        let mut check = self
            .attr_stack
            .selected_attribute_matches(["filter", "working-tree-encoding"]);
        let platform = self
            .attr_stack
            .at_path(
                rel_path,
                Some(gix::index::entry::Mode::FILE),
                &self.repo.objects,
            )
            .map_err(|error| Error::UnsupportedRepository(error.to_string()))?;
        platform.matching_attributes(&mut check);
        Self::check_platform_attrs(&self.active_drivers, self.op_label, path, &check)?;

        let outcome = self
            .pipeline
            .convert_to_git(
                io::Cursor::new(raw_bytes),
                rel_path,
                &mut |_, attrs| {
                    platform.matching_attributes(attrs);
                },
                &mut |buf| -> std::result::Result<
                    Option<()>,
                    Box<dyn std::error::Error + Send + Sync>,
                > {
                    let Some(entry) = index.entry_by_path(path.as_bstr()) else {
                        return Ok(None);
                    };
                    let obj = self.repo.objects.try_find(&entry.id, buf)?;
                    Ok(obj
                        .filter(|obj| obj.kind == gix::object::Kind::Blob)
                        .map(|_| ()))
                },
            )
            .map_err(|error| Error::UnsupportedRepository(error.to_string()))?;
        let mut converted = Vec::with_capacity(raw_bytes.len().min(MAX_OBJECT_BYTES));
        outcome
            .take(MAX_OBJECT_BYTES as u64 + 1)
            .read_to_end(&mut converted)?;
        if converted.len() > MAX_OBJECT_BYTES {
            return Err(Error::UnsupportedRepository(format!(
                "converted blob {} exceeds max Git object size",
                escape_path_bytes(path)
            )));
        }
        Ok(converted)
    }

    pub(crate) fn convert_to_worktree(
        &mut self,
        path: &[u8],
        git_bytes: &[u8],
        max_bytes: usize,
    ) -> Result<Vec<u8>> {
        let rel_path = Path::new(OsStr::from_bytes(path));
        let mut check = self
            .attr_stack
            .selected_attribute_matches(["filter", "working-tree-encoding"]);
        let platform = self
            .attr_stack
            .at_path(
                rel_path,
                Some(gix::index::entry::Mode::FILE),
                &self.repo.objects,
            )
            .map_err(|error| Error::UnsupportedRepository(error.to_string()))?;
        platform.matching_attributes(&mut check);
        Self::check_platform_attrs(&self.active_drivers, self.op_label, path, &check)?;

        let outcome = self
            .pipeline
            .convert_to_worktree(
                git_bytes,
                path.as_bstr(),
                &mut |_, attrs| {
                    platform.matching_attributes(attrs);
                },
                gix::filter::plumbing::driver::apply::Delay::Forbid,
            )
            .map_err(|error| Error::UnsupportedRepository(error.to_string()))?;
        let mut converted = Vec::with_capacity(git_bytes.len().min(max_bytes));
        outcome
            .take(max_bytes as u64 + 1)
            .read_to_end(&mut converted)?;
        if converted.len() > max_bytes {
            return Err(Error::UnsupportedRepository(format!(
                "converted worktree file {} exceeds persisted size limit",
                escape_path_bytes(path)
            )));
        }
        Ok(converted)
    }
}

struct PreparedBlob {
    mode: gix::index::entry::Mode,
    oid: GitOid,
    missing_from_objects: Option<Vec<u8>>,
}

#[allow(clippy::too_many_arguments)]
fn convert_and_prepare_blobs(
    repo: &LocalRepository,
    worktree: &CheckedRoot,
    reader: &mut BoundedReader,
    index: &gix::index::State,
    filter: &mut RepoFilter<'_>,
    staged_paths: &BTreeSet<BString>,
    gitlinks: &BTreeMap<BString, GitOid>,
    policy: CapturePolicy,
) -> Result<BTreeMap<BString, PreparedBlob>> {
    let trust_filemode = repo.trust_filemode();
    let mut prepared = BTreeMap::new();
    for (path, oid) in gitlinks {
        prepared.insert(
            path.clone(),
            PreparedBlob {
                mode: gix::index::entry::Mode::COMMIT,
                oid: *oid,
                missing_from_objects: None,
            },
        );
    }
    for path in staged_paths {
        checked_split(path.as_slice())?;
        let captured = worktree
            .read_entry(path.as_slice(), policy.max_file_bytes)?
            .ok_or_else(|| {
                Error::UnsupportedRepository(format!(
                    "path {} disappeared during staging",
                    escape_path_bytes(path.as_slice())
                ))
            })?;
        let blob_bytes = if captured.kind == FileKind::Symlink {
            if captured.bytes.len() > MAX_SYMLINK_TARGET_BYTES {
                return Err(Error::UnsupportedRepository(format!(
                    "symlink {} target exceeds maximum length",
                    escape_path_bytes(path.as_slice())
                )));
            }
            captured.bytes
        } else {
            filter.convert_to_git(path.as_slice(), &captured.bytes, index)?
        };

        let oid = hash_object_in(ObjectKind::Blob, &blob_bytes, reader.format());
        let missing_from_objects = match reader.read(oid) {
            Ok(_) => None,
            Err(Error::ObjectNotFound(_)) => Some(blob_bytes),
            Err(error) => return Err(error),
        };
        prepared.insert(
            path.clone(),
            PreparedBlob {
                mode: worktree_mode(
                    captured.kind,
                    index.entry_by_path(path.as_bstr()).map(|entry| entry.mode),
                    trust_filemode,
                ),
                oid,
                missing_from_objects,
            },
        );
    }
    Ok(prepared)
}

pub(crate) fn worktree_mode(
    kind: FileKind,
    staged: Option<gix::index::entry::Mode>,
    trust_filemode: bool,
) -> gix::index::entry::Mode {
    use gix::index::entry::Mode;

    match kind {
        FileKind::Symlink => Mode::SYMLINK,
        _ if !trust_filemode && staged == Some(Mode::FILE_EXECUTABLE) => Mode::FILE_EXECUTABLE,
        FileKind::Executable if trust_filemode => Mode::FILE_EXECUTABLE,
        _ => Mode::FILE,
    }
}

fn index_entries_differ(
    base: &gix::index::State,
    removed: &BTreeSet<BString>,
    staged: &BTreeMap<BString, PreparedBlob>,
    staged_ancestors: &BTreeSet<BString>,
    staged_set: &BTreeSet<&[u8]>,
) -> bool {
    let mut base_matches = 0_usize;
    for entry in base.entries() {
        let path_bytes = entry.path(base).as_ref();
        let path = BString::from(path_bytes);
        if removed.contains(&path)
            || staged_ancestors.contains(&path)
            || has_ancestor_in(path_bytes, staged_set)
        {
            return true;
        }
        if let Some(blob) = staged.get(&path) {
            if entry.stage_raw() != 0
                || entry
                    .flags
                    .contains(gix::index::entry::Flags::INTENT_TO_ADD)
                || entry.mode != blob.mode
                || entry.id.as_slice() != blob.oid.as_slice()
            {
                return true;
            }
            base_matches += 1;
        }
    }
    base_matches != staged.len()
}

fn rebuild_staged_index(
    repo: &LocalRepository,
    base: &gix::index::State,
    removed: &BTreeSet<BString>,
    staged: &BTreeMap<BString, PreparedBlob>,
    staged_ancestors: &BTreeSet<BString>,
    staged_set: &BTreeSet<&[u8]>,
) -> Result<Vec<u8>> {
    let mut preserved: BTreeMap<BString, (gix::index::entry::Stat, gix::index::entry::Flags)> =
        BTreeMap::new();
    let mut next = gix::index::State::new(repo.object_format().to_gix());
    for entry in base.entries() {
        let path = BString::from(entry.path(base).to_vec());
        if removed.contains(&path)
            || staged_ancestors.contains(&path)
            || has_ancestor_in(path.as_slice(), staged_set)
        {
            continue;
        }
        if let Some(blob) = staged.get(&path) {
            if entry.stage_raw() == 0
                && !entry
                    .flags
                    .contains(gix::index::entry::Flags::INTENT_TO_ADD)
                && entry.mode == blob.mode
                && entry.id.as_slice() == blob.oid.as_slice()
            {
                preserved.insert(path, (entry.stat, entry.flags));
            }
            continue;
        }
        next.dangerously_push_entry(
            entry.stat,
            entry.id,
            entry.flags,
            entry.mode,
            path.as_bstr(),
        );
    }
    for (path, blob) in staged {
        let (mut stat, mut flags) = preserved.get(path).copied().unwrap_or((
            gix::index::entry::Stat::default(),
            gix::index::entry::Flags::empty(),
        ));
        if blob.mode == gix::index::entry::Mode::COMMIT {
            // Git does not keep stat data for a gitlink and never marks it skip-worktree here.
            stat = gix::index::entry::Stat::default();
            flags.remove(gix::index::entry::Flags::SKIP_WORKTREE);
        }
        let gix_oid = gix::ObjectId::from_bytes_or_panic(blob.oid.as_slice());
        next.dangerously_push_entry(stat, gix_oid, flags, blob.mode, path.as_bstr());
    }
    crate::reset::serialize_index_for(repo, &mut next, None)
}

pub(crate) type PendingBlobMap = BTreeMap<GitOid, (ContentId, Vec<u8>)>;

fn collect_missing_blobs(staged: &BTreeMap<BString, PreparedBlob>) -> PendingBlobMap {
    let mut new_blobs = BTreeMap::new();
    for blob in staged.values() {
        if let Some(bytes) = &blob.missing_from_objects
            && !new_blobs.contains_key(&blob.oid)
        {
            let raw = RawObject {
                kind: ObjectKind::Blob,
                data: bytes.clone(),
            };
            let canonical = raw.canonical_bytes();
            let content = ContentId::for_bytes(&canonical);
            new_blobs.insert(blob.oid, (content, canonical));
        }
    }
    new_blobs
}

fn build_stage_actions(
    live_index_id: Option<ContentId>,
    new_index_id: ContentId,
    new_blobs: &PendingBlobMap,
) -> Vec<Action> {
    let mut actions = Vec::with_capacity(new_blobs.len() + 1);
    for (&oid, &(content, _)) in new_blobs {
        actions.push(Action::RehydrateObject { oid, content });
    }
    if live_index_id != Some(new_index_id) {
        actions.push(Action::WriteIndex {
            expected_before: live_index_id,
            target: new_index_id,
        });
    }
    actions
}

fn persist_stage_view(
    store: &RecoveryStore,
    objects: &ObjectStore,
    live_view: &View,
    new_index_bytes: &[u8],
    decoded_index: &gix::index::State,
    new_blobs: &PendingBlobMap,
) -> Result<ContentId> {
    persist_view_with_blobs(
        store,
        objects,
        live_view,
        Some(new_index_bytes),
        Some(decoded_index),
        new_blobs,
        &live_view.files,
        &[],
    )
}

/// Persist a view whose index and worktree files may introduce new Git blobs.
///
/// `new_blobs` maps a staged blob OID to its canonical loose-object bytes so the view can retain
/// content that is not in the object database yet; the pending plan rehydrates it before writing
/// the index. `cas_writes` adds any new worktree payloads referenced by `files`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn persist_view_with_blobs(
    store: &RecoveryStore,
    objects: &ObjectStore,
    live_view: &View,
    new_index_bytes: Option<&[u8]>,
    decoded_index: Option<&gix::index::State>,
    new_blobs: &PendingBlobMap,
    files: &[FileRecord],
    cas_writes: &[Vec<u8>],
) -> Result<ContentId> {
    let known = known_cas_for_view(live_view);
    for payload in cas_writes {
        retention::persist_cas_with_known(store, payload, &known)?;
    }
    let mut staged_cas_map = BTreeMap::new();
    for (&oid, (expected_content, canonical)) in new_blobs {
        let written = retention::persist_cas_with_known(store, canonical, &known)?;
        debug_assert_eq!(written, *expected_content);
        staged_cas_map.insert(oid, written);
    }
    let index_id = new_index_bytes
        .map(|bytes| retention::persist_cas_with_known(store, bytes, &known))
        .transpose()?;
    let roots = retention::roots(
        live_view.head.as_slice(),
        &live_view.refs,
        decoded_index,
        objects.object_format(),
    )?;
    let shallow_set: BTreeSet<GitOid> = live_view.shallow_oids.iter().copied().collect();
    crate::recovery::check_view_size_for_shallow(
        live_view.head.len(),
        &live_view.refs,
        index_id.is_some(),
        files.iter().map(|file| file.path.len()),
        roots.len(),
        objects.object_format(),
        live_view.ref_storage,
        live_view.shallow_oids.len(),
    )?;
    let retained_objects = retention::retain_roots_with_blobs(
        store,
        objects,
        roots,
        &shallow_set,
        &staged_cas_map,
        &known,
    )?;
    crate::recovery::check_view_size_for_shallow(
        live_view.head.len(),
        &live_view.refs,
        index_id.is_some(),
        files.iter().map(|file| file.path.len()),
        retained_objects.len(),
        objects.object_format(),
        live_view.ref_storage,
        live_view.shallow_oids.len(),
    )?;
    let view = View {
        head: live_view.head.clone(),
        refs: live_view.refs.clone(),
        index: index_id,
        files: files.to_vec(),
        retained_objects,
        object_format: objects.object_format(),
        ref_storage: live_view.ref_storage,
        shallow_oids: live_view.shallow_oids.clone(),
    };
    store.put_view(&view)
}

fn dir_prefix(path: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(path.len() + 1);
    out.extend_from_slice(path);
    out.push(b'/');
    out
}

fn format_add_command(all: bool, paths: &[OsString]) -> BString {
    if all {
        return BString::from("add --all");
    }
    let mut out = String::from("add");
    for arg in paths {
        let escaped = escape_path_bytes(arg.as_bytes());
        if out.len() + 1 + escaped.len() > MAX_COMMAND_BYTES {
            out.push_str(" ...");
            break;
        }
        out.push(' ');
        out.push_str(&escaped);
    }
    BString::from(out)
}
