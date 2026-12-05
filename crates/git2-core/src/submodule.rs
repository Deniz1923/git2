//! Delegated `submodule` plumbing (`status`, `summary`, `init`, `sync`, `add`, `update`).
//!
//! Read-only and config-only subcommands pass straight through to installed Git. `add` and
//! `update` are superproject mutations and use the generic conflict-safe delegated transaction.
//! Nested repository contents stay outside recovery views (D029): they are not captured or
//! rolled back, and `add` rollback removes only artifacts that the command created from nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};

use bstr::{BString, ByteSlice as _};

use crate::delegate::{self, DelegateCommand, DelegateOutcome};
use crate::network;
use crate::options::{long_option, long_option_takes_next, short_option, short_option_takes_next};
use crate::paths::{CheckedRoot, checked_split};
use crate::recovery::{ContentId, MAX_CAS_BYTES, MAX_FIELD_BYTES, RecoveryStore};
use crate::repository::{LocalRepository, decode_index_in};
use crate::restore;
use crate::{Error, Result};

/// Run read-only `git submodule status` with inherited stdio.
///
/// # Errors
///
/// Returns an error if Git cannot be started or the working directory is missing.
pub fn status(cwd: &Path, args: &[OsString]) -> Result<i32> {
    passthrough(cwd, "status", args)
}

/// Run read-only `git submodule summary` with inherited stdio.
///
/// # Errors
///
/// Returns an error if Git cannot be started or the working directory is missing.
pub fn summary(cwd: &Path, args: &[OsString]) -> Result<i32> {
    passthrough(cwd, "summary", args)
}

/// Run config-only `git submodule init`. The write is outside recovery views and not undoable.
///
/// # Errors
///
/// Returns an error if Git cannot be started or the working directory is missing.
pub fn init(cwd: &Path, args: &[OsString]) -> Result<i32> {
    passthrough(cwd, "init", args)
}

/// Run config-only `git submodule sync`. The write is outside recovery views and not undoable.
///
/// # Errors
///
/// Returns an error if Git cannot be started or the working directory is missing.
pub fn sync(cwd: &Path, args: &[OsString]) -> Result<i32> {
    passthrough(cwd, "sync", args)
}

fn passthrough(cwd: &Path, action: &str, args: &[OsString]) -> Result<i32> {
    let mut child_args = Vec::with_capacity(args.len() + 2);
    child_args.push(OsString::from("submodule"));
    child_args.push(OsString::from(action));
    child_args.extend(args.iter().cloned());
    network::run_git_passthrough(cwd, &child_args)
}

/// Refuse a submodule subcommand that git2 cannot make recoverable.
///
/// # Errors
///
/// Always returns an [`Error::UnsupportedRepository`] explaining why installed Git must be used.
#[must_use]
pub fn refuse(action: &str) -> Error {
    let reason = if action == "foreach" {
        "it runs arbitrary commands inside nested repositories"
    } else {
        "it deletes nested repository content that git2 cannot restore"
    };
    Error::UnsupportedRepository(format!(
        "`git2 submodule {action}` is not supported because {reason}; use `git submodule {action}` directly"
    ))
}

/// Add a submodule through Git and record the superproject mutation when the view changes.
///
/// Nested repository contents are not part of recovery views. `git2 undo` therefore restores
/// the superproject only and leaves `.git/modules/<name>` and the checked-out submodule files
/// in place unless they are removed explicitly.
///
/// # Errors
///
/// Returns an error if the repository is unadopted, arguments are unsafe, the target path or its
/// module directory already exists, a pending transaction exists, or Git fails.
pub fn add(repo: &LocalRepository, args: &[OsString]) -> Result<DelegateOutcome> {
    add_in(repo.workdir(), repo, args)
}

/// Add a submodule with the child running in the caller's directory.
///
/// # Errors
///
/// Returns the same errors as [`add`].
pub fn add_in(cwd: &Path, repo: &LocalRepository, args: &[OsString]) -> Result<DelegateOutcome> {
    add_in_with_hook(cwd, repo, args, |_| Ok(()))
}

