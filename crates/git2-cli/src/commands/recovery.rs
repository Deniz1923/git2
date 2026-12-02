//! Recovery, snapshot, inspection, and storage management commands.

use std::ffi::OsString;
use std::io::{self, Write};

use anyhow::{Context, bail};
use git2_core::gc::{self, Options as GcOptions};
use git2_core::oplog::{self, OplogOptions};
use git2_core::recovery::{ContentId, IdPrefix, RecordKind, RecoveryStore};
use git2_core::redo::{self, RedoOutcome};
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::restore;
use git2_core::restore_path::{self, PathRestoreOptions, PathRestoreOutcome};
use git2_core::restore_view_path::{self, ViewPathRestoreOutcome};
use git2_core::sidecar;
use git2_core::transaction::{self, RecoveryOutcome, RecoveryRepository};
use git2_core::undo::{self, UndoOutcome};
use git2_core::verify::{self, PendingAudit};

use super::{ensure_no_pending, phase_label, print_preview_changes};
use crate::cli::{OplogArgs, RestoreArgs, SidecarArgs, SidecarCommand};
use crate::failpoints::gc_failpoint_hook;
#[cfg(debug_assertions)]
use crate::failpoints::test_failpoint_hook;

const WARN_STORE_BYTES: u64 = 5 * 1024 * 1024 * 1024;

#[cfg(unix)]
pub(crate) fn run_adopt(max_file_mib: u64) -> anyhow::Result<()> {
    let max_file_bytes = max_file_mib
        .checked_mul(1024 * 1024)
        .context("--max-file-mib is too large")?;
    let repository =
        LocalRepository::discover(".").context("repository cannot safely be adopted")?;
    let adoption = repository
        .adopt(AdoptOptions { max_file_bytes })
        .context("could not capture the recovery baseline")?;

    println!(
        "adopted {} files ({} bytes) as view {}",
        adoption.file_count, adoption.content_bytes, adoption.view_id
    );
    if adoption.content_bytes >= WARN_STORE_BYTES {
        eprintln!(
            "warning: the baseline contains at least 5 GiB; git2 will not prune recovery data silently"
        );
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn run_checkpoint(message: Option<&str>) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let imported = repository
        .checkpoint_with_message(message.map(str::as_bytes))
        .context("could not save a checkpoint")?;
    if message.is_some() {
        println!(
            "checkpointed {} files ({} bytes) as view {} as operation {}",
            imported.file_count, imported.content_bytes, imported.view_id, imported.operation_id
        );
    } else {
        println!(
            "checkpointed {} files ({} bytes) as view {}",
            imported.file_count, imported.content_bytes, imported.view_id
        );
    }
    Ok(())
}

/// Resolve the one user-supplied view ID argument, full or abbreviated.
#[cfg(unix)]
fn resolve_view_argument(store: &RecoveryStore, raw: &str) -> anyhow::Result<ContentId> {
    let prefix = IdPrefix::parse(raw.as_bytes()).context("invalid --view identifier")?;
    store
        .resolve_prefix(RecordKind::View, &prefix)
        .with_context(|| format!("could not resolve --view {raw}"))
}

#[cfg(unix)]
pub(crate) fn run_restore(args: &RestoreArgs) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    if let Some(raw_view) = &args.view {
        let store = RecoveryStore::open(repository.git_dir())
            .context("repository is not adopted")?
            .with_format(repository.object_format());
        let view = resolve_view_argument(&store, raw_view)?;
        if !args.paths.is_empty() {
            let cwd =
                std::env::current_dir().context("could not determine current working directory")?;
            if args.dry_run {
                let plan = restore_view_path::plan(&repository, &cwd, view, &args.paths)
                    .with_context(|| format!("could not plan path restore from view {view}"))?;
                print_preview_changes(plan.changes());
                return Ok(());
            }
            let outcome = run_restore_view_path_apply(&repository, &cwd, view, &args.paths)
                .with_context(|| format!("could not restore paths from view {view}"))?;
            println!(
                "restored {} path(s) from view {} at view {} as operation {}",
                outcome.matched_paths, view, outcome.after_view, outcome.operation_id
            );
            return Ok(());
        }
        if args.dry_run {
            let plan = restore::plan(&repository, view)
                .with_context(|| format!("could not plan restore to view {view}"))?;
            print_preview_changes(plan.changes());
            return Ok(());
        }

        let operation_id = run_restore_apply(&repository, view)
            .with_context(|| format!("could not restore view {view}"))?;
        println!("restored view {view} as operation {operation_id}");
        return Ok(());
    }

    if args.paths.is_empty() {
        bail!(
            "usage: git2 restore [--staged] [--worktree] [-s <source>] [--] <path>... (or --view <id>)"
        );
    }
    let cwd = std::env::current_dir().context("could not determine current working directory")?;
    let options = PathRestoreOptions {
        staged: args.staged,
        worktree: args.worktree,
        source: args.source.clone(),
    };
    if args.dry_run {
        let plan = restore_path::plan(&repository, &cwd, &options, &args.paths)
            .context("could not plan path restore")?;
        print_preview_changes(plan.changes());
        return Ok(());
    }

    let outcome = run_restore_path_apply(&repository, &cwd, &options, &args.paths)
        .context("could not restore paths")?;
    println!(
        "restored {} path(s) at view {} as operation {}",
        outcome.matched_paths, outcome.after_view, outcome.operation_id
    );
    Ok(())
}

