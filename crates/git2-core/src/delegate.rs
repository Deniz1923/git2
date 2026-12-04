//! Generic strict-argv delegation for mutating Git commands.
//!
//! Callers describe the exact `git` argv, which positional revisions must resolve before any
//! write, and whether Git may stop with conflicts. The wrapper owns adoption/conflict refusal,
//! the durable `pending/delegated` record, continue/skip/abort lifecycles, and undo capture.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use bstr::BString;

use crate::network::{
    format_delegated_argv, format_git_failure, reject_ext_protocol, reject_leading_dash,
    run_git_command_for_parsing, run_git_command_with_env,
};
use crate::recovery::{ContentId, RecoveryStore};
use crate::repository::LocalRepository;
use crate::transaction::{
    self, DelegatedExit, Failpoint, PendingPhase, PendingSummary, RecoveryOutcome,
    RecoveryRepository, command_matches_kind,
};
use crate::{Error, Result};

/// Environment that keeps a delegated Git command from opening an editor.
pub(crate) const NON_INTERACTIVE_ENV: [(&str, &str); 3] = [
    ("GIT_EDITOR", "true"),
    ("GIT_SEQUENCE_EDITOR", "true"),
    ("GIT_MERGE_AUTOEDIT", "no"),
];

/// Description of one delegated Git mutation.
#[derive(Debug, Clone)]
pub struct DelegateCommand {
    /// First word of the recorded command and the pending-record kind (`merge`, `am`, ...).
    pub kind: String,
    /// Exact arguments after `git`, including the subcommand as the first element.
    pub args: Vec<OsString>,
    /// Directory the child must run in, so caller-relative paths mean what Git expects.
    ///
    /// `None` keeps the historical repository-root behaviour for callers without a CLI cwd.
    pub cwd: Option<PathBuf>,
    /// Positional revisions verified as commits before any write; file paths stay untouched.
    pub revisions_to_verify: Vec<String>,
    /// Inherit stdio and let Git use the caller's normal editors.
    pub interactive: bool,
    /// Leave `pending/delegated` active when Git stops with conflicts.
    pub conflict_capable: bool,
    /// Capture child output instead of inheriting it (used by `--json`).
    pub quiet: bool,
}

/// Lifecycle state of a delegated command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DelegateStatus {
    /// Git finished and one undoable operation was appended.
    Applied,
    /// Git made no change; no operation was appended.
    UpToDate,
    /// Git stopped with conflicts or at an interactive `edit`/`break`; the pending record stays active.
    Stopped,
    /// Rollback restored the pre-command view byte-for-byte.
    Aborted,
}

/// Result of a delegated command, continue, skip, or abort.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegateOutcome {
    /// Final lifecycle state.
    pub status: DelegateStatus,
    /// Durable pre-command view.
    pub before_view: ContentId,
    /// Captured post-command view (equal to `before_view` when stopped or aborted).
    pub after_view: ContentId,
    /// Newly appended operation, if the view changed.
    pub operation_id: Option<ContentId>,
    /// Unmerged worktree paths reported when `status` is [`DelegateStatus::Stopped`].
    pub conflicts: Vec<BString>,
    /// Git stopped at an interactive `edit`/`break` with no conflicts.
    pub stopped_clean: bool,
}

/// Run a delegated mutation through `pending/delegated`.
///
/// # Errors
///
/// Returns an error if the repository is unadopted, a Git operation or pending transaction is
/// already in progress, a verified revision does not name a commit, or Git cannot be started.
/// Conflicts are reported as [`DelegateStatus::Stopped`] with the pending record intact.
pub fn run_delegated_command(
    repo: &LocalRepository,
    command: &DelegateCommand,
) -> Result<DelegateOutcome> {
    run_delegated_command_with_hook(repo, command, |_| Ok(()))
}

#[doc(hidden)]
pub fn run_delegated_command_with_hook(
    repo: &LocalRepository,
    command: &DelegateCommand,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    run_delegated_command_with_paths(repo, command, Vec::new(), hook)
}