#[doc(hidden)]
pub fn add_with_hook(
    repo: &LocalRepository,
    args: &[OsString],
    hook: impl FnMut(crate::transaction::Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    add_in_with_hook(repo.workdir(), repo, args, hook)
}

#[doc(hidden)]
pub fn add_in_with_hook(
    cwd: &Path,
    repo: &LocalRepository,
    args: &[OsString],
    hook: impl FnMut(crate::transaction::Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    let target = add_target(cwd, repo, args)?;
    validate_tokens(args)?;
    ensure_add_targets_absent(repo, &target, args_have_force(args))?;
    let created = vec![crate::transaction::CreatedPath {
        path: target.path.clone(),
        absolute: false,
        kind: crate::transaction::CreatedKind::SubmoduleWorktree,
        expected_head: None,
    }];
    let mut child_args = vec![OsString::from("submodule"), OsString::from("add")];
    child_args.extend(args.iter().cloned());
    run_delegated(cwd, repo, child_args, created, hook)
}

/// Update submodules through Git after refusing unsafe URLs and dirty target worktrees.
///
/// # Errors
///
/// Returns an error if the repository is unadopted, a targeted checked-out submodule has
/// uncommitted changes, a `.gitmodules` URL uses `ext::`, a pending transaction exists, or Git
/// fails. The dirty-submodule refusal happens before any write because nested changes are not
/// captured and `git submodule update` could overwrite them.
pub fn update(repo: &LocalRepository, args: &[OsString]) -> Result<DelegateOutcome> {
    update_in(repo.workdir(), repo, args)
}

/// Update submodules with the child running in the caller's directory.
///
/// # Errors
///
/// Returns the same errors as [`update`].
pub fn update_in(cwd: &Path, repo: &LocalRepository, args: &[OsString]) -> Result<DelegateOutcome> {
    update_in_with_hook(cwd, repo, args, |_| Ok(()))
}

#[doc(hidden)]
pub fn update_with_hook(
    repo: &LocalRepository,
    args: &[OsString],
    hook: impl FnMut(crate::transaction::Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    update_in_with_hook(repo.workdir(), repo, args, hook)
}

#[doc(hidden)]
pub fn update_in_with_hook(
    cwd: &Path,
    repo: &LocalRepository,
    args: &[OsString],
    hook: impl FnMut(crate::transaction::Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    validate_tokens(args)?;
    reject_ext_module_urls(repo)?;
    let targets = update_targets(repo, args)?;
    ensure_submodules_clean(repo.workdir(), &targets)?;
    let mut child_args = vec![OsString::from("submodule"), OsString::from("update")];
    child_args.extend(args.iter().cloned());
    run_delegated(cwd, repo, child_args, Vec::new(), hook)
}

fn run_delegated(
    cwd: &Path,
    repo: &LocalRepository,
    argv: Vec<OsString>,
    created_paths: Vec<crate::transaction::CreatedPath>,
    hook: impl FnMut(crate::transaction::Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    let command = DelegateCommand {
        kind: "submodule".to_owned(),
        args: argv,
        cwd: Some(cwd.to_path_buf()),
        revisions_to_verify: Vec::new(),
        interactive: false,
        conflict_capable: false,
        quiet: false,
    };
    delegate::run_delegated_command_with_paths(repo, &command, created_paths, hook)
}

struct AddTarget {
    path: BString,
    name: BString,
}

/// Discover the worktree path and module name of an `add` invocation.
fn add_target(cwd: &Path, repo: &LocalRepository, args: &[OsString]) -> Result<AddTarget> {
    let mut positional = Vec::new();
    let mut name = None;
    let mut skip_value = false;
    let mut after_barrier = false;
    let mut index = 0;
    while index < args.len() {
        let bytes = args[index].as_bytes();
        if after_barrier {
            positional.push(bytes.to_vec());
            index += 1;
            continue;
        }
        if skip_value {
            skip_value = false;
            index += 1;
            continue;
        }
        if bytes == b"--" {
            after_barrier = true;
            index += 1;
            continue;
        }
        if long_option(OsStr::from_bytes(bytes), "--name") {
            if let Some(equals) = bytes.iter().position(|byte| *byte == b'=') {
                name = Some(BString::from(bytes[equals + 1..].to_vec()));
                index += 1;
                continue;
            }
            let value = args.get(index + 1).ok_or_else(|| {
                Error::UnsupportedRepository("submodule add --name requires a value".to_owned())
            })?;
            name = Some(BString::from(value.as_bytes().to_vec()));
            skip_value = true;
            index += 1;
            continue;
        }
        if add_option_takes_value(bytes) {
            skip_value = true;
            index += 1;
            continue;
        }
        if bytes.starts_with(b"-") && bytes.len() > 1 {
            index += 1;
            continue;
        }
        positional.push(bytes.to_vec());
        index += 1;
    }
    let url = positional.first().ok_or_else(|| {
        Error::UnsupportedRepository("submodule add requires a repository URL".to_owned())
    })?;
    network::reject_ext_protocol_os(OsStr::from_bytes(url))?;
    let raw_path = match positional.get(1) {
        Some(path) => BString::from(path.clone()),
        None => default_submodule_path(url).ok_or_else(|| {
            Error::UnsupportedRepository(
                "could not derive a submodule path from the URL; pass an explicit path".to_owned(),
            )
        })?,
    };
    // Git resolves the submodule path relative to the caller's directory, but recovery views
    // and safety checks use repository-relative paths.
    let mut normalized = crate::pathspec::resolve_literal_args(
        repo.workdir(),
        cwd,
        &[OsString::from_vec(raw_path.as_slice().to_vec())],
    )?;
    let path = normalized.remove(0);
    checked_split(path.as_slice()).map_err(|_| {
        Error::UnsupportedRepository(format!(
            "unsafe submodule path {:?}",
            BString::from(path.as_slice())
        ))
    })?;
    let name = name.unwrap_or_else(|| path.clone());
    checked_split(name.as_slice()).map_err(|_| {
        Error::UnsupportedRepository(format!(
            "unsafe submodule name {:?}",
            BString::from(name.as_slice())
        ))
    })?;
    Ok(AddTarget { path, name })
}

fn add_option_takes_value(bytes: &[u8]) -> bool {
    let arg = OsStr::from_bytes(bytes);
    ["--reference", "--depth", "--branch", "--jobs"]
        .iter()
        .any(|name| long_option_takes_next(arg, name))
        || short_option_takes_next(arg, b'b')
        || short_option_takes_next(arg, b'j')
}

/// Derive Git's default submodule path from a URL, mirroring `git submodule add`.
fn default_submodule_path(url: &[u8]) -> Option<BString> {
    let mut trimmed = url;
    while trimmed.ends_with(b"/") {
        trimmed = &trimmed[..trimmed.len() - 1];
    }
    if let Some(stripped) = trimmed.strip_suffix(b"/.git") {
        trimmed = stripped;
    } else if let Some(stripped) = trimmed.strip_suffix(b".git") {
        trimmed = stripped;
    }
    let leaf = trimmed
        .rsplit(|byte| *byte == b'/' || *byte == b':')
        .next()?;
    if leaf.is_empty() || leaf == b"." || leaf == b".." {
        return None;
    }
    Some(BString::from(leaf.to_vec()))
}

fn ensure_add_targets_absent(
    repo: &LocalRepository,
    target: &AddTarget,
    force: bool,
) -> Result<()> {
    let worktree = repo.workdir();
    if crate::paths::CheckedRoot::open(worktree)?
        .entry_kind(target.path.as_slice())?
        .is_some()
    {
        return Err(Error::UnsupportedRepository(format!(
            "submodule path {:?} already exists; git2 submodule add only records submodules it creates from nothing",
            BString::from(target.path.as_slice())
        )));
    }
    let mut modules = BString::from("modules/");
    modules.extend_from_slice(target.name.as_slice());
    if repo.meta_root()?.entry_kind(modules.as_slice())?.is_some() && !force {
        return Err(Error::UnsupportedRepository(format!(
            "module directory {:?} already exists; pass `--force` to reuse it, or remove it manually",
            BString::from(modules.as_slice())
        )));
    }
    Ok(())
}

fn args_have_force(args: &[OsString]) -> bool {
    args.iter()
        .any(|arg| long_option(arg.as_os_str(), "--force") || short_option(arg.as_os_str(), b'f'))
}

fn validate_tokens(args: &[OsString]) -> Result<()> {
    for arg in args {
        let bytes = arg.as_bytes();
        if bytes.contains(&0) {
            return Err(Error::UnsupportedRepository(
                "submodule arguments cannot contain NUL bytes".to_owned(),
            ));
        }
        network::reject_ext_protocol_os(arg)?;
        if bytes.find(b"refs/git2").is_some() || bytes.find(b".git/git2").is_some() {
            return Err(Error::UnsupportedRepository(format!(
                "submodule argument {:?} cannot reference private `.git/git2` or `refs/git2` state",
                BString::from(bytes)
            )));
        }
    }
    Ok(())
}

/// Return the submodule paths named by `update` arguments, or every index gitlink when none are.
fn update_targets(repo: &LocalRepository, args: &[OsString]) -> Result<Vec<BString>> {
    let requested = update_positional_paths(args);
    let gitlinks = index_gitlinks(repo)?;
    if requested.is_empty() {
        return Ok(gitlinks);
    }
    let mut targets = Vec::new();
    for path in gitlinks {
        if requested
            .iter()
            .any(|target| matches_target(target.as_slice(), path.as_slice()))
        {
            targets.push(path);
        }
    }
    Ok(targets)
}

fn update_positional_paths(args: &[OsString]) -> Vec<BString> {
    let mut paths = Vec::new();
    let mut skip_value = false;
    let mut after_barrier = false;
    for arg in args {
        let bytes = arg.as_bytes();
        if after_barrier {
            paths.push(normalize_target(bytes));
            continue;
        }
        if skip_value {
            skip_value = false;
            continue;
        }
        if bytes == b"--" {
            after_barrier = true;
            continue;
        }
        if bytes.starts_with(b"--") {
            if update_option_takes_value(bytes) {
                skip_value = true;
            }
            continue;
        }
        if bytes.starts_with(b"-") && bytes.len() > 1 {
            if short_option_takes_next(arg.as_os_str(), b'j') {
                skip_value = true;
            }
            continue;
        }
        paths.push(normalize_target(bytes));
    }
    paths
}

fn update_option_takes_value(bytes: &[u8]) -> bool {
    let arg = OsStr::from_bytes(bytes);
    ["--reference", "--depth", "--jobs"]
        .iter()
        .any(|name| long_option_takes_next(arg, name))
        || short_option_takes_next(arg, b'j')
}

fn normalize_target(path: &[u8]) -> BString {
    let mut trimmed = path;
    while trimmed.ends_with(b"/") && trimmed.len() > 1 {
        trimmed = &trimmed[..trimmed.len() - 1];
    }
    BString::from(trimmed.to_vec())
}

fn matches_target(target: &[u8], path: &[u8]) -> bool {
    path == target
        || (path.len() > target.len()
            && path.starts_with(target)
            && path.get(target.len()) == Some(&b'/'))
}

/// Refuse `.gitmodules` URLs that Git would run through an `ext::` remote helper.
fn reject_ext_module_urls(repo: &LocalRepository) -> Result<()> {
    let path = repo.workdir().join(".gitmodules");
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() {
        return Err(Error::UnsupportedRepository(
            ".gitmodules must not be a symlink".to_owned(),
        ));
    }
    if !metadata.is_file() {
        return Err(Error::UnsupportedRepository(
            ".gitmodules must be a regular file".to_owned(),
        ));
    }
    let bytes = fs::read(&path)?;
    let lowered = bytes.to_ascii_lowercase();
    if lowered
        .windows(b"ext::".len())
        .any(|window| window == b"ext::")
    {
        return Err(Error::UnsupportedRepository(
            "submodule URLs using the `ext::` remote helper are forbidden".to_owned(),
        ));
    }
    Ok(())
}

fn index_gitlinks(repo: &LocalRepository) -> Result<Vec<BString>> {
    let Some(bytes) = repo
        .meta_root()?
        .read_file_raw(b"index", MAX_CAS_BYTES as u64)?
    else {
        return Ok(Vec::new());
    };
    let index = decode_index_in(&bytes, repo.object_format())?;
    Ok(restore::gitlink_set(Some(&index)).into_iter().collect())
}

/// Refuse an `update` or `add` rollback when a targeted checked-out submodule is dirty.
pub(crate) fn ensure_submodules_clean(workdir: &Path, targets: &[BString]) -> Result<()> {
    if targets.is_empty() {
        return Ok(());
    }
    for path in targets {
        let sub_dir = workdir.join(Path::new(OsStr::from_bytes(path.as_slice())));
        match fs::symlink_metadata(&sub_dir) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(Error::UnsupportedRepository(format!(
                    "submodule path {:?} is a symlink; refusing to inspect or update it",
                    BString::from(path.as_slice())
                )));
            }
            Ok(metadata) if !metadata.is_dir() => continue,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        }
        if fs::symlink_metadata(sub_dir.join(".git")).is_err() {
            continue;
        }
        let args = [
            OsString::from("status"),
            OsString::from("--porcelain"),
            OsString::from("--ignore-submodules=none"),
        ];
        let output = network::run_git_command_for_parsing(Some(&sub_dir), &args)?;
        if !output.status.success() {
            return Err(Error::UnsupportedRepository(format!(
                "could not inspect submodule {:?}: {}",
                BString::from(path.as_slice()),
                network::format_git_failure("git status", output.status, &output.stderr)
            )));
        }
        if !output.stdout.is_empty() {
            return Err(Error::UnsupportedRepository(format!(
                "submodule {:?} has uncommitted changes; nested worktree contents are not captured, so a submodule update could overwrite them. Commit, stash, or clean the submodule first",
                BString::from(path.as_slice())
            )));
        }
    }
    Ok(())
}

/// Gitlink paths present in `after` but absent from `before`.
pub(crate) fn added_gitlinks(
    store: &RecoveryStore,
    before: ContentId,
    after: ContentId,
) -> Result<Vec<BString>> {
    let before = view_gitlinks(store, before)?;
    let after = view_gitlinks(store, after)?;
    Ok(after.difference(&before).cloned().collect())
}

fn view_gitlinks(store: &RecoveryStore, view_id: ContentId) -> Result<BTreeSet<BString>> {
    let view = store.read_view(view_id)?;
    let Some(index_id) = view.index else {
        return Ok(BTreeSet::new());
    };
    let bytes = store.read_content_bounded(index_id, MAX_CAS_BYTES)?;
    let index = decode_index_in(&bytes, view.object_format)?;
    Ok(restore::gitlink_set(Some(&index)))
}

/// Pair each created worktree path with the module directory name recorded in `.gitmodules`.
///
/// `--name` lets a submodule's module directory differ from its worktree path; fall back to the
/// path when the file is absent or a section cannot be found.
pub(crate) fn module_locations(workdir: &Path, paths: &[BString]) -> Vec<(BString, BString)> {
    let names = read_module_names(workdir);
    paths
        .iter()
        .map(|path| {
            let name = names
                .get(path.as_slice())
                .cloned()
                .unwrap_or_else(|| path.clone());
            (path.clone(), name)
        })
        .collect()
}

fn read_module_names(workdir: &Path) -> BTreeMap<BString, BString> {
    let Ok(bytes) = fs::read(workdir.join(".gitmodules")) else {
        return BTreeMap::new();
    };
    let Ok(file) = gix::config::File::from_bytes_no_includes(
        &bytes,
        gix::config::file::Metadata::api(),
        gix::config::file::init::Options::default(),
    ) else {
        return BTreeMap::new();
    };
    let mut names = BTreeMap::new();
    for section in file.sections_by_name("submodule").into_iter().flatten() {
        let Some(name) = section.header().subsection_name() else {
            continue;
        };
        let Some(path) = section.value("path") else {
            continue;
        };
        names.insert(BString::from(path.to_vec()), BString::from(name.to_vec()));
    }
    names
}

/// Validate that each created worktree uses the absorbed `.git`-file layout.
///
/// A non-absorbed worktree keeps its own `.git` directory, so deleting the worktree would destroy
/// nested history. Refuse before any undo/rollback mutation. The module directory itself is never
/// deleted: it holds all nested history and survives both operations.
pub(crate) fn ensure_removable_submodule_worktrees(
    workdir: &Path,
    common_dir: &Path,
    artifacts: &[(BString, BString)],
) -> Result<()> {
    for (path, name) in artifacts {
        validate_absorbed_submodule_worktree(workdir, common_dir, path, name)?;
    }
    Ok(())
}

/// Validate a submodule worktree that the delegated record proved did not exist before `add`.
///
/// Returns true when the worktree exists and is safe to remove. The absorbed `.git` marker must
/// point below the common `.git/modules/` directory so nested history survives.
pub(crate) fn validate_created_submodule(
    workdir: &Path,
    common: &Path,
    path: &BString,
) -> Result<bool> {
    checked_split(path.as_slice())?;
    let target = workdir.join(Path::new(OsStr::from_bytes(path.as_slice())));
    let metadata = match fs::symlink_metadata(&target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove {:?} during rollback: it is not a directory",
            BString::from(path.as_slice())
        )));
    }
    if fs::read_dir(&target)?.next().is_none() {
        return Ok(true);
    }
    let marker = target.join(".git");
    let marker_metadata = match fs::symlink_metadata(&marker) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // A kill can happen after the module checkout wrote files but before Git created
            // the absorbed `.git` marker. Prove the files are that checkout by comparing them
            // to the module repository's HEAD; user files stop the rollback.
            if let Some(module) = expected_module_path(workdir, common, path)
                && module.is_dir()
                && crate::worktree::checkout_is_disposable_with_git_dir(&target, &module)?
            {
                return Ok(true);
            }
            return Err(Error::UnsupportedRepository(format!(
                "refusing to remove {:?} during rollback: it has no `.git` marker, so nested history cannot be proven safe. Check that the directory contains no files you need, then delete it and run the rollback again",
                BString::from(path.as_slice())
            )));
        }
        Err(error) => return Err(error.into()),
    };
    if !marker_metadata.is_file() || marker_metadata.file_type().is_symlink() {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove {:?} during rollback: its `.git` entry is not an absorbed file",
            BString::from(path.as_slice())
        )));
    }
    let bytes = fs::read(&marker)?;
    let rest = bytes.strip_prefix(b"gitdir: ").ok_or_else(|| {
        Error::UnsupportedRepository(format!(
            "refusing to remove {:?} during rollback: its `.git` file does not use the absorbed `gitdir:` form",
            BString::from(path.as_slice())
        ))
    })?;
    let value = rest.strip_suffix(b"\n").unwrap_or(rest);
    let value = value.strip_suffix(b"\r").unwrap_or(value);
    if value.is_empty() || value.contains(&0) {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove {:?} during rollback: its `.git` file names an invalid Git directory",
            BString::from(path.as_slice())
        )));
    }
    let relative = PathBuf::from(OsStr::from_bytes(value));
    let resolved = if relative.is_absolute() {
        relative
    } else {
        target.join(relative)
    };
    let actual = fs::canonicalize(&resolved).map_err(|_| {
        Error::UnsupportedRepository(format!(
            "refusing to remove {:?} during rollback: its `.git` file points at an unavailable Git directory",
            BString::from(path.as_slice())
        ))
    })?;
    let expected_path = expected_module_path(workdir, common, path).ok_or_else(|| {
        Error::UnsupportedRepository(format!(
            "refusing to remove {:?} during rollback: git2 cannot determine the module directory this submodule path should use",
            BString::from(path.as_slice())
        ))
    })?;
    let expected = fs::canonicalize(&expected_path).map_err(|_| {
        Error::UnsupportedRepository(format!(
            "refusing to remove {:?} during rollback: expected nested history in {:?}, which is unavailable",
            BString::from(path.as_slice()),
            BString::from(expected_path.as_os_str().as_bytes())
        ))
    })?;
    if actual != expected {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove {:?} during rollback: its `.git` file must point at {:?} so nested history survives",
            BString::from(path.as_slice()),
            BString::from(expected_path.as_os_str().as_bytes())
        )));
    }
    if !crate::worktree::checkout_is_disposable(&target)? {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove {:?} during rollback: it holds local changes or commits that are not safely elsewhere; save what you need, delete the directory, and run the rollback again",
            BString::from(path.as_slice())
        )));
    }
    Ok(true)
}

