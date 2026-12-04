//! Opt-in client hook execution with durable pre-hook and post-hook snapshots.
//!
//! Hooks are disabled by default. A repository can opt in with `git2.runHooks = true` or a
//! caller can pass [`HookOptions::run_hooks`]; `--no-verify` skips commit hooks entirely, like
//! Git. Before any commit hook runs, the current repository state is recorded as an immutable
//! `git2:pre-hook` operation, and after commit hooks finish the resulting state is recorded as
//! `git2:hooks`. Both operations are durable views, so hook file/index mutations stay
//! recoverable with `git2 undo` or `git2 restore --view`.
//!
//! Post-success hooks (`post-commit` for `commit`/`commit --amend` and `post-checkout` for
//! `switch`) run after the triggering transaction has committed and released the recovery
//! lock. Once a post hook has actually run, `run_post_hook` re-acquires that lock and records
//! its mutations as another `git2:hooks` operation, but only when the live view changed. This
//! keeps a hook that rewrites the worktree or index from becoming an unjournaled outside
//! change that would block `git2 undo`; the hook changes are removed first, then the commit or
//! switch itself can be undone.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};

use bstr::BString;

use crate::commit::normalize_message_bytes;
use crate::recovery::{FileKind, OperationKind, RecoveryLock, RecoveryStore};
use crate::repository::{ExternalImport, LocalRepository};
use crate::{Error, Result};

const COMMIT_HOOKS: [&str; 4] = [
    "pre-commit",
    "prepare-commit-msg",
    "commit-msg",
    "post-commit",
];

/// Client hook opt-in policy resolved from CLI flags and repository config.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HookOptions {
    /// Run client hooks even when `git2.runHooks` is not enabled.
    pub run_hooks: bool,
    /// Skip every commit hook, matching Git's `--no-verify`.
    pub no_verify: bool,
}

impl HookOptions {
    /// Combine explicit CLI flags with the repository's `git2.runHooks` setting.
    ///
    /// # Errors
    ///
    /// Returns an error if the repository configuration cannot be read.
    pub fn resolve(repo: &LocalRepository, run_hooks: bool, no_verify: bool) -> Result<Self> {
        let configured = repo.inner.config_snapshot().boolean("git2.runHooks") == Some(true);
        Ok(Self {
            run_hooks: run_hooks || configured,
            no_verify,
        })
    }

    /// Return true when client hooks should actually run for this command.
    #[must_use]
    pub fn enabled(self) -> bool {
        self.run_hooks && !self.no_verify
    }
}

/// Whether a named hook exists and is executable.
#[derive(Debug, Clone, PartialEq, Eq)]
enum HookPresence {
    /// No file at the hook path.
    Absent,
    /// A file exists but is not executable, so Git would ignore it.
    Disabled,
    /// An executable hook ready to run.
    Active(PathBuf),
}

fn hook_directory(repo: &LocalRepository) -> Result<Option<PathBuf>> {
    let config = repo.inner.config_snapshot();
    if let Some(raw) = config.string("core.hooksPath")
        && raw.is_empty()
    {
        return Ok(None);
    }
    if let Some(configured) = config.trusted_path("core.hooksPath") {
        let path = configured.map_err(|error| Error::Gix(error.to_string()))?;
        let resolved = if path.is_absolute() {
            path.into_owned()
        } else {
            repo.workdir().join(path.as_ref())
        };
        return Ok(Some(resolved));
    }
    Ok(Some(repo.common_dir().join("hooks")))
}

fn hook_presence(repo: &LocalRepository, name: &str) -> Result<HookPresence> {
    let Some(directory) = hook_directory(repo)? else {
        return Ok(HookPresence::Absent);
    };
    let path = directory.join(name);
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(HookPresence::Absent),
        Err(error) => Err(error.into()),
        Ok(_) => match fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() && metadata.permissions().mode() & 0o111 == 0 => {
                Ok(HookPresence::Disabled)
            }
            Ok(_) => Ok(HookPresence::Active(path)),
            Err(error) => Err(Error::UnsupportedRepository(format!(
                "Git hook `{name}` at {} blocks commit ({error})",
                path.display()
            ))),
        },
    }
}

