//! Linked-worktree delegation with recovery-sidecar archiving.
//!
//! `add`, `remove`, and `prune` are delegated to installed Git, but every local
//! operation still runs through the delegated pending journal. `remove` and
//! `prune` export a worktree's `<git_dir>/git2/` sidecar before Git deletes the
//! admin directory. `list`, `lock`, `unlock`, and `move` are direct passthroughs:
//! they touch only admin files that recovery views do not capture.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use bstr::BString;

use crate::network::{
    format_delegated_argv, format_git_failure, run_git_command, run_git_command_for_parsing,
    run_git_command_with_env, run_git_passthrough,
};
use crate::options::{
    long_option, long_option_takes_next, option_segment, short_option, short_option_takes_next,
};
use crate::paths::CheckedRoot;
use crate::recovery::{ContentId, RecoveryStore};
use crate::repository::{AdoptOptions, Adoption, LocalRepository, current_timestamp_seconds};
use crate::sidecar;
use crate::transaction::{
    self, CreatedKind, CreatedPath, DelegatedExit, Failpoint, RecoveryRepository,
};
use crate::{Error, Result};

/// Options for removing a linked worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoveOptions {
    /// Pass `--force` to `git worktree remove`.
    pub force: bool,
    /// Skip archiving the target worktree's recovery sidecar.
    pub discard_recovery: bool,
}

/// Options for pruning stale worktree admin directories.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PruneOptions {
    /// Skip archiving the recovery sidecar of every pruned worktree.
    pub discard_recovery: bool,
}

/// A worktree created by [`add`] and the adoption performed for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedWorktree {
    /// Absolute path reported by `git worktree list`.
    pub path: PathBuf,
    /// Recovery baseline created by automatic adoption, if it was enabled.
    pub adoption: Option<Adoption>,
}

/// Summary of a delegated `git2 worktree add`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddOutcome {
    /// Appended recovery operation, if the current worktree's view changed.
    pub operation_id: Option<ContentId>,
    /// Durable pre-command view of the current worktree.
    pub before_view: ContentId,
    /// Captured post-command view of the current worktree.
    pub after_view: ContentId,
    /// Worktrees that did not exist before the command.
    pub created: Vec<CreatedWorktree>,
}

/// Summary of a delegated `git2 worktree remove`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoveOutcome {
    /// Appended recovery operation, if the current worktree's view changed.
    pub operation_id: Option<ContentId>,
    /// Durable pre-command view of the current worktree.
    pub before_view: ContentId,
    /// Captured post-command view of the current worktree.
    pub after_view: ContentId,
    /// Sidecar archives written before Git removed the worktree.
    pub archives: Vec<PathBuf>,
}

/// Summary of a delegated `git2 worktree prune`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PruneOutcome {
    /// Appended recovery operation, if the current worktree's view changed.
    pub operation_id: Option<ContentId>,
    /// Durable pre-command view of the current worktree.
    pub before_view: ContentId,
    /// Captured post-command view of the current worktree.
    pub after_view: ContentId,
    /// Sidecar archives written before Git pruned the worktree.
    pub archives: Vec<PathBuf>,
}

/// Run a read-only or admin-only `git worktree` subcommand with inherited stdio.
///
/// `args` starts with the subcommand (`list`, `lock`, `unlock`, or `move`).
///
/// # Errors
///
/// Returns an error if the Git executable cannot be started or `cwd` is missing.
pub fn passthrough(cwd: &Path, args: &[OsString]) -> Result<i32> {
    let mut command_args = Vec::with_capacity(args.len() + 1);
    command_args.push(OsString::from("worktree"));
    command_args.extend(args.iter().cloned());
    run_git_passthrough(cwd, &command_args)
}

/// Delegate `git worktree add`, then adopt every newly created worktree.
///
/// The current worktree's pre- and post-command views are captured through the
/// delegated pending journal, so a branch created by `-b`/`-B` is undoable from
/// the worktree that ran the command.
///
/// # Errors
///
/// Returns an error if the current repository is not adopted, a pending transaction
/// exists, Git fails, or automatic adoption of a new worktree fails.
pub fn add(cwd: &Path, args: &[OsString], adopt: bool) -> Result<AddOutcome> {
    add_with_hook(cwd, args, adopt, |_point| Ok(()))
}

