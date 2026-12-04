//! Delegated patch workflows (`apply`, `format-patch`, `am`).
//!
//! The actual patch engine is installed Git. Inspection-only invocations are read-only
//! passthroughs; mutating invocations run inside `pending/delegated` so an interruption or a
//! `--3way` conflict stays rollback-safe and the successful result is one undoable operation.
//! Interactive rebase-style editing and `--quit` are refused: the former cannot be scripted
//! safely, and the latter would orphan the durable pending record.

use std::ffi::OsString;
use std::path::Path;

use crate::delegate::{self, DelegateCommand, DelegateOutcome};
use crate::network::run_git_passthrough;
use crate::repository::LocalRepository;
use crate::transaction::{Failpoint, RecoveryRepository};
use crate::{Error, Result};

/// Args that only inspect a patch instead of applying it.
const APPLY_INSPECTION_FLAGS: [&str; 4] = ["--check", "--stat", "--numstat", "--summary"];

/// Args that make `git apply` leave partial or inconsistent results.
const APPLY_PARTIAL_FLAGS: [&str; 2] = ["--reject", "--unidiff-zero"];

/// Args that let a patch touch paths outside the worktree.
const APPLY_UNSAFE_FLAGS: [&str; 1] = ["--unsafe-paths"];

/// Whether an `apply` invocation inspects or mutates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyMode {
    /// `--check`, `--stat`, `--numstat`, or `--summary` without `--apply`.
    Inspect,
    /// Everything else, which needs adoption and the pending journal.
    Mutate,
}

/// Lifecycle action requested by an `am` invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AmAction {
    /// Apply new patches from a mailbox.
    Start,
    /// Continue a stopped series after resolving conflicts.
    Continue,
    /// Skip the patch that stopped the series.
    Skip,
    /// Restore the pre-command view (git2 rollback, never `git am --abort`).
    Abort,
    /// Print the patch currently being applied, read-only.
    ShowCurrentPatch,
}

/// Classify `git2 apply` arguments and refuse modes that leave partial results.
///
/// # Errors
///
/// Returns an error for `--reject` or `--unidiff-zero`, which Git can stop half-applied.
pub fn apply_mode(args: &[OsString]) -> Result<ApplyMode> {
    reject_apply_refused_flags(args)?;
    let options = option_segment(args);
    if options.iter().any(|arg| is_flag(arg, "--apply")) {
        return Ok(ApplyMode::Mutate);
    }
    if options
        .iter()
        .any(|arg| APPLY_INSPECTION_FLAGS.iter().any(|flag| is_flag(arg, flag)))
    {
        return Ok(ApplyMode::Inspect);
    }
    Ok(ApplyMode::Mutate)
}

/// Run an inspection-only `git apply` (`--check`, `--stat`, `--numstat`, `--summary`).
///
/// # Errors
///
/// Returns an error for a mutating invocation, a refused partial-result flag, or a Git spawn
/// failure.
pub fn apply_passthrough(cwd: &Path, args: &[OsString]) -> Result<i32> {
    if apply_mode(args)? != ApplyMode::Inspect {
        return Err(Error::UnsupportedRepository(
            "a mutating `git2 apply` must run through the pending journal".to_owned(),
        ));
    }
    let command_argv = with_subcommand("apply", args);
    run_git_passthrough(cwd, &command_argv)
}

/// Apply a patch through the delegated pending transaction.
///
/// The patch path arguments (including `-` for stdin) are forwarded untouched; stdin is
/// inherited so `git2 apply -` works. A clean result is recorded as one undoable `git2:apply`
/// operation. With `--3way`, conflicts are reported as [`delegate::DelegateStatus::Stopped`]
/// and keep the pending record active.
///
/// # Errors
///
/// Returns an error if the repository is unadopted, another transaction or Git operation is in
/// progress, the arguments request a refused mode, or Git fails without leaving a conflict.
pub fn apply(repo: &LocalRepository, args: &[OsString]) -> Result<DelegateOutcome> {
    apply_with_hook(repo, args, |_| Ok(()))
}

