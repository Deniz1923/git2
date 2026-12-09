//! Native linked-worktree administration (`add`, `list`, `remove`, `move`, `prune`, `lock`, `unlock`).
//!
//! Every mutating operation runs natively in Rust with zero `git` subprocess calls while
//! preserving `pending/delegated` crash rollback, sidecar `.git2a` archiving on `remove` and
//! `prune`, and per-worktree reftable stack initialization.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use bstr::{BString, ByteSlice};
use gix::index::entry::{Flags, Mode, Stat};

use crate::network::format_delegated_argv;
use crate::object::{Commit, GitOid, ObjectFormat, ObjectKind};
use crate::options::{long_option, long_option_takes_next, short_option, short_option_takes_next};
use crate::paths::{CheckedRoot, PathEntryKind, checked_split};
use crate::recovery::{ContentId, FileKind, RecoveryStore, RefStorage};
use crate::reflog;
use crate::refs;
use crate::reftable::{self, LogRecord, LogValue, RefUpdate, RefValue};
use crate::repository::{
    AdoptOptions, Adoption, GitLayout, LocalRepository, common_dir_from_git_dir,
    current_timestamp_seconds, decode_index_in, expand_index_from_git_dir, ref_storage_from_config,
};
use crate::reset;
use crate::retention::MAX_OBJECT_BYTES;
use crate::sidecar;
use crate::stage::RepoFilter;
use crate::status::{self, IgnoreMode, StatusCode, StatusOptions, UntrackedMode};
use crate::store::{BoundedReader, ObjectStore};
use crate::transaction::{
    self, CreatedKind, CreatedPath, DelegatedExit, Failpoint, RecoveryRepository,
};
use crate::{Error, Result};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Options for removing a linked worktree.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RemoveOptions {
    /// Force removal of a dirty worktree.
    pub force: bool,
    /// Force removal even when the worktree is locked (requires `-f -f`).
    pub force_locked: bool,
    /// Skip archiving the target worktree's recovery sidecar.
    pub discard_recovery: bool,
}

/// Options for pruning stale worktree admin directories.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PruneOptions {
    /// Skip archiving the recovery sidecar of every pruned worktree.
    pub discard_recovery: bool,
}

/// A worktree created by [`add`] and the adoption performed for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedWorktree {
    /// Absolute path reported by `worktree list`.
    pub path: PathBuf,
    /// Recovery baseline created by automatic adoption, if it was enabled.
    pub adoption: Option<Adoption>,
}

/// Summary of a native `git2 worktree add`.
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

/// Summary of a native `git2 worktree remove`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoveOutcome {
    /// Appended recovery operation, if the current worktree's view changed.
    pub operation_id: Option<ContentId>,
    /// Durable pre-command view of the current worktree.
    pub before_view: ContentId,
    /// Captured post-command view of the current worktree.
    pub after_view: ContentId,
    /// Sidecar archives written before removing the worktree.
    pub archives: Vec<PathBuf>,
}

/// Summary of a native `git2 worktree prune`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PruneOutcome {
    /// Appended recovery operation, if the current worktree's view changed.
    pub operation_id: Option<ContentId>,
    /// Durable pre-command view of the current worktree.
    pub before_view: ContentId,
    /// Captured post-command view of the current worktree.
    pub after_view: ContentId,
    /// Sidecar archives written before pruning the worktree.
    pub archives: Vec<PathBuf>,
}

/// Run a non-journaled `worktree` subcommand (`list`, `lock`, `unlock`, or `move`) natively.
///
/// # Errors
///
/// Returns an error if the subcommand is unsupported, arguments are invalid, or the operation
/// fails.
pub fn passthrough(cwd: &Path, args: &[OsString]) -> Result<i32> {
    let Some((subcommand, rest)) = args.split_first() else {
        return Err(Error::UnsupportedRepository(
            "worktree subcommand is required".to_owned(),
        ));
    };
    match subcommand.as_bytes() {
        b"list" => list(cwd, rest),
        b"lock" => lock(cwd, rest),
        b"unlock" => unlock(cwd, rest),
        b"move" => move_wt(cwd, rest),
        other => Err(Error::UnsupportedRepository(format!(
            "unsupported worktree subcommand `{}`",
            String::from_utf8_lossy(other)
        ))),
    }
}

/// List the main worktree and all linked worktrees natively.
///
/// Supports `--porcelain`, `-z`, and `-v` / `--verbose`.
///
/// # Errors
///
/// Returns an error if the repository cannot be discovered or worktree metadata is unreadable.
#[allow(clippy::too_many_lines)]
pub fn list(cwd: &Path, args: &[OsString]) -> Result<i32> {
    let mut porcelain = false;
    let mut nul = false;
    let mut verbose = false;
    let mut expire: Option<Duration> = None;
    let mut after_barrier = false;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let bytes = arg.as_bytes();
        if !after_barrier && bytes == b"--" {
            after_barrier = true;
            i += 1;
            continue;
        }
        if !after_barrier && (bytes == b"-h" || long_option(arg, "--help")) {
            let mut out = std::io::stdout().lock();
            writeln!(
                out,
                "usage: git2 worktree list [-v | --porcelain [-z]] [--expire <time>]"
            )?;
            return Ok(0);
        }
        if !after_barrier && long_option(arg, "--porcelain") {
            porcelain = true;
            i += 1;
            continue;
        }
        if !after_barrier && short_option(arg, b'z') {
            nul = true;
            i += 1;
            continue;
        }
        if !after_barrier && (short_option(arg, b'v') || long_option(arg, "--verbose")) {
            verbose = true;
            i += 1;
            continue;
        }
        if !after_barrier && long_option_takes_next(arg, "--expire") {
            let value = args
                .get(i + 1)
                .ok_or_else(|| Error::UnsupportedRepository("--expire requires a value".into()))?;
            expire = Some(parse_expire_duration(value)?);
            i += 2;
            continue;
        }
        if !after_barrier && let Some(value) = bytes.strip_prefix(b"--expire=") {
            expire = Some(parse_expire_duration(OsStr::from_bytes(value))?);
            i += 1;
            continue;
        }
        if !after_barrier && bytes.starts_with(b"-") && bytes.len() > 1 {
            return Err(Error::UnsupportedRepository(format!(
                "unsupported `worktree list` option: {}",
                arg.to_string_lossy()
            )));
        }
        return Err(Error::UnsupportedRepository(format!(
            "unexpected `worktree list` argument: {}",
            arg.to_string_lossy()
        )));
    }
    if nul && !porcelain {
        return Err(Error::UnsupportedRepository(
            "`-z` requires `--porcelain` in `worktree list`".to_owned(),
        ));
    }

    let layout = discover_layout_allowing_bare(cwd)?;
    let infos = collect_worktrees(&layout, expire)?;
    let mut out = std::io::stdout().lock();

    if porcelain {
        let sep = if nul { b"\0" } else { b"\n" };
        for wt in &infos {
            out.write_all(b"worktree ")?;
            out.write_all(wt.path.as_os_str().as_bytes())?;
            out.write_all(sep)?;
            if wt.is_bare {
                out.write_all(b"bare")?;
                out.write_all(sep)?;
            } else {
                out.write_all(b"HEAD ")?;
                let oid = wt
                    .head_oid
                    .map_or_else(|| layout.format.zero().to_hex(), GitOid::to_hex);
                out.write_all(oid.as_bytes())?;
                out.write_all(sep)?;
                if let Some(branch) = &wt.branch {
                    out.write_all(b"branch ")?;
                    out.write_all(branch.as_slice())?;
                    out.write_all(sep)?;
                } else {
                    out.write_all(b"detached")?;
                    out.write_all(sep)?;
                }
            }
            if let Some(reason) = &wt.locked {
                if reason.is_empty() {
                    out.write_all(b"locked")?;
                } else {
                    out.write_all(b"locked ")?;
                    out.write_all(reason.as_slice())?;
                }
                out.write_all(sep)?;
            }
            if let Some(reason) = &wt.prunable {
                out.write_all(b"prunable ")?;
                out.write_all(reason.as_bytes())?;
                out.write_all(sep)?;
            }
            out.write_all(sep)?;
        }
        out.flush()?;
        return Ok(0);
    }

    let max_path_len = infos
        .iter()
        .map(|wt| wt.path.as_os_str().as_bytes().len())
        .max()
        .unwrap_or(0);

    for wt in &infos {
        let path_bytes = wt.path.as_os_str().as_bytes();
        out.write_all(path_bytes)?;
        let pad = max_path_len.saturating_sub(path_bytes.len()) + 1;
        for _ in 0..pad {
            out.write_all(b" ")?;
        }
        if wt.is_bare {
            out.write_all(b"(bare)")?;
        } else if let Some(oid) = wt.head_oid {
            let hex = oid.to_hex();
            out.write_all(&hex.as_bytes()[..7])?;
            out.write_all(b" ")?;
            if let Some(branch) = &wt.branch {
                let short = branch
                    .strip_prefix(b"refs/heads/")
                    .unwrap_or(branch.as_slice());
                out.write_all(b"[")?;
                out.write_all(short)?;
                out.write_all(b"]")?;
            } else {
                out.write_all(b"(detached HEAD)")?;
            }
        } else {
            let zero = layout.format.zero().to_hex();
            out.write_all(&zero.as_bytes()[..7])?;
            out.write_all(b" ")?;
            if let Some(branch) = &wt.branch {
                let short = branch
                    .strip_prefix(b"refs/heads/")
                    .unwrap_or(branch.as_slice());
                out.write_all(b"[")?;
                out.write_all(short)?;
                out.write_all(b"]")?;
            } else {
                out.write_all(b"(error)")?;
            }
        }

        if verbose {
            out.write_all(b"\n")?;
            if let Some(reason) = &wt.locked {
                if reason.is_empty() {
                    out.write_all(b"\tlocked\n")?;
                } else {
                    out.write_all(b"\tlocked: ")?;
                    out.write_all(reason.as_slice())?;
                    out.write_all(b"\n")?;
                }
            }
            if let Some(reason) = &wt.prunable {
                out.write_all(b"\tprunable: ")?;
                out.write_all(reason.as_bytes())?;
                out.write_all(b"\n")?;
            }
        } else {
            if wt.locked.is_some() {
                out.write_all(b" locked")?;
            }
            if wt.prunable.is_some() {
                out.write_all(b" prunable")?;
            }
            out.write_all(b"\n")?;
        }
    }
    out.flush()?;
    Ok(0)
}

