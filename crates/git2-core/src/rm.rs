//! Native `git2 rm` with Git-compatible safety checks and journaled removal.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use bstr::{BString, ByteSlice};
use gix::ignore::glob::pattern::Case;
use gix::index::entry::Mode;

use crate::object::{Commit, GitOid, ObjectKind, hash_object_in};
use crate::paths::{CheckedRoot, PathEntryKind};
use crate::pathspec::Pathspec;
use crate::recovery::{ContentId, FileKind, FileRecord, MAX_CAS_BYTES, RecoveryStore, View};
use crate::refs;
use crate::repository::{LocalRepository, decode_index, known_cas_for_view, validate_index};
use crate::reset::{flatten_tree, persist_target_view, trim_newline};
use crate::restore::{
    IgnoreProfile, capture_newly_unignored_files, component_count, decode_view_index_readonly,
    ensure_no_foreign_locks, file_map, is_gitignore_path, join_rel,
};
use crate::retention::MAX_OBJECT_BYTES;
use crate::sparse::effective_skip_paths;
use crate::stage::{RepoFilter, worktree_mode};
use crate::store::{BoundedReader, ObjectStore};
use crate::transaction::{self, Action, EntryState, Failpoint, MutationPlan, escape_path_bytes};
use crate::{Error, Result};

const MAX_COMMAND_BYTES: usize = 4096;

/// Options controlling a `git2 rm` operation.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RmOptions {
    /// `-r`: allow removing a directory's tracked contents.
    pub recursive: bool,
    /// `-f` / `--force`: skip the up-to-date safety checks.
    pub force: bool,
    /// `--cached`: remove entries from the index but leave the worktree untouched.
    pub cached: bool,
    /// `-n` / `--dry-run`: report the paths without mutating anything.
    pub dry_run: bool,
    /// `-q` / `--quiet`: suppress `rm '<path>'` output.
    pub quiet: bool,
    /// `--ignore-unmatch`: exit successfully when a pathspec matches nothing.
    pub ignore_unmatch: bool,
    /// CWD-relative Git pathspecs selecting tracked paths.
    pub paths: Vec<OsString>,
}

/// A path selected by `git2 rm`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RmEntry {
    /// Repository-relative path bytes.
    pub path: BString,
}

/// Read-only preview of an rm operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RmPlan {
    /// Paths Git would report, in index order.
    pub entries: Vec<RmEntry>,
}

/// Durable result of a `git2 rm` application.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RmOutcome {
    /// Selected operation ID, or the previous HEAD when nothing changed.
    pub operation_id: ContentId,
    /// View selected after the operation.
    pub after_view: ContentId,
    /// Paths reported by the command, in index order.
    pub entries: Vec<RmEntry>,
    /// Whether a new operation was appended.
    pub changed: bool,
}

struct PreparedRm {
    entries: Vec<RmEntry>,
    actions: Vec<Action>,
    target_view: ContentId,
}

/// Return one Git-compatible `rm '<path>'` line, preserving raw path bytes.
#[must_use]
pub fn format_rm_line(path: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(path.len() + 5);
    out.extend_from_slice(b"rm '");
    out.extend_from_slice(path);
    out.extend_from_slice(b"'\n");
    out
}

/// Plan an rm without acquiring the recovery lock or writing any state.
///
/// # Errors
///
/// Returns an error if the repository is not adopted, a pending transaction exists, pathspecs
/// are missing or unmatched, the operation is unsafe or unsupported, or the live view cannot be
/// captured faithfully.
pub fn plan(repo: &LocalRepository, cwd: &Path, options: &RmOptions) -> Result<RmPlan> {
    if !RecoveryStore::exists(repo.git_dir())? {
        return Err(Error::UnsupportedRepository(
            "run `git2 adopt` before removing tracked files".to_owned(),
        ));
    }
    let store = RecoveryStore::open(repo.git_dir())?.with_format(repo.object_format());
    if store.has_pending()? {
        return Err(Error::UnsupportedRepository(
            "a pending transaction exists; reconcile or inspect it with `recover` first".to_owned(),
        ));
    }
    ensure_no_unmerged_selection(repo, cwd, options)?;
    let policy = store.policy()?;
    let (live_view_id, live_view) = repo.capture_live_view_readonly(policy)?;
    let prepared = prepare_rm(repo, cwd, options, &store, live_view_id, &live_view, false)?;
    Ok(RmPlan {
        entries: prepared.entries,
    })
}

