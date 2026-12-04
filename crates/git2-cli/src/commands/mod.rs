//! Command handlers grouped by domain.

pub(crate) mod debug;
#[cfg(unix)]
pub(crate) mod delegated;
pub(crate) mod docs;
#[cfg(unix)]
pub(crate) mod init;
#[cfg(unix)]
pub(crate) mod local;
#[cfg(unix)]
pub(crate) mod plumbing;
#[cfg(unix)]
pub(crate) mod recovery;

#[cfg(unix)]
use anyhow::Context;
#[cfg(unix)]
use git2_core::{
    Error as CoreError, PendingDetails,
    transaction::{self, Change, PendingPhase, RecoveryRepository, format_change_line},
};

#[cfg(unix)]
pub(crate) const EXIT_CONFLICT: u8 = 1;
#[cfg(unix)]
pub(crate) const EXIT_PENDING: u8 = 3;
#[cfg(unix)]
pub(crate) const EXIT_DIVERGED: u8 = 4;
#[cfg(unix)]
pub(crate) const EXIT_CORRUPT: u8 = 5;
#[cfg(unix)]
pub(crate) const EXIT_HORIZON: u8 = 6;

#[cfg(unix)]
#[derive(Debug)]
pub(crate) struct CliHandledError {
    pub(crate) code: u8,
    pub(crate) message: String,
    pub(crate) already_printed: bool,
}

#[cfg(unix)]
impl std::fmt::Display for CliHandledError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

#[cfg(unix)]
impl std::error::Error for CliHandledError {}

#[cfg(unix)]
pub(crate) const fn phase_label(phase: PendingPhase) -> &'static str {
    match phase {
        PendingPhase::Prepared => "prepared",
        PendingPhase::Applying => "applying",
        PendingPhase::Finalizing => "finalizing",
        PendingPhase::Committed => "committed",
        PendingPhase::Delegated => "delegated",
    }
}

#[cfg(unix)]
pub(crate) fn ensure_no_pending() -> anyhow::Result<()> {
    if let Ok(recovery) = RecoveryRepository::open(".")
        && let Some(summary) =
            transaction::pending(&recovery).context("could not inspect pending transaction")?
    {
        let mut message = format!(
            "a pending transaction {} ({}) exists for {}; run `git2 recover --status`, `git2 recover`, or `git2 recover --rollback` first",
            summary.tx_id,
            phase_label(summary.phase),
            String::from_utf8_lossy(summary.command.as_ref()),
        );
        // A stopped delegated operation is resolved with the same command family, not by
        // replaying the whole journal. Native mutations stay refused, but the hint must name the
        // step that actually finishes it.
        if summary.phase == PendingPhase::Delegated && summary.conflict_state {
            let kind = summary
                .command
                .split(|byte| *byte == b' ')
                .next()
                .map(String::from_utf8_lossy)
                .unwrap_or_default();
            let (finish, abort) =
                git2_core::delegate::finish_and_abort_commands(recovery.git_dir())?;
            message = format!(
                "a stopped `{kind}` operation is in progress; stage resolutions with `git2 add <path>` and run `{finish}`, or restore the previous state with `{abort}`"
            );
        } else if summary.phase == PendingPhase::Delegated && summary.command.starts_with(b"rebase")
        {
            message.push_str(
                "; to amend the current commit during an interactive rebase stop, use `git2 commit --amend`",
            );
        }
        return Err(CoreError::PendingTransaction(Box::new(PendingDetails {
            message,
            tx_id: Some(summary.tx_id.to_hex()),
            phase: Some(phase_label(summary.phase).to_owned()),
            before_view: Some(summary.before_view.to_hex()),
            conflict_state: summary.conflict_state,
        }))
        .into());
    }
    Ok(())
}

/// Refuse pending work for read-only commands, except a stopped delegated operation.
///
/// Read-only commands must remain usable to inspect conflicts, but a native journal in any phase
/// still owns the index and worktree and must be reconciled first.
#[cfg(unix)]
pub(crate) fn ensure_no_pending_read_only() -> anyhow::Result<()> {
    if let Ok(recovery) = RecoveryRepository::open(".")
        && let Some(summary) =
            transaction::pending(&recovery).context("could not inspect pending transaction")?
    {
        if summary.phase == PendingPhase::Delegated && summary.conflict_state {
            return Ok(());
        }
        return Err(CoreError::PendingTransaction(Box::new(PendingDetails {
            message: format!(
                "a pending transaction {} ({}) exists for {}; run `git2 recover --status` or `git2 recover` first",
                summary.tx_id,
                phase_label(summary.phase),
                String::from_utf8_lossy(summary.command.as_ref()),
            ),
            tx_id: Some(summary.tx_id.to_hex()),
            phase: Some(phase_label(summary.phase).to_owned()),
            before_view: Some(summary.before_view.to_hex()),
            conflict_state: summary.conflict_state,
        }))
        .into());
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn print_preview_changes(changes: &[Change]) {
    if changes.is_empty() {
        println!("no changes");
    } else {
        for change in changes {
            println!("{}", format_change_line(change));
        }
    }
}
