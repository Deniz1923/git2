//! Conflict-safe delegated history operations (`merge`, `rebase`, `cherry-pick`, `revert`).
//!
//! These commands deliberately delegate the merge machinery to the installed `git` binary
//! (D013/D018) under the existing `pending/delegated` recovery wrapper. git2 owns validation,
//! the redacted command text, conflict reporting, `--continue`/`--abort` lifecycle, and the single
//! undoable operation that records the original pre-command view. No native merge engine lives
//! here, and no local path is taken that could accidentally run without `git` on `PATH`.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::Path;

use bstr::BString;

use crate::network::{
    format_delegated_command, format_git_failure, reject_ext_protocol, reject_leading_dash,
    run_git_command, run_git_command_with_env,
};
use crate::recovery::{ContentId, RecoveryStore};
use crate::repository::LocalRepository;
use crate::transaction::{
    self, DelegatedExit, Failpoint, PendingPhase, RecoveryOutcome, RecoveryRepository,
};
use crate::{Error, Result};

/// The four delegated history command families.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryKind {
    /// `git2 merge`.
    Merge,
    /// `git2 rebase`.
    Rebase,
    /// `git2 cherry-pick`.
    CherryPick,
    /// `git2 revert`.
    Revert,
}

impl fmt::Display for HistoryKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl HistoryKind {
    /// Stable command name used in `oplog` and in delegated command text.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Rebase => "rebase",
            Self::CherryPick => "cherry-pick",
            Self::Revert => "revert",
        }
    }

    fn prefix(self) -> &'static [u8] {
        self.as_str().as_bytes()
    }

    fn matches_command(self, command: &[u8]) -> bool {
        command_has_kind(command, self.prefix())
    }
}

/// How a delegated history command finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryStatus {
    /// Git completed the operation and one undoable recovery operation was appended.
    Applied,
    /// Git had nothing to do; the view is unchanged and no operation was appended.
    UpToDate,
    /// Git stopped with conflicts; the pending delegated record stays active.
    Stopped,
    /// `--abort` removed transient state and restored the pre-command view byte-for-byte.
    Aborted,
}

/// Result of a delegated history command, `--continue`, or `--abort`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryOutcome {
    /// Command family that produced this outcome.
    pub kind: HistoryKind,
    /// Final lifecycle state.
    pub status: HistoryStatus,
    /// Durable pre-command view (also the `before` of the recorded operation).
    pub before_view: ContentId,
    /// Captured post-command view.
    pub after_view: ContentId,
    /// Newly appended operation, if the view changed.
    pub operation_id: Option<ContentId>,
    /// Unmerged worktree paths reported by Git when `status` is [`HistoryStatus::Stopped`].
    pub conflicts: Vec<BString>,
}

/// Options for [`merge`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MergeOptions {
    /// Refuse a non-fast-forward merge instead of creating a merge commit.
    pub ff_only: bool,
    /// Always create a merge commit, even when a fast-forward is possible.
    pub no_ff: bool,
    /// Optional merge commit message (passed to Git as `-m <msg>`).
    pub message: Option<String>,
    /// Commit, branch, tag, or revision to merge.
    pub commit: String,
    /// Capture delegated Git stdout/stderr rather than inheriting stdio (used by `--json`).
    pub quiet: bool,
}

/// Options for [`rebase`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RebaseOptions {
    /// Replay onto `<newbase>` instead of `<upstream>` (`git rebase --onto`).
    pub onto: Option<String>,
    /// Upstream revision to rebase onto.
    pub upstream: String,
    /// Capture delegated Git stdout/stderr rather than inheriting stdio (used by `--json`).
    pub quiet: bool,
}

/// Options for [`cherry_pick`] and [`revert`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PickOptions {
    /// Commits (or commit ranges) to apply or revert, in order.
    pub commits: Vec<String>,
    /// Capture delegated Git stdout/stderr rather than inheriting stdio (used by `--json`).
    pub quiet: bool,
}

const NON_INTERACTIVE_ENV: [(&str, &str); 3] = [
    ("GIT_EDITOR", "true"),
    ("GIT_SEQUENCE_EDITOR", "true"),
    ("GIT_MERGE_AUTOEDIT", "no"),
];

/// Merge `<commit>` into the current branch through a conflict-recoverable delegated transaction.
///
/// # Errors
///
/// Returns an error if the repository is unadopted, another transaction is pending, an ordinary
/// Git merge/rebase/sequencer is already in progress, arguments are unsafe or do not name commits,
/// or Git cannot be started. Conflicts are reported as [`HistoryStatus::Stopped`] with the pending
/// record intact rather than as a silent success.
pub fn merge(repo: &LocalRepository, options: &MergeOptions) -> Result<HistoryOutcome> {
    merge_with_hook(repo, options, |_| Ok(()))
}

