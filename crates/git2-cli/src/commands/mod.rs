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
        // Native mutations are refused while a delegated rebase owns the worktree/index. The
        // interactive workflow still needs an amend, so point at the Git command Git itself
        // expects while stopped at an `edit` todo entry.
        if summary.phase == PendingPhase::Delegated && summary.command.starts_with(b"rebase") {
            message.push_str(
                "; to amend the current commit during an interactive rebase stop, use `git commit --amend`",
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