/// Resolve the Git directory that owns a submodule's objects.
///
/// A checked-out submodule's `.git` marker points at `.git/modules/<name>`; a deinitialized
/// one has no marker, so fall back to the module directory recorded in `.gitmodules`.
pub(crate) fn module_git_dir(workdir: &Path, common: &Path, path: &[u8]) -> Option<PathBuf> {
    let submodule = workdir.join(Path::new(OsStr::from_bytes(path)));
    if let Ok(Some((git_dir, _common))) = crate::status::submodule_git_dirs(&submodule) {
        return Some(git_dir);
    }
    expected_module_path(workdir, common, &BString::from(path)).filter(|dir| dir.is_dir())
}

/// The exact `.git/modules/<name>` directory a submodule path should absorb.
///
/// `--name` lets the module directory differ from the worktree path; the name comes from
/// `.gitmodules`, falling back to the path only when that file has no matching section.
fn expected_module_path(workdir: &Path, common: &Path, path: &BString) -> Option<PathBuf> {
    let (_, name) = module_locations(workdir, std::slice::from_ref(path))
        .into_iter()
        .next()?;
    if checked_split(name.as_slice()).is_err() {
        return None;
    }
    Some(
        common
            .join("modules")
            .join(Path::new(OsStr::from_bytes(name.as_slice()))),
    )
}

