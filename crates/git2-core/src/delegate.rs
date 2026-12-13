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

/// The kind of Git operation currently in progress, inferred from its marker files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitOperationKind {
    /// A merge (`MERGE_HEAD`).
    Merge,
    /// A rebase (`rebase-merge` or `rebase-apply`).
    Rebase,
    /// A cherry-pick (`CHERRY_PICK_HEAD` or a pick sequencer todo).
    CherryPick,
    /// A revert (`REVERT_HEAD` or a revert sequencer todo).
    Revert,
    /// A mailbox application (`rebase-apply/applying`).
    Am,
    /// An `apply` that stopped with conflicts.
    Apply,
    /// An unresolved index without a recognized marker file.
    Unmerged,
}

impl GitOperationKind {
    /// Stable command word used in hints and pending records.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Merge | Self::Unmerged => "merge",
            Self::Rebase => "rebase",
            Self::CherryPick => "cherry-pick",
            Self::Revert => "revert",
            Self::Am => "am",
            Self::Apply => "apply",
        }
    }

    /// Command that finishes the operation, or `None` when only staging is meaningful.
    #[must_use]
    pub const fn continue_command(self) -> Option<&'static str> {
        match self {
            Self::Merge => Some("merge"),
            Self::Rebase => Some("rebase"),
            Self::CherryPick => Some("cherry-pick"),
            Self::Revert => Some("revert"),
            Self::Am => Some("am"),
            Self::Apply | Self::Unmerged => None,
        }
    }
}

/// Detect the in-progress Git operation from its marker files.
///
/// # Errors
///
/// Returns an error if a marker exists but cannot be inspected.
pub fn in_progress_kind(git_dir: &Path) -> Result<Option<GitOperationKind>> {
    if git_dir.join("rebase-apply").exists() {
        return Ok(Some(
            if git_dir.join("rebase-apply").join("applying").exists() {
                GitOperationKind::Am
            } else {
                GitOperationKind::Rebase
            },
        ));
    }
    if git_dir.join("rebase-merge").exists() {
        return Ok(Some(GitOperationKind::Rebase));
    }
    if git_dir.join("MERGE_HEAD").exists() {
        return Ok(Some(GitOperationKind::Merge));
    }
    if git_dir.join("CHERRY_PICK_HEAD").exists() {
        return Ok(Some(GitOperationKind::CherryPick));
    }
    if git_dir.join("REVERT_HEAD").exists() {
        return Ok(Some(GitOperationKind::Revert));
    }
    let sequencer = git_dir.join("sequencer").join("todo");
    if let Ok(todo) = std::fs::read(&sequencer) {
        let first = todo
            .split(|byte| *byte == b' ' || *byte == b'\n')
            .find(|word| !word.is_empty());
        if first == Some(b"revert".as_slice()) {
            return Ok(Some(GitOperationKind::Revert));
        }
        return Ok(Some(GitOperationKind::CherryPick));
    }
    Ok(None)
}

/// The git2 commands that finish and undo the stopped operation in `git_dir`.
///
/// # Errors
///
/// Returns an error if a marker exists but cannot be inspected.
pub fn finish_and_abort_commands(git_dir: &Path) -> Result<(String, String)> {
    Ok(
        match in_progress_kind(git_dir)?.and_then(GitOperationKind::continue_command) {
            Some(word) => (
                format!("git2 {word} --continue"),
                format!("git2 {word} --abort"),
            ),
            None => (
                "git2 recover".to_owned(),
                "git2 recover --rollback".to_owned(),
            ),
        },
    )
}

/// How a conflict-started command should be routed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConflictRoute {
    /// git2 owns the stopped `pending/delegated` record.
    Owned {
        /// Command word stored in the record (`merge`, `rebase`, ...).
        kind: String,
        /// Original pre-operation view.
        before_view: ContentId,
    },
    /// Ordinary Git started the operation; git2 has no record to finalize.
    Foreign {
        /// Detected operation kind.
        kind: GitOperationKind,
    },
}