#[doc(hidden)]
pub fn merge_with_hook(
    repo: &LocalRepository,
    options: &MergeOptions,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<HistoryOutcome> {
    let mut flags = Vec::new();
    if options.ff_only {
        flags.push("--ff-only".to_owned());
    }
    if options.no_ff {
        flags.push("--no-ff".to_owned());
    }
    if let Some(message) = &options.message {
        validate_token("merge message", message)?;
        flags.push("-m".to_owned());
        flags.push(message.clone());
    }
    validate_token("merge commit", &options.commit)?;
    start(
        repo,
        HistoryKind::Merge,
        &flags,
        std::slice::from_ref(&options.commit),
        std::slice::from_ref(&options.commit),
        "git merge",
        options.quiet,
        hook,
    )
}

/// Rebase the current branch onto `<upstream>` (or `--onto <newbase> <upstream>`).
///
/// # Errors
///
/// Returns an error under the same preconditions as [`merge`]: adoption, pending records, a
/// foreign Git operation in progress, unsafe or unknown revisions, or a missing `git` executable.
/// Conflicts leave the pending record active and are reported as [`HistoryStatus::Stopped`].
pub fn rebase(repo: &LocalRepository, options: &RebaseOptions) -> Result<HistoryOutcome> {
    rebase_with_hook(repo, options, |_| Ok(()))
}

#[doc(hidden)]
pub fn rebase_with_hook(
    repo: &LocalRepository,
    options: &RebaseOptions,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<HistoryOutcome> {
    let mut flags = Vec::new();
    let mut verify = Vec::new();
    if let Some(newbase) = &options.onto {
        validate_token("rebase --onto", newbase)?;
        flags.push("--onto".to_owned());
        flags.push(newbase.clone());
        verify.push(newbase.clone());
    }
    validate_token("rebase upstream", &options.upstream)?;
    verify.push(options.upstream.clone());
    start(
        repo,
        HistoryKind::Rebase,
        &flags,
        std::slice::from_ref(&options.upstream),
        &verify,
        "git rebase",
        options.quiet,
        hook,
    )
}

/// Cherry-pick the given commits through a conflict-recoverable delegated transaction.
///
/// # Errors
///
/// Returns an error under the same preconditions as [`merge`]: adoption, pending records, a
/// foreign Git operation in progress, unsafe or unknown revisions, or a missing `git` executable.
/// A conflict at any commit in a range stops with [`HistoryStatus::Stopped`] and the record intact.
pub fn cherry_pick(repo: &LocalRepository, options: &PickOptions) -> Result<HistoryOutcome> {
    cherry_pick_with_hook(repo, options, |_| Ok(()))
}

#[doc(hidden)]
pub fn cherry_pick_with_hook(
    repo: &LocalRepository,
    options: &PickOptions,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<HistoryOutcome> {
    start_pick(repo, HistoryKind::CherryPick, options, hook)
}

/// Revert the given commits through a conflict-recoverable delegated transaction.
///
/// # Errors
///
/// Returns an error under the same preconditions as [`merge`]: adoption, pending records, a
/// foreign Git operation in progress, unsafe or unknown revisions, or a missing `git` executable.
/// A conflict at any commit in a range stops with [`HistoryStatus::Stopped`] and the record intact.
pub fn revert(repo: &LocalRepository, options: &PickOptions) -> Result<HistoryOutcome> {
    revert_with_hook(repo, options, |_| Ok(()))
}

#[doc(hidden)]
pub fn revert_with_hook(
    repo: &LocalRepository,
    options: &PickOptions,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<HistoryOutcome> {
    start_pick(repo, HistoryKind::Revert, options, hook)
}

fn start_pick(
    repo: &LocalRepository,
    kind: HistoryKind,
    options: &PickOptions,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<HistoryOutcome> {
    if options.commits.is_empty() {
        return Err(Error::UnsupportedRepository(format!(
            "{} requires at least one commit",
            kind.as_str()
        )));
    }
    let mut revisions = Vec::new();
    for commit in &options.commits {
        validate_token("commit", commit)?;
        revisions.push(commit.clone());
    }
    let label = match kind {
        HistoryKind::CherryPick => "git cherry-pick",
        HistoryKind::Revert => "git revert",
        _ => unreachable!("start_pick is only used by cherry-pick and revert"),
    };
    start(
        repo,
        kind,
        &[],
        &revisions,
        &revisions,
        label,
        options.quiet,
        hook,
    )
}

/// Continue a stopped `merge`, `rebase`, `cherry-pick`, or `revert`.
///
/// The pending delegated record must belong to the same command family. When Git finishes, the
/// result is finalized into a single undoable operation with the original pre-command view; when
/// Git stops again (multi-commit rebase/cherry-pick/revert) the record stays pending.
///
/// # Errors
///
/// Returns an error if there is no matching pending record, recovery HEAD moved, Git fails, or
/// sidecar state is corrupt.
pub fn continue_operation(
    recovery: &RecoveryRepository,
    kind: HistoryKind,
) -> Result<HistoryOutcome> {
    continue_operation_quiet(recovery, kind, false)
}

/// Continue a stopped history command while optionally capturing Git output (`--json`).
///
/// # Errors
///
/// Returns the same errors as [`continue_operation`].
pub fn continue_operation_quiet(
    recovery: &RecoveryRepository,
    kind: HistoryKind,
    quiet: bool,
) -> Result<HistoryOutcome> {
    continue_operation_with_quiet_and_hook(recovery, kind, quiet, |_| Ok(()))
}

#[doc(hidden)]
pub fn continue_operation_with_hook(
    recovery: &RecoveryRepository,
    kind: HistoryKind,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<HistoryOutcome> {
    continue_operation_with_quiet_and_hook(recovery, kind, false, hook)
}

#[doc(hidden)]
pub fn continue_operation_with_quiet_and_hook(
    recovery: &RecoveryRepository,
    kind: HistoryKind,
    quiet: bool,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<HistoryOutcome> {
    let summary = pending_for(recovery, kind, "continue")?;
    let before_view = summary.before_view;

    let argv = vec![
        OsString::from("-c"),
        OsString::from("core.editor=true"),
        OsString::from(kind.as_str()),
        OsString::from("--continue"),
    ];

    let outcome =
        transaction::run_delegated_continue_with_hook(recovery, kind.prefix(), hook, || {
            let output = run_git_command_with_env(
                Some(recovery.workdir()),
                &argv,
                quiet,
                &NON_INTERACTIVE_ENV,
            )?;
            if output.status.success() {
                Ok(())
            } else {
                Err(Error::UnsupportedRepository(format_git_failure(
                    &format!("git {} --continue", kind.as_str()),
                    output.status,
                    &output.stderr,
                )))
            }
        })?;

    Ok(HistoryOutcome {
        kind,
        status: if outcome.still_conflicted {
            HistoryStatus::Stopped
        } else if outcome.operation_id.is_some() {
            HistoryStatus::Applied
        } else {
            HistoryStatus::UpToDate
        },
        before_view,
        after_view: outcome.after_view,
        operation_id: outcome.operation_id,
        conflicts: if outcome.still_conflicted {
            conflicted_paths(recovery.workdir())?
        } else {
            Vec::new()
        },
    })
}

/// Abort a stopped history command by rolling its delegated record back to `before_view`.
///
/// This performs the same work as `git2 recover --rollback` for that record: transient Git state
/// (`MERGE_HEAD`, `CHERRY_PICK_HEAD`, `REVERT_HEAD`, `rebase-*`, `sequencer`) is removed and the
/// exact pre-command view is restored. `git <cmd> --abort` is never invoked.
///
/// # Errors
///
/// Returns an error if there is no matching pending record, recovery HEAD moved, the pre-command
/// view is unavailable, or restoration fails.
pub fn abort(recovery: &RecoveryRepository, kind: HistoryKind) -> Result<HistoryOutcome> {
    let _summary = pending_for(recovery, kind, "abort")?;
    match transaction::rollback(recovery)? {
        RecoveryOutcome::RolledBack { before_view } | RecoveryOutcome::Aborted { before_view } => {
            Ok(HistoryOutcome {
                kind,
                status: HistoryStatus::Aborted,
                before_view,
                after_view: before_view,
                operation_id: None,
                conflicts: Vec::new(),
            })
        }
        other => Err(Error::UnsupportedRepository(format!(
            "unexpected recovery outcome while aborting {kind}: {other:?}"
        ))),
    }
}

fn pending_for(
    recovery: &RecoveryRepository,
    kind: HistoryKind,
    action: &str,
) -> Result<transaction::PendingSummary> {
    let Some(summary) = transaction::pending(recovery)? else {
        return Err(Error::UnsupportedRepository(format!(
            "no pending `{kind}` operation to {action}; nothing to restore"
        )));
    };
    if summary.phase != PendingPhase::Delegated || !kind.matches_command(&summary.command) {
        return Err(Error::UnsupportedRepository(format!(
            "pending transaction is `{}`, not a `{kind}` operation; run `git2 recover --status` to inspect it",
            String::from_utf8_lossy(summary.command.as_slice())
        )));
    }
    Ok(summary)
}

#[allow(clippy::too_many_arguments)]
fn start(
    repo: &LocalRepository,
    kind: HistoryKind,
    flags: &[String],
    revisions: &[String],
    verify: &[String],
    label: &str,
    quiet: bool,
    mut hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<HistoryOutcome> {
    ensure_adopted(repo)?;
    if transaction::has_git_conflict_state(repo.git_dir(), repo.object_format())? {
        return Err(Error::UnsupportedRepository(format!(
            "a Git merge, rebase, cherry-pick, revert, or sequencer is already in progress; finish or abort it in Git before running `git2 {kind}`"
        )));
    }
    verify_revisions(repo.workdir(), verify)?;

    let mut command_tokens = flags.to_vec();
    command_tokens.extend_from_slice(revisions);
    let command = format_delegated_command(kind.as_str(), &[], None, &command_tokens);
    let recovery = RecoveryRepository::open(repo.workdir())?;
    let workdir = repo.workdir().to_path_buf();
    let mut argv = Vec::with_capacity(command_tokens.len() + 5);
    argv.push(OsString::from("-c"));
    argv.push(OsString::from("core.editor=true"));
    argv.push(OsString::from(kind.as_str()));
    argv.extend(flags.iter().map(OsString::from));
    // A `--` barrier keeps every revision literal, even one that resembles an option.
    argv.push(OsString::from("--"));
    argv.extend(revisions.iter().map(OsString::from));

    let delegated =
        transaction::run_delegated_with_hook(repo, command.clone(), true, &mut hook, move || {
            let output =
                run_git_command_with_env(Some(&workdir), &argv, quiet, &NON_INTERACTIVE_ENV)?;
            if output.status.success() {
                Ok(DelegatedExit::Success)
            } else {
                Ok(DelegatedExit::Failed(format_git_failure(
                    label,
                    output.status,
                    &output.stderr,
                )))
            }
        });

    match delegated {
        Ok(outcome) => Ok(HistoryOutcome {
            kind,
            status: if outcome.operation_id.is_some() {
                HistoryStatus::Applied
            } else {
                HistoryStatus::UpToDate
            },
            before_view: outcome.before_view,
            after_view: outcome.after_view,
            operation_id: outcome.operation_id,
            conflicts: Vec::new(),
        }),
        Err(error) => {
            let pending = transaction::pending(&recovery)?;
            if pending.as_ref().is_some_and(|summary| {
                summary.phase == PendingPhase::Delegated && kind.matches_command(&summary.command)
            }) && transaction::has_git_conflict_state(repo.git_dir(), repo.object_format())?
            {
                let before_view = pending.map_or_else(
                    || recovery.store().head(),
                    |summary| Ok(summary.before_view),
                )?;
                Ok(HistoryOutcome {
                    kind,
                    status: HistoryStatus::Stopped,
                    before_view,
                    after_view: before_view,
                    operation_id: None,
                    conflicts: conflicted_paths(repo.workdir())?,
                })
            } else {
                Err(error)
            }
        }
    }
}

fn ensure_adopted(repo: &LocalRepository) -> Result<()> {
    if !RecoveryStore::exists(repo.git_dir())? {
        return Err(Error::UnsupportedRepository(
            "repository is not adopted; run `git2 adopt` before delegated history commands"
                .to_owned(),
        ));
    }
    Ok(())
}

fn validate_token(label: &str, token: &str) -> Result<()> {
    reject_leading_dash(label, OsStr::new(token))?;
    reject_ext_protocol(token)?;
    if token.contains("refs/git2") || token.contains(".git/git2") {
        return Err(Error::UnsupportedRepository(format!(
            "{label} {token:?} cannot reference private `refs/git2/` or `.git/git2` state"
        )));
    }
    Ok(())
}

fn verify_revisions(workdir: &Path, revisions: &[String]) -> Result<()> {
    for revision in revisions {
        // Ranges and explicit parent selectors are interpreted by Git itself at start time;
        // checking them with `^{commit}` here would reject valid `A..B` cherry-pick ranges.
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
        let output = run_git_command(Some(workdir), &args, true)?;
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
    let output = run_git_command(Some(workdir), &args, true)?;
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

fn command_has_kind(command: &[u8], kind: &[u8]) -> bool {
    command == kind
        || command
            .strip_prefix(kind)
            .is_some_and(|rest| rest.first() == Some(&b' '))
}