pub(crate) fn run_delegated_command_with_paths(
    repo: &LocalRepository,
    command: &DelegateCommand,
    created_paths: Vec<crate::transaction::CreatedPath>,
    mut hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    ensure_adopted(repo)?;
    if transaction::has_git_conflict_state(repo.git_dir(), repo.object_format())? {
        return Err(Error::UnsupportedRepository(format!(
            "a Git merge, rebase, cherry-pick, revert, or sequencer is already in progress; finish or abort it in Git before running `git2 {}`",
            command.kind
        )));
    }
    let workdir = command
        .cwd
        .clone()
        .unwrap_or_else(|| repo.workdir().to_path_buf());
    verify_revisions(&workdir, &command.revisions_to_verify)?;

    let recorded = format_delegated_argv(&command.kind, &command.args);
    let recovery = RecoveryRepository::open(repo.workdir())?;
    let argv = start_argv(command);
    let label = format!("git {}", command.kind);
    let quiet = !command.interactive && command.quiet;
    let env: &[(&str, &str)] = if command.interactive {
        &[]
    } else {
        &NON_INTERACTIVE_ENV
    };

    let delegated = transaction::run_delegated_with_hook(
        repo,
        recorded,
        command.conflict_capable,
        created_paths,
        &mut hook,
        move || {
            let output = run_git_command_with_env(Some(&workdir), &argv, quiet, env)?;
            if output.status.success() {
                Ok(DelegatedExit::Success)
            } else {
                Ok(DelegatedExit::Failed(format_git_failure(
                    &label,
                    output.status,
                    &output.stderr,
                )))
            }
        },
    );

    match delegated {
        Ok(outcome) => Ok(DelegateOutcome {
            status: if outcome.stopped_clean {
                DelegateStatus::Stopped
            } else if outcome.operation_id.is_some() {
                DelegateStatus::Applied
            } else {
                DelegateStatus::UpToDate
            },
            before_view: outcome.before_view,
            after_view: outcome.after_view,
            operation_id: outcome.operation_id,
            conflicts: Vec::new(),
            stopped_clean: outcome.stopped_clean,
        }),
        Err(error) => {
            let pending = transaction::pending(&recovery)?;
            if pending.as_ref().is_some_and(|summary| {
                summary.phase == PendingPhase::Delegated
                    && command_matches_kind(&summary.command, command.kind.as_bytes())
            }) && transaction::has_git_conflict_state(repo.git_dir(), repo.object_format())?
            {
                let before_view = pending.map_or_else(
                    || recovery.store().head(),
                    |summary| Ok(summary.before_view),
                )?;
                Ok(DelegateOutcome {
                    status: DelegateStatus::Stopped,
                    before_view,
                    after_view: before_view,
                    operation_id: None,
                    conflicts: conflicted_paths(repo.workdir())?,
                    stopped_clean: false,
                })
            } else {
                Err(error)
            }
        }
    }
}

/// Continue a stopped delegated command, keeping its original record and `before_view`.
///
/// # Errors
///
/// Returns an error if there is no matching pending record, recovery HEAD moved, Git fails, or
/// sidecar state is corrupt.
pub fn continue_delegated(
    recovery: &RecoveryRepository,
    kind: &str,
    git_args: &[OsString],
) -> Result<DelegateOutcome> {
    continue_delegated_with_hook(recovery, kind, git_args, false, |_| Ok(()))
}

#[doc(hidden)]
pub fn continue_delegated_with_hook(
    recovery: &RecoveryRepository,
    kind: &str,
    git_args: &[OsString],
    quiet: bool,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    continue_delegated_with_mode(recovery, kind, git_args, quiet, false, hook)
}

#[doc(hidden)]
pub fn continue_delegated_with_mode(
    recovery: &RecoveryRepository,
    kind: &str,
    git_args: &[OsString],
    quiet: bool,
    interactive: bool,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    resume_delegated(
        recovery,
        kind,
        git_args,
        quiet,
        interactive,
        hook,
        "continue",
    )
}

/// Skip the current step of a stopped delegated command, keeping its original record.
///
/// # Errors
///
/// Returns the same errors as [`continue_delegated`].
pub fn skip_delegated(
    recovery: &RecoveryRepository,
    kind: &str,
    git_args: &[OsString],
) -> Result<DelegateOutcome> {
    skip_delegated_with_mode(recovery, kind, git_args, false, |_| Ok(()))
}