/// Classify the current conflict state for `add`/`rm`/`commit`.
///
/// # Errors
///
/// Returns an error if a pending non-delegated transaction exists or recovery state is corrupt.
pub fn conflict_route(
    repo: &crate::repository::ReadOnlyRepository,
) -> Result<Option<ConflictRoute>> {
    let kind = in_progress_kind(repo.git_dir())?;
    if kind.is_none() && !repo.has_unmerged_index() {
        return Ok(None);
    }
    if RecoveryStore::exists(repo.git_dir())? {
        let recovery = RecoveryRepository::open(repo.workdir())?;
        if let Some(summary) = transaction::pending(&recovery)? {
            if summary.phase != PendingPhase::Delegated || !summary.conflict_state {
                return Err(Error::PendingTransaction(Box::new(crate::PendingDetails {
                    message: format!(
                        "a pending transaction {} ({:?}) exists; reconcile it with `git2 recover` first",
                        summary.tx_id, summary.phase
                    ),
                    tx_id: Some(summary.tx_id.to_hex()),
                    phase: None,
                    before_view: Some(summary.before_view.to_hex()),
                    conflict_state: summary.conflict_state,
                })));
            }
            let kind = summary
                .command
                .split(|byte| *byte == b' ')
                .next()
                .map(|word| String::from_utf8_lossy(word).into_owned())
                .unwrap_or_default();
            return Ok(Some(ConflictRoute::Owned {
                kind,
                before_view: summary.before_view,
            }));
        }
    }
    Ok(Some(ConflictRoute::Foreign {
        kind: kind.unwrap_or(GitOperationKind::Unmerged),
    }))
}

/// Outcome of one `git add`, `git rm`, or `git commit` step inside a stopped record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegatedStep {
    /// Command word of the owning record.
    pub kind: String,
    /// Original pre-operation view.
    pub before_view: ContentId,
    /// Post-step view when the step finalized the record.
    pub after_view: ContentId,
    /// Operation appended when the step completed the operation.
    pub operation_id: Option<ContentId>,
    /// True when the record is still stopped and needs `--continue` or `--abort`.
    pub still_active: bool,
}

