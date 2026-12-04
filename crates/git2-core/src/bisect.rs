//! Interruption-safe `git bisect` sessions delegated to the installed `git` binary.
//!
//! Every mutating step runs through the generic `pending/delegated` wrapper. The wrapper snapshots
//! the exact bytes of the `BISECT_*` pseudo-state files alongside the recovery view, so an
//! interrupted step can be rolled back to the previous checkout and the byte-identical session
//! state. Read-only inspection (`log`, `terms`, `visualize`/`view`) is a plain passthrough and
//! never touches the recovery journal.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use crate::delegate::{self, DelegateCommand, DelegateOutcome};
use crate::network::run_git_passthrough;
use crate::repository::LocalRepository;
use crate::{Error, Result};

/// Options for `bisect start`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BisectStart {
    /// The commit known to be bad; omitted to start a session without marks.
    pub bad: Option<String>,
    /// Commits known to be good.
    pub good: Vec<String>,
    /// Replacement for the `good`/`old` term (`--term-old`).
    pub term_old: Option<String>,
    /// Replacement for the `bad`/`new` term (`--term-new`).
    pub term_new: Option<String>,
    /// Follow only the first parent when walking merge commits.
    pub first_parent: bool,
    /// Prepare the bisect without checking out the next commit.
    pub no_checkout: bool,
}

/// A commit-marking term accepted by `git bisect`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BisectTerm {
    /// `good` (or a custom old term).
    Good,
    /// `bad` (or a custom new term).
    Bad,
    /// `old`, the custom-term spelling of [`Self::Good`].
    Old,
    /// `new`, the custom-term spelling of [`Self::Bad`].
    New,
}

impl BisectTerm {
    /// Git subcommand name used on the command line and in the recorded operation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Good => "good",
            Self::Bad => "bad",
            Self::Old => "old",
            Self::New => "new",
        }
    }
}

/// A mutating `git bisect` action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BisectAction {
    /// Start a session.
    Start(BisectStart),
    /// Mark commits with a term.
    Mark {
        /// Term to apply.
        term: BisectTerm,
        /// Revisions to mark; empty means the current checkout.
        revisions: Vec<String>,
    },
    /// Skip commits (or the current checkout when no revisions are given).
    Skip(Vec<String>),
    /// End the session and return to the original branch, or to `<commit>`.
    Reset(Option<String>),
    /// Replay a previously saved `bisect log` file.
    Replay(OsString),
    /// Run a command for every step of the session.
    Run(Vec<OsString>),
}

/// A read-only `git bisect` inspection command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BisectQuery {
    /// Show the session log.
    Log,
    /// Show the current good/bad (old/new) terms.
    Terms,
    /// Show the remaining candidate commits through `git log`.
    Visualize,
    /// Alias for [`Self::Visualize`].
    View,
}

impl BisectQuery {
    /// Git subcommand name used for the passthrough.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Log => "log",
            Self::Terms => "terms",
            Self::Visualize => "visualize",
            Self::View => "view",
        }
    }
}

/// Run one mutating `bisect` step through the pending/delegated journal.
///
/// Git inherits stdio so the user sees its progress and `bisect run` script output. The step is
/// recorded as one undoable `git2:bisect ...` operation whenever the captured view changes.
///
/// # Errors
///
/// Returns an error if the repository is unadopted, another transaction or a conflicting Git
/// operation is in progress, a supplied revision does not name a commit, or Git cannot be
/// started. A partial Git failure leaves `pending/delegated` active for `git2 recover`.
pub fn execute(repo: &LocalRepository, action: &BisectAction) -> Result<DelegateOutcome> {
    execute_with_hook(repo, action, |_| Ok(()))
}

