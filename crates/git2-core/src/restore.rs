//! Read-only verified restore planning and transactional restore execution.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use bstr::{BString, ByteSlice};
use gix::ignore::glob::pattern::Case;
use gix::ignore::search::Ignore;

use crate::paths::{CheckedRoot, PathEntryKind, checked_split};
use crate::recovery::{
    CapturePolicy, ContentId, FileKind, FileRecord, MAX_CAS_BYTES, RecoveryStore, View,
};
use crate::repository::{LocalRepository, decode_index_in};
use crate::retention;
use crate::store::ObjectStore;
use crate::transaction::{self, Action, EntryState, Failpoint, MutationPlan, escape_path_bytes};
use crate::{Error, Result};

pub(crate) const MAX_SYMLINK_TARGET_BYTES: usize = 64 * 1024;

/// Plan a verified, ignore-aware restore from the current live state to `target`.
///
/// This performs zero recovery-lock acquisitions and zero writes to `.git/` or `.git/git2/`.
///
/// # Errors
///
/// Returns an error if a pending transaction exists, `target` is missing or corrupt, any
/// required target object fails verification, ignore-rule changes leave an uncaptured entry
/// ambiguous, or an ignored entry blocks replacement or directory creation.
pub fn plan(repo: &LocalRepository, target: ContentId) -> Result<MutationPlan> {
    let message = format!(
        "git2: restore {}",
        &target.to_hex()[..crate::reflog::REFLOG_ID_HEX_LEN]
    );
    plan_with_command_and_reflog(
        repo,
        target,
        BString::from(format!("restore --view {target}")),
        Some(message.as_bytes()),
    )
}

/// Plan a restore while appending `reflog_message` for every ref that moves.
pub(crate) fn plan_with_command_and_reflog(
    repo: &LocalRepository,
    target: ContentId,
    command: BString,
    reflog_message: Option<&[u8]>,
) -> Result<MutationPlan> {
    let store = RecoveryStore::open(repo.git_dir())?.with_format(repo.object_format());
    if store.has_pending()? {
        return Err(Error::UnsupportedRepository(
            "a pending transaction exists; reconcile or inspect it with `recover` first".to_owned(),
        ));
    }
    plan_with_store(repo, &store, target, command, reflog_message)
}

pub(crate) fn plan_with_store(
    repo: &LocalRepository,
    store: &RecoveryStore,
    target: ContentId,
    command: BString,
    reflog_message: Option<&[u8]>,
) -> Result<MutationPlan> {
    let policy = store.policy()?;
    let target_view = store.read_view(target)?;
    let target_index = verify_target_view(store, &target_view, policy)?;
    let plan = plan_prepared(
        repo,
        store,
        target,
        &target_view,
        target_index.as_ref(),
        command,
        None,
        reflog_message,
    )?;
    transaction::ensure_no_other_worktree_branch(
        &repo.layout(),
        repo.object_format(),
        repo.ref_storage(),
        &plan.actions,
    )?;
    Ok(plan)
}

/// Plan a restore to an already prepared in-memory target view.
///
/// `target_bytes` supplies worktree payloads for target files whose CAS records may not
/// exist yet (for example during a read-only dry run of a path-scoped restore). The
/// planner otherwise shares the verified restore machinery used by [`plan_with_store`].
///
/// # Errors
///
/// Returns an error if live state diverges from the captured view, ignore rules leave an
/// entry ambiguous, an obstruction blocks a path, or an object/action cannot be prepared.
#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_prepared(
    repo: &LocalRepository,
    store: &RecoveryStore,
    target: ContentId,
    target_view: &View,
    target_index: Option<&gix::index::State>,
    command: BString,
    target_bytes: Option<&BTreeMap<ContentId, Vec<u8>>>,
    reflog_message: Option<&[u8]>,
) -> Result<MutationPlan> {
    let expected_head = store.head()?;
    let policy = store.policy()?;

    let live_has_conflict_pseudo =
        !crate::repository::collect_conflict_pseudo_files(repo.git_dir())?.is_empty();
    let (live_view_id, live_view) = if target_view.has_conflicts() || live_has_conflict_pseudo {
        repo.capture_live_view_readonly_allowing_conflicts(policy)?
    } else {
        repo.capture_live_view_readonly(policy)?
    };
    let live_index = decode_view_index_readonly(repo.git_dir(), &live_view)?;
    let target_worktree_paths: BTreeSet<BString> = target_view
        .files
        .iter()
        .map(|file| file.path.clone())
        .collect();
    let worktree = CheckedRoot::open(repo.workdir())?;
    let live_gitlinks = gitlink_set(live_index.as_ref());
    let materialized = materialized_gitlinks(&worktree, &live_gitlinks)?;
    refuse_gitlink_file_transition(
        live_index.as_ref(),
        target_index,
        Some(&target_worktree_paths),
        Some(&materialized),
        "restore",
    )?;

    let excludes_file = repo.global_excludes_file()?;
    let case = if repo.ignore_case() {
        Case::Fold
    } else {
        Case::Sensitive
    };
    let target_profile = IgnoreProfile::for_target(
        repo.common_dir(),
        repo.workdir(),
        excludes_file.clone(),
        case,
        target_index,
        target_view,
        store,
        policy,
        target_bytes,
    )?;

    let live_map = file_map(&live_view);
    let target_map = file_map(target_view);
    verify_target_files_eligible(&target_map, &target_profile)?;

    let current_profile = IgnoreProfile::for_live(
        repo.common_dir(),
        repo.workdir(),
        &worktree,
        excludes_file,
        case,
        live_index.as_ref(),
        target_index,
        policy,
    )?;

    let scan = inspect_worktree(
        &worktree,
        policy,
        &live_map,
        &target_map,
        &current_profile,
        &target_profile,
    )?;
    let plan_ctx = WorktreePlanContext {
        live_map: &live_map,
        target_map: &target_map,
        target_profile: &target_profile,
        target_gitlinks: gitlink_set(target_index),
        scan,
    };
    let mut actions = collect_rehydrate_actions(repo.git_dir(), target_view)?;
    append_worktree_actions(&mut actions, &plan_ctx)?;
    let live_shallow_raw =
        crate::shallow::read_shallow_file(repo.common_dir(), repo.object_format())?
            .map(|(raw, _)| BString::from(raw));
    append_metadata_actions(
        &mut actions,
        &live_view,
        target_view,
        reflog_message.map(|message| (repo, message)),
        live_shallow_raw,
    )?;
    append_conflict_pseudo_actions(&mut actions, repo.git_dir(), store, target_view)?;

    let changes = MutationPlan::changes_for_actions(&actions);
    Ok(MutationPlan {
        expected_head,
        before_view: live_view_id,
        target_view: target,
        command,
        actions,
        changes,
    })
}