#[doc(hidden)]
pub fn add_with_hook(
    cwd: &Path,
    args: &[OsString],
    adopt: bool,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<AddOutcome> {
    let repo = LocalRepository::discover(cwd)?;
    let before_paths = list_worktree_paths(cwd)?;

    let mut command_args = vec![OsString::from("worktree"), OsString::from("add")];
    command_args.extend(args.iter().cloned());
    let command = format_delegated_argv("worktree", &command_args);
    let created = worktree_add_created_path(cwd, args, &repo)?;
    let existing_admins = existing_worktree_admin_ids(repo.common_dir())?;
    let child_cwd = cwd.to_path_buf();
    let delegated = transaction::run_delegated_with_hook_and_admins(
        &repo,
        command,
        false,
        created,
        existing_admins,
        hook,
        move || run_delegated_git(&child_cwd, &command_args, "git worktree add"),
    )?;

    let after_paths = list_worktree_paths(cwd)?;
    let created = after_paths
        .into_iter()
        .filter(|path| !before_paths.contains(path))
        .map(|path| adopt_new_worktree(path, adopt))
        .collect::<Result<Vec<_>>>()?;

    Ok(AddOutcome {
        operation_id: delegated.operation_id,
        before_view: delegated.before_view,
        after_view: delegated.after_view,
        created,
    })
}

/// Archive the target sidecar, then delegate `git worktree remove`.
///
/// The `notice` callback runs after each archive is durably published and before
/// Git is invoked, so callers can print the restore command even if removal fails.
///
/// # Errors
///
/// Returns an error before any Git mutation when the target is the current
/// worktree, its sidecar has a pending transaction, or archiving fails. Delegation
/// errors are returned after Git runs.
pub fn remove(
    cwd: &Path,
    worktree: &OsStr,
    options: RemoveOptions,
    notice: impl FnMut(&Path),
) -> Result<RemoveOutcome> {
    remove_with_hook(cwd, worktree, options, |_point| Ok(()), notice)
}

#[doc(hidden)]
pub fn remove_with_hook(
    cwd: &Path,
    worktree: &OsStr,
    options: RemoveOptions,
    hook: impl FnMut(Failpoint) -> Result<()>,
    mut notice: impl FnMut(&Path),
) -> Result<RemoveOutcome> {
    let repo = LocalRepository::discover(cwd)?;
    ensure_no_pending(&repo)?;

    let current = fs::canonicalize(repo.workdir())?;
    let target = absolute_target(cwd, worktree);
    let target_canon = fs::canonicalize(&target).ok();
    if target_canon.as_deref() == Some(current.as_path()) {
        return Err(Error::UnsupportedRepository(
            "refusing to remove the current worktree; run this command from another worktree"
                .to_owned(),
        ));
    }

    let mut archives = Vec::new();
    if let Some((id, admin)) = find_admin(repo.common_dir(), &target, target_canon.as_deref())?
        && let Some(archive) =
            archive_sidecar(repo.common_dir(), &id, &admin, options.discard_recovery)?
    {
        notice(&archive);
        archives.push(archive);
    }

    let mut command_args = vec![OsString::from("worktree"), OsString::from("remove")];
    if options.force {
        command_args.push(OsString::from("--force"));
    }
    command_args.push(OsString::from("--"));
    command_args.push(worktree.to_os_string());
    let command = format_delegated_argv("worktree", &command_args);
    let child_cwd = cwd.to_path_buf();
    let delegated =
        transaction::run_delegated_with_hook(&repo, command, false, Vec::new(), hook, move || {
            run_delegated_git(&child_cwd, &command_args, "git worktree remove")
        })?;

    Ok(RemoveOutcome {
        operation_id: delegated.operation_id,
        before_view: delegated.before_view,
        after_view: delegated.after_view,
        archives,
    })
}

/// Ask Git which admin directories it would prune, archive their sidecars, then
/// delegate the real `git worktree prune`.
///
/// # Errors
///
/// Returns an error before pruning when the dry run fails, a target sidecar has a
/// pending transaction, or archiving fails. Delegation errors are returned after
/// Git runs.
pub fn prune(
    cwd: &Path,
    args: &[OsString],
    options: PruneOptions,
    notice: impl FnMut(&Path),
) -> Result<PruneOutcome> {
    prune_with_hook(cwd, args, options, |_point| Ok(()), notice)
}

#[doc(hidden)]
pub fn prune_with_hook(
    cwd: &Path,
    args: &[OsString],
    options: PruneOptions,
    hook: impl FnMut(Failpoint) -> Result<()>,
    mut notice: impl FnMut(&Path),
) -> Result<PruneOutcome> {
    let repo = LocalRepository::discover(cwd)?;
    ensure_no_pending(&repo)?;

    if is_dry_run(args) {
        // A dry run removes nothing, so it must not export sidecar archives or open the journal.
        let mut command_args = vec![OsString::from("worktree"), OsString::from("prune")];
        command_args.extend(args.iter().cloned());
        let output = run_git_command(Some(cwd), &command_args, false)?;
        if !output.status.success() {
            return Err(Error::UnsupportedRepository(format_git_failure(
                "git worktree prune",
                output.status,
                &output.stderr,
            )));
        }
        let view = RecoveryStore::open(repo.git_dir())?.current_view()?;
        return Ok(PruneOutcome {
            operation_id: None,
            before_view: view,
            after_view: view,
            archives: Vec::new(),
        });
    }

    let ids = prunable_ids(cwd, args)?;
    let mut archives = Vec::new();
    for id in &ids {
        let admin = repo.common_dir().join("worktrees").join(id);
        if let Some(archive) =
            archive_sidecar(repo.common_dir(), id, &admin, options.discard_recovery)?
        {
            notice(&archive);
            archives.push(archive);
        }
    }

    let mut command_args = vec![OsString::from("worktree"), OsString::from("prune")];
    command_args.extend(args.iter().cloned());
    let command = format_delegated_argv("worktree", &command_args);
    let child_cwd = cwd.to_path_buf();
    let delegated =
        transaction::run_delegated_with_hook(&repo, command, false, Vec::new(), hook, move || {
            run_delegated_git(&child_cwd, &command_args, "git worktree prune")
        })?;

    Ok(PruneOutcome {
        operation_id: delegated.operation_id,
        before_view: delegated.before_view,
        after_view: delegated.after_view,
        archives,
    })
}

fn run_delegated_git(cwd: &Path, command_args: &[OsString], label: &str) -> Result<DelegatedExit> {
    let output = run_git_command(Some(cwd), command_args, false)?;
    if output.status.success() {
        Ok(DelegatedExit::Success)
    } else {
        Ok(DelegatedExit::Failed(format_git_failure(
            label,
            output.status,
            &output.stderr,
        )))
    }
}

fn list_worktree_paths(cwd: &Path) -> Result<Vec<PathBuf>> {
    let args = [
        OsString::from("worktree"),
        OsString::from("list"),
        OsString::from("--porcelain"),
        OsString::from("-z"),
    ];
    let output = run_git_command_for_parsing(Some(cwd), &args)?;
    if !output.status.success() {
        return Err(Error::UnsupportedRepository(format_git_failure(
            "git worktree list",
            output.status,
            &output.stderr,
        )));
    }
    let mut paths = Vec::new();
    for field in output.stdout.split(|byte| *byte == 0) {
        if let Some(path) = field.strip_prefix(b"worktree ") {
            paths.push(PathBuf::from(OsStr::from_bytes(path)));
        }
    }
    Ok(paths)
}

fn adopt_new_worktree(path: PathBuf, adopt: bool) -> Result<CreatedWorktree> {
    if !adopt {
        return Ok(CreatedWorktree {
            path,
            adoption: None,
        });
    }
    let repo = LocalRepository::discover(&path).map_err(|error| {
        Error::UnsupportedRepository(format!(
            "created worktree {}, but automatic git2 adoption failed: {error}",
            path.display()
        ))
    })?;
    let adoption = repo.adopt(AdoptOptions::default()).map_err(|error| {
        Error::UnsupportedRepository(format!(
            "created worktree {}, but automatic git2 adoption failed: {error}",
            path.display()
        ))
    })?;
    Ok(CreatedWorktree {
        path,
        adoption: Some(adoption),
    })
}

fn ensure_no_pending(repo: &LocalRepository) -> Result<()> {
    let store = RecoveryStore::open(repo.git_dir())?;
    if store.has_pending()? {
        return Err(Error::UnsupportedRepository(
            "a pending transaction exists; reconcile or inspect it with `recover` first".to_owned(),
        ));
    }
    Ok(())
}

fn absolute_target(cwd: &Path, worktree: &OsStr) -> PathBuf {
    let path = PathBuf::from(worktree);
    if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    }
}