#[doc(hidden)]
pub fn apply_with_hook(
    repo: &LocalRepository,
    args: &[OsString],
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    if apply_mode(args)? != ApplyMode::Mutate {
        return Err(Error::UnsupportedRepository(
            "`git2 apply --check/--stat/--numstat/--summary` is read-only; no journal is needed"
                .to_owned(),
        ));
    }
    let command = DelegateCommand {
        kind: "apply".to_owned(),
        args: with_subcommand("apply", args),
        revisions_to_verify: Vec::new(),
        interactive: false,
        conflict_capable: true,
        quiet: false,
    };
    delegate::run_delegated_command_with_hook(repo, &command, hook)
}

/// Run read-only `git format-patch`; it writes patch files as ordinary external changes.
///
/// # Errors
///
/// Returns an error if Git cannot be started in `cwd`.
pub fn format_patch(cwd: &Path, args: &[OsString]) -> Result<i32> {
    run_git_passthrough(cwd, &with_subcommand("format-patch", args))
}

/// Classify `git2 am` arguments and refuse interactive and orphan-prone modes.
///
/// # Errors
///
/// Returns an error for `-i`/`--interactive`, `--quit`, several lifecycle actions at once, or
/// extra arguments next to `--continue`/`--skip`/`--abort`.
pub fn am_action(args: &[OsString]) -> Result<AmAction> {
    let options = option_segment(args);
    if options.iter().any(is_short_interactive)
        || options.iter().any(|arg| is_flag(arg, "--interactive"))
    {
        return Err(Error::UnsupportedRepository(
            "interactive `git2 am -i` is not supported; run it with ordinary git".to_owned(),
        ));
    }

    let mut action = None;
    for arg in options {
        let bytes = arg.as_os_str().as_encoded_bytes();
        let found = if bytes == b"--continue" {
            Some(AmAction::Continue)
        } else if bytes == b"--skip" {
            Some(AmAction::Skip)
        } else if bytes == b"--abort" {
            Some(AmAction::Abort)
        } else if bytes == b"--quit" {
            return Err(Error::UnsupportedRepository(
                "`git2 am --quit` is refused because it would orphan the pending recovery record; use `git2 am --abort` to restore the pre-command view"
                    .to_owned(),
            ));
        } else if bytes == b"--show-current-patch" || bytes.starts_with(b"--show-current-patch=") {
            Some(AmAction::ShowCurrentPatch)
        } else {
            None
        };
        if let Some(found) = found {
            if action.is_some() {
                return Err(Error::UnsupportedRepository(
                    "`git2 am` accepts only one of --continue, --skip, --abort, or --show-current-patch"
                        .to_owned(),
                ));
            }
            action = Some(found);
        }
    }

    match action {
        None => Ok(AmAction::Start),
        Some(action @ (AmAction::Continue | AmAction::Skip | AmAction::Abort)) => {
            if options.len() != 1 {
                return Err(Error::UnsupportedRepository(
                    "`git2 am --continue/--skip/--abort` accepts no other arguments".to_owned(),
                ));
            }
            Ok(action)
        }
        Some(AmAction::ShowCurrentPatch) => Ok(AmAction::ShowCurrentPatch),
        // `Start` is represented by `None`; the parser never stores it.
        Some(AmAction::Start) => Err(Error::UnsupportedRepository(
            "`git2 am` did not request a lifecycle action".to_owned(),
        )),
    }
}

/// Start `git am` inside the delegated pending transaction.
///
/// # Errors
///
/// Returns an error under the same preconditions as [`apply`]. A conflict leaves
/// `rebase-apply/` and the pending record active and reports
/// [`delegate::DelegateStatus::Stopped`].
pub fn am_start(repo: &LocalRepository, args: &[OsString]) -> Result<DelegateOutcome> {
    am_start_with_hook(repo, args, |_| Ok(()))
}