/// Apply an rm through the pending transaction journal.
///
/// # Errors
///
/// Returns an error if planning refuses the operation, a foreign state change occurs, or the
/// durable transaction cannot complete.
pub fn apply(repo: &LocalRepository, cwd: &Path, options: &RmOptions) -> Result<RmOutcome> {
    apply_with_hook(repo, cwd, options, |_| Ok(()))
}

#[doc(hidden)]
pub fn apply_with_hook(
    repo: &LocalRepository,
    cwd: &Path,
    options: &RmOptions,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<RmOutcome> {
    if !RecoveryStore::exists(repo.git_dir())? {
        return Err(Error::UnsupportedRepository(
            "run `git2 adopt` before removing tracked files".to_owned(),
        ));
    }
    let store = RecoveryStore::open(repo.git_dir())?.with_format(repo.object_format());
    let lock = store.try_lock()?;
    if store.has_pending()? {
        return Err(Error::UnsupportedRepository(
            "a pending transaction exists; reconcile or inspect it with `recover` first".to_owned(),
        ));
    }
    ensure_no_unmerged_selection(repo, cwd, options)?;

    repo.import_external_changes_locked(&store, &lock)?;
    let expected_head = store.head()?;
    let policy = store.policy()?;
    let (live_view_id, live_view) = repo.capture_live_view_readonly(policy)?;
    let prepared = prepare_rm(repo, cwd, options, &store, live_view_id, &live_view, true)?;
    if prepared.entries.is_empty() {
        return Ok(RmOutcome {
            operation_id: expected_head,
            after_view: live_view_id,
            entries: Vec::new(),
            changed: false,
        });
    }
    let plan = MutationPlan {
        expected_head,
        before_view: live_view_id,
        target_view: prepared.target_view,
        command: format_rm_command(options),
        changes: MutationPlan::changes_for_actions(&prepared.actions),
        actions: prepared.actions,
    };
    let operation_id = transaction::run_locked_with_hook(repo, &store, &lock, &plan, hook)?;
    Ok(RmOutcome {
        operation_id,
        after_view: plan.target_view,
        entries: prepared.entries,
        changed: true,
    })
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn prepare_rm(
    repo: &LocalRepository,
    cwd: &Path,
    options: &RmOptions,
    store: &RecoveryStore,
    live_view_id: ContentId,
    live_view: &View,
    persist_target: bool,
) -> Result<PreparedRm> {
    if options.paths.is_empty() {
        return Err(Error::UnsupportedRepository(
            "fatal: No pathspec was given. Which files should I remove?".to_owned(),
        ));
    }
    let pathspec = Pathspec::parse(repo.workdir(), cwd, &options.paths)?;
    let index = decode_view_index_readonly(repo.git_dir(), live_view)?
        .unwrap_or_else(|| gix::index::State::new(repo.object_format().to_gix()));
    let skip_paths = effective_skip_paths(
        repo,
        Some(&index),
        index
            .entries()
            .iter()
            .map(|entry| BString::from(entry.path(&index).to_vec())),
    )?;

    let mut selected: Vec<&gix::index::Entry> = Vec::new();
    let mut selected_skip: Option<BString> = None;
    for entry in index.entries() {
        let path = entry.path(&index);
        if !pathspec.matches(path, false) {
            continue;
        }
        let path = BString::from(path.to_vec());
        if entry.stage_raw() != 0 {
            return Err(Error::UnsupportedRepository(format!(
                "fatal: unmerged index entry {} cannot be removed; resolve the conflict first",
                escape_path_bytes(path.as_slice())
            )));
        }
        if skip_paths.contains(&path) {
            selected_skip.get_or_insert(path);
            continue;
        }
        selected.push(entry);
    }

    if let Some(path) = selected_skip {
        return Err(Error::UnsupportedRepository(format!(
            "fatal: path {} is outside the sparse-checkout cone or has skip-worktree set; git2 rm does not support --sparse",
            escape_path_bytes(path.as_slice())
        )));
    }

    if !pathspec.has_positive() && !index.entries().is_empty() && !options.recursive {
        // An exclude-only pathspec implicitly selects "." (everything not excluded), and
        // Git still requires -r for that implicit recursive match.
        return Err(Error::UnsupportedRepository(
            "fatal: not removing '.' recursively without -r".to_owned(),
        ));
    }

    for (argument, matched, recursive) in pathspec.entry_results() {
        if !matched {
            if options.ignore_unmatch {
                continue;
            }
            return Err(Error::UnsupportedRepository(format!(
                "fatal: pathspec '{}' did not match any files",
                String::from_utf8_lossy(argument.as_slice())
            )));
        }
        if recursive && !options.recursive {
            return Err(Error::UnsupportedRepository(format!(
                "fatal: not removing '{}' recursively without -r",
                String::from_utf8_lossy(argument.as_slice())
            )));
        }
    }

    if selected.is_empty() {
        return Ok(PreparedRm {
            entries: Vec::new(),
            actions: Vec::new(),
            target_view: live_view_id,
        });
    }

    let selected_paths: BTreeSet<BString> = selected
        .iter()
        .map(|entry| BString::from(entry.path(&index).to_vec()))
        .collect();

    if !options.cached
        && let Some(entry) = selected.iter().find(|entry| entry.mode == Mode::COMMIT)
    {
        return Err(Error::UnsupportedRepository(format!(
            "fatal: submodule {} cannot be removed without --cached",
            escape_path_bytes(entry.path(&index))
        )));
    }

    if !options.force {
        refuse_unsafe_paths(repo, live_view, &index, &selected, options)?;
    }

    let worktree = CheckedRoot::open(repo.workdir())?;
    let live_files = file_map(live_view);
    let mut removed_worktree: Vec<BString> = Vec::new();
    let mut removed_dirs: BTreeSet<BString> = BTreeSet::new();
    if !options.cached {
        for entry in &selected {
            let path = BString::from(entry.path(&index).to_vec());
            if entry.mode == Mode::COMMIT {
                return Err(Error::UnsupportedRepository(format!(
                    "fatal: submodule {} cannot be removed without --cached",
                    escape_path_bytes(path.as_slice())
                )));
            }
            match selected_kind(&worktree, repo.workdir(), path.as_slice(), false)? {
                None => {}
                Some(PathEntryKind::Directory) => {
                    return Err(Error::UnsupportedRepository(format!(
                        "fatal: '{}': Is a directory",
                        String::from_utf8_lossy(path.as_slice())
                    )));
                }
                Some(PathEntryKind::Other) => {
                    return Err(Error::UnsupportedRepository(format!(
                        "fatal: special file {} cannot be removed",
                        escape_path_bytes(path.as_slice())
                    )));
                }
                Some(
                    PathEntryKind::Regular | PathEntryKind::Executable | PathEntryKind::Symlink,
                ) => {
                    if !live_files.contains_key(&path) {
                        return Err(Error::UnsupportedRepository(format!(
                            "tracked path {} disappeared during rm planning",
                            escape_path_bytes(path.as_slice())
                        )));
                    }
                    removed_dirs.extend(ancestor_dirs(path.as_slice()));
                    removed_worktree.push(path);
                }
            }
        }
    }

    let removed_set: BTreeSet<BString> = selected_paths.clone();
    let new_index_bytes = rebuild_index(repo, &index, &removed_set)?;
    let decoded_new = decode_index(&new_index_bytes)?;
    validate_index(&decoded_new)?;
    let decoded_new = crate::repository::expand_index_from_git_dir(repo.git_dir(), &decoded_new)?;
    let new_index_id = ContentId::for_bytes(&new_index_bytes);

    let empty_dirs = if options.cached {
        Vec::new()
    } else {
        removable_empty_dirs(&worktree, &removed_worktree, &removed_dirs)?
    };

    let mut actions = Vec::new();
    let mut worktree_removals: Vec<(BString, EntryState)> = removed_worktree
        .into_iter()
        .map(|path| {
            let state = live_files.get(&path).copied().ok_or_else(|| {
                Error::UnsupportedRepository(format!(
                    "tracked path {} disappeared during rm planning",
                    escape_path_bytes(path.as_slice())
                ))
            })?;
            Ok((path, state))
        })
        .collect::<Result<_>>()?;
    worktree_removals.sort_by(|left, right| {
        std::cmp::Reverse(component_count(left.0.as_slice()))
            .cmp(&std::cmp::Reverse(component_count(right.0.as_slice())))
            .then_with(|| std::cmp::Reverse(&left.0).cmp(&std::cmp::Reverse(&right.0)))
    });
    actions.extend(
        worktree_removals
            .into_iter()
            .map(|(path, expected_before)| Action::RemoveWorktreeEntry {
                path,
                expected_before,
            }),
    );
    actions.extend(
        empty_dirs
            .into_iter()
            .map(|path| Action::RemoveEmptyDir { path, mode: None }),
    );
    actions.push(Action::WriteIndex {
        expected_before: live_view.index,
        target: new_index_id,
    });

    if persist_target {
        let known_cas = known_cas_for_view(live_view);
        ensure_no_foreign_locks(&repo.meta_root()?, &actions)?;
        let objects = ObjectStore::open(repo.git_dir())?;
        let mut target_files: BTreeMap<BString, FileRecord> = live_view
            .files
            .iter()
            .map(|file| (file.path.clone(), file.clone()))
            .collect();
        let mut cas_writes = Vec::new();
        if options.cached {
            remove_newly_ignored(
                repo,
                store,
                &decoded_new,
                &selected_paths,
                &mut target_files,
            )?;
        } else {
            target_files.retain(|path, _| !selected_paths.contains(path));
            if selected_paths
                .iter()
                .any(|path| is_gitignore_path(path.as_slice()))
            {
                cas_writes = capture_newly_unignored_files(
                    repo,
                    store,
                    &worktree,
                    live_view,
                    Some(&index),
                    &mut target_files,
                    &decoded_new,
                    store.policy()?,
                    None,
                )?;
            }
        }
        let target_view = persist_target_view(
            store,
            &objects,
            &known_cas,
            live_view.head.clone(),
            live_view.refs.clone(),
            Some(&new_index_bytes),
            target_files.into_values().collect(),
            cas_writes,
            live_view.ref_storage,
            &live_view.shallow_oids,
        )?;
        return Ok(PreparedRm {
            entries: selected
                .into_iter()
                .map(|entry| RmEntry {
                    path: BString::from(entry.path(&index).to_vec()),
                })
                .collect(),
            actions,
            target_view,
        });
    }

    Ok(PreparedRm {
        entries: selected
            .into_iter()
            .map(|entry| RmEntry {
                path: BString::from(entry.path(&index).to_vec()),
            })
            .collect(),
        actions,
        target_view: live_view_id,
    })
}

fn ensure_no_unmerged_selection(
    repo: &LocalRepository,
    cwd: &Path,
    options: &RmOptions,
) -> Result<()> {
    if options.paths.is_empty() {
        return Ok(());
    }
    let meta = CheckedRoot::open(repo.git_dir())?;
    let Some(bytes) = meta.read_file_raw(b"index", MAX_CAS_BYTES as u64)? else {
        return Ok(());
    };
    let index = decode_index(&bytes)?;
    let pathspec = Pathspec::parse(repo.workdir(), cwd, &options.paths)?;
    for entry in index.entries() {
        if entry.stage_raw() != 0 && pathspec.matches(entry.path(&index), false) {
            return Err(Error::UnsupportedRepository(format!(
                "fatal: unmerged index entry {} cannot be removed; resolve the conflict first",
                escape_path_bytes(entry.path(&index))
            )));
        }
    }
    Ok(())
}

fn rebuild_index(
    repo: &LocalRepository,
    base: &gix::index::State,
    removed: &BTreeSet<BString>,
) -> Result<Vec<u8>> {
    let mut next = gix::index::State::new(repo.object_format().to_gix());
    for entry in base.entries() {
        let path = BString::from(entry.path(base).to_vec());
        if removed.contains(&path) {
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
    crate::reset::serialize_index_for(repo, &mut next, None)
}

fn refuse_unsafe_paths(
    repo: &LocalRepository,
    live_view: &View,
    index: &gix::index::State,
    selected: &[&gix::index::Entry],
    options: &RmOptions,
) -> Result<()> {
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let (head_files, head_gitlinks) = head_entries(&mut reader, live_view)?;
    let worktree = CheckedRoot::open(repo.workdir())?;
    let mut filter = RepoFilter::new_clean(repo, index)?;
    let trust_filemode = repo.trust_filemode();
    let policy = RecoveryStore::open(repo.git_dir())?.policy()?;

    let mut both = Vec::new();
    let mut staged = Vec::new();
    let mut local = Vec::new();
    for entry in selected {
        let path = entry.path(index);
        let path_owned = BString::from(path.to_vec());
        let mut local_changes = false;
        if entry.mode != Mode::COMMIT
            && !entry.flags.contains(gix::index::entry::Flags::ASSUME_VALID)
        {
            match selected_kind(&worktree, repo.workdir(), path, options.cached)? {
                None | Some(PathEntryKind::Directory) => continue,
                Some(PathEntryKind::Other) => local_changes = true,
                Some(
                    PathEntryKind::Regular | PathEntryKind::Executable | PathEntryKind::Symlink,
                ) => {
                    let Some(captured) = read_selected_entry(
                        &worktree,
                        repo.workdir(),
                        path,
                        options.cached,
                        policy.max_file_bytes,
                    )?
                    else {
                        continue;
                    };
                    let mode =
                        worktree_mode(captured.kind, Some(entry.mode), trust_filemode).bits();
                    let data = if captured.kind == FileKind::Symlink {
                        captured.bytes
                    } else {
                        filter.convert_to_git(path, &captured.bytes, index)?
                    };
                    let oid = hash_object_in(ObjectKind::Blob, &data, reader.format());
                    local_changes =
                        mode != entry.mode.bits() || oid.as_slice() != entry.id.as_slice();
                }
            }
        }

        let staged_changes = if entry.mode == Mode::COMMIT {
            head_gitlinks.get(&path_owned).map(GitOid::as_slice) != Some(entry.id.as_slice())
        } else {
            match head_files.get(&path_owned) {
                Some((kind, oid)) => {
                    file_kind_mode(*kind) != entry.mode || oid.as_slice() != entry.id.as_slice()
                }
                None => true,
            }
        };

        if local_changes && staged_changes {
            if !options.cached
                || !entry
                    .flags
                    .contains(gix::index::entry::Flags::INTENT_TO_ADD)
            {
                both.push(path_owned);
            }
        } else if !options.cached {
            if staged_changes {
                staged.push(path_owned.clone());
            }
            if local_changes {
                local.push(path_owned);
            }
        }
    }
    let mut message = String::new();
    push_error_files(
        &mut message,
        &both,
        "the following file has staged content different from both the\nfile and the HEAD:",
        "the following files have staged content different from both the\nfile and the HEAD:",
        "\n(use -f to force removal)",
    );
    push_error_files(
        &mut message,
        &staged,
        "the following file has changes staged in the index:",
        "the following files have changes staged in the index:",
        "\n(use --cached to keep the file, or -f to force removal)",
    );
    push_error_files(
        &mut message,
        &local,
        "the following file has local modifications:",
        "the following files have local modifications:",
        "\n(use --cached to keep the file, or -f to force removal)",
    );
    if message.is_empty() {
        Ok(())
    } else {
        Err(Error::UnsupportedRepository(message))
    }
}

fn push_error_files(out: &mut String, files: &[BString], singular: &str, plural: &str, hint: &str) {
    if files.is_empty() {
        return;
    }
    if !out.is_empty() {
        out.push('\n');
    }
    let main = if files.len() == 1 { singular } else { plural };
    let _ = write!(out, "error: {main}");
    for path in files {
        out.push_str("\n    ");
        out.push_str(&String::from_utf8_lossy(path.as_slice()));
    }
    out.push_str(hint);
}

type HeadFiles = BTreeMap<BString, (FileKind, GitOid)>;
type HeadGitlinks = BTreeMap<BString, GitOid>;

fn head_entries(reader: &mut BoundedReader, view: &View) -> Result<(HeadFiles, HeadGitlinks)> {
    let trimmed = trim_newline(view.head.as_slice());
    let commit = if let Some(target) = trimmed.strip_prefix(b"ref: ") {
        let (_, oid) = refs::resolve_view_ref(view, target)?;
        match oid {
            Some(oid) => refs::peel_to_commit(reader, oid)?,
            None => return Ok((BTreeMap::new(), BTreeMap::new())),
        }
    } else {
        let oid = GitOid::from_hex(trimmed)?;
        refs::peel_to_commit(reader, oid)?
    };
    let obj = reader.read(commit)?;
    if obj.kind != ObjectKind::Commit {
        return Err(Error::CorruptObject(format!(
            "object {commit} is a {}, expected commit",
            obj.kind
        )));
    }
    let parsed = Commit::parse(&obj.data)?;
    let mut files = BTreeMap::new();
    let mut gitlinks = BTreeMap::new();
    flatten_tree(reader, parsed.tree, b"", &mut files, &mut gitlinks)?;
    Ok((files, gitlinks))
}

fn file_kind_mode(kind: FileKind) -> Mode {
    match kind {
        FileKind::Regular => Mode::FILE,
        FileKind::Executable => Mode::FILE_EXECUTABLE,
        FileKind::Symlink => Mode::SYMLINK,
    }
}

/// Inspect a selected path without following a final symlink.
///
/// A plain `rm` whose path lies below a symlinked directory cannot safely delete the target, so
/// an existing leaf is refused before any write; a missing leaf is treated like Git's index-only
/// removal. `rm --cached` still reads through the parent symlink to compare the worktree exactly
/// as Git does, but never writes or deletes through it.
fn selected_kind(
    worktree: &CheckedRoot,
    workdir: &Path,
    path: &[u8],
    cached: bool,
) -> Result<Option<PathEntryKind>> {
    match worktree.entry_kind(path) {
        Ok(kind) => Ok(kind),
        Err(Error::UnsupportedRepository(message)) if message.contains("crosses a symlink") => {
            match std::fs::symlink_metadata(workdir.join(OsStr::from_bytes(path))) {
                Ok(metadata) if cached => Ok(Some(kind_from_metadata(&metadata))),
                Ok(_) => Err(Error::UnsupportedRepository(format!(
                    "fatal: path '{}' is beyond a symbolic link; git2 refuses to remove it through the symlink",
                    String::from_utf8_lossy(path)
                ))),
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    Ok(None)
                }
                Err(error) => Err(error.into()),
            }
        }
        Err(error) => Err(error),
    }
}

fn kind_from_metadata(metadata: &std::fs::Metadata) -> PathEntryKind {
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        PathEntryKind::Symlink
    } else if file_type.is_dir() {
        PathEntryKind::Directory
    } else if file_type.is_file() {
        if metadata.permissions().mode() & 0o111 != 0 {
            PathEntryKind::Executable
        } else {
            PathEntryKind::Regular
        }
    } else {
        PathEntryKind::Other
    }
}

/// Read a cached selection through a parent symlink; the final component is never followed.
fn read_selected_entry(
    worktree: &CheckedRoot,
    workdir: &Path,
    path: &[u8],
    cached: bool,
    limit: u64,
) -> Result<Option<crate::paths::CapturedEntry>> {
    match worktree.read_entry(path, limit) {
        Ok(entry) => Ok(entry),
        Err(Error::UnsupportedRepository(message))
            if cached && message.contains("crosses a symlink") =>
        {
            let full = workdir.join(OsStr::from_bytes(path));
            let metadata = match std::fs::symlink_metadata(&full) {
                Ok(metadata) => metadata,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    return Ok(None);
                }
                Err(error) => return Err(error.into()),
            };
            let file_type = metadata.file_type();
            let entry = if file_type.is_symlink() {
                crate::paths::CapturedEntry {
                    kind: FileKind::Symlink,
                    bytes: std::fs::read_link(&full)?.as_os_str().as_bytes().to_vec(),
                }
            } else if file_type.is_file() {
                if metadata.len() > limit {
                    return Err(Error::UnsupportedRepository(format!(
                        "eligible file {} exceeds the capture limit",
                        String::from_utf8_lossy(path)
                    )));
                }
                crate::paths::CapturedEntry {
                    kind: if metadata.permissions().mode() & 0o111 != 0 {
                        FileKind::Executable
                    } else {
                        FileKind::Regular
                    },
                    bytes: std::fs::read(&full)?,
                }
            } else {
                return Err(Error::UnsupportedRepository(format!(
                    "special file {} cannot be compared without following a symlink",
                    String::from_utf8_lossy(path)
                )));
            };
            Ok(Some(entry))
        }
        Err(error) => Err(error),
    }
}

fn ancestor_dirs(path: &[u8]) -> Vec<BString> {
    let mut out = Vec::new();
    let mut current = path;
    while let Some(slash) = current.rfind_byte(b'/') {
        current = &current[..slash];
        out.push(BString::from(current));
    }
    out
}

fn removable_empty_dirs(
    worktree: &CheckedRoot,
    removed_files: &[BString],
    candidates: &BTreeSet<BString>,
) -> Result<Vec<BString>> {
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let removed: BTreeSet<&[u8]> = removed_files.iter().map(|path| path.as_slice()).collect();
    let mut ordered: Vec<&BString> = candidates.iter().collect();
    ordered.sort_by(|left, right| {
        std::cmp::Reverse(component_count(left.as_slice()))
            .cmp(&std::cmp::Reverse(component_count(right.as_slice())))
            .then_with(|| std::cmp::Reverse(*left).cmp(&std::cmp::Reverse(*right)))
    });
    let mut removable = BTreeSet::new();
    for dir in ordered {
        let entries = worktree.list_dir_entries(dir.as_slice())?;
        let all_removed = entries.iter().all(|(name, kind)| {
            let child = join_rel(dir.as_slice(), name.as_slice());
            match kind {
                PathEntryKind::Directory => removable.contains(&child),
                PathEntryKind::Other
                | PathEntryKind::Regular
                | PathEntryKind::Executable
                | PathEntryKind::Symlink => removed.contains(child.as_slice()),
            }
        });
        if all_removed {
            removable.insert(dir.clone());
        }
    }
    let mut out: Vec<BString> = removable.into_iter().collect();
    out.sort_by(|left, right| {
        std::cmp::Reverse(component_count(left.as_slice()))
            .cmp(&std::cmp::Reverse(component_count(right.as_slice())))
            .then_with(|| std::cmp::Reverse(left).cmp(&std::cmp::Reverse(right)))
    });
    Ok(out)
}

fn remove_newly_ignored(
    repo: &LocalRepository,
    store: &RecoveryStore,
    new_index: &gix::index::State,
    removed: &BTreeSet<BString>,
    target_files: &mut BTreeMap<BString, FileRecord>,
) -> Result<()> {
    let worktree = CheckedRoot::open(repo.workdir())?;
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
        None,
        Some(new_index),
        store.policy()?,
    )?;
    target_files
        .retain(|path, _| !removed.contains(path) || !profile.is_ignored(path.as_slice(), false));
    Ok(())
}

fn format_rm_command(options: &RmOptions) -> BString {
    let mut out = String::from("rm");
    for (enabled, flag) in [
        (options.recursive, " -r"),
        (options.force, " -f"),
        (options.cached, " --cached"),
        (options.dry_run, " -n"),
        (options.quiet, " -q"),
        (options.ignore_unmatch, " --ignore-unmatch"),
    ] {
        if enabled {
            out.push_str(flag);
        }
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