/// Find the admin directory (`<common>/worktrees/<id>`) for a worktree path.
fn find_admin(
    common: &Path,
    target: &Path,
    target_canon: Option<&Path>,
) -> Result<Option<(OsString, PathBuf)>> {
    let root = common.join("worktrees");
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let admin = entry.path();
        let Some(worktree) = admin_worktree_path(&admin) else {
            continue;
        };
        let matches = match target_canon {
            Some(canonical) => fs::canonicalize(&worktree)
                .ok()
                .as_deref()
                .is_some_and(|candidate| candidate == canonical),
            None => worktree == target,
        };
        if matches {
            return Ok(Some((entry.file_name(), admin)));
        }
    }
    Ok(None)
}

fn admin_worktree_path(admin: &Path) -> Option<PathBuf> {
    let bytes = fs::read(admin.join("gitdir")).ok()?;
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
    if bytes.is_empty() {
        return None;
    }
    let gitdir = PathBuf::from(OsStr::from_bytes(bytes));
    // `worktree.useRelativePaths` makes Git write this path relative to the admin directory.
    let gitdir = if gitdir.is_absolute() {
        gitdir
    } else {
        admin.join(gitdir)
    };
    Some(
        gitdir
            .parent()
            .map_or_else(|| gitdir.clone(), Path::to_path_buf),
    )
}

