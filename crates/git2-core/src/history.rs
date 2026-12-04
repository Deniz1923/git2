//! Conflict-safe delegated history operations (`merge`, `rebase`, `cherry-pick`, `revert`).
//!
//! These commands deliberately delegate the merge machinery to the installed `git` binary
//! (D013/D018) through the generic `pending/delegated` wrapper in [`crate::delegate`]. git2 owns
//! validation, the redacted command text, conflict reporting, continue/abort lifecycle, and the
//! single undoable operation that records the original pre-command view. No native merge engine
//! lives here, and no local path is taken that could accidentally run without `git` on `PATH`.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::os::unix::ffi::OsStrExt;

use bstr::BString;

use crate::delegate::{self, DelegateCommand, DelegateOutcome, DelegateStatus};
use crate::repository::LocalRepository;
use crate::transaction::{self, PendingPhase, RecoveryRepository};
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
}

/// How a delegated history command finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryStatus {
    /// Git completed the operation and one undoable recovery operation was appended.
    Applied,
    /// Git had nothing to do; the view is unchanged and no operation was appended.
    UpToDate,
    /// Git stopped with conflicts or at an interactive `edit`/`break`; the pending record stays active.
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
    pub before_view: crate::recovery::ContentId,
    /// Captured post-command view.
    pub after_view: crate::recovery::ContentId,
    /// Newly appended operation, if the view changed.
    pub operation_id: Option<crate::recovery::ContentId>,
    /// Unmerged worktree paths reported by Git when `status` is [`HistoryStatus::Stopped`].
    pub conflicts: Vec<BString>,
    /// Git stopped at an interactive `edit`/`break` with no conflicts.
    pub stopped_clean: bool,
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
#[allow(clippy::struct_excessive_bools)]
pub struct RebaseOptions {
    /// Replay onto `<newbase>` instead of `<upstream>` (`git rebase --onto`).
    pub onto: Option<String>,
    /// Upstream revision to rebase onto; omitted only with `root`.
    pub upstream: Option<String>,
    /// Branch to check out before rebasing (`git rebase <upstream> <branch>`).
    pub branch: Option<String>,
    /// Edit the todo list with the user's editor (`git rebase -i`).
    pub interactive: bool,
    /// Move `fixup!`/`squash!` commits under their target.
    pub autosquash: bool,
    /// Commands to insert after each todo entry (`git rebase --exec`).
    pub exec: Vec<String>,
    /// Rebase all reachable commits up to the root.
    pub root: bool,
    /// Update local branches pointing at commits being rebased.
    pub update_refs: bool,
    /// Recreate merge commits; an empty string passes `--rebase-merges` without a mode.
    pub rebase_merges: Option<String>,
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
    hook: impl FnMut(crate::transaction::Failpoint) -> Result<()>,
) -> Result<HistoryOutcome> {
    let mut args = vec![OsString::from("merge")];
    if options.ff_only {
        args.push(OsString::from("--ff-only"));
    }
    if options.no_ff {
        args.push(OsString::from("--no-ff"));
    }
    if let Some(message) = &options.message {
        delegate::validate_token("merge message", message)?;
        args.push(OsString::from("-m"));
        args.push(OsString::from(message));
    }
    delegate::validate_token("merge commit", &options.commit)?;
    args.push(OsString::from("--"));
    args.push(OsString::from(&options.commit));
    start(
        repo,
        HistoryKind::Merge,
        args,
        vec![options.commit.clone()],
        options.quiet,
        false,
        hook,
    )
}