/// Lock a linked worktree so it cannot be pruned or removed without `-f -f`.
///
/// # Errors
///
/// Returns an error if the target is the main worktree, does not exist, or is already locked.
pub fn lock(cwd: &Path, args: &[OsString]) -> Result<i32> {
    let mut reason: Option<OsString> = None;
    let mut worktree: Option<OsString> = None;
    let mut after_barrier = false;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let bytes = arg.as_bytes();
        if !after_barrier && bytes == b"--" {
            after_barrier = true;
            i += 1;
            continue;
        }
        if !after_barrier && (bytes == b"-h" || long_option(arg, "--help")) {
            let mut out = std::io::stdout().lock();
            writeln!(
                out,
                "usage: git2 worktree lock [--reason <string>] <worktree>"
            )?;
            return Ok(0);
        }
        if !after_barrier && long_option_takes_next(arg, "--reason") {
            let value = args
                .get(i + 1)
                .ok_or_else(|| Error::UnsupportedRepository("--reason requires a value".into()))?;
            reason = Some(value.clone());
            i += 2;
            continue;
        }
        if !after_barrier && let Some(value) = bytes.strip_prefix(b"--reason=") {
            reason = Some(OsString::from_vec(value.to_vec()));
            i += 1;
            continue;
        }
        if !after_barrier && bytes.starts_with(b"-") && bytes.len() > 1 {
            return Err(Error::UnsupportedRepository(format!(
                "unsupported `worktree lock` option: {}",
                arg.to_string_lossy()
            )));
        }
        if worktree.is_some() {
            return Err(Error::UnsupportedRepository(
                "`worktree lock` accepts a single worktree path".to_owned(),
            ));
        }
        worktree = Some(arg.clone());
        i += 1;
    }
    let raw_target = worktree
        .ok_or_else(|| Error::UnsupportedRepository("worktree lock requires a path".to_owned()))?;
    let layout = discover_layout_allowing_bare(cwd)?;
    let target = absolute_target(cwd, &raw_target);
    let target_canon = fs::canonicalize(&target).ok();
    if is_main_worktree(&layout, &target, target_canon.as_deref())? {
        return Err(Error::UnsupportedRepository(
            "cannot lock the main working tree".to_owned(),
        ));
    }
    let Some((_id, admin)) = find_admin(&layout.common_dir, &target, target_canon.as_deref())?
    else {
        return Err(Error::UnsupportedRepository(format!(
            "'{}' is not a working tree",
            raw_target.to_string_lossy()
        )));
    };
    let lock_file = admin.join("locked");
    let mut payload = Vec::new();
    if let Some(reason) = reason
        && !reason.is_empty()
    {
        payload.extend_from_slice(reason.as_bytes());
        payload.push(b'\n');
    }
    let mut file = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&lock_file)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(Error::UnsupportedRepository(format!(
                "'{}' is already locked",
                raw_target.to_string_lossy()
            )));
        }
        Err(error) => return Err(error.into()),
    };
    file.write_all(&payload)?;
    file.sync_all()?;
    Ok(0)
}

/// Unlock a locked linked worktree.
///
/// # Errors
///
/// Returns an error if the target is the main worktree, does not exist, or is not locked.
pub fn unlock(cwd: &Path, args: &[OsString]) -> Result<i32> {
    let mut worktree: Option<OsString> = None;
    let mut after_barrier = false;
    for arg in args {
        let bytes = arg.as_bytes();
        if !after_barrier && bytes == b"--" {
            after_barrier = true;
            continue;
        }
        if !after_barrier && (bytes == b"-h" || long_option(arg, "--help")) {
            let mut out = std::io::stdout().lock();
            writeln!(out, "usage: git2 worktree unlock <worktree>")?;
            return Ok(0);
        }
        if !after_barrier && bytes.starts_with(b"-") && bytes.len() > 1 {
            return Err(Error::UnsupportedRepository(format!(
                "unsupported `worktree unlock` option: {}",
                arg.to_string_lossy()
            )));
        }
        if worktree.is_some() {
            return Err(Error::UnsupportedRepository(
                "`worktree unlock` accepts a single worktree path".to_owned(),
            ));
        }
        worktree = Some(arg.clone());
    }
    let raw_target = worktree.ok_or_else(|| {
        Error::UnsupportedRepository("worktree unlock requires a path".to_owned())
    })?;
    let layout = discover_layout_allowing_bare(cwd)?;
    let target = absolute_target(cwd, &raw_target);
    let target_canon = fs::canonicalize(&target).ok();
    if is_main_worktree(&layout, &target, target_canon.as_deref())? {
        return Err(Error::UnsupportedRepository(
            "cannot unlock the main working tree".to_owned(),
        ));
    }
    let Some((_id, admin)) = find_admin(&layout.common_dir, &target, target_canon.as_deref())?
    else {
        return Err(Error::UnsupportedRepository(format!(
            "'{}' is not a working tree",
            raw_target.to_string_lossy()
        )));
    };
    let lock_file = admin.join("locked");
    match fs::remove_file(&lock_file) {
        Ok(()) => Ok(0),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err(Error::UnsupportedRepository(format!(
                "'{}' is not locked",
                raw_target.to_string_lossy()
            )))
        }
        Err(error) => Err(error.into()),
    }
}

/// Move a linked worktree to a new location while keeping its admin directory and recovery sidecar intact.
///
/// # Errors
///
/// Returns an error if the source is missing, is the main worktree, is locked without `-f -f`,
/// contains submodules without `-f`, or the destination already exists.
#[allow(clippy::too_many_lines)]
pub fn move_wt(cwd: &Path, args: &[OsString]) -> Result<i32> {
    let mut force_count = 0_u8;
    let mut positionals: Vec<OsString> = Vec::new();
    let mut after_barrier = false;
    for arg in args {
        let bytes = arg.as_bytes();
        if !after_barrier && bytes == b"--" {
            after_barrier = true;
            continue;
        }
        if !after_barrier && (bytes == b"-h" || long_option(arg, "--help")) {
            let mut out = std::io::stdout().lock();
            writeln!(out, "usage: git2 worktree move [-f] <worktree> <new-path>")?;
            return Ok(0);
        }
        if !after_barrier && (short_option(arg, b'f') || long_option(arg, "--force")) {
            force_count = force_count.saturating_add(1);
            continue;
        }
        if !after_barrier && bytes.starts_with(b"-") && bytes.len() > 1 {
            return Err(Error::UnsupportedRepository(format!(
                "unsupported `worktree move` option: {}",
                arg.to_string_lossy()
            )));
        }
        positionals.push(arg.clone());
    }
    if positionals.len() != 2 {
        return Err(Error::UnsupportedRepository(
            "usage: git2 worktree move [-f] <worktree> <new-path>".to_owned(),
        ));
    }

    let layout = discover_layout_allowing_bare(cwd)?;
    let src_raw = &positionals[0];
    let dst_raw = &positionals[1];
    let src = normalize_absolute(&absolute_target(cwd, src_raw));
    let src_canon = fs::canonicalize(&src).map_err(|_| {
        Error::UnsupportedRepository(format!("'{}' does not exist", src_raw.to_string_lossy()))
    })?;
    if is_main_worktree(&layout, &src, Some(&src_canon))? {
        return Err(Error::UnsupportedRepository(
            "cannot move the main working tree".to_owned(),
        ));
    }
    let Some((_id, admin)) = find_admin(&layout.common_dir, &src, Some(&src_canon))? else {
        return Err(Error::UnsupportedRepository(format!(
            "'{}' is not a working tree",
            src_raw.to_string_lossy()
        )));
    };
    if admin.join("locked").exists() && force_count < 2 {
        return Err(Error::UnsupportedRepository(format!(
            "cannot move a locked working tree; use `-f -f` to override: {}",
            src_raw.to_string_lossy()
        )));
    }
    validate_worktree_backlink(&src_canon, &admin)?;
    if force_count == 0 && worktree_has_submodules(&admin, layout.format)? {
        return Err(Error::UnsupportedRepository(format!(
            "working tree '{}' contains initialized submodules; pass `--force` to move it",
            src_raw.to_string_lossy()
        )));
    }

    let mut dst = normalize_absolute(&absolute_target(cwd, dst_raw));
    if let Ok(meta) = fs::symlink_metadata(&dst) {
        if meta.is_dir() {
            let leaf = src_canon.file_name().ok_or_else(|| {
                Error::UnsupportedRepository("source worktree has no directory name".to_owned())
            })?;
            dst = dst.join(leaf);
            if fs::symlink_metadata(&dst).is_ok() {
                return Err(Error::UnsupportedRepository(format!(
                    "destination '{}' already exists",
                    dst.display()
                )));
            }
        } else {
            return Err(Error::UnsupportedRepository(format!(
                "destination '{}' already exists",
                dst.display()
            )));
        }
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    let dst_parent_canon = fs::canonicalize(dst.parent().unwrap_or_else(|| Path::new("/")))?;
    let dst_leaf = dst.file_name().ok_or_else(|| {
        Error::UnsupportedRepository("destination worktree has no directory name".to_owned())
    })?;
    let dst_canon = dst_parent_canon.join(dst_leaf);

    fs::rename(&src_canon, &dst_canon)?;

    let use_relative = worktree_use_relative_paths(&layout.common_dir, None);
    let admin_canon = fs::canonicalize(&admin)?;
    let admin_root = CheckedRoot::open(&admin_canon)?;

    let gitdir_target = dst_canon.join(".git");
    let gitdir_content = if use_relative {
        let rel = relative_path(&admin_canon, &gitdir_target);
        [rel.as_os_str().as_bytes(), b"\n"].concat()
    } else {
        [gitdir_target.as_os_str().as_bytes(), b"\n"].concat()
    };
    let wt_dot_git_content = if use_relative {
        let rel = relative_path(&dst_canon, &admin_canon);
        [b"gitdir: ".as_slice(), rel.as_os_str().as_bytes(), b"\n"].concat()
    } else {
        [
            b"gitdir: ".as_slice(),
            admin_canon.as_os_str().as_bytes(),
            b"\n",
        ]
        .concat()
    };
    let temp_a = next_temp_name("wt-move-gitdir");
    admin_root.write_new_file_atomic(b"gitdir", &gitdir_content, &temp_a)?;
    write_dot_git_file_atomic(&dst_canon, &wt_dot_git_content)?;
    Ok(0)
}

/// Create a linked worktree natively, then adopt it if `adopt` is true.
///
/// The current worktree's pre- and post-command views are captured through `pending/delegated`, so
/// a branch created by `-b`/`-B` or DWIM is undoable from the worktree that ran the command.
///
/// # Errors
///
/// Returns an error if the current repository is not adopted, a pending transaction exists, the
/// arguments or target path are invalid, or automatic adoption fails.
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
    let before_paths = list_worktree_paths_in(&repo.layout())?;

    let mut command_args = vec![OsString::from("worktree"), OsString::from("add")];
    command_args.extend(args.iter().cloned());
    let command = format_delegated_argv("worktree", &command_args);
    let created = worktree_add_created_path(cwd, args, &repo)?;
    let existing_admins = existing_worktree_admin_ids(repo.common_dir())?;
    let child_cwd = cwd.to_path_buf();
    let owned_args = args.to_vec();
    let repo_workdir = repo.workdir().to_path_buf();
    let delegated = transaction::run_delegated_with_hook_and_admins(
        &repo,
        command,
        false,
        created,
        existing_admins,
        hook,
        move || {
            let live_repo = LocalRepository::discover(&repo_workdir)?;
            match execute_native_add(&live_repo, &child_cwd, &owned_args) {
                Ok(()) => Ok(DelegatedExit::Success),
                Err(error) => Ok(DelegatedExit::Failed(error.to_string())),
            }
        },
    )?;

    let after_paths = list_worktree_paths_in(&repo.layout())?;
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

/// Archive the target sidecar, then natively remove the linked worktree.
///
/// The `notice` callback runs after each archive is durably published and before removal starts,
/// so callers can print the restore command even if removal fails.
///
/// # Errors
///
/// Returns an error before any deletion when the target is the current or main worktree, is locked
/// without `-f -f`, is dirty without `-f`, its sidecar has a pending transaction, or archiving
/// fails.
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
    let target = normalize_absolute(&absolute_target(cwd, worktree));
    let target_canon = fs::canonicalize(&target).ok();
    if target_canon.as_deref() == Some(current.as_path()) {
        return Err(Error::UnsupportedRepository(
            "refusing to remove the current worktree; run this command from another worktree"
                .to_owned(),
        ));
    }
    let layout = discover_layout_allowing_bare(cwd)?;
    if is_main_worktree(&layout, &target, target_canon.as_deref())? {
        return Err(Error::UnsupportedRepository(
            "cannot remove the main working tree".to_owned(),
        ));
    }
    let Some((id, admin)) = find_admin(repo.common_dir(), &target, target_canon.as_deref())? else {
        return Err(Error::UnsupportedRepository(format!(
            "'{}' is not a working tree",
            worktree.to_string_lossy()
        )));
    };
    validate_removable_worktree(&admin, target_canon.as_deref(), options, worktree, &id)?;

    let mut archives = Vec::new();
    if let Some(archive) =
        archive_sidecar(repo.common_dir(), &id, &admin, options.discard_recovery)?
    {
        notice(&archive);
        archives.push(archive);
    }

    let mut command_args = vec![OsString::from("worktree"), OsString::from("remove")];
    if options.force {
        command_args.push(OsString::from("--force"));
    }
    if options.force_locked {
        command_args.push(OsString::from("--force"));
    }
    command_args.push(OsString::from("--"));
    command_args.push(worktree.to_os_string());
    let command = format_delegated_argv("worktree", &command_args);
    let common_dir = repo.common_dir().to_path_buf();
    let wt_dir = target_canon.unwrap_or(target);
    let delegated =
        transaction::run_delegated_with_hook(&repo, command, false, Vec::new(), hook, move || {
            match execute_native_remove(&common_dir, &id, &wt_dir) {
                Ok(()) => Ok(DelegatedExit::Success),
                Err(error) => Ok(DelegatedExit::Failed(error.to_string())),
            }
        })?;

    Ok(RemoveOutcome {
        operation_id: delegated.operation_id,
        before_view: delegated.before_view,
        after_view: delegated.after_view,
        archives,
    })
}