/// Refuse active commit hooks unless the caller opted in.
///
/// # Errors
///
/// Returns an error naming the first active hook when hooks are not opted in.
pub(crate) fn ensure_commit_hooks_permitted(
    repo: &LocalRepository,
    options: HookOptions,
) -> Result<()> {
    if options.run_hooks || options.no_verify {
        return Ok(());
    }
    for name in COMMIT_HOOKS {
        if let HookPresence::Active(path) = hook_presence(repo, name)? {
            return Err(Error::UnsupportedRepository(format!(
                "active Git hook `{name}` at {} is not supported; opt in with `--run-hooks` or `git2.runHooks = true` (or pass `--no-verify` to skip hooks)",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Resolve the Git-directory-relative path used as a hook argument.
fn git_relative(repo: &LocalRepository, name: &str) -> PathBuf {
    let relative = repo
        .git_dir()
        .strip_prefix(repo.workdir())
        .unwrap_or_else(|_| repo.git_dir());
    relative.join(name)
}

/// Return the invoking directory relative to the worktree root, in Git's hook `GIT_PREFIX`
/// form (`sub/`, or empty at the root).
fn git_prefix(repo: &LocalRepository) -> OsString {
    let Ok(root) = repo.workdir().canonicalize() else {
        return OsString::new();
    };
    let Ok(cwd) = std::env::current_dir().and_then(|path| path.canonicalize()) else {
        return OsString::new();
    };
    let Ok(relative) = cwd.strip_prefix(&root) else {
        return OsString::new();
    };
    let bytes = relative.as_os_str().as_bytes();
    if bytes.is_empty() {
        return OsString::new();
    }
    let mut prefix = bytes.to_vec();
    prefix.push(b'/');
    OsString::from_vec(prefix)
}

/// Invoke one hook with strict argv and a working directory at the worktree root.
///
/// Standard output and error are inherited so hook output streams through to the caller.
fn invoke(
    repo: &LocalRepository,
    name: &str,
    args: &[OsString],
    commit_environment: bool,
) -> Result<Option<ExitStatus>> {
    let HookPresence::Active(path) = hook_presence(repo, name)? else {
        return Ok(None);
    };
    let mut cmd = Command::new(&path);
    cmd.current_dir(repo.workdir())
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .env("GIT_PREFIX", git_prefix(repo))
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(args);
    crate::context::anchor_inherited_git_environment(&mut cmd);
    let context = crate::context::global();
    if let Some(git_dir) = context.git_dir() {
        cmd.env("GIT_DIR", git_dir);
    }
    if let Some(work_tree) = context.work_tree() {
        cmd.env("GIT_WORK_TREE", work_tree);
    }
    add_config_overrides(&mut cmd, context);
    if commit_environment {
        cmd.env("GIT_INDEX_FILE", git_relative(repo, "index"))
            .env("GIT_EDITOR", ":");
    }
    let status = cmd.status().map_err(|error| {
        Error::UnsupportedRepository(format!(
            "could not run `{name}` hook at {}: {error}",
            path.display()
        ))
    })?;
    Ok(Some(status))
}

/// Pass `-c` overrides to hooks through Git's environment-based config protocol.
fn add_config_overrides(cmd: &mut Command, context: &crate::context::Context) {
    let overrides = context.config_overrides();
    if overrides.is_empty() {
        return;
    }
    let inherited = std::env::var("GIT_CONFIG_COUNT")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    for (offset, entry) in overrides.iter().enumerate() {
        let index = inherited + offset;
        cmd.env(
            format!("GIT_CONFIG_KEY_{index}"),
            OsStr::from_bytes(entry.name()),
        );
        cmd.env(
            format!("GIT_CONFIG_VALUE_{index}"),
            OsStr::from_bytes(entry.value()),
        );
    }
    cmd.env(
        "GIT_CONFIG_COUNT",
        (inherited + overrides.len()).to_string(),
    );
}

fn hook_failure(name: &str, status: ExitStatus) -> Error {
    let detail = match status.code() {
        Some(code) => format!("exit status {code}"),
        None => "a signal".to_owned(),
    };
    Error::UnsupportedRepository(format!("`{name}` hook failed with {detail}"))
}

/// Record the current live state as an immutable hook operation.
fn record_hook_view(
    repo: &LocalRepository,
    store: &RecoveryStore,
    lock: &RecoveryLock,
    kind: &'static str,
) -> Result<ExternalImport> {
    repo.record_operation_for_current_view_locked(
        store,
        lock,
        OperationKind::Git2(BString::from(kind)),
    )
}

/// Snapshot the pre-hook state, run the commit hooks, and return the final message bytes.
///
/// Returns `None` when hooks are not enabled. A non-zero `pre-commit` or `commit-msg` hook
/// snapshots the mutated state as `git2:hooks` before returning an error so the hook's own
/// worktree/index changes remain undoable.
///
/// # Errors
///
/// Returns an error if a required hook fails, a snapshot cannot be persisted, or the message
/// file cannot be written or re-read.
pub(crate) fn run_commit_hooks(
    repo: &LocalRepository,
    store: &RecoveryStore,
    lock: &RecoveryLock,
    initial_message: &[u8],
    options: HookOptions,
) -> Result<Option<BString>> {
    if !options.enabled() {
        return Ok(None);
    }
    let mut has_message_hook = false;
    for name in ["pre-commit", "prepare-commit-msg", "commit-msg"] {
        if matches!(hook_presence(repo, name)?, HookPresence::Active(_)) {
            has_message_hook = true;
            break;
        }
    }
    if !has_message_hook {
        return Ok(None);
    }

    record_hook_view(repo, store, lock, "pre-hook")?;

    let edit_path = git_relative(repo, "COMMIT_EDITMSG");
    repo.meta_root()?.write_entry_atomic(
        b"COMMIT_EDITMSG",
        FileKind::Regular,
        initial_message,
        "COMMIT_EDITMSG.git2-tmp",
    )?;
    let edit_arg = OsString::from(edit_path);

    if let Some(status) = invoke(repo, "pre-commit", &[], true)?
        && !status.success()
    {
        let error = hook_failure("pre-commit", status);
        record_hook_view(repo, store, lock, "hooks")?;
        return Err(error);
    }

    let message_arg = OsString::from("message");
    if let Some(status) = invoke(
        repo,
        "prepare-commit-msg",
        &[edit_arg.clone(), message_arg],
        true,
    )? && !status.success()
    {
        let error = hook_failure("prepare-commit-msg", status);
        record_hook_view(repo, store, lock, "hooks")?;
        return Err(error);
    }

    if let Some(status) = invoke(repo, "commit-msg", &[edit_arg], true)?
        && !status.success()
    {
        let error = hook_failure("commit-msg", status);
        record_hook_view(repo, store, lock, "hooks")?;
        return Err(error);
    }

    let rewritten = fs::read(repo.git_dir().join("COMMIT_EDITMSG"))?;
    let message = normalize_message_bytes(&rewritten)?;
    record_hook_view(repo, store, lock, "hooks")?;
    Ok(Some(message))
}

/// Run a post-success hook, snapshotting any mutations it makes.
///
/// The triggering transaction has already committed and dropped the recovery lock before this
/// function is called. When a hook actually ran, the lock is re-acquired and the resulting live
/// view is recorded as a `git2:hooks` operation (only when it changed), so a hook that rewrites
/// tracked files or creates untracked files stays undoable. A failing post hook is snapshotted
/// too, because it may still have mutated the worktree before exiting non-zero.
///
/// # Errors
///
/// Returns an error if the hook cannot be started, the recovery lock cannot be re-acquired, or
/// the post-hook view cannot be captured and persisted. A non-zero hook exit is reported as a
/// warning rather than an error.
pub(crate) fn run_post_hook(
    repo: &LocalRepository,
    name: &str,
    args: &[OsString],
    commit_environment: bool,
) -> Result<Option<String>> {
    let Some(status) = invoke(repo, name, args, commit_environment)? else {
        return Ok(None);
    };
    let store = RecoveryStore::open(repo.git_dir())?;
    let lock = store.try_lock()?;
    repo.record_post_hook_view_locked(&store, &lock)?;
    drop(lock);
    if status.success() {
        Ok(None)
    } else {
        let detail = match status.code() {
            Some(code) => format!("exit status {code}"),
            None => "a signal".to_owned(),
        };
        Ok(Some(format!("warning: `{name}` hook failed with {detail}")))
    }
}