fn is_dry_run(args: &[OsString]) -> bool {
    option_segment(args)
        .iter()
        .any(|arg| long_option(arg.as_os_str(), "--dry-run") || short_option(arg.as_os_str(), b'n'))
}

fn prunable_ids(cwd: &Path, args: &[OsString]) -> Result<Vec<OsString>> {
    let mut command_args = vec![
        OsString::from("worktree"),
        OsString::from("prune"),
        OsString::from("--dry-run"),
        OsString::from("-v"),
    ];
    command_args.extend(args.iter().cloned());
    let output = run_git_command_for_parsing(Some(cwd), &command_args)?;
    if !output.status.success() {
        return Err(Error::UnsupportedRepository(format_git_failure(
            "git worktree prune",
            output.status,
            &output.stderr,
        )));
    }

    let mut ids = Vec::new();
    // Git versions differ: `worktree prune -v` has written these lines to stdout and,
    // on the version pinned by this project, to stderr.
    for stream in [&output.stdout, &output.stderr] {
        for line in stream.split(|byte| *byte == b'\n') {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            let Some(rest) = line.strip_prefix(b"Removing ") else {
                continue;
            };
            let Some(colon) = rest.iter().position(|byte| *byte == b':') else {
                continue;
            };
            let Some(id) = rest[..colon].strip_prefix(b"worktrees/") else {
                continue;
            };
            if id.is_empty() || id == b"." || id == b".." || id.contains(&b'/') || id.contains(&0) {
                continue;
            }
            ids.push(OsString::from_vec(id.to_vec()));
        }
    }
    Ok(ids)
}

/// Record the exact absolute path `worktree add` is about to create.
///
/// A path that already exists is never recorded: Git accepts an empty directory there, and rollback
/// must not remove anything that predates the command.
fn worktree_add_created_path(
    cwd: &Path,
    args: &[OsString],
    repo: &LocalRepository,
) -> Result<Vec<CreatedPath>> {
    let raw = worktree_add_path_arg(args)?;
    let path = Path::new(raw);
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    let absolute = normalize_absolute(&absolute);
    if fs::symlink_metadata(&absolute).is_ok() {
        return Ok(Vec::new());
    }
    Ok(vec![CreatedPath {
        path: BString::from(absolute.as_os_str().as_bytes()),
        absolute: true,
        kind: CreatedKind::Worktree,
        expected_head: expected_worktree_head(cwd, args, repo)?,
    }])
}

/// Snapshot the admin ids that already exist below `<common>/worktrees`.
fn existing_worktree_admin_ids(common: &Path) -> Result<Vec<BString>> {
    let root = common.join("worktrees");
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut ids = Vec::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        if ids.len() == transaction::MAX_WORKTREE_ADMINS {
            return Err(Error::UnsupportedRepository(format!(
                "refusing `worktree add`: more than {} existing worktree admin directories cannot be recorded for crash rollback",
                transaction::MAX_WORKTREE_ADMINS
            )));
        }
        ids.push(BString::from(entry.file_name().as_bytes().to_vec()));
    }
    ids.sort();
    Ok(ids)
}