/// Archive sidecars for stale worktree admin directories, then natively prune them.
///
/// # Errors
///
/// Returns an error before pruning if a target sidecar has a pending transaction or archiving
/// fails.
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
    let parsed = parse_prune_args(args)?;

    let candidates = find_prunable_worktrees(repo.common_dir(), parsed.expire)?;
    if parsed.dry_run {
        // A dry run removes nothing, so it must not export sidecar archives or open the journal.
        if parsed.verbose {
            let mut err = std::io::stderr().lock();
            for item in &candidates {
                writeln!(
                    err,
                    "Removing worktrees/{}: {}",
                    item.id.to_string_lossy(),
                    item.reason
                )?;
            }
        }
        let view = RecoveryStore::open(repo.git_dir())?.current_view()?;
        return Ok(PruneOutcome {
            operation_id: None,
            before_view: view,
            after_view: view,
            archives: Vec::new(),
        });
    }

    let mut archives = Vec::new();
    for item in &candidates {
        let admin = repo.common_dir().join("worktrees").join(&item.id);
        if let Some(archive) = archive_sidecar(
            repo.common_dir(),
            &item.id,
            &admin,
            options.discard_recovery,
        )? {
            notice(&archive);
            archives.push(archive);
        }
    }

    let mut command_args = vec![OsString::from("worktree"), OsString::from("prune")];
    command_args.extend(args.iter().cloned());
    let command = format_delegated_argv("worktree", &command_args);
    let common_dir = repo.common_dir().to_path_buf();
    let verbose = parsed.verbose;
    let delegated =
        transaction::run_delegated_with_hook(&repo, command, false, Vec::new(), hook, move || {
            match execute_native_prune(&common_dir, &candidates, verbose) {
                Ok(()) => Ok(DelegatedExit::Success),
                Err(error) => Ok(DelegatedExit::Failed(error.to_string())),
            }
        })?;

    Ok(PruneOutcome {
        operation_id: delegated.operation_id,
        before_view: delegated.before_view,
        after_view: delegated.after_view,
        archives,
    })
}

/// Checkout `commit_oid` into `workdir`, populating working files and `<git_dir>/index` natively.
#[allow(clippy::too_many_lines)]
pub(crate) fn checkout_commit_into_worktree(
    workdir: &Path,
    git_dir: &Path,
    common_dir: &Path,
    format: ObjectFormat,
    commit_oid: GitOid,
) -> Result<()> {
    let objects = ObjectStore::open(common_dir)?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let commit_obj = reader.read_expected(commit_oid, ObjectKind::Commit)?;
    let tree_oid = Commit::parse(&commit_obj)?.tree;

    let mut entries = BTreeMap::new();
    let mut gitlinks = BTreeMap::new();
    reset::flatten_tree(&mut reader, tree_oid, b"", &mut entries, &mut gitlinks)?;

    let root = CheckedRoot::open(workdir)?;
    let discovered = LocalRepository::discover_allowing_in_progress(workdir).ok();
    let mut initial_state = gix::index::State::new(format.to_gix());
    for (path, (kind, oid)) in &entries {
        let mode = match kind {
            FileKind::Regular => Mode::FILE,
            FileKind::Executable => Mode::FILE_EXECUTABLE,
            FileKind::Symlink => Mode::SYMLINK,
        };
        let gix_oid = gix::ObjectId::from_bytes_or_panic(oid.as_slice());
        initial_state.dangerously_push_entry(
            Stat::default(),
            gix_oid,
            Flags::empty(),
            mode,
            path.as_bstr(),
        );
    }
    let mut smudge = discovered
        .as_ref()
        .map(|repo| RepoFilter::new_smudge(repo, &initial_state))
        .transpose()?;

    for (path, (kind, oid)) in &entries {
        checked_split(path.as_slice())?;
        let blob = reader.read_expected(*oid, ObjectKind::Blob)?;
        let worktree_bytes = if *kind == FileKind::Symlink {
            blob
        } else if let Some(filter) = smudge.as_mut() {
            filter.convert_to_worktree(path.as_slice(), &blob, MAX_OBJECT_BYTES)?
        } else {
            blob
        };
        let temp = next_temp_name("wt-checkout");
        root.write_entry_atomic(path.as_slice(), *kind, &worktree_bytes, &temp)?;
    }

    for path in gitlinks.keys() {
        checked_split(path.as_slice())?;
        root.ensure_dir(path.as_slice())?;
    }

    let empty_skip = BTreeSet::new();
    let index_bytes = match discovered.as_ref() {
        Some(repo) => reset::build_written_index_bytes(
            repo,
            &entries,
            &gitlinks,
            &empty_skip,
            Some(tree_oid),
        )?,
        None => reset::build_index_bytes(&entries, &gitlinks, &empty_skip, format)?,
    };

    let meta_root = CheckedRoot::open(git_dir)?;
    let temp = next_temp_name("wt-index");
    meta_root.write_new_file_atomic(b"index", &index_bytes, &temp)?;
    Ok(())
}

struct WorktreeInfo {
    path: PathBuf,
    head_oid: Option<GitOid>,
    branch: Option<BString>,
    is_bare: bool,
    locked: Option<BString>,
    prunable: Option<String>,
}

struct DiscoveredLayout {
    common_dir: PathBuf,
    is_bare: bool,
    format: ObjectFormat,
    ref_storage: RefStorage,
}

fn discover_layout_allowing_bare(cwd: &Path) -> Result<DiscoveredLayout> {
    if let Ok(repo) = LocalRepository::discover_read_only(cwd) {
        let common_dir = repo.common_dir().to_path_buf();
        return Ok(DiscoveredLayout {
            ref_storage: ref_storage_from_config(&common_dir)?,
            common_dir,
            is_bare: false,
            format: repo.object_format(),
        });
    }
    let gix_repo = crate::repository::discover_gix(cwd)?;
    let common_dir = fs::canonicalize(gix_repo.common_dir())?;
    let format = ObjectFormat::from_gix(gix_repo.object_hash())?;
    let ref_storage = ref_storage_from_config(&common_dir)?;
    let is_bare = gix_repo.is_bare();
    Ok(DiscoveredLayout {
        common_dir,
        is_bare,
        format,
        ref_storage,
    })
}