/// Remove a validated created submodule worktree; `.git/modules/<name>` is kept.
pub(crate) fn remove_created_submodule(workdir: &Path, path: &BString) -> Result<()> {
    let root = CheckedRoot::open(workdir)?;
    if root.entry_kind(path.as_slice())?.is_some() {
        root.remove_tree_no_follow(path.as_slice())?;
    }
    Ok(())
}

/// Remove only the created submodule worktree directories; `.git/modules/<name>` is kept.
pub(crate) fn remove_created_submodule_worktrees(
    workdir: &Path,
    common_dir: &Path,
    artifacts: &[(BString, BString)],
) -> Result<()> {
    let root = CheckedRoot::open(workdir)?;
    for (path, name) in artifacts {
        validate_absorbed_submodule_worktree(workdir, common_dir, path, name)?;
        if root.entry_kind(path.as_slice())?.is_some() {
            root.remove_tree_no_follow(path.as_slice())?;
        }
    }
    Ok(())
}

/// Refuse to delete a worktree unless its `.git` is a file pointing at the kept module dir.
fn validate_absorbed_submodule_worktree(
    workdir: &Path,
    common_dir: &Path,
    path: &BString,
    name: &BString,
) -> Result<()> {
    checked_split(path.as_slice())?;
    let target = workdir.join(Path::new(OsStr::from_bytes(path.as_slice())));
    let metadata = match fs::symlink_metadata(&target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove {:?}: it is no longer the submodule worktree created by `submodule add`",
            BString::from(path.as_slice())
        )));
    }
    let git_marker = target.join(".git");
    let marker_metadata = match fs::symlink_metadata(&git_marker) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(Error::UnsupportedRepository(format!(
                "refusing to remove {:?}: it has no `.git` marker, so git2 cannot prove its nested history lives in `.git/modules`",
                BString::from(path.as_slice())
            )));
        }
        Err(error) => return Err(error.into()),
    };
    if !marker_metadata.is_file() || marker_metadata.file_type().is_symlink() {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove {:?}: its `.git` entry is not an absorbed file. A `.git` directory keeps nested history only inside the worktree, so removing it would destroy unrecoverable commits",
            BString::from(path.as_slice())
        )));
    }
    if marker_metadata.len() > MAX_FIELD_BYTES as u64 {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove {:?}: its `.git` marker is unexpectedly large",
            BString::from(path.as_slice())
        )));
    }
    let bytes = fs::read(&git_marker)?;
    let rest = bytes.strip_prefix(b"gitdir: ").ok_or_else(|| {
        Error::UnsupportedRepository(format!(
            "refusing to remove {:?}: its `.git` file does not use the absorbed `gitdir:` form",
            BString::from(path.as_slice())
        ))
    })?;
    let value = rest.strip_suffix(b"\n").unwrap_or(rest);
    let value = value.strip_suffix(b"\r").unwrap_or(value);
    if value.is_empty() || value.contains(&0) {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove {:?}: its `.git` file names an invalid Git directory",
            BString::from(path.as_slice())
        )));
    }
    let relative = PathBuf::from(OsStr::from_bytes(value));
    let resolved = if relative.is_absolute() {
        relative
    } else {
        target.join(relative)
    };
    let actual = fs::canonicalize(&resolved).map_err(|_| {
        Error::UnsupportedRepository(format!(
            "refusing to remove {:?}: its `.git` file points at an unavailable Git directory",
            BString::from(path.as_slice())
        ))
    })?;
    let expected_path = common_dir
        .join("modules")
        .join(Path::new(OsStr::from_bytes(name.as_slice())));
    let expected = fs::canonicalize(&expected_path).map_err(|_| {
        Error::UnsupportedRepository(format!(
            "refusing to remove {:?}: expected nested history in {:?}, which is unavailable",
            BString::from(path.as_slice()),
            BString::from(expected_path.as_os_str().as_bytes())
        ))
    })?;
    if actual != expected {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove {:?}: its `.git` file must point at {:?} so nested history survives",
            BString::from(path.as_slice()),
            BString::from(expected_path.as_os_str().as_bytes())
        )));
    }
    Ok(())
}