/// Rebase the current branch onto `<upstream>` (or `--onto <newbase> <upstream>`).
///
/// With [`RebaseOptions::interactive`] Git opens the user's sequence editor and keeps the
/// `pending/delegated` record active across `edit`, `break`, conflict, and failed `exec` stops.
/// `root`, `autosquash`, `exec`, `update_refs`, and `rebase_merges` are passed through to Git.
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
    hook: impl FnMut(crate::transaction::Failpoint) -> Result<()>,
) -> Result<HistoryOutcome> {
    let mut args = vec![OsString::from("rebase")];
    let mut verify = Vec::new();
    if options.interactive {
        args.push(OsString::from("-i"));
    }
    if options.autosquash {
        args.push(OsString::from("--autosquash"));
    }
    if options.root {
        args.push(OsString::from("--root"));
    }
    if options.update_refs {
        args.push(OsString::from("--update-refs"));
    }
    if let Some(mode) = &options.rebase_merges {
        if mode.is_empty() {
            args.push(OsString::from("--rebase-merges"));
        } else {
            args.push(OsString::from(format!("--rebase-merges={mode}")));
        }
    }
    for command in &options.exec {
        if command.contains('\0') {
            return Err(Error::UnsupportedRepository(
                "rebase --exec command cannot contain NUL bytes".to_owned(),
            ));
        }
        args.push(OsString::from("--exec"));
        args.push(OsString::from(command));
    }
    if let Some(newbase) = &options.onto {
        delegate::validate_token("rebase --onto", newbase)?;
        args.push(OsString::from("--onto"));
        args.push(OsString::from(newbase));
        verify.push(newbase.clone());
    }
    if let Some(upstream) = &options.upstream {
        delegate::validate_token("rebase upstream", upstream)?;
        verify.push(upstream.clone());
        args.push(OsString::from("--"));
        args.push(OsString::from(upstream));
    } else if !options.root {
        return Err(Error::UnsupportedRepository(
            "rebase requires an upstream unless --root is used".to_owned(),
        ));
    }
    if let Some(branch) = &options.branch {
        delegate::validate_token("rebase branch", branch)?;
        verify.push(branch.clone());
        args.push(OsString::from(branch));
    }
    start(
        repo,
        HistoryKind::Rebase,
        args,
        verify,
        options.quiet,
        options.interactive,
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
    hook: impl FnMut(crate::transaction::Failpoint) -> Result<()>,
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
    hook: impl FnMut(crate::transaction::Failpoint) -> Result<()>,
) -> Result<HistoryOutcome> {
    start_pick(repo, HistoryKind::Revert, options, hook)
}

fn start_pick(
    repo: &LocalRepository,
    kind: HistoryKind,
    options: &PickOptions,
    hook: impl FnMut(crate::transaction::Failpoint) -> Result<()>,
) -> Result<HistoryOutcome> {
    if options.commits.is_empty() {
        return Err(Error::UnsupportedRepository(format!(
            "{} requires at least one commit",
            kind.as_str()
        )));
    }
    let mut args = vec![OsString::from(kind.as_str())];
    let mut revisions = Vec::new();
    for commit in &options.commits {
        delegate::validate_token("commit", commit)?;
        revisions.push(commit.clone());
    }
    args.push(OsString::from("--"));
    args.extend(revisions.iter().map(OsString::from));
    start(repo, kind, args, revisions, options.quiet, false, hook)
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
    hook: impl FnMut(crate::transaction::Failpoint) -> Result<()>,
) -> Result<HistoryOutcome> {
    continue_operation_with_quiet_and_hook(recovery, kind, false, hook)
}

#[doc(hidden)]
pub fn continue_operation_with_quiet_and_hook(
    recovery: &RecoveryRepository,
    kind: HistoryKind,
    quiet: bool,
    hook: impl FnMut(crate::transaction::Failpoint) -> Result<()>,
) -> Result<HistoryOutcome> {
    let args = [OsString::from(kind.as_str()), OsString::from("--continue")];
    let interactive = kind == HistoryKind::Rebase && pending_rebase_is_interactive(recovery)?;
    let outcome = delegate::continue_delegated_with_mode(
        recovery,
        kind.as_str(),
        &args,
        quiet,
        interactive,
        hook,
    )?;
    Ok(history_outcome(kind, outcome))
}

/// Skip the current patch of a stopped history command and continue.
///
/// For an interactive rebase the continuation inherits stdio and the user's editor; for every
/// other delegated history command it keeps the non-interactive environment.
///
/// # Errors
///
/// Returns an error if there is no matching pending record, recovery HEAD moved, Git fails, or
/// sidecar state is corrupt.
pub fn skip_operation(recovery: &RecoveryRepository, kind: HistoryKind) -> Result<HistoryOutcome> {
    skip_operation_with_hook(recovery, kind, |_| Ok(()))
}

#[doc(hidden)]
pub fn skip_operation_with_hook(
    recovery: &RecoveryRepository,
    kind: HistoryKind,
    hook: impl FnMut(crate::transaction::Failpoint) -> Result<()>,
) -> Result<HistoryOutcome> {
    let args = [OsString::from(kind.as_str()), OsString::from("--skip")];
    let interactive = kind == HistoryKind::Rebase && pending_rebase_is_interactive(recovery)?;
    let outcome =
        delegate::skip_delegated_with_mode(recovery, kind.as_str(), &args, interactive, hook)?;
    Ok(history_outcome(kind, outcome))
}

/// Edit the todo list of a stopped interactive rebase without finishing it.
///
/// Git opens the configured sequence editor and rewrites `.git/rebase-merge/git-rebase-todo`;
/// the pending delegated record stays active so `--continue`, `--skip`, or `--abort` can follow.
///
/// # Errors
///
/// Returns an error if no interactive `rebase` record is pending, Git fails, or sidecar state is
/// corrupt.
pub fn edit_todo(recovery: &RecoveryRepository) -> Result<()> {
    delegate::edit_todo_delegated(recovery, HistoryKind::Rebase.as_str())
}

fn pending_rebase_is_interactive(recovery: &RecoveryRepository) -> Result<bool> {
    let Some(summary) = transaction::pending(recovery)? else {
        return Ok(false);
    };
    if summary.phase != PendingPhase::Delegated {
        return Ok(false);
    }
    Ok(summary.command.split(|byte| *byte == b' ').any(|word| {
        let word = OsStr::from_bytes(word);
        crate::options::short_option(word, b'i')
            || crate::options::long_option(word, "--interactive")
    }))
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
    let outcome = delegate::abort_delegated(recovery, kind.as_str())?;
    Ok(history_outcome(kind, outcome))
}

fn start(
    repo: &LocalRepository,
    kind: HistoryKind,
    args: Vec<OsString>,
    revisions_to_verify: Vec<String>,
    quiet: bool,
    interactive: bool,
    hook: impl FnMut(crate::transaction::Failpoint) -> Result<()>,
) -> Result<HistoryOutcome> {
    let command = DelegateCommand {
        kind: kind.as_str().to_owned(),
        args,
        cwd: None,
        revisions_to_verify,
        interactive,
        conflict_capable: true,
        quiet,
    };
    let outcome = delegate::run_delegated_command_with_hook(repo, &command, hook)?;
    Ok(history_outcome(kind, outcome))
}

fn history_outcome(kind: HistoryKind, outcome: DelegateOutcome) -> HistoryOutcome {
    HistoryOutcome {
        kind,
        status: match outcome.status {
            DelegateStatus::Applied => HistoryStatus::Applied,
            DelegateStatus::UpToDate => HistoryStatus::UpToDate,
            DelegateStatus::Stopped => HistoryStatus::Stopped,
            DelegateStatus::Aborted => HistoryStatus::Aborted,
        },
        before_view: outcome.before_view,
        after_view: outcome.after_view,
        operation_id: outcome.operation_id,
        conflicts: outcome.conflicts,
        stopped_clean: outcome.stopped_clean,
    }
}