/// Run a Git command inside an existing stopped `pending/delegated` record.
///
/// The original record and `before_view` are preserved. A command that clears all operation
/// markers (for example `git commit` completing a merge) finalizes the record exactly like the
/// matching `--continue`; a command that leaves markers (an `add`/`rm`, or `commit --amend`
/// during a rebase) keeps it active.
///
/// # Errors
///
/// Returns an error if no stopped delegated record exists, recovery HEAD moved, Git fails, or
/// sidecar state is corrupt.
pub fn step_pending_with_hook(
    recovery: &RecoveryRepository,
    cwd: &Path,
    git_args: &[OsString],
    interactive: bool,
    quiet: bool,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegatedStep> {
    let Some(summary) = transaction::pending(recovery)? else {
        return Err(Error::UnsupportedRepository(
            "no stopped delegated operation to continue".to_owned(),
        ));
    };
    if summary.phase != PendingPhase::Delegated || !summary.conflict_state {
        return Err(Error::UnsupportedRepository(
            "no stopped delegated operation to continue".to_owned(),
        ));
    }
    let kind = summary
        .command
        .split(|byte| *byte == b' ')
        .next()
        .map(|word| String::from_utf8_lossy(word).into_owned())
        .unwrap_or_default();
    let argv = if interactive {
        git_args.to_vec()
    } else {
        non_interactive_argv(git_args)
    };
    let env: &[(&str, &str)] = if interactive {
        &[]
    } else {
        &NON_INTERACTIVE_ENV
    };
    // `git commit` completes the operation, so its after-view is captured immediately afterwards.
    // Prove the live worktree is capturable first; otherwise Git would create the commit and only
    // then fail, leaving a committed operation git2 cannot record (for example a nested repository
    // created while resolving).
    if git_args
        .first()
        .is_some_and(|arg| arg.as_os_str() == OsStr::new("commit"))
    {
        let live_repo = crate::repository::LocalRepository::discover_read_only(recovery.workdir())?;
        live_repo.ensure_worktree_capturable(recovery.store().policy()?)?;
    }
    let label = format!("git {kind}");
    let outcome =
        transaction::run_delegated_step_with_hook(recovery, kind.as_bytes(), hook, || {
            let output = run_git_command_with_env(Some(cwd), &argv, quiet, env)?;
            if output.status.success() {
                Ok(())
            } else {
                Err(Error::UnsupportedRepository(format_git_failure(
                    &label,
                    output.status,
                    &output.stderr,
                )))
            }
        })?;
    Ok(DelegatedStep {
        kind,
        before_view: summary.before_view,
        after_view: outcome.after_view,
        operation_id: outcome.operation_id,
        still_active: outcome.still_conflicted || outcome.stopped_clean,
    })
}

/// Run a read-only or passthrough Git command with inherited stdio.
///
/// # Errors
///
/// Returns an error if Git cannot be started; a non-zero child status is returned to the caller.
pub fn run_git_passthrough(cwd: &Path, args: &[OsString]) -> Result<i32> {
    let output = run_git_command_with_env(Some(cwd), args, false, &[])?;
    Ok(output.status.code().unwrap_or(1))
}

/// Refuse an `rm` that would delete worktree bytes the index does not hold.
///
/// `--cached` only changes the index and is always safe. For a real removal, a file whose live
/// bytes match none of its index stages may be the only copy of the user's work, conflicted or
/// not (`-f` skips Git's own check); refusing it keeps `git2 rm` from destroying it.
///
/// # Errors
///
/// Returns an error if the pathspec is invalid, Git metadata cannot be read, or a selected
/// path has unique worktree bytes.
pub fn ensure_conflict_rm_safe(
    recovery: &RecoveryRepository,
    cwd: &Path,
    paths: &[OsString],
    cached: bool,
) -> Result<()> {
    if cached {
        return Ok(());
    }
    let specs = crate::pathspec::Pathspec::parse(recovery.workdir(), cwd, paths)?;
    let meta = recovery.meta_root()?;
    let Some(bytes) = meta.read_file_raw(b"index", crate::recovery::MAX_CAS_BYTES as u64)? else {
        return Ok(());
    };
    let index = crate::repository::decode_index_in(&bytes, recovery.object_format()?)?;
    let objects = crate::store::ObjectStore::open(recovery.git_dir())?;
    let mut reader = objects.bounded_reader(crate::retention::MAX_OBJECT_BYTES)?;
    let worktree = crate::paths::CheckedRoot::open(recovery.workdir())?;
    let mut stages: std::collections::BTreeMap<Vec<u8>, Vec<crate::object::GitOid>> =
        std::collections::BTreeMap::new();
    for entry in index.entries() {
        if !specs.matches(entry.path(&index), false) {
            continue;
        }
        if entry.mode == gix::index::entry::Mode::COMMIT {
            return Err(Error::UnsupportedRepository(format!(
                "`git2 rm` cannot remove submodule {} while an operation is stopped; use `git2 rm --cached <path>`",
                crate::transaction::escape_path_bytes(entry.path(&index))
            )));
        }
        let oid = crate::object::GitOid::from_raw(entry.id.as_slice(), recovery.object_format()?)?;
        stages
            .entry(entry.path(&index).to_vec())
            .or_default()
            .push(oid);
    }
    for (path, oids) in stages {
        let Some(captured) =
            worktree.read_entry(&path, crate::retention::MAX_OBJECT_BYTES as u64)?
        else {
            continue;
        };
        let mut matches_stage = false;
        for oid in oids {
            if reader.read(oid)?.data == captured.bytes {
                matches_stage = true;
                break;
            }
        }
        if !matches_stage {
            return Err(Error::UnsupportedRepository(format!(
                "`git2 rm` would delete unsaved edits in {}; save them first or use `git2 rm --cached <path>`",
                crate::transaction::escape_path_bytes(&path)
            )));
        }
    }
    Ok(())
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
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    ensure_adopted(repo)?;
    if transaction::has_git_conflict_state(repo.git_dir(), repo.object_format())? {
        return Err(Error::UnsupportedRepository(
            "a Git merge, rebase, cherry-pick, revert, or sequencer is already in progress; stage resolutions with `git2 add <path>` and continue with the tool that started it, or abort it first".to_owned(),
        ));
    }
    let workdir = command
        .cwd
        .clone()
        .unwrap_or_else(|| repo.workdir().to_path_buf());
    verify_revisions(&workdir, &command.revisions_to_verify)?;

    let recorded = format_delegated_argv(&command.kind, &command.args);
    let kind = command.kind.as_str();
    let argv = start_argv(command);
    let label = format!("git {}", command.kind);
    let quiet = !command.interactive && command.quiet;
    let env: &[(&str, &str)] = if command.interactive {
        &[]
    } else {
        &NON_INTERACTIVE_ENV
    };

    run_native_with_conflict_journal(
        repo,
        kind,
        recorded,
        command.conflict_capable,
        created_paths,
        hook,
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
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_native_with_conflict_journal(
    repo: &LocalRepository,
    kind: &str,
    recorded: BString,
    conflict_capable: bool,
    created_paths: Vec<crate::transaction::CreatedPath>,
    mut hook: impl FnMut(Failpoint) -> Result<()>,
    work: impl FnOnce() -> Result<DelegatedExit>,
) -> Result<DelegateOutcome> {
    ensure_adopted(repo)?;
    let recovery = RecoveryRepository::open(repo.workdir())?;
    crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::SequencerStep {
        event: "start",
        state: "Running",
        conflict: false,
        refs_published: false,
        steps_remaining: 0,
    });
    let delegated = transaction::run_delegated_with_hook(
        repo,
        recorded,
        conflict_capable,
        created_paths,
        &mut hook,
        work,
    );

    match delegated {
        Ok(outcome) => {
            if outcome.stopped_clean {
                crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::SequencerStep {
                    event: "pause_clean",
                    state: "PausedEditOrBreak",
                    conflict: false,
                    refs_published: false,
                    steps_remaining: 0,
                });
            } else if outcome.operation_id.is_some() {
                crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::SequencerStep {
                    event: "commit",
                    state: "Committed",
                    conflict: false,
                    refs_published: true,
                    steps_remaining: 0,
                });
            }
            Ok(DelegateOutcome {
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
            })
        }
        Err(error) => {
            let pending = transaction::pending(&recovery)?;
            if pending.as_ref().is_some_and(|summary| {
                summary.phase == PendingPhase::Delegated
                    && command_matches_kind(&summary.command, kind.as_bytes())
            }) && transaction::has_git_conflict_state(repo.git_dir(), repo.object_format())?
            {
                let before_view = pending.map_or_else(
                    || recovery.store().head(),
                    |summary| Ok(summary.before_view),
                )?;
                crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::SequencerStep {
                    event: "pause_conflict",
                    state: "PausedConflict",
                    conflict: true,
                    refs_published: false,
                    steps_remaining: 0,
                });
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
        | RecoveryOutcome::Aborted { before_view } => {
            crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::SequencerStep {
                event: "abort",
                state: "Aborted",
                conflict: false,
                refs_published: false,
                steps_remaining: 0,
            });
            Ok(DelegateOutcome {
                status: DelegateStatus::Aborted,
                before_view,
                after_view: before_view,
                operation_id: None,
                conflicts: Vec::new(),
                stopped_clean: false,
            })
        }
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
    hook: impl FnMut(Failpoint) -> Result<()>,
    action: &str,
) -> Result<DelegateOutcome> {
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
    resume_native_with_conflict_journal(recovery, kind, action, hook, move || {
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
    })
}

pub(crate) fn resume_native_with_conflict_journal(
    recovery: &RecoveryRepository,
    kind: &str,
    action: &str,
    mut hook: impl FnMut(Failpoint) -> Result<()>,
    work: impl FnOnce() -> Result<()>,
) -> Result<DelegateOutcome> {
    let summary = pending_for(recovery, kind, action)?;
    let resume_event = if action == "skip" { "skip" } else { "continue" };
    crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::SequencerStep {
        event: resume_event,
        state: "Running",
        conflict: false,
        refs_published: false,
        steps_remaining: 0,
    });
    let outcome =
        transaction::run_delegated_continue_with_hook(recovery, kind.as_bytes(), &mut hook, work)?;

    if outcome.still_conflicted {
        crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::SequencerStep {
            event: "pause_conflict",
            state: "PausedConflict",
            conflict: true,
            refs_published: false,
            steps_remaining: 0,
        });
    } else if outcome.stopped_clean {
        crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::SequencerStep {
            event: "pause_clean",
            state: "PausedEditOrBreak",
            conflict: false,
            refs_published: false,
            steps_remaining: 0,
        });
    } else if outcome.operation_id.is_some() {
        crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::SequencerStep {
            event: "commit",
            state: "Committed",
            conflict: false,
            refs_published: true,
            steps_remaining: 0,
        });
    }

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
    let Ok(repo) = LocalRepository::discover_allowing_in_progress(workdir) else {
        return Ok(Vec::new());
    };
    let index_path = repo.git_dir().join("index");
    let Ok(bytes) = std::fs::read(&index_path) else {
        return Ok(Vec::new());
    };
    let index = crate::repository::decode_index_in(&bytes, repo.object_format())?;
    let mut paths = std::collections::BTreeSet::new();
    for entry in index.entries() {
        if entry.stage() != gix::index::entry::Stage::Unconflicted {
            paths.insert(BString::from(entry.path(&index)));
        }
    }
    Ok(paths.into_iter().collect())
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