#[doc(hidden)]
pub fn skip_delegated_with_mode(
    recovery: &RecoveryRepository,
    kind: &str,
    git_args: &[OsString],
    interactive: bool,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    resume_delegated(recovery, kind, git_args, false, interactive, hook, "skip")
}

/// Run `git <kind> --edit-todo` while keeping the pending delegated record active.
///
/// This is the one delegated continuation that intentionally does not finalize: Git only rewrites
/// its todo list, and the caller must still choose `--continue`, `--skip`, or `--abort`.
///
/// # Errors
///
/// Returns an error if there is no matching pending record, Git fails, or sidecar state is corrupt.
pub(crate) fn edit_todo_delegated(recovery: &RecoveryRepository, kind: &str) -> Result<()> {
    pending_for(recovery, kind, "edit-todo")?;
    let store = RecoveryStore::open(recovery.git_dir())?.with_format(recovery.object_format()?);
    let _lock = store.try_lock()?;
    pending_for(recovery, kind, "edit-todo")?;
    let workdir = recovery.workdir().to_path_buf();
    let argv = [OsString::from(kind), OsString::from("--edit-todo")];
    let output = run_git_command_with_env(Some(&workdir), &argv, false, &[])?;
    if output.status.success() {
        Ok(())
    } else {
        Err(Error::UnsupportedRepository(format_git_failure(
            &format!("git {kind}"),
            output.status,
            &output.stderr,
        )))
    }
}

#[doc(hidden)]
pub fn skip_delegated_with_hook(
    recovery: &RecoveryRepository,
    kind: &str,
    git_args: &[OsString],
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    skip_delegated_with_mode(recovery, kind, git_args, false, hook)
}

/// Abort a stopped delegated command by rolling its record back to the original view.
///
/// # Errors
///
/// Returns an error if there is no matching pending record, recovery HEAD moved, the pre-command
/// view is unavailable, or restoration fails.
pub fn abort_delegated(recovery: &RecoveryRepository, kind: &str) -> Result<DelegateOutcome> {
    pending_for(recovery, kind, "abort")?;
    match transaction::rollback_preserving_untracked(recovery)? {
        RecoveryOutcome::RolledBack { before_view, .. }
        | RecoveryOutcome::Aborted { before_view } => Ok(DelegateOutcome {
            status: DelegateStatus::Aborted,
            before_view,
            after_view: before_view,
            operation_id: None,
            conflicts: Vec::new(),
            stopped_clean: false,
        }),
        other => Err(Error::UnsupportedRepository(format!(
            "unexpected recovery outcome while aborting {kind}: {other:?}"
        ))),
    }
}

/// Return the pending record only when its first command word is exactly `kind`.
///
/// # Errors
///
/// Returns an error if no delegated record is pending, it belongs to another kind, or it is
/// unreadable.
pub(crate) fn pending_for(
    recovery: &RecoveryRepository,
    kind: &str,
    action: &str,
) -> Result<PendingSummary> {
    let Some(summary) = transaction::pending(recovery)? else {
        return Err(Error::UnsupportedRepository(format!(
            "no pending `{kind}` operation to {action}; nothing to restore"
        )));
    };
    if summary.phase != PendingPhase::Delegated
        || !command_matches_kind(&summary.command, kind.as_bytes())
    {
        return Err(Error::UnsupportedRepository(format!(
            "pending transaction is `{}`, not a `{kind}` operation; run `git2 recover --status` to inspect it",
            String::from_utf8_lossy(summary.command.as_slice())
        )));
    }
    Ok(summary)
}