#[allow(clippy::unnecessary_wraps)]
fn is_main_worktree(
    layout: &DiscoveredLayout,
    target: &Path,
    target_canon: Option<&Path>,
) -> Result<bool> {
    if layout.is_bare {
        return Ok(false);
    }
    let Some(main_root) = layout.common_dir.parent() else {
        return Ok(false);
    };
    let main_canon = fs::canonicalize(main_root).unwrap_or_else(|_| main_root.to_path_buf());
    Ok(match target_canon {
        Some(canon) => canon == main_canon,
        None => target == main_canon,
    })
}

fn collect_worktrees(
    layout: &DiscoveredLayout,
    expire: Option<Duration>,
) -> Result<Vec<WorktreeInfo>> {
    let mut infos = Vec::new();
    let main_path = if layout.is_bare {
        layout.common_dir.clone()
    } else {
        let root = layout.common_dir.parent().unwrap_or(&layout.common_dir);
        fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
    };
    let (main_head, main_branch) = read_worktree_head_state(
        &layout.common_dir,
        &layout.common_dir,
        layout.ref_storage,
        layout.format,
    )?;
    infos.push(WorktreeInfo {
        path: main_path,
        head_oid: main_head,
        branch: main_branch,
        is_bare: layout.is_bare,
        locked: None,
        prunable: None,
    });

    let worktrees_dir = layout.common_dir.join("worktrees");
    let mut ids = Vec::new();
    if let Ok(entries) = fs::read_dir(&worktrees_dir) {
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                ids.push(entry.file_name());
            }
        }
    }
    ids.sort();

    for id in ids {
        let admin = worktrees_dir.join(&id);
        let locked = read_locked_reason(&admin)?;
        let wt_path =
            admin_worktree_path(&admin).map_or_else(|| admin.clone(), |p| normalize_absolute(&p));
        let prunable = check_prunable_reason(&admin, expire)?;
        let (head_oid, branch) = read_worktree_head_state(
            &admin,
            &layout.common_dir,
            layout.ref_storage,
            layout.format,
        )?;
        infos.push(WorktreeInfo {
            path: wt_path,
            head_oid,
            branch,
            is_bare: false,
            locked,
            prunable,
        });
    }
    Ok(infos)
}

fn list_worktree_paths_in(layout: &GitLayout) -> Result<Vec<PathBuf>> {
    let common_dir = layout.common_dir();
    let mut paths = Vec::new();
    if let Some(main) = common_dir.parent() {
        paths.push(fs::canonicalize(main).unwrap_or_else(|_| main.to_path_buf()));
    }
    let worktrees_dir = common_dir.join("worktrees");
    let mut ids = Vec::new();
    if let Ok(entries) = fs::read_dir(&worktrees_dir) {
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                ids.push(entry.file_name());
            }
        }
    }
    ids.sort();
    for id in ids {
        let admin = worktrees_dir.join(&id);
        if let Some(wt) = admin_worktree_path(&admin) {
            paths.push(fs::canonicalize(&wt).unwrap_or(wt));
        }
    }
    Ok(paths)
}