#[doc(hidden)]
pub fn am_start_with_hook(
    repo: &LocalRepository,
    args: &[OsString],
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    if am_action(args)? != AmAction::Start {
        return Err(Error::UnsupportedRepository(
            "`git2 am` lifecycle actions cannot start a new mailbox series".to_owned(),
        ));
    }
    let command = DelegateCommand {
        kind: "am".to_owned(),
        args: with_subcommand("am", args),
        revisions_to_verify: Vec::new(),
        interactive: false,
        conflict_capable: true,
        quiet: false,
    };
    delegate::run_delegated_command_with_hook(repo, &command, hook)
}

/// Continue a stopped `am` series, keeping the original record and before view.
///
/// # Errors
///
/// Returns an error if there is no matching pending `am` record, recovery HEAD moved, or Git
/// fails.
pub fn am_continue(recovery: &RecoveryRepository) -> Result<DelegateOutcome> {
    am_continue_with_hook(recovery, |_| Ok(()))
}

#[doc(hidden)]
pub fn am_continue_with_hook(
    recovery: &RecoveryRepository,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    resume(recovery, "--continue", hook)
}

/// Skip the patch that stopped an `am` series, keeping the original record and before view.
///
/// # Errors
///
/// Returns the same errors as [`am_continue`].
pub fn am_skip(recovery: &RecoveryRepository) -> Result<DelegateOutcome> {
    am_skip_with_hook(recovery, |_| Ok(()))
}

#[doc(hidden)]
pub fn am_skip_with_hook(
    recovery: &RecoveryRepository,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    resume(recovery, "--skip", hook)
}

/// Abort a stopped `am` series with git2 rollback; `git am --abort` is never run.
///
/// # Errors
///
/// Returns an error if there is no matching pending `am` record, recovery HEAD moved, or the
/// pre-command view cannot be restored.
pub fn am_abort(recovery: &RecoveryRepository) -> Result<DelegateOutcome> {
    delegate::abort_delegated(recovery, "am")
}

/// Run read-only `git am --show-current-patch`.
///
/// # Errors
///
/// Returns an error if Git cannot be started in `cwd`.
pub fn am_show_current_patch(cwd: &Path, args: &[OsString]) -> Result<i32> {
    run_git_passthrough(cwd, &with_subcommand("am", args))
}

fn resume(
    recovery: &RecoveryRepository,
    flag: &str,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    let args = [OsString::from("am"), OsString::from(flag)];
    match flag {
        "--skip" => delegate::skip_delegated_with_hook(recovery, "am", &args, hook),
        _ => delegate::continue_delegated_with_hook(recovery, "am", &args, false, hook),
    }
}

fn reject_apply_refused_flags(args: &[OsString]) -> Result<()> {
    let options = option_segment(args);
    for arg in options {
        for flag in APPLY_PARTIAL_FLAGS {
            if is_flag(arg, flag) {
                return Err(Error::UnsupportedRepository(format!(
                    "`git2 apply {flag}` can leave partial or inconsistent results; commit the result or use ordinary git if you accept that risk"
                )));
            }
        }
        for flag in APPLY_UNSAFE_FLAGS {
            if is_flag(arg, flag) {
                return Err(Error::UnsupportedRepository(format!(
                    "`git2 apply {flag}` would let a patch touch paths outside the worktree; refusing"
                )));
            }
        }
    }
    Ok(())
}

fn with_subcommand(subcommand: &str, args: &[OsString]) -> Vec<OsString> {
    let mut command_argv = Vec::with_capacity(args.len() + 1);
    command_argv.push(OsString::from(subcommand));
    command_argv.extend_from_slice(args);
    command_argv
}

fn option_segment(args: &[OsString]) -> &[OsString] {
    let end = args
        .iter()
        .position(|arg| arg.as_os_str().as_encoded_bytes() == b"--")
        .unwrap_or(args.len());
    &args[..end]
}

fn is_flag(arg: &OsString, flag: &str) -> bool {
    arg.as_os_str().as_encoded_bytes() == flag.as_bytes()
}

fn is_short_interactive(arg: &OsString) -> bool {
    let bytes = arg.as_os_str().as_encoded_bytes();
    bytes.len() > 1 && bytes[0] == b'-' && bytes[1] != b'-' && bytes.contains(&b'i')
}