#[derive(Default)]
struct WorktreeAddArguments {
    new_branch: Option<OsString>,
    commitish: Option<OsString>,
    detach: bool,
    orphan: bool,
}

fn parse_worktree_add_arguments(args: &[OsString]) -> WorktreeAddArguments {
    let mut parsed = WorktreeAddArguments::default();
    let mut positionals = 0_usize;
    let mut index = 0_usize;
    let mut after_barrier = false;
    while index < args.len() {
        let arg = &args[index];
        let bytes = arg.as_bytes();
        if !after_barrier && bytes == b"--" {
            after_barrier = true;
            index += 1;
            continue;
        }
        if !after_barrier && bytes.starts_with(b"--") {
            if crate::options::long_option(arg.as_os_str(), "--detach") {
                parsed.detach = true;
            } else if crate::options::long_option(arg.as_os_str(), "--orphan") {
                parsed.orphan = true;
            }
            if crate::options::long_option_takes_next(arg.as_os_str(), "--reason") {
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        if !after_barrier && bytes.starts_with(b"-") && bytes.len() > 1 {
            if crate::options::short_option_takes_next(arg.as_os_str(), b'b')
                || crate::options::short_option_takes_next(arg.as_os_str(), b'B')
            {
                if let Some(value) = args.get(index + 1) {
                    parsed.new_branch = Some(value.clone());
                }
                index += 2;
                continue;
            }
            let branch_attached = bytes
                .strip_prefix(b"-b")
                .or_else(|| bytes.strip_prefix(b"-B"))
                .filter(|value| !value.is_empty());
            if let Some(value) = branch_attached {
                parsed.new_branch = Some(OsString::from_vec(value.to_vec()));
                index += 1;
                continue;
            }
            if crate::options::short_option(arg.as_os_str(), b'd') {
                parsed.detach = true;
            }
            index += 1;
            continue;
        }
        positionals += 1;
        if positionals == 2 {
            parsed.commitish = Some(arg.clone());
        }
        index += 1;
    }
    parsed
}

/// Predict the exact `HEAD` bytes a new linked worktree will hold.
///
/// Rollback uses this to tell the worktree this command was creating from one the user created
/// at the same path after an interruption. `None` means the outcome is not predictable enough
/// to make that distinction (an unborn `--orphan` checkout), so rollback stays conservative.
fn expected_worktree_head(
    cwd: &Path,
    args: &[OsString],
    repo: &LocalRepository,
) -> Result<Option<BString>> {
    let parsed = parse_worktree_add_arguments(args);
    if let Some(branch) = parsed.new_branch {
        return Ok(Some(BString::from(
            [b"ref: refs/heads/".as_slice(), branch.as_bytes(), b"\n"].concat(),
        )));
    }
    if parsed.orphan {
        return Ok(None);
    }
    if parsed.commitish.is_none() && !parsed.detach {
        return Ok(Some(repo.logical_head_bytes()?));
    }
    let target = parsed.commitish.unwrap_or_else(|| OsString::from("HEAD"));
    if !parsed.detach
        && let Some(full_name) = resolve_local_branch(cwd, &target)?
    {
        return Ok(Some(BString::from(
            [b"ref: ".as_slice(), full_name.as_bytes(), b"\n"].concat(),
        )));
    }
    let Some(oid) = resolve_commit_oid(cwd, &target)? else {
        return Ok(None);
    };
    Ok(Some(BString::from([oid.as_bytes(), b"\n"].concat())))
}

fn resolve_local_branch(cwd: &Path, revision: &OsStr) -> Result<Option<OsString>> {
    let args = [
        OsString::from("rev-parse"),
        OsString::from("--symbolic-full-name"),
        OsString::from("--end-of-options"),
        revision.to_os_string(),
    ];
    let output = run_git_command_for_parsing(Some(cwd), &args)?;
    if !output.status.success() {
        return Ok(None);
    }
    let name = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
    if name.starts_with(b"refs/heads/") {
        return Ok(Some(OsString::from_vec(name.to_vec())));
    }
    Ok(None)
}

fn resolve_commit_oid(cwd: &Path, revision: &OsStr) -> Result<Option<OsString>> {
    let mut spec = revision.as_bytes().to_vec();
    spec.extend_from_slice(b"^{commit}");
    let args = [
        OsString::from("rev-parse"),
        OsString::from("--verify"),
        OsString::from("--end-of-options"),
        OsString::from_vec(spec),
    ];
    let output = run_git_command_for_parsing(Some(cwd), &args)?;
    if !output.status.success() {
        return Ok(None);
    }
    let oid = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
    if oid.is_empty() {
        return Ok(None);
    }
    Ok(Some(OsString::from_vec(oid.to_vec())))
}

fn worktree_add_path_arg(args: &[OsString]) -> Result<&OsStr> {
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let bytes = arg.as_bytes();
        if bytes == b"--" {
            return args.get(index + 1).map(OsString::as_os_str).ok_or_else(|| {
                Error::UnsupportedRepository("worktree add requires a path".to_owned())
            });
        }
        if bytes.starts_with(b"--") {
            let name = bytes.split(|byte| *byte == b'=').next().unwrap_or(bytes);
            let name = OsStr::from_bytes(name);
            if !bytes.contains(&b'=') && long_option_takes_next(name, "--reason") {
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        if bytes.starts_with(b"-") && bytes.len() > 1 {
            let name = OsStr::from_bytes(bytes);
            if short_option_takes_next(name, b'b') || short_option_takes_next(name, b'B') {
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        return Ok(arg.as_os_str());
    }
    Err(Error::UnsupportedRepository(
        "worktree add requires a path".to_owned(),
    ))
}

fn normalize_absolute(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::RootDir => out.push("/"),
            std::path::Component::Normal(part) => out.push(part),
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir | std::path::Component::Prefix(_) => {}
        }
    }
    out
}

/// Result of validating a path recorded as created by `worktree add`.
pub(crate) enum WorktreeRollback {
    /// The path does not exist, so there is nothing to remove.
    Missing,
    /// The command created an empty directory but no usable admin entry (killed early).
    Empty,
    /// A validated linked worktree and its admin id.
    Linked(OsString),
}

/// Validate a linked worktree that the delegated record proved did not exist before the command.
///
/// A kill can leave an empty target directory before Git writes the admin entry, or a partial
/// checkout whose admin entry exists. Both are removable when the directory is provably the
/// command's own; anything else is refused with the path to inspect.
#[allow(clippy::too_many_lines)]
pub(crate) fn validate_created_worktree(
    workdir: &Path,
    common: &Path,
    target: &Path,
    preexisting_admins: &BTreeSet<OsString>,
    expected_head: Option<&[u8]>,
) -> Result<WorktreeRollback> {
    let metadata = match fs::symlink_metadata(target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(WorktreeRollback::Missing);
        }
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove {} during rollback: it is a symlink",
            target.display()
        )));
    }
    if !metadata.is_dir() {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove {} during rollback: it is not a directory",
            target.display()
        )));
    }
    let target_canon = fs::canonicalize(target)?;
    let current = fs::canonicalize(workdir)?;
    if target_canon == current || current.starts_with(&target_canon) {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove {} while rolling back `worktree add`: it contains the current worktree",
            target.display()
        )));
    }
    let from_admin_scan = find_admin(common, target, Some(&target_canon))?;
    let from_git_file = admin_from_target_git_file(common, target);
    let Some((id, admin)) = from_git_file else {
        if fs::read_dir(target)?.next().is_none() && from_admin_scan.is_none() {
            // Git creates the target before it can register any files; an empty directory cannot
            // hold user work, so a killed early command leaves it safe to remove. An admin that
            // already points here makes even an empty directory unproven.
            return Ok(WorktreeRollback::Empty);
        }
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove {} during rollback: it is not a linked worktree created by this command; its `.git` entry does not name a matching admin directory. Check that the directory contains no files you need, then delete it and run the rollback again",
            target.display()
        )));
    };
    if let Some((scan_id, scan_admin)) = from_admin_scan
        && (scan_id != id || fs::canonicalize(&scan_admin)? != fs::canonicalize(&admin)?)
    {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove {} during rollback: its `.git` file and the admin entry disagree about which worktree it belongs to. Check that the directory contains no files you need, then delete it and run the rollback again",
            target.display()
        )));
    }
    if preexisting_admins.contains(&id) {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove {} during rollback: its admin entry `{}` existed before this command, so it belongs to another worktree. Check that the directory contains no files you need, then delete it and run the rollback again",
            target.display(),
            id.to_string_lossy()
        )));
    }
    let Some(admin_target) = admin_worktree_path(&admin) else {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove {} during rollback: its admin entry has no readable `gitdir` file",
            target.display()
        )));
    };
    let admin_target_matches =
        fs::canonicalize(&admin_target).is_ok_and(|candidate| candidate == target_canon);
    if !admin_target_matches {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove {} during rollback: its admin `gitdir` file does not point at this directory",
            target.display()
        )));
    }
    if let Some(expected) = expected_head {
        let actual = fs::read(admin.join("HEAD")).map_err(|error| {
            Error::UnsupportedRepository(format!(
                "refusing to remove {} during rollback: cannot read its admin HEAD ({error})",
                target.display()
            ))
        })?;
        // A reftable worktree keeps a placeholder file; its logical HEAD lives in the stack.
        let actual_head = if actual.split(|byte| *byte == b'\n').next()
            == Some(b"ref: refs/heads/.invalid".as_slice())
        {
            let stack = crate::reftable::read_stack_scoped(&admin, common)?;
            crate::reftable::synthesize_head(&stack)
        } else {
            Some(BString::from(actual))
        };
        if actual_head.as_ref().map(|head| head.as_slice()) != Some(expected) {
            return Err(Error::UnsupportedRepository(format!(
                "refusing to remove {} during rollback: its checked-out HEAD does not match the worktree this command was creating, so it belongs to another invocation. Check that the directory contains no files you need, then delete it and run the rollback again",
                target.display()
            )));
        }
    }
    if admin.join("locked").exists() {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove locked worktree {} during rollback",
            target.display()
        )));
    }
    if !checkout_is_disposable_with_git_dir(&target_canon, &admin)? {
        return Err(Error::UnsupportedRepository(format!(
            "refusing to remove {} during rollback: it holds local changes or commits that are not safely elsewhere; save what you need, run `git worktree remove --force` on it, and run the rollback again",
            target.display()
        )));
    }
    Ok(WorktreeRollback::Linked(id))
}

