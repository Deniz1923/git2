//! Command handlers grouped by domain.

pub(crate) mod debug;
#[cfg(unix)]
pub(crate) mod delegated;
#[cfg(unix)]
pub(crate) mod local;
#[cfg(unix)]
pub(crate) mod recovery;

#[cfg(unix)]
use anyhow::{Context, bail};
#[cfg(unix)]
use git2_core::transaction::{self, Change, PendingPhase, RecoveryRepository, format_change_line};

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
        bail!(
            "a pending transaction {} ({}) exists for {}; run `git2 recover --status`, `git2 recover`, or `git2 recover --rollback` first",
            summary.tx_id,
            phase_label(summary.phase),
            String::from_utf8_lossy(summary.command.as_ref()),
        );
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