fn resume_delegated(
    recovery: &RecoveryRepository,
    kind: &str,
    git_args: &[OsString],
    quiet: bool,
    interactive: bool,
    mut hook: impl FnMut(Failpoint) -> Result<()>,
    action: &str,
) -> Result<DelegateOutcome> {
    let summary = pending_for(recovery, kind, action)?;
    let workdir = recovery.workdir().to_path_buf();
    let argv = if interactive {
        git_args.to_vec()
    } else {
        non_interactive_argv(git_args)
    };
    let quiet = !interactive && quiet;
    let env: &[(&str, &str)] = if interactive {
        &[]
    } else {
        &NON_INTERACTIVE_ENV
    };
    let label = format!("git {kind}");
    let outcome = transaction::run_delegated_continue_with_hook(
        recovery,
        kind.as_bytes(),
        &mut hook,
        || {
            let output = run_git_command_with_env(Some(&workdir), &argv, quiet, env)?;
            if output.status.success() {
                Ok(())
            } else {
                Err(Error::UnsupportedRepository(format_git_failure(
                    &label,
                    output.status,
                    &output.stderr,
                )))
            }
        },
    )?;

    Ok(DelegateOutcome {
        status: if outcome.still_conflicted || outcome.stopped_clean {
            DelegateStatus::Stopped
        } else if outcome.operation_id.is_some() {
            DelegateStatus::Applied
        } else {
            DelegateStatus::UpToDate
        },
        before_view: summary.before_view,
        after_view: outcome.after_view,
        operation_id: outcome.operation_id,
        conflicts: if outcome.still_conflicted {
            conflicted_paths(recovery.workdir())?
        } else {
            Vec::new()
        },
        stopped_clean: outcome.stopped_clean,
    })
}

fn start_argv(command: &DelegateCommand) -> Vec<OsString> {
    if command.interactive {
        command.args.clone()
    } else {
        non_interactive_argv(&command.args)
    }
}

fn non_interactive_argv(args: &[OsString]) -> Vec<OsString> {
    let mut command_argv = Vec::with_capacity(args.len() + 2);
    command_argv.push(OsString::from("-c"));
    command_argv.push(OsString::from("core.editor=true"));
    command_argv.extend(args.iter().cloned());
    command_argv
}

fn ensure_adopted(repo: &LocalRepository) -> Result<()> {
    if !RecoveryStore::exists(repo.git_dir())? {
        return Err(Error::UnsupportedRepository(
            "repository is not adopted; run `git2 adopt` before delegated commands".to_owned(),
        ));
    }
    Ok(())
}

fn verify_revisions(workdir: &Path, revisions: &[String]) -> Result<()> {
    for revision in revisions {
        // Ranges and explicit parent selectors are interpreted by Git itself at start time;
        // checking them with `^{commit}` here would reject valid `A..B` ranges.
        if revision.contains("..") || revision.contains('^') {
            continue;
        }
        let target = OsString::from(format!("{revision}^{{commit}}"));
        let args = [
            OsString::from("rev-parse"),
            OsString::from("--verify"),
            OsString::from("--quiet"),
            OsString::from("--end-of-options"),
            target,
        ];
        let output = run_git_command_for_parsing(Some(workdir), &args)?;
        if !output.status.success() {
            return Err(Error::UnsupportedRepository(format!(
                "revision {revision:?} does not name a commit"
            )));
        }
    }
    Ok(())
}

fn conflicted_paths(workdir: &Path) -> Result<Vec<BString>> {
    let args = [
        OsString::from("diff"),
        OsString::from("--name-only"),
        OsString::from("--diff-filter=U"),
        OsString::from("-z"),
    ];
    let output = run_git_command_for_parsing(Some(workdir), &args)?;
    if !output.status.success() {
        return Ok(Vec::new());
    }
    Ok(output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
        .map(BString::from)
        .collect())
}

/// Reject an option-like or private-state token before it reaches a delegated command.
///
/// # Errors
///
/// Returns an error for an empty or `-`-prefixed token, an `ext::` helper, or a private git2
/// reference string.
pub(crate) fn validate_token(label: &str, token: &str) -> Result<()> {
    reject_leading_dash(label, OsStr::new(token))?;
    reject_ext_protocol(token)?;
    if token.contains("refs/git2") || token.contains(".git/git2") {
        return Err(Error::UnsupportedRepository(format!(
            "{label} {token:?} cannot reference private `refs/git2/` or `.git/git2` state"
        )));
    }
    Ok(())
}