/// Recover the admin id from a target `.git` file when Git was killed before writing `gitdir`.
fn admin_from_target_git_file(common: &Path, target: &Path) -> Option<(OsString, PathBuf)> {
    let bytes = fs::read(target.join(".git")).ok()?;
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
    let value = bytes.strip_prefix(b"gitdir: ")?;
    let gitdir = PathBuf::from(OsStr::from_bytes(value));
    let gitdir = if gitdir.is_absolute() {
        gitdir
    } else {
        target.join(gitdir)
    };
    let admin = fs::canonicalize(gitdir).ok()?;
    let root = fs::canonicalize(common.join("worktrees")).ok()?;
    if admin.parent()? != root {
        return None;
    }
    Some((admin.file_name()?.to_os_string(), admin))
}

/// Remove a validated empty target directory and any admin entry it names.
pub(crate) fn remove_created_worktree(
    common: &Path,
    target: &Path,
    id: Option<&OsStr>,
) -> Result<()> {
    let target_canon = fs::canonicalize(target)?;
    let parent = target_canon
        .parent()
        .ok_or_else(|| Error::UnsupportedRepository("worktree path has no parent".to_owned()))?;
    let leaf = target_canon
        .file_name()
        .ok_or_else(|| Error::UnsupportedRepository("worktree path has no name".to_owned()))?;
    CheckedRoot::open(parent)?.remove_tree_no_follow(leaf.as_bytes())?;
    if let Some(id) = id {
        let admin_root = CheckedRoot::open(&common.join("worktrees"))?;
        admin_root.remove_tree_no_follow(id.as_bytes())?;
    }
    Ok(())
}