fn read_locked_reason(admin: &Path) -> Result<Option<BString>> {
    let path = admin.join("locked");
    match fs::read(&path) {
        Ok(bytes) => {
            let trimmed = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
            let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
            Ok(Some(BString::from(trimmed.to_vec())))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn read_worktree_head_state(
    git_dir: &Path,
    common_dir: &Path,
    ref_storage: RefStorage,
    format: ObjectFormat,
) -> Result<(Option<GitOid>, Option<BString>)> {
    let head_bytes = match ref_storage {
        RefStorage::Files => match fs::read(git_dir.join("HEAD")) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok((None, None)),
            Err(error) => return Err(error.into()),
        },
        RefStorage::Reftable => {
            let stack = reftable::read_stack_scoped(git_dir, common_dir)?;
            let Some(head_val) = stack.refs.get(b"HEAD".as_slice()) else {
                return Ok((None, None));
            };
            match head_val {
                RefValue::Symref(target) => {
                    let oid = resolve_symref_in_stack(&stack, target.as_slice());
                    return Ok((oid, Some(target.clone())));
                }
                RefValue::Oid { oid, .. } => return Ok((Some(*oid), None)),
            }
        }
    };
    let trimmed = reset::trim_newline(&head_bytes);
    if let Some(target) = trimmed.strip_prefix(b"ref: ") {
        let oid = resolve_files_ref_oid(git_dir, common_dir, target, format)?;
        return Ok((oid, Some(BString::from(target.to_vec()))));
    }
    Ok((GitOid::from_hex(trimmed).ok(), None))
}

fn resolve_symref_in_stack<'a>(
    stack: &'a reftable::RefStack,
    mut target: &'a [u8],
) -> Option<GitOid> {
    for _ in 0..8 {
        match stack.refs.get(target)? {
            RefValue::Oid { oid, .. } => return Some(*oid),
            RefValue::Symref(next) => target = next.as_slice(),
        }
    }
    None
}

fn resolve_files_ref_oid(
    git_dir: &Path,
    common_dir: &Path,
    initial_target: &[u8],
    format: ObjectFormat,
) -> Result<Option<GitOid>> {
    let mut target = initial_target.to_vec();
    for _ in 0..8 {
        if checked_split(&target).is_err() {
            return Ok(None);
        }
        let dirs = if crate::paths::metadata_is_shared(&target) {
            [common_dir, common_dir]
        } else {
            [git_dir, common_dir]
        };
        let mut found = None;
        for dir in dirs {
            let candidate = dir.join(OsStr::from_bytes(&target));
            match fs::read(&candidate) {
                Ok(bytes) => {
                    found = Some(bytes);
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        if let Some(bytes) = found {
            let trimmed = reset::trim_newline(&bytes);
            if let Some(next) = trimmed.strip_prefix(b"ref: ") {
                target = next.to_vec();
                continue;
            }
            return Ok(GitOid::from_hex(trimmed).ok());
        }
        let common_root = CheckedRoot::open(common_dir)?;
        return reset::resolve_packed_ref_oid(&common_root, &target, format);
    }
    Ok(None)
}

#[allow(clippy::struct_excessive_bools)]
struct ParsedWorktreeAdd {
    new_branch: Option<(OsString, bool)>,
    commitish: Option<OsString>,
    detach: bool,
    orphan: bool,
    force_count: u8,
    checkout: bool,
    lock: bool,
    reason: Option<OsString>,
    quiet: bool,
    relative_paths: Option<bool>,
    path: OsString,
}

#[allow(clippy::too_many_lines)]
fn parse_worktree_add(args: &[OsString]) -> Result<ParsedWorktreeAdd> {
    let mut new_branch: Option<(OsString, bool)> = None;
    let mut detach = false;
    let mut orphan = false;
    let mut force_count = 0_u8;
    let mut checkout = true;
    let mut lock = false;
    let mut reason: Option<OsString> = None;
    let mut quiet = false;
    let mut relative_paths: Option<bool> = None;
    let mut positionals: Vec<OsString> = Vec::new();
    let mut after_barrier = false;
    let mut i = 0;

    while i < args.len() {
        let arg = &args[i];
        let bytes = arg.as_bytes();
        if !after_barrier && bytes == b"--" {
            after_barrier = true;
            i += 1;
            continue;
        }
        if !after_barrier && bytes.starts_with(b"--") {
            if long_option(arg, "--detach") {
                detach = true;
            } else if long_option(arg, "--orphan") {
                orphan = true;
            } else if long_option(arg, "--force") {
                force_count = force_count.saturating_add(1);
            } else if long_option(arg, "--checkout") {
                checkout = true;
            } else if long_option(arg, "--no-checkout") {
                checkout = false;
            } else if long_option(arg, "--lock") {
                lock = true;
            } else if long_option(arg, "--quiet") {
                quiet = true;
            } else if long_option(arg, "--relative-paths") {
                relative_paths = Some(true);
            } else if long_option(arg, "--no-relative-paths") {
                relative_paths = Some(false);
            } else if long_option(arg, "--track")
                || long_option(arg, "--no-track")
                || long_option(arg, "--guess-remote")
                || long_option(arg, "--no-guess-remote")
            {
                // Accepted for Git CLI parity.
            } else if long_option_takes_next(arg, "--reason") {
                let value = args.get(i + 1).ok_or_else(|| {
                    Error::UnsupportedRepository("--reason requires a value".into())
                })?;
                reason = Some(value.clone());
                i += 2;
                continue;
            } else if let Some(value) = bytes.strip_prefix(b"--reason=") {
                reason = Some(OsString::from_vec(value.to_vec()));
            } else {
                return Err(Error::UnsupportedRepository(format!(
                    "unsupported `worktree add` option: {}",
                    arg.to_string_lossy()
                )));
            }
            i += 1;
            continue;
        }
        if !after_barrier && bytes.starts_with(b"-") && bytes.len() > 1 {
            if short_option_takes_next(arg, b'b') || short_option_takes_next(arg, b'B') {
                let force_b = short_option_takes_next(arg, b'B');
                let value = args.get(i + 1).ok_or_else(|| {
                    Error::UnsupportedRepository("-b/-B requires a branch".into())
                })?;
                new_branch = Some((value.clone(), force_b));
                i += 2;
                continue;
            }
            if let Some(rest) = bytes.strip_prefix(b"-b").filter(|v| !v.is_empty()) {
                new_branch = Some((OsString::from_vec(rest.to_vec()), false));
                i += 1;
                continue;
            }
            if let Some(rest) = bytes.strip_prefix(b"-B").filter(|v| !v.is_empty()) {
                new_branch = Some((OsString::from_vec(rest.to_vec()), true));
                i += 1;
                continue;
            }
            for &ch in &bytes[1..] {
                match ch {
                    b'd' => detach = true,
                    b'f' => force_count = force_count.saturating_add(1),
                    b'q' => quiet = true,
                    _ => {
                        return Err(Error::UnsupportedRepository(format!(
                            "unsupported `worktree add` option: {}",
                            arg.to_string_lossy()
                        )));
                    }
                }
            }
            i += 1;
            continue;
        }
        positionals.push(arg.clone());
        i += 1;
    }

    let path = positionals
        .first()
        .cloned()
        .ok_or_else(|| Error::UnsupportedRepository("worktree add requires a path".to_owned()))?;
    if positionals.len() > 2 {
        return Err(Error::UnsupportedRepository(
            "worktree add accepts at most <path> [<commit-ish>]".to_owned(),
        ));
    }
    let commitish = positionals.get(1).cloned();
    if reason.is_some() && !lock {
        return Err(Error::UnsupportedRepository(
            "--reason requires --lock".to_owned(),
        ));
    }
    if detach && new_branch.is_some() {
        return Err(Error::UnsupportedRepository(
            "--detach cannot be combined with -b/-B".to_owned(),
        ));
    }
    if detach && orphan {
        return Err(Error::UnsupportedRepository(
            "--detach cannot be combined with --orphan".to_owned(),
        ));
    }

    Ok(ParsedWorktreeAdd {
        new_branch,
        commitish,
        detach,
        orphan,
        force_count,
        checkout,
        lock,
        reason,
        quiet,
        relative_paths,
        path,
    })
}

#[allow(clippy::too_many_lines)]
fn execute_native_add(repo: &LocalRepository, cwd: &Path, args: &[OsString]) -> Result<()> {
    let parsed = parse_worktree_add(args)?;
    let raw_wt = absolute_target(cwd, &parsed.path);
    let wt_path = normalize_absolute(&raw_wt);

    let wt_preexisted = match fs::symlink_metadata(&wt_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(Error::UnsupportedRepository(format!(
                    "'{}' already exists and is not an empty directory",
                    wt_path.display()
                )));
            }
            if fs::read_dir(&wt_path)?.next().is_some() {
                return Err(Error::UnsupportedRepository(format!(
                    "'{}' already exists",
                    wt_path.display()
                )));
            }
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };

    let live_view = repo.live_ref_view()?;
    let existing_refs = refs::collect_view_ref_names(&live_view)?;
    let other_heads =
        checked_out_branches(repo.common_dir(), repo.ref_storage(), repo.object_format())?;

    let mut branch_to_create: Option<(BString, GitOid, bool)> = None;
    let head_target: BString;
    let mut checkout_commit: Option<GitOid> = None;
    let status_msg: String;

    if parsed.orphan {
        let branch_name = match &parsed.new_branch {
            Some((name, _)) => os_to_utf8_branch(name)?,
            None => path_leaf_branch_name(&wt_path)?,
        };
        let full_ref = refs::validate_short_ref_name("branch", &branch_name, "refs/heads/")?;
        let force_b = parsed.new_branch.as_ref().is_some_and(|(_, f)| *f);
        if !force_b && existing_refs.contains(&full_ref) {
            return Err(Error::UnsupportedRepository(format!(
                "a branch named '{branch_name}' already exists"
            )));
        }
        refs::check_ref_df_conflict(&existing_refs, full_ref.as_slice(), None)?;
        head_target = BString::from([b"ref: ".as_slice(), full_ref.as_slice(), b"\n"].concat());
        status_msg = format!("Preparing worktree (new branch '{branch_name}')");
    } else if parsed.detach {
        let rev = match &parsed.commitish {
            Some(c) => c.to_str().ok_or_else(|| {
                Error::UnsupportedRepository("revision must be valid UTF-8".to_owned())
            })?,
            None => "HEAD",
        };
        let oid = refs::resolve_revision_oid(repo, rev, true)?;
        head_target = BString::from(format!("{oid}\n"));
        checkout_commit = Some(oid);
        let short = &oid.to_hex()[..7];
        status_msg = format!("Preparing worktree (detached HEAD {short})");
    } else if let Some((branch_os, force_b)) = &parsed.new_branch {
        let branch_name = os_to_utf8_branch(branch_os)?;
        let full_ref = refs::validate_short_ref_name("branch", &branch_name, "refs/heads/")?;
        let rev = match &parsed.commitish {
            Some(c) => c.to_str().ok_or_else(|| {
                Error::UnsupportedRepository("revision must be valid UTF-8".to_owned())
            })?,
            None => "HEAD",
        };
        let oid = refs::resolve_revision_oid(repo, rev, true)?;
        let exists = existing_refs.contains(&full_ref);
        if exists && !*force_b {
            return Err(Error::UnsupportedRepository(format!(
                "a branch named '{branch_name}' already exists"
            )));
        }
        if exists && parsed.force_count == 0 && other_heads.contains(&full_ref) {
            return Err(Error::UnsupportedRepository(format!(
                "'{branch_name}' is already used by another worktree"
            )));
        }
        refs::check_ref_df_conflict(&existing_refs, full_ref.as_slice(), None)?;
        branch_to_create = Some((full_ref.clone(), oid, exists));
        head_target = BString::from([b"ref: ".as_slice(), full_ref.as_slice(), b"\n"].concat());
        checkout_commit = Some(oid);
        status_msg = format!("Preparing worktree (new branch '{branch_name}')");
    } else if let Some(commitish_os) = &parsed.commitish {
        let rev = commitish_os.to_str().ok_or_else(|| {
            Error::UnsupportedRepository("revision must be valid UTF-8".to_owned())
        })?;
        let candidate_ref = BString::from(format!("refs/heads/{rev}"));
        let lookup = refs::lookup_ref_in_view(&live_view, candidate_ref.as_slice())?;
        if let Some(oid) = lookup.resolved_oid {
            if parsed.force_count == 0 && other_heads.contains(&candidate_ref) {
                return Err(Error::UnsupportedRepository(format!(
                    "'{rev}' is already used by another worktree"
                )));
            }
            head_target =
                BString::from([b"ref: ".as_slice(), candidate_ref.as_slice(), b"\n"].concat());
            checkout_commit = Some(oid);
            status_msg = format!("Preparing worktree (checking out '{rev}')");
        } else {
            let oid = refs::resolve_revision_oid(repo, rev, true)?;
            head_target = BString::from(format!("{oid}\n"));
            checkout_commit = Some(oid);
            let short = &oid.to_hex()[..7];
            status_msg = format!("Preparing worktree (detached HEAD {short})");
        }
    } else {
        // DWIM: derive branch name from directory basename at HEAD.
        let oid = refs::resolve_revision_oid(repo, "HEAD", true)?;
        let branch_name = path_leaf_branch_name(&wt_path)?;
        let full_ref = refs::validate_short_ref_name("branch", &branch_name, "refs/heads/")?;
        let lookup = refs::lookup_ref_in_view(&live_view, full_ref.as_slice())?;
        if let Some(existing_oid) = lookup.resolved_oid {
            if parsed.force_count == 0 && other_heads.contains(&full_ref) {
                return Err(Error::UnsupportedRepository(format!(
                    "'{branch_name}' is already used by another worktree"
                )));
            }
            head_target = BString::from([b"ref: ".as_slice(), full_ref.as_slice(), b"\n"].concat());
            checkout_commit = Some(existing_oid);
            status_msg = format!("Preparing worktree (checking out '{branch_name}')");
        } else {
            refs::check_ref_df_conflict(&existing_refs, full_ref.as_slice(), None)?;
            branch_to_create = Some((full_ref.clone(), oid, false));
            head_target = BString::from([b"ref: ".as_slice(), full_ref.as_slice(), b"\n"].concat());
            checkout_commit = Some(oid);
            status_msg = format!("Preparing worktree (new branch '{branch_name}')");
        }
    }

    if !wt_preexisted {
        fs::create_dir_all(&wt_path)?;
    }
    let cleanup_wt = |created: bool, path: &Path| {
        if !created {
            let _ = fs::remove_dir_all(path);
        }
    };

    let admin_res = (|| -> Result<PathBuf> {
        let worktrees_dir = repo.common_dir().join("worktrees");
        fs::create_dir_all(&worktrees_dir)?;
        let id = pick_unique_admin_id(&worktrees_dir, &wt_path)?;
        let admin_dir = worktrees_dir.join(&id);
        fs::create_dir(&admin_dir)?;
        Ok(admin_dir)
    })();
    let admin_dir = match admin_res {
        Ok(dir) => dir,
        Err(error) => {
            cleanup_wt(wt_preexisted, &wt_path);
            return Err(error);
        }
    };

    let populate_res = (|| -> Result<()> {
        let wt_canon = fs::canonicalize(&wt_path)?;
        let admin_canon = fs::canonicalize(&admin_dir)?;
        let admin_root = CheckedRoot::open(&admin_canon)?;
        let use_relative = worktree_use_relative_paths(repo.common_dir(), parsed.relative_paths);

        admin_root.write_new_file_atomic(b"commondir", b"../..\n", &next_temp_name("wt-common"))?;
        let gitdir_bytes = if use_relative {
            let rel = relative_path(&admin_canon, &wt_canon.join(".git"));
            [rel.as_os_str().as_bytes(), b"\n"].concat()
        } else {
            [wt_canon.join(".git").as_os_str().as_bytes(), b"\n"].concat()
        };
        admin_root.write_new_file_atomic(b"gitdir", &gitdir_bytes, &next_temp_name("wt-gitdir"))?;

        let dot_git_bytes = if use_relative {
            let rel = relative_path(&wt_canon, &admin_canon);
            [b"gitdir: ".as_slice(), rel.as_os_str().as_bytes(), b"\n"].concat()
        } else {
            [
                b"gitdir: ".as_slice(),
                admin_canon.as_os_str().as_bytes(),
                b"\n",
            ]
            .concat()
        };
        write_dot_git_file_atomic(&wt_canon, &dot_git_bytes)?;

        if parsed.lock {
            let mut lock_bytes = Vec::new();
            if let Some(reason) = &parsed.reason
                && !reason.is_empty()
            {
                lock_bytes.extend_from_slice(reason.as_bytes());
                lock_bytes.push(b'\n');
            }
            admin_root.write_new_file_atomic(b"locked", &lock_bytes, &next_temp_name("wt-lock"))?;
        }

        let committer = reflog::committer(repo)?;
        if let Some((full_ref, oid, _existed)) = &branch_to_create {
            write_common_branch_ref(repo, full_ref.as_slice(), *oid, &committer)?;
        }

        write_worktree_head(
            &admin_canon,
            repo.common_dir(),
            repo.ref_storage(),
            repo.object_format(),
            head_target.as_slice(),
            checkout_commit,
            &committer,
        )?;

        if parsed.checkout
            && let Some(oid) = checkout_commit
        {
            checkout_commit_into_worktree(
                &wt_canon,
                &admin_canon,
                repo.common_dir(),
                repo.object_format(),
                oid,
            )?;
        }
        Ok(())
    })();

    if let Err(error) = populate_res {
        let _ = fs::remove_dir_all(&admin_dir);
        cleanup_wt(wt_preexisted, &wt_path);
        return Err(error);
    }

    if !parsed.quiet {
        eprintln!("{status_msg}");
        if parsed.checkout
            && let Some(oid) = checkout_commit
        {
            let objects = ObjectStore::open(repo.common_dir())?;
            let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
            let subject = commit_subject(&mut reader, oid).unwrap_or_default();
            println!("HEAD is now at {} {}", &oid.to_hex()[..7], subject);
        }
    }
    Ok(())
}

fn write_common_branch_ref(
    repo: &LocalRepository,
    full_ref: &[u8],
    oid: GitOid,
    committer: &crate::object::Signature,
) -> Result<()> {
    let format = repo.object_format();
    let zero = format.zero();
    let msg = BString::from("branch: Created from worktree add");
    match repo.ref_storage() {
        RefStorage::Files => {
            let common_root = CheckedRoot::open(repo.common_dir())?;
            let value = format!("{oid}\n");
            common_root.write_new_file_atomic(
                full_ref,
                value.as_bytes(),
                &next_temp_name("wt-branch"),
            )?;
            let mut log_path = b"logs/".to_vec();
            log_path.extend_from_slice(full_ref);
            let line = reflog::format_line(zero, oid, committer, msg.as_slice())?;
            reflog::apply_append(&common_root, &log_path, line.as_slice(), None, false)?;
        }
        RefStorage::Reftable => {
            let update_index = reftable::next_update_index(repo.common_dir())?;
            let updates = [RefUpdate {
                name: BString::from(full_ref),
                value: Some(RefValue::Oid { oid, peeled: None }),
            }];
            let logs = [LogRecord {
                refname: BString::from(full_ref),
                update_index,
                value: LogValue::Update {
                    old_oid: zero,
                    new_oid: oid,
                    name: committer.name.clone(),
                    email: committer.email.clone(),
                    time: u64::try_from(committer.timestamp.max(0)).unwrap_or(0),
                    tz_offset: committer.timezone_offset_minutes,
                    message: msg,
                },
            }];
            reftable::append_updates(repo.common_dir(), format, &updates, &logs)?;
        }
    }
    Ok(())
}

fn write_worktree_head(
    admin_dir: &Path,
    _common_dir: &Path,
    ref_storage: RefStorage,
    format: ObjectFormat,
    head_bytes: &[u8],
    commit_oid: Option<GitOid>,
    committer: &crate::object::Signature,
) -> Result<()> {
    let admin_root = CheckedRoot::open(admin_dir)?;
    let trimmed = reset::trim_newline(head_bytes);
    match ref_storage {
        RefStorage::Files => {
            admin_root.write_new_file_atomic(b"HEAD", head_bytes, &next_temp_name("wt-head"))?;
            if let Some(oid) = commit_oid {
                let zero = format.zero();
                let line = reflog::format_line(zero, oid, committer, b"worktree: created")?;
                reflog::apply_append(&admin_root, b"logs/HEAD", line.as_slice(), None, false)?;
            }
        }
        RefStorage::Reftable => {
            admin_root.write_new_file_atomic(
                b"HEAD",
                b"ref: refs/heads/.invalid\n",
                &next_temp_name("wt-head"),
            )?;
            admin_root.write_new_file_atomic(
                b"refs/heads",
                b"this repository uses the reftable format\n",
                &next_temp_name("wt-reftable-marker"),
            )?;
            let ref_value = if let Some(target) = trimmed.strip_prefix(b"ref: ") {
                RefValue::Symref(BString::from(target.to_vec()))
            } else {
                let oid = GitOid::from_hex(trimmed)?;
                RefValue::Oid { oid, peeled: None }
            };
            let updates = [RefUpdate {
                name: BString::from(b"HEAD".as_slice()),
                value: Some(ref_value),
            }];
            let logs = if let Some(oid) = commit_oid {
                let zero = format.zero();
                vec![LogRecord {
                    refname: BString::from(b"HEAD".as_slice()),
                    update_index: 1,
                    value: LogValue::Update {
                        old_oid: zero,
                        new_oid: oid,
                        name: committer.name.clone(),
                        email: committer.email.clone(),
                        time: u64::try_from(committer.timestamp.max(0)).unwrap_or(0),
                        tz_offset: committer.timezone_offset_minutes,
                        message: BString::from("worktree: created"),
                    },
                }]
            } else {
                Vec::new()
            };
            reftable::append_updates(admin_dir, format, &updates, &logs)?;
        }
    }
    Ok(())
}

fn validate_removable_worktree(
    admin: &Path,
    wt_canon: Option<&Path>,
    options: RemoveOptions,
    raw_arg: &OsStr,
    id: &OsStr,
) -> Result<()> {
    if RecoveryStore::exists(admin)? && !RecoveryStore::open(admin)?.pending_is_empty()? {
        return Err(Error::UnsupportedRepository(format!(
            "worktree {} has a pending transaction; run `git2 recover` there before removing it",
            id.to_string_lossy()
        )));
    }
    if admin.join("locked").exists() && !options.force_locked {
        return Err(Error::UnsupportedRepository(format!(
            "cannot remove a locked working tree; use `-f -f` to override: {}",
            raw_arg.to_string_lossy()
        )));
    }
    if options.force {
        return Ok(());
    }
    let Some(wt_path) = wt_canon else {
        return Ok(());
    };
    if let Ok(repo) = LocalRepository::discover_read_only(wt_path) {
        let status = repo.status_with_options(StatusOptions {
            untracked: UntrackedMode::Normal,
            ..StatusOptions::default()
        })?;
        if !status.is_clean() {
            return Err(Error::UnsupportedRepository(format!(
                "'{}' contains modified or untracked files, use --force to delete it",
                raw_arg.to_string_lossy()
            )));
        }
        if worktree_has_submodules(admin, repo.object_format())? {
            return Err(Error::UnsupportedRepository(format!(
                "'{}' contains initialized submodules, use --force to delete it",
                raw_arg.to_string_lossy()
            )));
        }
    }
    Ok(())
}

fn execute_native_remove(common_dir: &Path, id: &OsStr, wt_dir: &Path) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(wt_dir)
        && meta.is_dir()
        && !meta.file_type().is_symlink()
    {
        let parent = wt_dir.parent().ok_or_else(|| {
            Error::UnsupportedRepository("worktree path has no parent".to_owned())
        })?;
        let leaf = wt_dir
            .file_name()
            .ok_or_else(|| Error::UnsupportedRepository("worktree path has no name".to_owned()))?;
        CheckedRoot::open(parent)?.remove_tree_no_follow(leaf.as_bytes())?;
    }
    let worktrees_root = common_dir.join("worktrees");
    if worktrees_root.is_dir() {
        let admin_root = CheckedRoot::open(&worktrees_root)?;
        admin_root.remove_tree_no_follow(id.as_bytes())?;
        if fs::read_dir(&worktrees_root)?.next().is_none() {
            let _ = fs::remove_dir(&worktrees_root);
        }
    }
    Ok(())
}

struct PrunableWorktree {
    id: OsString,
    reason: String,
}

struct ParsedPruneArgs {
    dry_run: bool,
    verbose: bool,
    expire: Option<Duration>,
}

fn parse_prune_args(args: &[OsString]) -> Result<ParsedPruneArgs> {
    let mut dry_run = false;
    let mut verbose = false;
    let mut expire: Option<Duration> = None;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let bytes = arg.as_bytes();
        if long_option(arg, "--dry-run") || short_option(arg, b'n') {
            dry_run = true;
            i += 1;
            continue;
        }
        if long_option(arg, "--verbose") || short_option(arg, b'v') {
            verbose = true;
            i += 1;
            continue;
        }
        if long_option_takes_next(arg, "--expire") {
            let value = args
                .get(i + 1)
                .ok_or_else(|| Error::UnsupportedRepository("--expire requires a value".into()))?;
            expire = Some(parse_expire_duration(value)?);
            i += 2;
            continue;
        }
        if let Some(value) = bytes.strip_prefix(b"--expire=") {
            expire = Some(parse_expire_duration(OsStr::from_bytes(value))?);
            i += 1;
            continue;
        }
        return Err(Error::UnsupportedRepository(format!(
            "unsupported `worktree prune` option: {}",
            arg.to_string_lossy()
        )));
    }
    Ok(ParsedPruneArgs {
        dry_run,
        verbose,
        expire,
    })
}

fn parse_expire_duration(raw: &OsStr) -> Result<Duration> {
    let s = raw.to_string_lossy();
    if s == "now" || s == "0" {
        return Ok(Duration::ZERO);
    }
    if let Some(secs) = s.strip_suffix(".seconds.ago")
        && let Ok(n) = secs.parse::<u64>()
    {
        return Ok(Duration::from_secs(n));
    }
    if let Some(days) = s.strip_suffix(".days.ago")
        && let Ok(n) = days.parse::<u64>()
    {
        return Ok(Duration::from_secs(n * 86_400));
    }
    if let Ok(n) = s.parse::<u64>() {
        return Ok(Duration::from_secs(n));
    }
    Err(Error::UnsupportedRepository(format!(
        "unsupported --expire duration `{s}`"
    )))
}

fn find_prunable_worktrees(
    common_dir: &Path,
    expire: Option<Duration>,
) -> Result<Vec<PrunableWorktree>> {
    let root = common_dir.join("worktrees");
    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let admin = entry.path();
        if admin.join("locked").exists() {
            continue;
        }
        if let Some(reason) = check_prunable_reason(&admin, expire)? {
            out.push(PrunableWorktree {
                id: entry.file_name(),
                reason,
            });
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}

#[allow(clippy::unnecessary_wraps)]
fn check_prunable_reason(admin: &Path, expire: Option<Duration>) -> Result<Option<String>> {
    let gitdir_file = admin.join("gitdir");
    let Ok(meta) = fs::symlink_metadata(&gitdir_file) else {
        return Ok(Some("gitdir file does not exist".to_owned()));
    };
    if let Some(max_age) = expire
        && let Ok(modified) = meta.modified()
        && let Ok(age) = SystemTime::now().duration_since(modified)
        && age < max_age
    {
        return Ok(None);
    }
    let Some(wt_path) = admin_worktree_path(admin) else {
        return Ok(Some("invalid gitdir file".to_owned()));
    };
    let dot_git = wt_path.join(".git");
    if fs::symlink_metadata(&dot_git).is_err() {
        return Ok(Some(
            "gitdir file points to non-existent location".to_owned(),
        ));
    }
    let Ok(bytes) = fs::read(&dot_git) else {
        return Ok(Some(
            "gitdir file points to non-existent location".to_owned(),
        ));
    };
    let Some(target) = bytes
        .strip_suffix(b"\n")
        .unwrap_or(&bytes)
        .strip_suffix(b"\r")
        .unwrap_or(bytes.strip_suffix(b"\n").unwrap_or(&bytes))
        .strip_prefix(b"gitdir: ")
    else {
        return Ok(Some("worktree .git file is invalid".to_owned()));
    };
    let p = Path::new(OsStr::from_bytes(target));
    let resolved = if p.is_absolute() {
        p.to_path_buf()
    } else {
        wt_path.join(p)
    };
    if fs::canonicalize(&resolved).ok() != fs::canonicalize(admin).ok() {
        return Ok(Some("gitdir file points to wrong location".to_owned()));
    }
    Ok(None)
}

fn execute_native_prune(
    common_dir: &Path,
    candidates: &[PrunableWorktree],
    verbose: bool,
) -> Result<()> {
    let worktrees_root = common_dir.join("worktrees");
    if !worktrees_root.is_dir() {
        return Ok(());
    }
    let admin_root = CheckedRoot::open(&worktrees_root)?;
    for item in candidates {
        if verbose {
            eprintln!(
                "Removing worktrees/{}: {}",
                item.id.to_string_lossy(),
                item.reason
            );
        }
        admin_root.remove_tree_no_follow(item.id.as_bytes())?;
    }
    if fs::read_dir(&worktrees_root)?.next().is_none() {
        let _ = fs::remove_dir(&worktrees_root);
    }
    Ok(())
}

fn validate_worktree_backlink(wt_canon: &Path, admin: &Path) -> Result<()> {
    let dot_git = wt_canon.join(".git");
    let bytes = fs::read(&dot_git).map_err(|_| {
        Error::UnsupportedRepository(format!(
            "'{}' has no readable .git file",
            wt_canon.display()
        ))
    })?;
    let trimmed = bytes
        .strip_suffix(b"\n")
        .unwrap_or(&bytes)
        .strip_suffix(b"\r")
        .unwrap_or(bytes.strip_suffix(b"\n").unwrap_or(&bytes));
    let Some(target) = trimmed.strip_prefix(b"gitdir: ") else {
        return Err(Error::UnsupportedRepository(format!(
            "'{}' does not contain a gitdir: marker",
            dot_git.display()
        )));
    };
    let p = Path::new(OsStr::from_bytes(target));
    let resolved = if p.is_absolute() {
        p.to_path_buf()
    } else {
        wt_canon.join(p)
    };
    if fs::canonicalize(&resolved).ok() != fs::canonicalize(admin).ok() {
        return Err(Error::UnsupportedRepository(format!(
            "'{}' does not point back to '{}'",
            dot_git.display(),
            admin.display()
        )));
    }
    Ok(())
}

fn worktree_has_submodules(admin: &Path, format: ObjectFormat) -> Result<bool> {
    let Some(wt) = admin_worktree_path(admin) else {
        return Ok(false);
    };
    let Ok(bytes) = fs::read(admin.join("index")) else {
        return Ok(false);
    };
    let index = decode_index_in(&bytes, format)?;
    for entry in index.entries() {
        if entry.mode == Mode::COMMIT {
            let rel = entry.path(&index);
            if checked_split(rel).is_ok()
                && fs::symlink_metadata(wt.join(OsStr::from_bytes(rel)).join(".git")).is_ok()
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn checked_out_branches(
    common_dir: &Path,
    ref_storage: RefStorage,
    format: ObjectFormat,
) -> Result<BTreeSet<BString>> {
    let mut set = BTreeSet::new();
    if let (_, Some(branch)) =
        read_worktree_head_state(common_dir, common_dir, ref_storage, format)?
    {
        set.insert(branch);
    }
    let worktrees_dir = common_dir.join("worktrees");
    if let Ok(entries) = fs::read_dir(&worktrees_dir) {
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && let (_, Some(branch)) =
                    read_worktree_head_state(&entry.path(), common_dir, ref_storage, format)?
            {
                set.insert(branch);
            }
        }
    }
    Ok(set)
}

#[allow(clippy::unnecessary_wraps)]
fn pick_unique_admin_id(worktrees_dir: &Path, wt_path: &Path) -> Result<OsString> {
    let raw = wt_path
        .file_name()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| OsStr::new("worktree"));
    let mut sanitized = Vec::with_capacity(raw.len());
    for &b in raw.as_bytes() {
        let bad = b <= 0x20
            || b == 0x7f
            || matches!(b, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\' | b'/');
        sanitized.push(if bad { b'-' } else { b });
    }
    while sanitized.starts_with(b".") {
        sanitized.remove(0);
    }
    while sanitized.ends_with(b".") {
        sanitized.pop();
    }
    if sanitized.is_empty() || sanitized.ends_with(b".lock") {
        sanitized.extend_from_slice(b"worktree");
    }
    let base = OsString::from_vec(sanitized);
    let mut candidate = base.clone();
    let mut suffix = 1_usize;
    while fs::symlink_metadata(worktrees_dir.join(&candidate)).is_ok() {
        let mut bytes = base.as_bytes().to_vec();
        bytes.extend_from_slice(suffix.to_string().as_bytes());
        candidate = OsString::from_vec(bytes);
        suffix += 1;
    }
    Ok(candidate)
}

fn worktree_use_relative_paths(common_dir: &Path, cli_override: Option<bool>) -> bool {
    if let Some(value) = cli_override {
        return value;
    }
    let Ok(cfg) = gix::config::File::from_git_dir(common_dir.to_path_buf()) else {
        return false;
    };
    cfg.boolean("worktree.useRelativePaths")
        .and_then(std::result::Result::ok)
        .unwrap_or(false)
}

fn relative_path(from_dir: &Path, to_path: &Path) -> PathBuf {
    let from_comps: Vec<Component<'_>> = from_dir.components().collect();
    let to_comps: Vec<Component<'_>> = to_path.components().collect();
    let mut common = 0_usize;
    while common < from_comps.len()
        && common < to_comps.len()
        && from_comps[common] == to_comps[common]
    {
        common += 1;
    }
    let mut out = PathBuf::new();
    for comp in &from_comps[common..] {
        if matches!(comp, Component::Normal(_)) {
            out.push("..");
        }
    }
    for comp in &to_comps[common..] {
        out.push(comp.as_os_str());
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

fn os_to_utf8_branch(raw: &OsStr) -> Result<String> {
    raw.to_str()
        .map(ToOwned::to_owned)
        .ok_or_else(|| Error::UnsupportedRepository("branch name must be valid UTF-8".to_owned()))
}

fn path_leaf_branch_name(wt_path: &Path) -> Result<String> {
    let leaf = wt_path.file_name().ok_or_else(|| {
        Error::UnsupportedRepository("worktree path has no basename for branch name".to_owned())
    })?;
    os_to_utf8_branch(leaf)
}

fn commit_subject(reader: &mut BoundedReader, oid: GitOid) -> Result<String> {
    let obj = reader.read_expected(oid, ObjectKind::Commit)?;
    let commit = Commit::parse(&obj)?;
    let first = commit
        .message
        .split(|b| *b == b'\n')
        .next()
        .unwrap_or_default();
    Ok(String::from_utf8_lossy(first).into_owned())
}

fn next_temp_name(prefix: &str) -> String {
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!(".git2-{prefix}-{}-{n}", std::process::id())
}

fn write_dot_git_file_atomic(wt_dir: &Path, bytes: &[u8]) -> Result<()> {
    let target = wt_dir.join(".git");
    match fs::symlink_metadata(&target) {
        Ok(meta) if meta.file_type().is_symlink() || meta.is_dir() => {
            return Err(Error::UnsupportedRepository(format!(
                "{} must not be a directory or symlink",
                target.display()
            )));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let temp = wt_dir.join(next_temp_name("dotgit"));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&temp)?;
    let write_res = (|| -> Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write_res {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    drop(file);
    if let Err(error) = fs::rename(&temp, &target) {
        let _ = fs::remove_file(&temp);
        return Err(error.into());
    }
    if let Ok(dir) = fs::File::open(wt_dir) {
        let _ = dir.sync_all();
    }
    Ok(())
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
            None => normalize_absolute(&worktree) == normalize_absolute(target),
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

/// Record the exact absolute path `worktree add` is about to create.
///
/// A path that already exists is never recorded: an empty directory may predate the command, and
/// rollback must not remove anything that predates the command.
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
        expected_head: expected_worktree_head(&absolute, args, repo)?,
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
            if long_option(arg.as_os_str(), "--detach") {
                parsed.detach = true;
            } else if long_option(arg.as_os_str(), "--orphan") {
                parsed.orphan = true;
            }
            if long_option_takes_next(arg.as_os_str(), "--reason") {
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        if !after_barrier && bytes.starts_with(b"-") && bytes.len() > 1 {
            if short_option_takes_next(arg.as_os_str(), b'b')
                || short_option_takes_next(arg.as_os_str(), b'B')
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
            if short_option(arg.as_os_str(), b'd') {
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
    wt_absolute: &Path,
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
        if let Some(leaf) = wt_absolute.file_name() {
            return Ok(Some(BString::from(
                [b"ref: refs/heads/".as_slice(), leaf.as_bytes(), b"\n"].concat(),
            )));
        }
        return Ok(Some(repo.logical_head_bytes()?));
    }
    let target = parsed.commitish.unwrap_or_else(|| OsString::from("HEAD"));
    if !parsed.detach
        && let Some(full_name) = resolve_local_branch_native(repo, &target)?
    {
        return Ok(Some(BString::from(
            [b"ref: ".as_slice(), full_name.as_bytes(), b"\n"].concat(),
        )));
    }
    let Some(oid) = resolve_commit_oid_native(repo, &target) else {
        return Ok(None);
    };
    Ok(Some(BString::from(format!("{oid}\n").into_bytes())))
}

fn resolve_local_branch_native(
    repo: &LocalRepository,
    revision: &OsStr,
) -> Result<Option<OsString>> {
    let Some(rev_str) = revision.to_str() else {
        return Ok(None);
    };
    let full = if rev_str.starts_with("refs/heads/") {
        BString::from(rev_str)
    } else {
        BString::from(format!("refs/heads/{rev_str}"))
    };
    let view = repo.live_ref_view()?;
    let lookup = refs::lookup_ref_in_view(&view, full.as_slice())?;
    if lookup.resolved_oid.is_some() {
        return Ok(Some(OsString::from_vec(full.into())));
    }
    Ok(None)
}

fn resolve_commit_oid_native(repo: &LocalRepository, revision: &OsStr) -> Option<GitOid> {
    let rev_str = revision.to_str()?;
    refs::resolve_revision_oid(repo, rev_str, true).ok()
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
            Component::RootDir => out.push("/"),
            Component::Normal(part) => out.push(part),
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir | Component::Prefix(_) => {}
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
/// A kill can leave an empty target directory before the admin entry is written, or a partial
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
            // An empty directory created before registering any files cannot hold user work.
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
            let stack = reftable::read_stack_scoped(&admin, common)?;
            reftable::synthesize_head(&stack)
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

/// Recover the admin id from a target `.git` file when killed before writing `gitdir`.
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

fn checkout_is_disposable_with(target: &Path, explicit_git_dir: Option<&Path>) -> Result<bool> {
    let git_dir = if let Some(dir) = explicit_git_dir {
        fs::canonicalize(dir)?
    } else {
        let layout = GitLayout::discover_from_workdir(target)?.ok_or_else(|| {
            Error::UnsupportedRepository(format!(
                "{} has no Git metadata directory",
                target.display()
            ))
        })?;
        layout.git_dir().to_path_buf()
    };
    let common_dir = common_dir_from_git_dir(&git_dir)?;
    let ref_storage = ref_storage_from_config(&common_dir)?;
    let objects = ObjectStore::open(&common_dir)?;
    let format = objects.object_format();

    let (head_oid, _branch) = read_worktree_head_state(&git_dir, &common_dir, ref_storage, format)?;
    let Some(head_oid) = head_oid else {
        // Unborn HEAD: any file beside `.git` is user work.
        for entry in fs::read_dir(target)? {
            if entry?.file_name() != ".git" {
                return Ok(false);
            }
        }
        return Ok(true);
    };

    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    if !commit_is_reachable_from_refs(&mut reader, &common_dir, ref_storage, format, head_oid)? {
        return Ok(false);
    }

    let index_bytes = match fs::read(git_dir.join("index")) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let index = match index_bytes {
        Some(bytes) => {
            let decoded = decode_index_in(&bytes, format)?;
            Some(expand_index_from_git_dir(&git_dir, &decoded)?)
        }
        None => None,
    };

    let has_dot_git = fs::symlink_metadata(target.join(".git")).is_ok();
    if has_dot_git
        && let Ok(repo) = LocalRepository::discover_read_only(target)
        && fs::canonicalize(repo.git_dir()).ok().as_deref() == Some(git_dir.as_path())
    {
        let status = repo.status_with_options(StatusOptions {
            untracked: UntrackedMode::All,
            ignored: IgnoreMode::Traditional,
            ..StatusOptions::default()
        })?;
        for entry in &status.entries {
            let only_missing = (entry.staged.is_none()
                && entry.worktree == Some(StatusCode::Deleted))
                || (entry.staged == Some(StatusCode::Deleted) && entry.worktree.is_none());
            if !only_missing {
                return Ok(false);
            }
        }
    } else if !partial_worktree_matches_index(target, index.as_ref(), &mut reader, format)? {
        return Ok(false);
    }

    if let Some(index) = index.as_ref() {
        for entry in index.entries() {
            let rel = entry.path(index);
            checked_split(rel)?;
            let path_on_disk = target.join(OsStr::from_bytes(rel));
            if entry.flags.contains(Flags::SKIP_WORKTREE)
                && fs::symlink_metadata(&path_on_disk).is_ok()
            {
                return Ok(false);
            }
            if entry.mode == Mode::COMMIT && fs::symlink_metadata(path_on_disk.join(".git")).is_ok()
            {
                let expected = GitOid::from_raw(entry.id.as_slice(), format)?;
                if status::submodule_head_oid(target, rel)? != Some(expected) {
                    return Ok(false);
                }
                if !checkout_is_disposable(&path_on_disk)? {
                    return Ok(false);
                }
            }
        }
    }

    Ok(true)
}

fn partial_worktree_matches_index(
    target: &Path,
    index: Option<&gix::index::State>,
    reader: &mut BoundedReader,
    format: ObjectFormat,
) -> Result<bool> {
    let mut indexed = BTreeMap::new();
    let mut gitlinks = BTreeSet::new();
    if let Some(index) = index {
        for entry in index.entries() {
            let path = entry.path(index).to_vec();
            if entry.mode == Mode::COMMIT {
                gitlinks.insert(path);
            } else {
                let oid = GitOid::from_raw(entry.id.as_slice(), format)?;
                indexed.insert(path, (entry.mode, oid));
            }
        }
    }
    let root = CheckedRoot::open(target)?;
    check_dir_against_index(&root, target, b"", &indexed, &gitlinks, reader)
}

fn check_dir_against_index(
    root: &CheckedRoot,
    abs_root: &Path,
    prefix: &[u8],
    indexed: &BTreeMap<Vec<u8>, (Mode, GitOid)>,
    gitlinks: &BTreeSet<Vec<u8>>,
    reader: &mut BoundedReader,
) -> Result<bool> {
    let entries = root.list_dir_entries(prefix)?;
    for (name, kind) in entries {
        if prefix.is_empty() && name.as_slice() == b".git" {
            continue;
        }
        let rel = if prefix.is_empty() {
            name.to_vec()
        } else {
            [prefix, b"/", name.as_slice()].concat()
        };
        if gitlinks.contains(&rel) {
            if kind != PathEntryKind::Directory {
                return Ok(false);
            }
            continue;
        }
        match kind {
            PathEntryKind::Directory => {
                if !check_dir_against_index(root, abs_root, &rel, indexed, gitlinks, reader)? {
                    return Ok(false);
                }
            }
            PathEntryKind::Regular | PathEntryKind::Executable | PathEntryKind::Symlink => {
                let Some((mode, oid)) = indexed.get(&rel) else {
                    return Ok(false);
                };
                let expected_symlink = *mode == Mode::SYMLINK;
                if (kind == PathEntryKind::Symlink) != expected_symlink {
                    return Ok(false);
                }
                let disk_bytes = if expected_symlink {
                    fs::read_link(abs_root.join(OsStr::from_bytes(&rel)))?
                        .as_os_str()
                        .as_bytes()
                        .to_vec()
                } else {
                    fs::read(abs_root.join(OsStr::from_bytes(&rel)))?
                };
                let blob = reader.read_expected(*oid, ObjectKind::Blob)?;
                if disk_bytes != blob {
                    return Ok(false);
                }
            }
            PathEntryKind::Other => return Ok(false),
        }
    }
    Ok(true)
}

fn commit_is_reachable_from_refs(
    reader: &mut BoundedReader,
    common_dir: &Path,
    ref_storage: RefStorage,
    format: ObjectFormat,
    target: GitOid,
) -> Result<bool> {
    let mut tips = Vec::new();
    match ref_storage {
        RefStorage::Files => {
            for prefix in ["refs/heads", "refs/tags", "refs/remotes"] {
                collect_loose_ref_tips(&common_dir.join(prefix), format, &mut tips)?;
            }
            collect_packed_ref_tips(common_dir, format, &mut tips)?;
        }
        RefStorage::Reftable => {
            let stack = reftable::read_stack(common_dir)?;
            for (name, val) in &stack.refs {
                if (name.starts_with(b"refs/heads/")
                    || name.starts_with(b"refs/tags/")
                    || name.starts_with(b"refs/remotes/"))
                    && let RefValue::Oid { oid, peeled } = val
                {
                    tips.push(peeled.unwrap_or(*oid));
                }
            }
        }
    }
    let mut queue = VecDeque::new();
    let mut seen = HashSet::new();
    for tip in tips {
        if let Ok(commit_oid) = refs::peel_to_commit(reader, tip) {
            if commit_oid == target {
                return Ok(true);
            }
            if seen.insert(commit_oid) {
                queue.push_back(commit_oid);
            }
        }
    }
    while let Some(oid) = queue.pop_front() {
        let Ok(raw) = reader.read_expected(oid, ObjectKind::Commit) else {
            continue;
        };
        let Ok(commit) = Commit::parse(&raw) else {
            continue;
        };
        for parent in commit.parents {
            if parent == target {
                return Ok(true);
            }
            if seen.insert(parent) {
                queue.push_back(parent);
            }
        }
    }
    Ok(false)
}

fn collect_loose_ref_tips(dir: &Path, format: ObjectFormat, out: &mut Vec<GitOid>) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_loose_ref_tips(&path, format, out)?;
        } else if file_type.is_file() {
            let bytes = fs::read(&path)?;
            let trimmed = reset::trim_newline(&bytes);
            if let Ok(oid) = GitOid::from_hex(trimmed)
                && oid.format() == format
            {
                out.push(oid);
            }
        }
    }
    Ok(())
}

fn collect_packed_ref_tips(
    common_dir: &Path,
    format: ObjectFormat,
    out: &mut Vec<GitOid>,
) -> Result<()> {
    let bytes = match fs::read(common_dir.join("packed-refs")) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for line in bytes.split(|b| *b == b'\n') {
        if line.is_empty() || line[0] == b'#' || line[0] == b'^' {
            continue;
        }
        let Some(space) = line.iter().position(|b| *b == b' ') else {
            continue;
        };
        let name = line[space + 1..].trim_ascii();
        if (name.starts_with(b"refs/heads/")
            || name.starts_with(b"refs/tags/")
            || name.starts_with(b"refs/remotes/"))
            && let Ok(oid) = GitOid::from_hex(&line[..space])
            && oid.format() == format
        {
            out.push(oid);
        }
    }
    Ok(())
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