#[cfg(unix)]
pub(crate) fn run_undo(dry_run: bool) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    if dry_run {
        let plan = undo::plan(&repository).context("could not plan undo")?;
        print_preview_changes(plan.changes());
        return Ok(());
    }
    let outcome = run_undo_apply(&repository).context("could not undo latest operation")?;
    println!(
        "undid operation to view {} as operation {}",
        outcome.restored_view, outcome.operation_id
    );
    Ok(())
}

#[cfg(unix)]
pub(crate) fn run_redo(dry_run: bool) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    if dry_run {
        let plan = redo::plan(&repository).context("could not plan redo")?;
        print_preview_changes(plan.changes());
        return Ok(());
    }
    let outcome = run_redo_apply(&repository).context("could not redo latest operation")?;
    println!(
        "redid operation to view {} as operation {}",
        outcome.restored_view, outcome.operation_id
    );
    Ok(())
}

#[cfg(all(unix, debug_assertions))]
fn run_restore_apply(
    repository: &LocalRepository,
    view: ContentId,
) -> git2_core::Result<ContentId> {
    restore::apply_with_hook(repository, view, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_restore_apply(
    repository: &LocalRepository,
    view: ContentId,
) -> git2_core::Result<ContentId> {
    restore::apply(repository, view)
}

#[cfg(all(unix, debug_assertions))]
fn run_restore_view_path_apply(
    repository: &LocalRepository,
    cwd: &std::path::Path,
    view: ContentId,
    paths: &[OsString],
) -> git2_core::Result<ViewPathRestoreOutcome> {
    restore_view_path::apply_with_hook(repository, cwd, view, paths, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_restore_view_path_apply(
    repository: &LocalRepository,
    cwd: &std::path::Path,
    view: ContentId,
    paths: &[OsString],
) -> git2_core::Result<ViewPathRestoreOutcome> {
    restore_view_path::apply(repository, cwd, view, paths)
}

#[cfg(all(unix, debug_assertions))]
fn run_restore_path_apply(
    repository: &LocalRepository,
    cwd: &std::path::Path,
    options: &PathRestoreOptions,
    paths: &[OsString],
) -> git2_core::Result<PathRestoreOutcome> {
    restore_path::apply_with_hook(repository, cwd, options, paths, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_restore_path_apply(
    repository: &LocalRepository,
    cwd: &std::path::Path,
    options: &PathRestoreOptions,
    paths: &[OsString],
) -> git2_core::Result<PathRestoreOutcome> {
    restore_path::apply(repository, cwd, options, paths)
}

#[cfg(all(unix, debug_assertions))]
fn run_undo_apply(repository: &LocalRepository) -> git2_core::Result<UndoOutcome> {
    undo::apply_with_hook(repository, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_undo_apply(repository: &LocalRepository) -> git2_core::Result<UndoOutcome> {
    undo::apply(repository)
}

#[cfg(all(unix, debug_assertions))]
fn run_redo_apply(repository: &LocalRepository) -> git2_core::Result<RedoOutcome> {
    redo::apply_with_hook(repository, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_redo_apply(repository: &LocalRepository) -> git2_core::Result<RedoOutcome> {
    redo::apply(repository)
}

#[cfg(unix)]
pub(crate) fn run_recover(status: bool, rollback: bool) -> anyhow::Result<()> {
    let recovery = RecoveryRepository::open(".").context("repository is not adopted")?;
    if status {
        let Some(summary) =
            transaction::pending(&recovery).context("could not inspect pending transaction")?
        else {
            println!("no pending transaction");
            return Ok(());
        };
        println!("pending transaction {}", summary.tx_id);
        println!("phase: {}", phase_label(summary.phase));
        println!(
            "command: {}",
            String::from_utf8_lossy(summary.command.as_ref())
        );
        println!("before view: {}", summary.before_view);
        println!("target view: {}", summary.target_view);
        println!(
            "progress: {}/{}",
            summary.next_action, summary.total_actions
        );
        println!("operation: {}", summary.operation_id);
        if summary.conflict_state {
            println!(
                "conflict state: present (resolve in Git and run `git2 recover`, or abort with `git2 recover --rollback`)"
            );
        }
        return Ok(());
    }

    let outcome = if rollback {
        transaction::rollback(&recovery).context("could not roll back pending transaction")?
    } else {
        run_transaction_recover(&recovery).context("could not recover pending transaction")?
    };
    match outcome {
        RecoveryOutcome::Clean => println!("no pending transaction"),
        RecoveryOutcome::Aborted { before_view } => {
            println!("aborted unapplied transaction; pre-operation view {before_view} intact");
        }
        RecoveryOutcome::RolledBack { before_view } => {
            println!("rolled back pending transaction to pre-operation view {before_view}");
        }
        RecoveryOutcome::Finalized {
            operation_id,
            after_view,
        } => {
            println!("recovered operation {operation_id} at view {after_view}");
        }
    }
    Ok(())
}

#[cfg(all(unix, debug_assertions))]
fn run_transaction_recover(recovery: &RecoveryRepository) -> git2_core::Result<RecoveryOutcome> {
    transaction::recover_with_hook(recovery, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_transaction_recover(recovery: &RecoveryRepository) -> git2_core::Result<RecoveryOutcome> {
    transaction::recover(recovery)
}

#[cfg(unix)]
pub(crate) fn run_oplog(args: &OplogArgs) -> anyhow::Result<()> {
    let since = args
        .since
        .as_deref()
        .map(|value| oplog::parse_since(value.as_bytes()).context("invalid --since"))
        .transpose()?;
    let recovery = RecoveryRepository::open(".").context("repository is not adopted")?;
    let paths = if args.paths.is_empty() {
        Vec::new()
    } else {
        let cwd =
            std::env::current_dir().context("could not determine current working directory")?;
        oplog::normalize_paths(recovery.workdir(), &cwd, &args.paths)
            .context("invalid --path filter")?
    };
    let options = OplogOptions {
        max_count: args.max_count,
        kind: args.kind.as_deref().map(oplog::kind_filter),
        since,
        paths,
    };
    let store = if let Some(summary) =
        transaction::pending(&recovery).context("could not inspect pending transaction")?
    {
        eprintln!(
            "warning: pending transaction {} ({}); showing last durable history",
            summary.tx_id,
            phase_label(summary.phase)
        );
        recovery.store().clone()
    } else {
        let repository = LocalRepository::discover(".")
            .context("could not open this supported Git repository")?;
        repository
            .import_external_changes()
            .context("could not import changes made outside git2")?;
        RecoveryStore::open(repository.git_dir()).context("repository is not adopted")?
    };
    let entries = oplog::read(&store, &options).context("could not read operation history")?;
    let mut stdout = io::stdout().lock();
    for entry in &entries {
        if args.oneline {
            writeln!(stdout, "{}", oplog::format_oneline(entry))?;
        } else {
            writeln!(stdout, "{}", oplog::format_default_line(entry))?;
            writeln!(stdout, "{}", oplog::format_summary_line(&entry.summary))?;
            if let Some(line) = oplog::format_message_line(&entry.operation) {
                writeln!(stdout, "{line}")?;
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn run_storage(porcelain: bool) -> anyhow::Result<()> {
    let recovery = RecoveryRepository::open(".").context("repository is not adopted")?;
    let store = recovery.store();
    let report = gc::storage(store).context("could not inspect the recovery store")?;
    if porcelain {
        println!("cas_count {}", report.cas_count);
        println!("cas_bytes {}", report.cas_bytes);
        println!("views_count {}", report.views_count);
        println!("views_bytes {}", report.views_bytes);
        println!("operations_count {}", report.operations_count);
        println!("operations_bytes {}", report.operations_bytes);
        println!("retained_objects_count {}", report.retained_objects_count);
        println!("retained_objects_bytes {}", report.retained_objects_bytes);
        println!("pending_count {}", report.pending_count);
        println!("pending_bytes {}", report.pending_bytes);
        println!("top_count {}", report.top_count);
        println!("top_bytes {}", report.top_bytes);
        println!("total_count {}", report.total_count);
        println!("total_bytes {}", report.total_bytes);
        println!("reachable_bytes {}", report.reachable_bytes);
        println!("unreachable_bytes {}", report.unreachable_bytes);
    } else {
        println!(
            "cas: {} files, {} bytes",
            report.cas_count, report.cas_bytes
        );
        println!(
            "views: {} files, {} bytes",
            report.views_count, report.views_bytes
        );
        println!(
            "operations: {} files, {} bytes",
            report.operations_count, report.operations_bytes
        );
        println!(
            "retained objects: {} objects, {} bytes",
            report.retained_objects_count, report.retained_objects_bytes
        );
        println!(
            "pending: {} files, {} bytes",
            report.pending_count, report.pending_bytes
        );
        println!(
            "top-level: {} files, {} bytes",
            report.top_count, report.top_bytes
        );
        println!(
            "total: {} files, {} bytes",
            report.total_count, report.total_bytes
        );
        println!("reachable: {} bytes", report.reachable_bytes);
        println!("unreachable: {} bytes", report.unreachable_bytes);
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn run_gc(
    dry_run: bool,
    keep_last: Option<usize>,
    keep_days: Option<u64>,
    porcelain: bool,
) -> anyhow::Result<()> {
    let recovery = RecoveryRepository::open(".").context("repository is not adopted")?;
    let store = recovery.store();
    let had_horizon = store
        .horizon()
        .context("could not read the collection horizon")?
        .is_some();
    let options = GcOptions {
        keep_last,
        keep_days,
    };
    let (before, deletions, horizon) = if dry_run {
        let plan = gc::plan(store, options).context("garbage collection refused")?;
        (plan.before, plan.deletions, plan.horizon)
    } else {
        let hook = gc_failpoint_hook();
        let outcome = gc::apply_with_hook(store, options, hook)
            .context("garbage collection refused or interrupted")?;
        (outcome.before, outcome.deletions, outcome.horizon)
    };
    let operations = gc::count_namespace(&deletions, "operations");
    let views = gc::count_namespace(&deletions, "views");
    let content = gc::count_namespace(&deletions, "cas");
    let bytes: u64 = deletions.iter().fold(0, |total, item| total + item.bytes);
    let horizon_added = horizon.is_some() && !had_horizon;
    let after_count = before
        .total_count
        .saturating_sub(u64::try_from(deletions.len())?)
        .saturating_add(u64::from(horizon_added));
    let after_bytes = before
        .total_bytes
        .saturating_sub(bytes)
        .saturating_add(if horizon_added { 65 } else { 0 });
    let horizon_text = horizon.map_or_else(|| "-".to_owned(), |id| id.to_string());
    if porcelain {
        println!("dry_run {dry_run}");
        println!("operations_removed {operations}");
        println!("views_removed {views}");
        println!("cas_removed {content}");
        println!("bytes_removed {bytes}");
        println!("before_files {}", before.total_count);
        println!("before_bytes {}", before.total_bytes);
        println!("after_files {after_count}");
        println!("after_bytes {after_bytes}");
        println!("horizon {horizon_text}");
    } else {
        let verb = if dry_run {
            "would be removed"
        } else {
            "removed"
        };
        println!(
            "gc{}: {} operations, {} views, {} CAS payloads {} ({} bytes{})",
            if dry_run { " dry-run" } else { "" },
            operations,
            views,
            content,
            verb,
            bytes,
            if dry_run { "" } else { " saved" }
        );
        println!(
            "before: {} files, {} bytes",
            before.total_count, before.total_bytes
        );
        println!("after: {after_count} files, {after_bytes} bytes");
        println!("horizon: {horizon_text}");
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn run_verify() -> anyhow::Result<()> {
    let recovery = RecoveryRepository::open(".").context("repository is not adopted")?;
    let report = verify::verify(&recovery).context("could not verify the recovery store")?;
    for warning in &report.warnings {
        eprintln!("warning: {warning}");
    }
    if !report.is_ok() {
        for issue in &report.issues {
            eprintln!("error [{}]: {}", issue.scope, issue.message);
        }
        bail!("verification failed with {} issue(s)", report.issues.len());
    }
    let format_label = report
        .object_format
        .map_or_else(|| "unknown".to_owned(), |fmt| fmt.to_string());
    let pending_label = match &report.pending {
        PendingAudit::Clean => "clean".to_owned(),
        PendingAudit::Active { phase, .. } => format!("active ({})", phase_label(*phase)),
        PendingAudit::Delegated { .. } => "delegated".to_owned(),
        PendingAudit::Corrupt => "corrupt".to_owned(),
    };
    println!(
        "verified recovery store ({format_label}): {} operations, {} views, {} CAS payloads ({} retained objects), chain {}, pending: {pending_label}",
        report.operations_checked,
        report.views_checked,
        report.cas_checked,
        report.retained_objects_checked,
        report.chain_length,
    );
    if let Some(horizon) = report.horizon {
        println!("horizon: {horizon}");
    }
    if report.unreachable_records > 0 {
        println!("unreachable: {} record(s)", report.unreachable_records);
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn run_sidecar(args: &SidecarArgs) -> anyhow::Result<()> {
    match &args.command {
        SidecarCommand::Export { archive } => {
            ensure_no_pending()?;
            let recovery = RecoveryRepository::open(".").context("repository is not adopted")?;
            let outcome =
                sidecar::export(&recovery, archive).context("could not export sidecar archive")?;
            let sha_prefix = &outcome.archive_sha256.to_hex()[..12];
            println!(
                "exported sidecar ({} files, {} bytes, sha256 {sha_prefix}) to {}",
                outcome.entry_count,
                outcome.archive_bytes,
                archive.display()
            );
        }
        SidecarCommand::Import { archive } => {
            let repository = LocalRepository::discover(".")
                .context("could not open this supported Git repository")?;
            let outcome = sidecar::import(&repository, archive)
                .context("could not import sidecar archive")?;
            println!(
                "imported sidecar ({} files: {} operations, {} views, {} CAS payloads, HEAD {}) from {}",
                outcome.entry_count,
                outcome.operations,
                outcome.views,
                outcome.cas,
                outcome.head,
                archive.display()
            );
        }
    }
    Ok(())
}