/// Whether a checkout can be removed without losing user work.
///
/// Files missing from an unfinished checkout are fine. Any added, changed, untracked, or ignored
/// file, and any commit that only this checkout's `HEAD` reaches, is treated as user work.
pub(crate) fn checkout_is_disposable(target: &Path) -> Result<bool> {
    checkout_is_disposable_with(target, None)
}

/// Like [`checkout_is_disposable`], for a partial checkout whose `.git` marker is not written yet.
pub(crate) fn checkout_is_disposable_with_git_dir(target: &Path, git_dir: &Path) -> Result<bool> {
    checkout_is_disposable_with(target, Some(git_dir))
}

fn checkout_is_disposable_with(target: &Path, git_dir: Option<&Path>) -> Result<bool> {
    let run = |args: &[&str]| {
        let mut full: Vec<OsString> = Vec::with_capacity(args.len() + 2);
        if let Some(git_dir) = git_dir {
            full.push(OsString::from("--git-dir"));
            full.push(git_dir.as_os_str().to_os_string());
            full.push(OsString::from("--work-tree"));
            full.push(target.as_os_str().to_os_string());
        }
        full.extend(args.iter().map(OsString::from));
        // These are read-only probes: never let Git refresh and rewrite the index.
        run_git_command_with_env(Some(target), &full, true, &[("GIT_OPTIONAL_LOCKS", "0")])
    };
    if !run(&["rev-parse", "--verify", "--quiet", "HEAD"])?
        .status
        .success()
    {
        // Git sets HEAD before it writes files, so files beside `.git` are not its leftovers.
        for entry in fs::read_dir(target)? {
            if entry?.file_name() != ".git" {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    for args in [
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignored",
            "--ignore-submodules=none",
        ][..],
        &[
            "rev-list",
            "--max-count=1",
            "HEAD",
            "--not",
            "--branches",
            "--tags",
            "--remotes",
        ][..],
    ] {
        let output = run(args)?;
        if !output.status.success() {
            return Err(Error::UnsupportedRepository(format_git_failure(
                &format!("git {}", args[0]),
                output.status,
                &output.stderr,
            )));
        }
        let only_missing_files = args[0] == "status"
            && output
                .stdout
                .split(|byte| *byte == 0)
                .filter(|record| !record.is_empty())
                .all(|record| matches!(record.get(..3), Some(b" D " | b"D  ")));
        if !output.stdout.is_empty() && !only_missing_files {
            return Ok(false);
        }
    }
    // A skip-worktree file normally has no worktree copy. If one exists, Git would not report an
    // edit to it but the bytes are still user data, so an unfinished checkout is not disposable.
    let output = run(&["ls-files", "-t", "-z"])?;
    if !output.status.success() {
        return Err(Error::UnsupportedRepository(format_git_failure(
            "git ls-files",
            output.status,
            &output.stderr,
        )));
    }
    for record in output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
    {
        let Some(path) = record
            .strip_prefix(b"S ")
            .or_else(|| record.strip_prefix(b"S\t"))
        else {
            continue;
        };
        crate::paths::checked_split(path)?;
        if fs::symlink_metadata(target.join(OsStr::from_bytes(path))).is_ok() {
            return Ok(false);
        }
    }
    Ok(true)
}

fn archive_sidecar(
    common: &Path,
    id: &OsStr,
    git_dir: &Path,
    discard: bool,
) -> Result<Option<PathBuf>> {
    if !RecoveryStore::exists(git_dir)? {
        return Ok(None);
    }
    let store = RecoveryStore::open(git_dir)?;
    if !store.pending_is_empty()? {
        return Err(Error::UnsupportedRepository(format!(
            "worktree {} has a pending transaction; run `git2 recover` there before removing it",
            id.to_string_lossy()
        )));
    }
    if discard {
        return Ok(None);
    }
    let archive_dir = ensure_archive_dir(common)?;
    let archive = archive_dir.join(archive_name(id, current_timestamp_seconds()));
    let recovery = RecoveryRepository::open_git_dir(git_dir)?;
    sidecar::export(&recovery, &archive)?;
    Ok(Some(archive))
}

fn ensure_archive_dir(common: &Path) -> Result<PathBuf> {
    let dir = common.join("git2-archives");
    match fs::symlink_metadata(&dir) {
        Ok(metadata) if metadata.file_type().is_dir() => return Ok(dir),
        Ok(_) => {
            return Err(Error::UnsupportedRepository(format!(
                "archive path {} exists and is not a directory",
                dir.display()
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700);
    builder.create(&dir)?;
    Ok(dir)
}

fn archive_name(id: &OsStr, timestamp_seconds: i64) -> OsString {
    let mut name = Vec::from(b"worktree-".as_slice());
    for byte in id.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b' ') {
            name.push(*byte);
        } else {
            name.extend_from_slice(format!("%{byte:02x}").as_bytes());
        }
    }
    name.push(b'-');
    name.extend_from_slice(timestamp_seconds.to_string().as_bytes());
    name.extend_from_slice(b".git2a");
    OsString::from_vec(name)
}