/// Apply a verified restore to `target`, returning the durable operation ID.
///
/// # Errors
///
/// Returns an error if planning fails, concurrent state diverges, a foreign Git lock exists,
/// or a transaction/storage failure prevents durable completion.
pub fn apply(repo: &LocalRepository, target: ContentId) -> Result<ContentId> {
    apply_with_hook(repo, target, |_| Ok(()))
}

#[doc(hidden)]
pub fn apply_with_hook(
    repo: &LocalRepository,
    target: ContentId,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<ContentId> {
    let message = format!(
        "git2: restore {}",
        &target.to_hex()[..crate::reflog::REFLOG_ID_HEX_LEN]
    );
    if crate::repository::collect_conflict_pseudo_files(repo.git_dir())?.is_empty() {
        repo.import_external_changes()?;
    } else {
        repo.import_external_changes_allowing_conflicts()?;
    }
    let mutation_plan = plan_with_command_and_reflog(
        repo,
        target,
        BString::from(format!("restore --view {target}")),
        Some(message.as_bytes()),
    )?;
    ensure_no_foreign_locks(&repo.meta_root()?, &mutation_plan.actions)?;
    transaction::run_with_hook(repo, &mutation_plan, hook)
}

pub(crate) fn ensure_no_foreign_locks(git_meta: &CheckedRoot, actions: &[Action]) -> Result<()> {
    for action in actions {
        let lock_path: Option<BString> = match action {
            Action::WriteIndex { .. } | Action::RemoveIndex { .. } => {
                Some(BString::from(b"index.lock".to_vec()))
            }
            Action::WriteRef { name, .. } | Action::RemoveRef { name, .. } => {
                let mut lock = name.clone();
                lock.extend_from_slice(b".lock");
                Some(lock)
            }
            Action::WritePackedRefs { .. } => Some(BString::from(b"packed-refs.lock".to_vec())),
            Action::WriteHead { .. } => Some(BString::from(b"HEAD.lock".to_vec())),
            Action::WriteShallow { .. } => Some(BString::from(b"shallow.lock".to_vec())),
            Action::WritePseudoFile { path, .. } => {
                let mut lock = path.clone();
                lock.extend_from_slice(b".lock");
                Some(lock)
            }
            _ => None,
        };
        if let Some(lock_rel) = lock_path {
            match git_meta.entry_kind(lock_rel.as_slice()) {
                Ok(Some(_)) => {
                    return Err(Error::UnsupportedRepository(format!(
                        "unknown Git lock {} blocks restore",
                        escape_path_bytes(lock_rel.as_slice())
                    )));
                }
                Ok(None) => {}
                Err(Error::Io(error))
                    if error.raw_os_error() == Some(rustix::io::Errno::NOTDIR.raw_os_error()) => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

pub(crate) fn verify_target_view(
    store: &RecoveryStore,
    view: &View,
    policy: CapturePolicy,
) -> Result<Option<gix::index::State>> {
    retention::verify(store, view)?;
    let index = view
        .index
        .map(|id| store.read_content_bounded(id, MAX_CAS_BYTES))
        .transpose()?;
    let decoded = index
        .as_deref()
        .map(|bytes| decode_index_in(bytes, view.object_format))
        .transpose()?;
    let decoded = match decoded {
        Some(index_state) => {
            crate::repository::validate_index_with(&index_state, view.has_conflicts())?;
            Some(crate::repository::expand_index_from_view(
                store,
                view,
                &index_state,
            )?)
        }
        None => None,
    };
    for (_, content) in &view.conflict_pseudo {
        store.verify_content_bounded(*content, crate::recovery::MAX_FIELD_BYTES)?;
    }

    let max_bytes = usize::try_from(policy.max_file_bytes)
        .unwrap_or(usize::MAX)
        .min(MAX_CAS_BYTES);
    let mut seen_paths = BTreeSet::new();
    for file in &view.files {
        checked_split(file.path.as_slice())?;
        if file.path.starts_with(b".git/") || file.path.as_slice() == b".git" {
            return Err(Error::CorruptRecovery(format!(
                "target view contains forbidden Git metadata path {}",
                escape_path_bytes(file.path.as_slice())
            )));
        }
        if !seen_paths.insert(file.path.as_slice()) {
            return Err(Error::CorruptRecovery(format!(
                "target view contains duplicate path {}",
                escape_path_bytes(file.path.as_slice())
            )));
        }
        let length = store.verify_content_bounded(file.content, max_bytes)?;
        if file.kind == FileKind::Symlink && length > MAX_SYMLINK_TARGET_BYTES as u64 {
            return Err(Error::UnsupportedRepository(format!(
                "symlink {} in target view exceeds maximum target length",
                escape_path_bytes(file.path.as_slice())
            )));
        }
    }
    for path in &seen_paths {
        if has_ancestor_in(path, &seen_paths) {
            return Err(Error::CorruptRecovery(format!(
                "target view has conflicting file and directory at {}",
                escape_path_bytes(path)
            )));
        }
    }
    Ok(decoded)
}

pub(crate) fn decode_view_index_readonly(
    git_dir: &Path,
    view: &View,
) -> Result<Option<gix::index::State>> {
    let Some(expected_id) = view.index else {
        return Ok(None);
    };
    let meta = CheckedRoot::open(git_dir)?;
    // Read before the bytes: an older timestamp only marks more entries as racy.
    let written_at = std::fs::metadata(git_dir.join("index"))
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |since_epoch| since_epoch.as_secs());
    let Some(bytes) = meta.read_file_raw(b"index", MAX_CAS_BYTES as u64)? else {
        return Ok(None);
    };
    if ContentId::for_bytes(&bytes) != expected_id {
        return Err(Error::UnsupportedRepository(
            "Git index changed concurrently during restore planning".to_owned(),
        ));
    }
    let mut index = decode_index_in(&bytes, view.object_format)?;
    // Like Git, drop the cached size of racily clean entries. Their stat data cannot prove they are
    // unmodified, and a rewritten index with a newer timestamp would hide a same-second edit.
    for entry in index.entries_mut() {
        if u64::from(entry.stat.mtime.secs) >= written_at {
            entry.stat.size = 0;
        }
    }
    Ok(Some(crate::repository::expand_index_from_git_dir(
        git_dir, &index,
    )?))
}

fn verify_target_files_eligible(
    target_map: &BTreeMap<BString, EntryState>,
    target_profile: &IgnoreProfile,
) -> Result<()> {
    for path in target_map.keys() {
        if target_profile.is_ignored(path.as_slice(), false) {
            return Err(Error::UnsupportedRepository(format!(
                "cannot verify target path {} because effective ignore rules ignore it without tracking it",
                escape_path_bytes(path.as_slice())
            )));
        }
    }
    Ok(())
}

pub(crate) struct IgnoreProfile {
    search: gix::ignore::Search,
    tracked: BTreeSet<BString>,
    /// Submodule worktrees are opaque: never descend into them or treat their contents as
    /// untracked state that restore may remove or reclassify.
    opaque_dirs: BTreeSet<BString>,
    case: Case,
}

/// Index paths whose mode is a gitlink (`160000`); their worktree directories stay untouched.
pub(crate) fn gitlink_set(index: Option<&gix::index::State>) -> BTreeSet<BString> {
    index.map_or_else(BTreeSet::new, |index| {
        index
            .entries()
            .iter()
            .filter(|entry| entry.mode == gix::index::entry::Mode::COMMIT)
            .map(|entry| BString::from(entry.path(index).to_vec()))
            .collect()
    })
}

pub(crate) fn at_or_under(path: &[u8], directory: &[u8]) -> bool {
    path == directory
        || path
            .strip_prefix(directory)
            .is_some_and(|rest| rest.first() == Some(&b'/'))
}

/// Gitlink paths whose worktree directory currently holds entries and therefore must not be
/// replaced by a regular file. An absent or empty directory carries no local work.
pub(crate) fn materialized_gitlinks(
    worktree: &CheckedRoot,
    gitlinks: &BTreeSet<BString>,
) -> Result<BTreeSet<BString>> {
    let mut materialized = BTreeSet::new();
    for path in gitlinks {
        match worktree.entry_kind(path.as_slice())? {
            None => {}
            Some(PathEntryKind::Directory) => {
                if !worktree.list_dir_entries(path.as_slice())?.is_empty() {
                    materialized.insert(path.clone());
                }
            }
            Some(_) => {
                materialized.insert(path.clone());
            }
        }
    }
    Ok(materialized)
}

/// Refuse a gitlink ↔ regular-file transition before any worktree action is planned.
///
/// A populated submodule directory is opaque: git2 never captures, descends into, replaces,
/// or removes its contents. Turning that directory into a file (or filtering a file into a
/// gitlink directory) cannot be expressed by the checked action vocabulary, so every caller
/// of the restore planner must refuse it up front instead of failing during `Applying`.
///
/// # Errors
///
/// Returns an error naming the conflicting path when a file on either side is at or below a
/// gitlink on the other side.
pub(crate) fn refuse_gitlink_file_transition(
    live_index: Option<&gix::index::State>,
    target_index: Option<&gix::index::State>,
    target_worktree_files: Option<&BTreeSet<BString>>,
    materialized_live_gitlinks: Option<&BTreeSet<BString>>,
    operation: &str,
) -> Result<()> {
    let live_gitlinks = gitlink_set(live_index);
    let target_gitlinks = gitlink_set(target_index);
    let mut live_files = tracked_set(live_index);
    live_files.retain(|path| !live_gitlinks.contains(path));
    let mut target_files = tracked_set(target_index);
    target_files.retain(|path| !target_gitlinks.contains(path));

    for path in &target_files {
        if let Some(gitlink) = live_gitlinks
            .iter()
            .find(|gitlink| at_or_under(path.as_slice(), gitlink.as_slice()))
        {
            // An uninitialized or empty gitlink directory holds no local work and may be
            // replaced by a regular file; a populated submodule worktree must stay opaque.
            let materialized =
                materialized_live_gitlinks.is_none_or(|gitlinks| gitlinks.contains(gitlink));
            if materialized {
                return Err(Error::UnsupportedRepository(format!(
                    "file/directory conflict at {} blocks {operation}: submodule worktree {} must stay opaque",
                    escape_path_bytes(path.as_slice()),
                    escape_path_bytes(gitlink.as_slice())
                )));
            }
        }
    }
    for path in &live_files {
        if let Some(gitlink) = target_gitlinks
            .iter()
            .find(|gitlink| at_or_under(path.as_slice(), gitlink.as_slice()))
        {
            // When the target worktree drops the old file, the gitlink only replaces it in
            // the index (for example a stashed file→gitlink change), which is safe.
            let retained = target_worktree_files.is_none_or(|files| {
                files
                    .iter()
                    .any(|file| at_or_under(file.as_slice(), path.as_slice()))
            });
            if retained {
                return Err(Error::UnsupportedRepository(format!(
                    "file/directory conflict at {} blocks {operation}: submodule worktree {} must stay opaque",
                    escape_path_bytes(path.as_slice()),
                    escape_path_bytes(gitlink.as_slice())
                )));
            }
        }
    }
    Ok(())
}

impl IgnoreProfile {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_gitignore_blobs(
        git_dir: &Path,
        workdir: &Path,
        excludes_file: Option<std::path::PathBuf>,
        case: Case,
        index: Option<&gix::index::State>,
        mut gitignores: Vec<(BString, Vec<u8>)>,
    ) -> Result<Self> {
        let mut buf = Vec::new();
        let mut search =
            gix::ignore::Search::from_git_dir(git_dir, excludes_file, &mut buf, Ignore::default())?;
        gitignores.sort_by(|left, right| {
            component_count(left.0.as_slice())
                .cmp(&component_count(right.0.as_slice()))
                .then_with(|| left.0.cmp(&right.0))
        });
        for (path, bytes) in gitignores {
            let source = workdir.join(OsStr::from_bytes(path.as_slice()));
            search.add_patterns_buffer(&bytes, source, Some(workdir), Ignore::default());
        }
        Ok(Self {
            search,
            tracked: tracked_set(index),
            opaque_dirs: gitlink_set(index),
            case,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn for_target(
        git_dir: &Path,
        workdir: &Path,
        excludes_file: Option<std::path::PathBuf>,
        case: Case,
        index: Option<&gix::index::State>,
        view: &View,
        store: &RecoveryStore,
        policy: CapturePolicy,
        bytes_override: Option<&BTreeMap<ContentId, Vec<u8>>>,
    ) -> Result<Self> {
        let max_bytes = usize::try_from(policy.max_file_bytes)
            .unwrap_or(usize::MAX)
            .min(MAX_CAS_BYTES);
        let mut gitignores = Vec::new();
        for file in &view.files {
            if file.kind != FileKind::Symlink && is_gitignore_path(file.path.as_slice()) {
                let bytes = match bytes_override.and_then(|overrides| overrides.get(&file.content))
                {
                    Some(bytes) => bytes.clone(),
                    None => store.read_content_bounded(file.content, max_bytes)?,
                };
                gitignores.push((file.path.clone(), bytes));
            }
        }
        Self::from_gitignore_blobs(git_dir, workdir, excludes_file, case, index, gitignores)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn for_live(
        git_dir: &Path,
        workdir: &Path,
        worktree: &CheckedRoot,
        excludes_file: Option<std::path::PathBuf>,
        case: Case,
        live_index: Option<&gix::index::State>,
        target_index: Option<&gix::index::State>,
        policy: CapturePolicy,
    ) -> Result<Self> {
        let mut buf = Vec::new();
        let search =
            gix::ignore::Search::from_git_dir(git_dir, excludes_file, &mut buf, Ignore::default())?;
        let mut opaque_dirs = gitlink_set(live_index);
        opaque_dirs.extend(gitlink_set(target_index));
        let mut profile = Self {
            search,
            tracked: tracked_set(live_index),
            opaque_dirs,
            case,
        };
        let mut descend_dirs = tracked_ancestor_dirs(live_index);
        descend_dirs.extend(tracked_ancestor_dirs(target_index));

        let mut queue = VecDeque::new();
        queue.push_back(BString::default());
        while let Some(dir) = queue.pop_front() {
            let entries = worktree.list_dir_entries(dir.as_slice())?;
            if let Some((_, kind)) = entries
                .iter()
                .find(|(name, _)| name.as_slice() == b".gitignore")
                && matches!(kind, PathEntryKind::Regular | PathEntryKind::Executable)
            {
                let rel = join_rel(dir.as_slice(), b".gitignore");
                if let Some(captured) =
                    worktree.read_entry(rel.as_slice(), policy.max_file_bytes)?
                {
                    let source = workdir.join(OsStr::from_bytes(rel.as_slice()));
                    profile.search.add_patterns_buffer(
                        &captured.bytes,
                        source,
                        Some(workdir),
                        Ignore::default(),
                    );
                }
            }
            for (name, kind) in entries {
                if dir.is_empty() && name.as_slice() == b".git" {
                    continue;
                }
                if kind == PathEntryKind::Directory {
                    let sub = join_rel(dir.as_slice(), name.as_slice());
                    if !profile.is_opaque(sub.as_slice())
                        && (!profile.is_ignored(sub.as_slice(), true)
                            || descend_dirs.contains(&sub))
                    {
                        queue.push_back(sub);
                    }
                }
            }
        }
        Ok(profile)
    }

    /// True when `path` is a submodule worktree (or a path inside one) that must stay untouched.
    pub(crate) fn is_opaque(&self, path: &[u8]) -> bool {
        if self.opaque_dirs.contains(path.as_bstr()) {
            return true;
        }
        let mut cur = path;
        while let Some(slash) = cur.rfind_byte(b'/') {
            cur = &cur[..slash];
            if self.opaque_dirs.contains(cur.as_bstr()) {
                return true;
            }
        }
        false
    }

    pub(crate) fn is_ignored(&self, path: &[u8], is_dir: bool) -> bool {
        if self.is_opaque(path) {
            return true;
        }
        if !is_dir && self.tracked.contains(path.as_bstr()) {
            return false;
        }
        let mut prefix = Vec::with_capacity(path.len());
        let mut iter = path.split(|&b| b == b'/').peekable();
        while let Some(part) = iter.next() {
            if !prefix.is_empty() {
                prefix.push(b'/');
            }
            prefix.extend_from_slice(part);
            if iter.peek().is_some()
                && matches!(
                    self.search.pattern_matching_relative_path(
                        prefix.as_bstr(),
                        Some(true),
                        self.case
                    ),
                    Some(matched) if !matched.pattern.is_negative()
                )
            {
                return true;
            }
        }
        matches!(
            self.search
                .pattern_matching_relative_path(path.as_bstr(), Some(is_dir), self.case),
            Some(matched) if !matched.pattern.is_negative()
        )
    }
}

struct WorktreeScan {
    existing_dirs: BTreeSet<BString>,
    dirs_with_kept_entries: BTreeSet<BString>,
    reclassified_keep: BTreeSet<BString>,
}

fn inspect_worktree(
    worktree: &CheckedRoot,
    policy: CapturePolicy,
    live_map: &BTreeMap<BString, EntryState>,
    target_map: &BTreeMap<BString, EntryState>,
    current_profile: &IgnoreProfile,
    target_profile: &IgnoreProfile,
) -> Result<WorktreeScan> {
    let target_dirs = ancestor_dir_set(target_map.keys().map(|p| p.as_slice()));
    let live_dirs = ancestor_dir_set(live_map.keys().map(|p| p.as_slice()));
    let target_file_set: BTreeSet<&[u8]> = target_map.keys().map(|p| p.as_slice()).collect();

    let mut scan = WorktreeScan {
        existing_dirs: BTreeSet::new(),
        dirs_with_kept_entries: BTreeSet::new(),
        reclassified_keep: BTreeSet::new(),
    };
    let mut queue = VecDeque::new();
    queue.push_back(BString::default());

    while let Some(dir) = queue.pop_front() {
        let entries = worktree.list_dir_entries(dir.as_slice())?;
        for (name, kind) in entries {
            if dir.is_empty() && name.as_slice() == b".git" {
                continue;
            }
            let rel = join_rel(dir.as_slice(), name.as_slice());
            let under_target_file = has_ancestor_in(rel.as_slice(), &target_file_set);
            match kind {
                PathEntryKind::Directory => {
                    // A gitlink directory that the target replaces with a regular file is not
                    // opaque: the transition planner verified above that it contains no local
                    // work, so it is scanned as an ordinary directory that must disappear.
                    let replaces_gitlink =
                        target_map.contains_key(rel.as_slice()) || under_target_file;
                    if (current_profile.is_opaque(rel.as_slice()) && !replaces_gitlink)
                        || target_profile.is_opaque(rel.as_slice())
                    {
                        if target_profile.is_opaque(rel.as_slice()) {
                            mark_ancestors(rel.as_slice(), &mut scan.dirs_with_kept_entries);
                        }
                        // Submodule worktrees are opaque and never part of a recovery view.
                        continue;
                    }
                    if name.as_slice() == b".git" && !dir.is_empty() {
                        check_nested_git_dir(
                            dir.as_slice(),
                            under_target_file,
                            target_dirs.contains(&dir),
                            target_profile,
                            "restore",
                        )?;
                        continue;
                    }
                    scan.existing_dirs.insert(rel.clone());
                    let must_descend = target_map.contains_key(&rel)
                        || under_target_file
                        || target_dirs.contains(&rel)
                        || live_dirs.contains(&rel)
                        || !current_profile.is_ignored(rel.as_slice(), true)
                        || !target_profile.is_ignored(rel.as_slice(), true);
                    if must_descend {
                        queue.push_back(rel);
                    } else {
                        // The directory and everything below it is ignored in both profiles.
                        // It is out of view scope, so it must survive untouched: mark the
                        // directory itself, not just its ancestors, as kept or the directory
                        // lifecycle planner would emit `RemoveEmptyDir` for it.
                        mark_kept_dir(rel.as_slice(), &mut scan.dirs_with_kept_entries);
                    }
                }
                PathEntryKind::Other => {
                    if under_target_file
                        || target_map.contains_key(&rel)
                        || target_dirs.contains(&rel)
                        || live_map.contains_key(&rel)
                        || !current_profile.is_ignored(rel.as_slice(), false)
                        || !target_profile.is_ignored(rel.as_slice(), false)
                    {
                        return Err(Error::UnsupportedRepository(format!(
                            "unsupported worktree entry at {} blocks restore",
                            escape_path_bytes(rel.as_slice())
                        )));
                    }
                    mark_ancestors(rel.as_slice(), &mut scan.dirs_with_kept_entries);
                }
                PathEntryKind::Regular | PathEntryKind::Executable | PathEntryKind::Symlink => {
                    if !live_map.contains_key(&rel) {
                        inspect_non_live_entry(
                            worktree,
                            policy,
                            &rel,
                            under_target_file,
                            target_map,
                            &target_dirs,
                            target_profile,
                            &mut scan,
                        )?;
                    }
                }
            }
        }
    }
    Ok(scan)
}

#[allow(clippy::too_many_arguments)]
fn inspect_non_live_entry(
    worktree: &CheckedRoot,
    policy: CapturePolicy,
    rel: &BString,
    under_target_file: bool,
    target_map: &BTreeMap<BString, EntryState>,
    target_dirs: &BTreeSet<BString>,
    target_profile: &IgnoreProfile,
    scan: &mut WorktreeScan,
) -> Result<()> {
    if under_target_file {
        return Err(Error::UnsupportedRepository(format!(
            "ignored entry {} blocks directory replacement without writes",
            escape_path_bytes(rel.as_slice())
        )));
    }
    if let Some(target_entry) = target_map.get(rel) {
        let captured = worktree
            .read_entry(rel.as_slice(), policy.max_file_bytes)?
            .ok_or_else(|| {
                Error::UnsupportedRepository(format!(
                    "entry {} disappeared during restore planning",
                    escape_path_bytes(rel.as_slice())
                ))
            })?;
        let disk_state = EntryState {
            kind: captured.kind,
            content: ContentId::for_bytes(&captured.bytes),
            mode: None,
        };
        if disk_state == *target_entry {
            scan.reclassified_keep.insert(rel.clone());
            return Ok(());
        }
        return Err(Error::UnsupportedRepository(format!(
            "ignored entry {} conflicts with target path",
            escape_path_bytes(rel.as_slice())
        )));
    }
    if target_dirs.contains(rel) {
        return Err(Error::UnsupportedRepository(format!(
            "ignored entry {} blocks target directory",
            escape_path_bytes(rel.as_slice())
        )));
    }
    if !target_profile.is_ignored(rel.as_slice(), false) {
        return Err(Error::UnsupportedRepository(format!(
            "currently ignored entry {} would become non-ignored untracked in target state",
            escape_path_bytes(rel.as_slice())
        )));
    }
    mark_ancestors(rel.as_slice(), &mut scan.dirs_with_kept_entries);
    Ok(())
}

struct WorktreePlanContext<'a> {
    live_map: &'a BTreeMap<BString, EntryState>,
    target_map: &'a BTreeMap<BString, EntryState>,
    target_profile: &'a IgnoreProfile,
    target_gitlinks: BTreeSet<BString>,
    scan: WorktreeScan,
}

fn append_worktree_actions(actions: &mut Vec<Action>, ctx: &WorktreePlanContext<'_>) -> Result<()> {
    let target_dirs = ancestor_dir_set(ctx.target_map.keys().map(|p| p.as_slice()));
    let target_file_set: BTreeSet<&[u8]> = ctx.target_map.keys().map(|p| p.as_slice()).collect();
    let mut dirs_with_kept = ctx.scan.dirs_with_kept_entries.clone();
    let mut removed_paths = BTreeSet::new();
    let mut remove_actions = Vec::new();
    let mut kept_live_files = BTreeSet::new();

    for (path, before) in ctx.live_map {
        if ctx.target_map.contains_key(path) {
            continue;
        }
        // A path that becomes a gitlink is opaque in the target profile, but a live regular
        // file there is not a submodule worktree: when the target worktree has nothing at
        // that path, removing the file is exactly the safe file→gitlink transition.
        let becomes_gitlink = ctx
            .target_gitlinks
            .iter()
            .any(|gitlink| at_or_under(path.as_slice(), gitlink.as_slice()));
        let keep_reclassified = !becomes_gitlink
            && ctx.target_profile.is_ignored(path.as_slice(), false)
            && !target_dirs.contains(path)
            && !has_ancestor_in(path.as_slice(), &target_file_set);
        if keep_reclassified {
            mark_ancestors(path.as_slice(), &mut dirs_with_kept);
            kept_live_files.insert(path.clone());
            continue;
        }
        removed_paths.insert(path.clone());
        remove_actions.push((
            path.clone(),
            Action::RemoveWorktreeEntry {
                path: path.clone(),
                expected_before: *before,
            },
        ));
    }
    remove_actions.sort_by(|left, right| {
        Reverse(component_count(left.0.as_slice()))
            .cmp(&Reverse(component_count(right.0.as_slice())))
            .then_with(|| Reverse(&left.0).cmp(&Reverse(&right.0)))
    });
    for (_, action) in remove_actions {
        actions.push(action);
    }

    let kept_set: BTreeSet<&[u8]> = kept_live_files.iter().map(|p| p.as_slice()).collect();
    for path in ctx.target_map.keys() {
        if has_ancestor_in(path.as_slice(), &kept_set) {
            return Err(Error::UnsupportedRepository(format!(
                "reclassified entry blocks target directory for {}",
                escape_path_bytes(path.as_slice())
            )));
        }
    }

    push_dir_lifecycle_actions(
        actions,
        &ctx.scan.existing_dirs,
        &target_dirs,
        &target_file_set,
        &dirs_with_kept,
        &removed_paths,
    );

    for (path, target) in ctx.target_map {
        if ctx.scan.reclassified_keep.contains(path) || ctx.live_map.get(path) == Some(target) {
            continue;
        }
        actions.push(Action::WriteWorktreeEntry {
            path: path.clone(),
            expected_before: ctx.live_map.get(path).copied(),
            target: *target,
        });
    }
    Ok(())
}

fn collect_rehydrate_actions(git_dir: &Path, target_view: &View) -> Result<Vec<Action>> {
    let objects = ObjectStore::open(git_dir)?;
    let mut reader = objects.bounded_reader(retention::MAX_OBJECT_BYTES)?;
    let mut actions = Vec::new();
    for retained in &target_view.retained_objects {
        match reader.read_physical(retained.oid) {
            Ok(_) => {}
            Err(Error::ObjectNotFound(_)) => actions.push(Action::RehydrateObject {
                oid: retained.oid,
                content: retained.content,
            }),
            Err(error) => return Err(error),
        }
    }
    Ok(actions)
}

#[allow(clippy::too_many_lines)]
pub(crate) fn append_metadata_actions(
    actions: &mut Vec<Action>,
    live_view: &View,
    target_view: &View,
    reflog: Option<(&LocalRepository, &[u8])>,
    live_shallow_raw: Option<BString>,
) -> Result<()> {
    match (live_view.index, target_view.index) {
        (before, Some(after)) if before != Some(after) => actions.push(Action::WriteIndex {
            expected_before: before,
            target: after,
        }),
        (Some(before), None) => actions.push(Action::RemoveIndex {
            expected_before: before,
        }),
        _ => {}
    }

    let (live_packed, live_loose) = split_refs(&live_view.refs);
    let (target_packed, target_loose) = split_refs(&target_view.refs);

    let mut remove_refs: Vec<(BString, BString)> = live_loose
        .iter()
        .filter(|(name, _)| !target_loose.contains_key(*name))
        .map(|(name, val)| (name.clone(), val.clone()))
        .collect();
    remove_refs.sort_by(|left, right| {
        Reverse(component_count(left.0.as_slice()))
            .cmp(&Reverse(component_count(right.0.as_slice())))
            .then_with(|| Reverse(&left.0).cmp(&Reverse(&right.0)))
    });
    for (name, expected_before) in remove_refs {
        // `logs/refs/stash` is captured verbatim in views and handled as a metadata file,
        // never through the generic reflog append/remove path. The same applies to
        // `refs/stash`: its log is restored byte-for-byte from the target view.
        if let Some((repo, _)) = reflog
            && name.as_slice() != b"refs/stash"
            && name.as_slice() != b"logs/refs/stash"
            && let Some(log_action) = crate::reflog::remove_action_for_ref(repo, name.as_slice())?
        {
            actions.push(log_action);
        }
        actions.push(Action::RemoveRef {
            name,
            expected_before,
        });
    }

    let mut write_refs: Vec<(BString, Option<BString>, BString)> = target_loose
        .iter()
        .filter_map(|(name, target_val)| {
            let before = live_loose.get(name).cloned();
            if before.as_ref() == Some(target_val) {
                None
            } else {
                Some((name.clone(), before, target_val.clone()))
            }
        })
        .collect();
    write_refs.sort_by(|left, right| {
        component_count(left.0.as_slice())
            .cmp(&component_count(right.0.as_slice()))
            .then_with(|| left.0.cmp(&right.0))
    });
    let committer = reflog
        .map(|(repo, _)| crate::reflog::committer(repo))
        .transpose()?;
    let head_ref = if reflog.is_some() {
        crate::refs::view_head_target_ref(live_view)?
    } else {
        None
    };
    let mut head_log_appended = false;
    for (name, expected_before, target) in write_refs {
        if name.as_slice() == b"refs/stash" || name.as_slice() == b"logs/refs/stash" {
            actions.push(Action::WriteRef {
                name,
                expected_before,
                target,
            });
            continue;
        }
        if let (Some((repo, message)), Some(committer)) = (reflog, committer.as_ref()) {
            let old_oid = crate::refs::lookup_ref_in_view(live_view, name.as_slice())?
                .resolved_oid
                .unwrap_or_else(|| crate::reflog::zero_oid_in(live_view.object_format));
            let new_oid = crate::refs::lookup_ref_in_view(target_view, name.as_slice())?
                .resolved_oid
                .unwrap_or_else(|| crate::reflog::zero_oid_in(live_view.object_format));
            let log_actions = crate::reflog::ref_update_actions(
                repo,
                name.as_slice(),
                head_ref.as_deref().map(Vec::as_slice),
                old_oid,
                new_oid,
                message,
                committer,
            )?;
            head_log_appended |= log_actions.len() > 1;
            actions.extend(log_actions);
        }
        actions.push(Action::WriteRef {
            name,
            expected_before,
            target,
        });
    }

    if live_packed != target_packed {
        actions.push(Action::WritePackedRefs {
            expected_before: live_packed,
            target: target_packed,
        });
    }

    if live_view.head != target_view.head {
        if !head_log_appended
            && let (Some((repo, message)), Some(committer)) = (reflog, committer.as_ref())
            && let Some(action) = crate::reflog::append_action_for_ref(
                repo,
                b"HEAD",
                crate::reflog::head_oid(live_view)?,
                crate::reflog::head_oid(target_view)?,
                message,
                committer,
            )?
        {
            actions.push(action);
        }
        actions.push(Action::WriteHead {
            expected_before: live_view.head.clone(),
            target: target_view.head.clone(),
        });
    }
    let encode = |oids: &[crate::object::GitOid]| {
        (!oids.is_empty()).then(|| BString::from(crate::shallow::format_shallow_bytes(oids)))
    };
    let expected_before = live_shallow_raw.or_else(|| encode(&live_view.shallow_oids));
    let target = encode(&target_view.shallow_oids);
    if expected_before != target {
        actions.push(Action::WriteShallow {
            expected_before,
            target,
        });
    }
    Ok(())
}

fn append_conflict_pseudo_actions(
    actions: &mut Vec<Action>,
    git_dir: &Path,
    store: &RecoveryStore,
    target_view: &View,
) -> Result<()> {
    let live_map: BTreeMap<BString, BString> =
        crate::repository::collect_conflict_pseudo_files(git_dir)?
            .into_iter()
            .map(|(path, bytes)| (path, BString::from(bytes)))
            .collect();
    let mut target_map: BTreeMap<BString, BString> = BTreeMap::new();
    for (path, content) in &target_view.conflict_pseudo {
        let bytes = store.read_content_bounded(*content, crate::recovery::MAX_FIELD_BYTES)?;
        target_map.insert(path.clone(), BString::from(bytes));
    }
    let all_paths: BTreeSet<BString> = live_map.keys().chain(target_map.keys()).cloned().collect();
    for path in all_paths {
        let before = live_map.get(&path).cloned();
        let target = target_map.get(&path).cloned();
        if before != target {
            actions.push(Action::WritePseudoFile {
                path,
                expected_before: before,
                target,
            });
        }
    }
    Ok(())
}

pub(crate) fn file_map(view: &View) -> BTreeMap<BString, EntryState> {
    view.files
        .iter()
        .map(|file| {
            (
                file.path.clone(),
                EntryState {
                    kind: file.kind,
                    content: file.content,
                    mode: None,
                },
            )
        })
        .collect()
}

/// Add worktree entries that become eligible untracked files once ignore rules change.
///
/// `rm` and `mv` can delete or relocate a tracked `.gitignore`, exposing files that the live
/// view omitted as ignored. Recovery views must describe the real post-mutation worktree, so
/// the target view is extended with those files before it is hashed. Returns the captured
/// payloads that the caller must persist to the CAS.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) fn capture_newly_unignored_files(
    repo: &LocalRepository,
    store: &RecoveryStore,
    worktree: &CheckedRoot,
    live_view: &View,
    live_index: Option<&gix::index::State>,
    target_files: &mut BTreeMap<BString, FileRecord>,
    target_index: &gix::index::State,
    policy: CapturePolicy,
    bytes_override: Option<&BTreeMap<ContentId, Vec<u8>>>,
) -> Result<Vec<Vec<u8>>> {
    let excludes_file = repo.global_excludes_file()?;
    let case = if repo.ignore_case() {
        Case::Fold
    } else {
        Case::Sensitive
    };
    let target_view = View {
        head: live_view.head.clone(),
        refs: live_view.refs.clone(),
        index: live_view.index,
        files: target_files.values().cloned().collect(),
        retained_objects: live_view.retained_objects.clone(),
        object_format: live_view.object_format,
        ref_storage: live_view.ref_storage,
        shallow_oids: live_view.shallow_oids.clone(),
        conflict_pseudo: live_view.conflict_pseudo.clone(),
    };
    let target_profile = IgnoreProfile::for_target(
        repo.common_dir(),
        repo.workdir(),
        excludes_file.clone(),
        case,
        Some(target_index),
        &target_view,
        store,
        policy,
        bytes_override,
    )?;
    let current_profile = IgnoreProfile::for_live(
        repo.common_dir(),
        repo.workdir(),
        worktree,
        excludes_file,
        case,
        live_index,
        Some(target_index),
        policy,
    )?;

    let live_map = file_map(live_view);
    let live_dirs = ancestor_dir_set(live_map.keys().map(|path| path.as_slice()));
    let target_dirs = ancestor_dir_set(target_files.keys().map(|path| path.as_slice()));
    let target_file_set: BTreeSet<&[u8]> =
        target_files.keys().map(|path| path.as_slice()).collect();
    let mut payloads = Vec::new();
    let mut new_files = Vec::new();
    let mut queue = VecDeque::new();
    queue.push_back(BString::default());

    while let Some(dir) = queue.pop_front() {
        for (name, kind) in worktree.list_dir_entries(dir.as_slice())? {
            if dir.is_empty() && name.as_slice() == b".git" {
                continue;
            }
            let rel = join_rel(dir.as_slice(), name.as_slice());
            let under_target_file = has_ancestor_in(rel.as_slice(), &target_file_set);
            match kind {
                PathEntryKind::Directory => {
                    if current_profile.is_opaque(rel.as_slice())
                        || target_profile.is_opaque(rel.as_slice())
                    {
                        continue;
                    }
                    if name.as_slice() == b".git" {
                        check_nested_git_dir(
                            rel.as_slice(),
                            under_target_file,
                            target_dirs.contains(&rel),
                            &target_profile,
                            "rm or mv",
                        )?;
                        continue;
                    }
                    if target_files.contains_key(&rel)
                        || target_file_set.contains(rel.as_slice())
                        || target_dirs.contains(&rel)
                        || live_dirs.contains(&rel)
                        || !current_profile.is_ignored(rel.as_slice(), true)
                        || !target_profile.is_ignored(rel.as_slice(), true)
                    {
                        queue.push_back(rel);
                    }
                }
                PathEntryKind::Other => {
                    if under_target_file
                        || target_files.contains_key(&rel)
                        || target_dirs.contains(&rel)
                        || live_map.contains_key(&rel)
                        || !current_profile.is_ignored(rel.as_slice(), false)
                        || !target_profile.is_ignored(rel.as_slice(), false)
                    {
                        return Err(Error::UnsupportedRepository(format!(
                            "unsupported worktree entry at {} blocks the operation",
                            escape_path_bytes(rel.as_slice())
                        )));
                    }
                }
                PathEntryKind::Regular | PathEntryKind::Executable | PathEntryKind::Symlink => {
                    if live_map.contains_key(&rel) || target_files.contains_key(&rel) {
                        continue;
                    }
                    if under_target_file || target_dirs.contains(&rel) {
                        return Err(Error::UnsupportedRepository(format!(
                            "newly unignored entry {} blocks a target path",
                            escape_path_bytes(rel.as_slice())
                        )));
                    }
                    if target_profile.is_ignored(rel.as_slice(), false) {
                        continue;
                    }
                    let captured = worktree
                        .read_entry(rel.as_slice(), policy.max_file_bytes)?
                        .ok_or_else(|| {
                            Error::UnsupportedRepository(format!(
                                "entry {} disappeared during planning",
                                escape_path_bytes(rel.as_slice())
                            ))
                        })?;
                    let content = ContentId::for_bytes(&captured.bytes);
                    new_files.push((
                        rel,
                        FileRecord {
                            path: BString::default(),
                            kind: captured.kind,
                            content,
                        },
                    ));
                    payloads.push(captured.bytes);
                }
            }
        }
    }
    for (path, mut file) in new_files {
        file.path = path.clone();
        target_files.insert(path, file);
    }
    // The symmetric change also has to leave the view: an untracked file that the target
    // ignore rules now exclude is absent from a fresh capture even though it stays on disk.
    target_files.retain(|path, _| !target_profile.is_ignored(path.as_slice(), false));
    Ok(payloads)
}

pub(crate) fn split_refs(
    refs: &[(BString, BString)],
) -> (Option<BString>, BTreeMap<BString, BString>) {
    let mut packed = None;
    let mut loose = BTreeMap::new();
    for (name, val) in refs {
        if name.as_slice() == b"packed-refs" {
            packed = Some(val.clone());
        } else {
            loose.insert(name.clone(), val.clone());
        }
    }
    (packed, loose)
}

pub(crate) fn tracked_set(index: Option<&gix::index::State>) -> BTreeSet<BString> {
    let Some(index) = index else {
        return BTreeSet::new();
    };
    index
        .entries()
        .iter()
        .map(|entry| BString::from(entry.path(index).to_vec()))
        .collect()
}

fn tracked_ancestor_dirs(index: Option<&gix::index::State>) -> BTreeSet<BString> {
    let Some(index) = index else {
        return BTreeSet::new();
    };
    ancestor_dir_set(
        index
            .entries()
            .iter()
            .map(|entry| entry.path(index).as_ref()),
    )
}

pub(crate) fn ancestor_dir_set<'a>(paths: impl IntoIterator<Item = &'a [u8]>) -> BTreeSet<BString> {
    let mut dirs = BTreeSet::new();
    for path in paths {
        mark_ancestors(path, &mut dirs);
    }
    dirs
}

pub(crate) fn mark_ancestors(path: &[u8], out: &mut BTreeSet<BString>) {
    let mut cur = path;
    while let Some(slash) = cur.rfind_byte(b'/') {
        cur = &cur[..slash];
        if !out.insert(BString::from(cur)) {
            break;
        }
    }
}

/// Mark a directory that must be preserved by an operation, including all of its ancestors.
///
/// Unlike [`mark_ancestors`] (used for kept *files*), this includes `path` itself so the
/// directory-lifecycle planner will not schedule `RemoveEmptyDir` for an out-of-scope ignored
/// directory that was never captured in either view.
pub(crate) fn mark_kept_dir(path: &[u8], out: &mut BTreeSet<BString>) {
    out.insert(BString::from(path));
    mark_ancestors(path, out);
}

pub(crate) fn has_ancestor_in(path: &[u8], set: &BTreeSet<&[u8]>) -> bool {
    let mut cur = path;
    while let Some(slash) = cur.rfind_byte(b'/') {
        cur = &cur[..slash];
        if set.contains(cur) {
            return true;
        }
    }
    false
}

pub(crate) fn is_gitignore_path(path: &[u8]) -> bool {
    path == b".gitignore" || path.ends_with(b"/.gitignore")
}

pub(crate) fn join_rel(dir: &[u8], name: &[u8]) -> BString {
    if dir.is_empty() {
        BString::from(name)
    } else {
        let mut out = Vec::with_capacity(dir.len() + 1 + name.len());
        out.extend_from_slice(dir);
        out.push(b'/');
        out.extend_from_slice(name);
        BString::from(out)
    }
}

pub(crate) fn component_count(path: &[u8]) -> usize {
    if path.is_empty() {
        0
    } else {
        path.split(|&b| b == b'/').count()
    }
}

pub(crate) fn check_nested_git_dir(
    dir: &[u8],
    under_target_file: bool,
    target_has_dir: bool,
    target_profile: &IgnoreProfile,
    context: &str,
) -> Result<()> {
    if under_target_file || target_has_dir || !target_profile.is_ignored(dir, true) {
        return Err(Error::UnsupportedRepository(format!(
            "nested repository at {} blocks {context}",
            escape_path_bytes(dir)
        )));
    }
    Ok(())
}

/// Drop worktree removals for paths that an abort or undo must preserve.
///
/// These are files created during a stopped operation that were never tracked, mirroring Git's
/// own `merge --abort`, which leaves untracked resolution artifacts in place.
pub(crate) fn preserve_untracked_actions(
    actions: Vec<Action>,
    kept: &BTreeSet<BString>,
) -> Vec<Action> {
    actions
        .into_iter()
        .filter(|action| match action {
            Action::WriteWorktreeEntry { path, .. } | Action::RemoveWorktreeEntry { path, .. } => {
                !kept.contains(path)
            }
            Action::RemoveEmptyDir { path, .. } => !kept.iter().any(|kept| {
                kept.len() > path.len()
                    && kept.as_slice().starts_with(path.as_slice())
                    && kept.get(path.len()) == Some(&b'/')
            }),
            _ => true,
        })
        .collect()
}

pub(crate) fn push_dir_lifecycle_actions(
    actions: &mut Vec<Action>,
    existing_dirs: &BTreeSet<BString>,
    target_dirs: &BTreeSet<BString>,
    target_file_set: &BTreeSet<&[u8]>,
    dirs_with_kept: &BTreeSet<BString>,
    removed_paths: &BTreeSet<BString>,
) {
    let mut dirs_to_remove: Vec<BString> = existing_dirs
        .iter()
        .filter(|dir| {
            let s = dir.as_slice();
            let replaced_by_file =
                target_file_set.contains(s) || has_ancestor_in(s, target_file_set);
            let orphaned = !target_dirs.contains(*dir) && !dirs_with_kept.contains(*dir);
            replaced_by_file || orphaned
        })
        .cloned()
        .collect();
    dirs_to_remove.sort_by(|left, right| {
        Reverse(component_count(left.as_slice()))
            .cmp(&Reverse(component_count(right.as_slice())))
            .then_with(|| Reverse(left).cmp(&Reverse(right)))
    });
    for dir in dirs_to_remove {
        actions.push(Action::RemoveEmptyDir {
            path: dir,
            mode: None,
        });
    }

    let mut dirs_to_ensure: Vec<BString> = target_dirs
        .iter()
        .filter(|dir| !existing_dirs.contains(*dir) || removed_paths.contains(*dir))
        .cloned()
        .collect();
    dirs_to_ensure.sort_by(|left, right| {
        component_count(left.as_slice())
            .cmp(&component_count(right.as_slice()))
            .then_with(|| left.cmp(right))
    });
    for dir in dirs_to_ensure {
        actions.push(Action::EnsureDir {
            path: dir,
            mode: None,
        });
    }
}
