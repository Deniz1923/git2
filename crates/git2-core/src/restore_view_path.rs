//! Surgical path-scoped recovery from a saved view (`git2 restore --view <id> -- <path>...`).
//!
//! Only files matching `<path>...` in the source view are restored into the live
//! worktree; unrelated worktree modifications, newer files, `.git/index`, `HEAD`,
//! and refs remain untouched, and the transition executes through the 4-phase
//! pending-transaction journal so `git2 undo` and `git2 recover` work normally.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

use bstr::BString;
use gix::index::entry::Flags;

use crate::paths::{CheckedRoot, checked_split};
use crate::pathspec::Pathspec;
use crate::recovery::{ContentId, FileKind, FileRecord, MAX_CAS_BYTES, RecoveryStore, View};
use crate::repository::LocalRepository;
use crate::restore::{
    self, MAX_SYMLINK_TARGET_BYTES, at_or_under, decode_view_index_readonly,
    ensure_no_foreign_locks, gitlink_set, is_gitignore_path,
};
use crate::transaction::{self, Failpoint, MutationPlan, escape_path_bytes};
use crate::{Error, Result};

const MAX_COMMAND_BYTES: usize = 4096;

/// Summary returned after a durable surgical view-path restore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewPathRestoreOutcome {
    /// The newly recorded `git2:restore ...` operation identifier.
    pub operation_id: ContentId,
    /// The resulting recovery view identifier.
    pub after_view: ContentId,
    /// Number of files from the source view matched by `<path>...`.
    pub matched_paths: usize,
}

struct PreparedViewPath {
    live_view_id: ContentId,
    view: View,
    live_index: Option<gix::index::State>,
    target_bytes: BTreeMap<ContentId, Vec<u8>>,
    cas_writes: Vec<Vec<u8>>,
    command: BString,
    matched_paths: usize,
}

impl PreparedViewPath {
    fn view_id(&self) -> Result<ContentId> {
        Ok(ContentId::for_bytes(&self.view.encode()?))
    }
}

/// Preview a surgical path-scoped restore from `source_view` without writing any state.
///
/// # Errors
///
/// Returns an error if a pending transaction exists, the repository is not adopted,
/// `source_view` is missing or corrupt, a pathspec is invalid or matches nothing in
/// `source_view`, a matched CAS payload is missing or corrupt, or restoring it conflicts
/// with live file/directory layout, ignore rules, gitlinks, or skip-worktree entries.
pub fn plan(
    repo: &LocalRepository,
    cwd: &Path,
    source_view: ContentId,
    paths: &[OsString],
) -> Result<MutationPlan> {
    let store = RecoveryStore::open(repo.git_dir())?.with_format(repo.object_format());
    reject_pending(&store)?;
    let head = store.head()?;
    let prepared = prepare(repo, cwd, &store, source_view, paths, true)?;
    let target = prepared.view_id()?;
    restore::plan_prepared(
        repo,
        &store,
        target,
        &prepared.view,
        prepared.live_index.as_ref(),
        prepared.command,
        Some(&prepared.target_bytes),
        None,
    )?
    .require_source(head, prepared.live_view_id)
}

/// Apply a surgical path-scoped restore from `source_view` inside the 4-phase journal.
///
/// # Errors
///
/// Returns an error if planning fails, a foreign Git lock exists, concurrent repository
/// state diverges, or durable transaction execution fails.
pub fn apply(
    repo: &LocalRepository,
    cwd: &Path,
    source_view: ContentId,
    paths: &[OsString],
) -> Result<ViewPathRestoreOutcome> {
    apply_with_hook(repo, cwd, source_view, paths, |_| Ok(()))
}