#[doc(hidden)]
pub fn execute_with_hook(
    repo: &LocalRepository,
    action: &BisectAction,
    hook: impl FnMut(crate::transaction::Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    execute_quiet_with_hook(repo, action, false, hook)
}

/// Like [`execute`], but captures child output instead of inheriting it.
///
/// `quiet` is used by core tests to keep Git's progress output out of the test log; the CLI always
/// inherits stdio so `bisect` output matches Git byte-for-byte.
///
/// # Errors
///
/// Returns the same errors as [`execute`].
pub fn execute_quiet(
    repo: &LocalRepository,
    action: &BisectAction,
    quiet: bool,
) -> Result<DelegateOutcome> {
    execute_quiet_with_hook(repo, action, quiet, |_| Ok(()))
}

#[doc(hidden)]
pub fn execute_quiet_with_hook(
    repo: &LocalRepository,
    action: &BisectAction,
    quiet: bool,
    hook: impl FnMut(crate::transaction::Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    let command = command_for(action, quiet)?;
    delegate::run_delegated_command_with_hook(repo, &command, hook)
}

/// Run one read-only `bisect` inspection command with inherited stdio.
///
/// The child exit code is returned unchanged.
///
/// # Errors
///
/// Returns an error if the Git executable cannot be started.
pub fn query(cwd: &Path, query: BisectQuery, args: &[OsString]) -> Result<i32> {
    let mut git_args = Vec::with_capacity(args.len() + 2);
    git_args.push(OsString::from("bisect"));
    git_args.push(OsString::from(query.as_str()));
    git_args.extend_from_slice(args);
    run_git_passthrough(cwd, &git_args)
}

fn command_for(action: &BisectAction, quiet: bool) -> Result<DelegateCommand> {
    let mut args = vec![OsString::from("bisect")];
    let mut revisions_to_verify = Vec::new();
    match action {
        BisectAction::Start(start) => {
            args.push(OsString::from("start"));
            if let Some(term) = &start.term_old {
                delegate::validate_token("bisect --term-old", term)?;
                args.push(OsString::from("--term-old"));
                args.push(OsString::from(term));
            }
            if let Some(term) = &start.term_new {
                delegate::validate_token("bisect --term-new", term)?;
                args.push(OsString::from("--term-new"));
                args.push(OsString::from(term));
            }
            if start.first_parent {
                args.push(OsString::from("--first-parent"));
            }
            if start.no_checkout {
                args.push(OsString::from("--no-checkout"));
            }
            if let Some(bad) = &start.bad {
                delegate::validate_token("bisect bad revision", bad)?;
                revisions_to_verify.push(bad.clone());
                args.push(OsString::from(bad));
            }
            for good in &start.good {
                delegate::validate_token("bisect good revision", good)?;
                revisions_to_verify.push(good.clone());
                args.push(OsString::from(good));
            }
        }
        BisectAction::Mark { term, revisions } => {
            args.push(OsString::from(term.as_str()));
            for revision in revisions {
                delegate::validate_token("bisect revision", revision)?;
                revisions_to_verify.push(revision.clone());
                args.push(OsString::from(revision));
            }
        }
        BisectAction::Skip(revisions) => {
            args.push(OsString::from("skip"));
            for revision in revisions {
                delegate::validate_token("bisect revision", revision)?;
                revisions_to_verify.push(revision.clone());
                args.push(OsString::from(revision));
            }
        }
        BisectAction::Reset(commit) => {
            args.push(OsString::from("reset"));
            if let Some(commit) = commit {
                delegate::validate_token("bisect reset commit", commit)?;
                revisions_to_verify.push(commit.clone());
                args.push(OsString::from(commit));
            }
        }
        BisectAction::Replay(file) => {
            validate_file_argument("bisect replay logfile", file)?;
            args.push(OsString::from("replay"));
            args.push(file.clone());
        }
        BisectAction::Run(command) => {
            let Some(first) = command.first() else {
                return Err(Error::UnsupportedRepository(
                    "`git2 bisect run` requires a command".to_owned(),
                ));
            };
            validate_file_argument("bisect run command", first)?;
            for argument in command {
                if argument.as_bytes().contains(&0) {
                    return Err(Error::UnsupportedRepository(
                        "bisect run arguments cannot contain NUL bytes".to_owned(),
                    ));
                }
            }
            args.push(OsString::from("run"));
            args.extend(command.iter().cloned());
        }
    }
    Ok(DelegateCommand {
        kind: "bisect".to_owned(),
        args,
        cwd: None,
        revisions_to_verify,
        interactive: false,
        conflict_capable: false,
        quiet,
    })
}

fn validate_file_argument(label: &str, value: &OsStr) -> Result<()> {
    if value.is_empty() {
        return Err(Error::UnsupportedRepository(format!(
            "{label} cannot be empty"
        )));
    }
    if value.as_bytes().contains(&0) {
        return Err(Error::UnsupportedRepository(format!(
            "{label} cannot contain NUL bytes"
        )));
    }
    Ok(())
}