#[doc(hidden)]
pub fn apply_with_hook(
    repo: &LocalRepository,
    cwd: &Path,
    source_view: ContentId,
    paths: &[OsString],
    mut hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<ViewPathRestoreOutcome> {
    let store = RecoveryStore::open(repo.git_dir())?.with_format(repo.object_format());
    let lock = store.try_lock()?;
    reject_pending(&store)?;
    repo.import_external_changes_locked(&store, &lock)?;
    let head = store.head()?;
    let prepared = prepare(repo, cwd, &store, source_view, paths, false)?;
    let live = store.read_view(prepared.live_view_id)?;
    let known_cas = crate::repository::known_cas_for_view(&live);
    for payload in &prepared.cas_writes {
        crate::retention::persist_cas_with_known(&store, payload, &known_cas)?;
    }
    let target = store.put_view(&prepared.view)?;
    hook(Failpoint::BeforeRestorePlan)?;
    let plan = restore::plan_prepared(
        repo,
        &store,
        target,
        &prepared.view,
        prepared.live_index.as_ref(),
        prepared.command,
        None,
        None,
    )?
    .require_source(head, prepared.live_view_id)?;
    ensure_no_foreign_locks(&repo.meta_root()?, &plan.actions)?;
    let operation_id = transaction::run_locked_with_hook(repo, &store, &lock, &plan, hook)?;
    Ok(ViewPathRestoreOutcome {
        operation_id,
        after_view: target,
        matched_paths: prepared.matched_paths,
    })
}

fn reject_pending(store: &RecoveryStore) -> Result<()> {
    if store.has_pending()? {
        return Err(Error::UnsupportedRepository(
            "a pending transaction exists; reconcile or inspect it with `recover` first".to_owned(),
        ));
    }
    Ok(())
}

fn prepare(
    repo: &LocalRepository,
    cwd: &Path,
    store: &RecoveryStore,
    source_view_id: ContentId,
    paths: &[OsString],
    include_dry_run_bytes: bool,
) -> Result<PreparedViewPath> {
    if paths.is_empty() {
        return Err(Error::UnsupportedRepository(
            "nothing specified, nothing restored; provide pathspecs".to_owned(),
        ));
    }
    let policy = store.policy()?;
    let source_view = store.read_view(source_view_id)?;
    let specs = Pathspec::parse(repo.workdir(), cwd, paths)?;
    let max_bytes = usize::try_from(policy.max_file_bytes)
        .unwrap_or(usize::MAX)
        .min(MAX_CAS_BYTES);
    let matched = collect_matched_files(store, source_view_id, &source_view, &specs, max_bytes)?;

    let (live_view_id, live_view) = repo.capture_live_view_readonly(policy)?;
    let live_index = decode_view_index_readonly(repo.git_dir(), &live_view)?;
    check_live_conflicts(&matched, live_index.as_ref())?;

    let mut target_files: BTreeMap<BString, FileRecord> = live_view
        .files
        .iter()
        .map(|file| (file.path.clone(), file.clone()))
        .collect();
    check_df_conflicts(&matched, &target_files)?;

    let matched_count = matched.len();
    let matched_has_gitignore = matched
        .keys()
        .any(|path| is_gitignore_path(path.as_slice()));
    for (path, record) in matched {
        target_files.insert(path, record);
    }

    let target_bytes = if include_dry_run_bytes {
        collect_dry_run_gitignore_bytes(
            repo.workdir(),
            store,
            &target_files,
            policy.max_file_bytes,
        )?
    } else {
        BTreeMap::new()
    };

    let mut cas_writes = Vec::new();
    if matched_has_gitignore {
        let worktree = CheckedRoot::open(repo.workdir())?;
        let target_index = live_index
            .clone()
            .unwrap_or_else(|| gix::index::State::new(repo.object_format().to_gix()));
        cas_writes = restore::capture_newly_unignored_files(
            repo,
            store,
            &worktree,
            &live_view,
            live_index.as_ref(),
            &mut target_files,
            &target_index,
            policy,
            Some(&target_bytes),
        )?;
    }

    let files: Vec<FileRecord> = target_files.into_values().collect();
    crate::recovery::check_view_size_for_shallow(
        live_view.head.len(),
        &live_view.refs,
        live_view.index.is_some(),
        files.iter().map(|file| file.path.len()),
        live_view.retained_objects.len(),
        repo.object_format(),
        live_view.ref_storage,
        live_view.shallow_oids.len(),
    )?;

    let view = View {
        head: live_view.head,
        refs: live_view.refs,
        index: live_view.index,
        files,
        retained_objects: live_view.retained_objects,
        object_format: repo.object_format(),
        ref_storage: live_view.ref_storage,
        shallow_oids: live_view.shallow_oids,
        conflict_pseudo: Vec::new(),
    };
    Ok(PreparedViewPath {
        live_view_id,
        view,
        live_index,
        target_bytes,
        cas_writes,
        command: view_path_restore_command(source_view_id, paths),
        matched_paths: matched_count,
    })
}

fn collect_matched_files(
    store: &RecoveryStore,
    source_view_id: ContentId,
    source_view: &View,
    specs: &Pathspec,
    max_bytes: usize,
) -> Result<BTreeMap<BString, FileRecord>> {
    let mut matched: BTreeMap<BString, FileRecord> = BTreeMap::new();
    for file in &source_view.files {
        if specs.matches(file.path.as_slice(), false) {
            matched.insert(file.path.clone(), file.clone());
        }
    }
    if let Some(unmatched) = specs.unmatched().next() {
        return Err(Error::UnsupportedRepository(format!(
            "pathspec {} did not match any files in view {source_view_id}",
            escape_path_bytes(unmatched.as_slice())
        )));
    }

    for file in matched.values() {
        checked_split(file.path.as_slice())?;
        if file.path.starts_with(b".git/") || file.path.as_slice() == b".git" {
            return Err(Error::CorruptRecovery(format!(
                "source view contains forbidden Git metadata path {}",
                escape_path_bytes(file.path.as_slice())
            )));
        }
        let length = store.verify_content_bounded(file.content, max_bytes)?;
        if file.kind == FileKind::Symlink && length > MAX_SYMLINK_TARGET_BYTES as u64 {
            return Err(Error::UnsupportedRepository(format!(
                "symlink {} in view {source_view_id} exceeds maximum target length",
                escape_path_bytes(file.path.as_slice())
            )));
        }
    }

    let matched_paths_list: Vec<&BString> = matched.keys().collect();
    for (idx, left) in matched_paths_list.iter().enumerate() {
        for right in matched_paths_list.iter().skip(idx + 1) {
            if has_dir_prefix(right.as_slice(), left.as_slice()) {
                return Err(Error::CorruptRecovery(format!(
                    "source view has conflicting file and directory at {}",
                    escape_path_bytes(left.as_slice())
                )));
            }
        }
    }
    Ok(matched)
}

fn check_live_conflicts(
    matched: &BTreeMap<BString, FileRecord>,
    live_index: Option<&gix::index::State>,
) -> Result<()> {
    if let Some(index) = live_index {
        for path in matched.keys() {
            if index
                .entry_by_path(path.as_slice().into())
                .is_some_and(|entry| entry.flags.contains(Flags::SKIP_WORKTREE))
            {
                return Err(Error::UnsupportedRepository(format!(
                    "path {} is marked skip-worktree; git2 restore does not support skip-worktree paths",
                    escape_path_bytes(path.as_slice())
                )));
            }
        }
    }
    let gitlinks = gitlink_set(live_index);
    for path in matched.keys() {
        if let Some(gitlink) = gitlinks.iter().find(|gitlink| {
            at_or_under(path.as_slice(), gitlink.as_slice())
                || at_or_under(gitlink.as_slice(), path.as_slice())
        }) {
            return Err(Error::UnsupportedRepository(format!(
                "submodule {} blocks surgical view restore of {}",
                escape_path_bytes(gitlink.as_slice()),
                escape_path_bytes(path.as_slice())
            )));
        }
    }
    Ok(())
}

fn check_df_conflicts(
    matched: &BTreeMap<BString, FileRecord>,
    target_files: &BTreeMap<BString, FileRecord>,
) -> Result<()> {
    for path in matched.keys() {
        for existing in target_files.keys() {
            if matched.contains_key(existing) {
                continue;
            }
            if has_dir_prefix(path.as_slice(), existing.as_slice())
                || has_dir_prefix(existing.as_slice(), path.as_slice())
            {
                return Err(Error::UnsupportedRepository(format!(
                    "file/directory conflict: live path {} blocks restore of {}",
                    escape_path_bytes(existing.as_slice()),
                    escape_path_bytes(path.as_slice())
                )));
            }
        }
    }
    Ok(())
}

fn collect_dry_run_gitignore_bytes(
    workdir: &Path,
    store: &RecoveryStore,
    target_files: &BTreeMap<BString, FileRecord>,
    max_file_bytes: u64,
) -> Result<BTreeMap<ContentId, Vec<u8>>> {
    let mut target_bytes = BTreeMap::new();
    let worktree = CheckedRoot::open(workdir)?;
    for file in target_files.values() {
        if file.kind != FileKind::Symlink
            && is_gitignore_path(file.path.as_slice())
            && !store.has_content(file.content)?
            && let Some(captured) = worktree.read_entry(file.path.as_slice(), max_file_bytes)?
        {
            target_bytes.insert(file.content, captured.bytes);
        }
    }
    Ok(target_bytes)
}

fn has_dir_prefix(path: &[u8], prefix: &[u8]) -> bool {
    path.starts_with(prefix) && path.get(prefix.len()).copied() == Some(b'/')
}

fn view_path_restore_command(source_view: ContentId, paths: &[OsString]) -> BString {
    use std::os::unix::ffi::OsStrExt as _;
    let mut out = format!("restore --view {source_view} --");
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
