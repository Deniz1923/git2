//! Recovery, snapshot, inspection, and storage management commands.

use std::ffi::OsString;
use std::io::{self, Write};

use anyhow::Context;
use git2_core::gc::{self, Options as GcOptions};
use git2_core::migrate::{self, MigrateOptions};
use git2_core::oplog::{self, OplogOptions};
use git2_core::patch::{self, PatchRestoreOptions};
use git2_core::pathspec::Pathspec;
use git2_core::recovery::{ContentId, RecoveryStore};
use git2_core::redo::{self, RedoOutcome};
use git2_core::repack::{self, MaintenanceOptions, RepackOptions};
use git2_core::repository::{AdoptOptions, Adoption, LocalRepository};
use git2_core::restore;
use git2_core::restore_path::{self, PathRestoreOptions, PathRestoreOutcome};
use git2_core::restore_view_path::{self, ViewPathRestoreOutcome};
use git2_core::sidecar;
use git2_core::transaction::{self, RecoveryOutcome, RecoveryRepository};
use git2_core::undo::{self, UndoOutcome};
use git2_core::verify::{self, PendingAudit};
use git2_core::watch::{self, WatchOptions};

use super::{CliHandledError, EXIT_CORRUPT, ensure_no_pending, phase_label, print_preview_changes};
use crate::cli::{CheckpointArgs, OplogArgs, RestoreArgs, SidecarArgs, SidecarCommand};
use crate::failpoints::gc_failpoint_hook;
#[cfg(debug_assertions)]
use crate::failpoints::test_failpoint_hook;
use crate::json_out;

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

    print_adoption(&adoption);
    Ok(())
}

pub(crate) fn print_adoption(adoption: &Adoption) {
    println!(
        "adopted {} files ({} bytes) as view {}",
        adoption.file_count, adoption.content_bytes, adoption.view_id
    );
    if adoption.content_bytes >= WARN_STORE_BYTES {
        eprintln!(
            "warning: the baseline contains at least 5 GiB; git2 will not prune recovery data silently"
        );
    }
}

#[cfg(unix)]
pub(crate) fn run_checkpoint(args: &CheckpointArgs) -> anyhow::Result<()> {
    if args.list_tags {
        let recovery = RecoveryRepository::open(".").context("repository is not adopted")?;
        let tags = recovery
            .store()
            .list_tags()
            .context("could not list checkpoint tags")?;
        if args.json {
            json_out::print_json(&json_out::checkpoint_list_tags_json(&tags));
        } else if tags.is_empty() {
            println!("no checkpoint tags");
        } else {
            for (name, view_id) in tags {
                println!("{name} -> {view_id}");
            }
        }
        return Ok(());
    }
    if let Some(tag_name) = &args.delete_tag {
        ensure_no_pending()?;
        let recovery = RecoveryRepository::open(".").context("repository is not adopted")?;
        let _lock = recovery
            .store()
            .try_lock()
            .context("could not lock recovery store")?;
        let view_id = recovery
            .store()
            .delete_tag(tag_name)
            .with_context(|| format!("could not delete checkpoint tag {tag_name:?}"))?;
        if args.json {
            json_out::print_json(&json_out::checkpoint_delete_tag_json(tag_name, view_id));
        } else {
            println!("deleted checkpoint tag {tag_name} (was view {view_id})");
        }
        return Ok(());
    }
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let imported = repository
        .checkpoint_with_options(
            args.message.as_deref().map(str::as_bytes),
            args.tag.as_deref(),
            args.force,
        )
        .context("could not save a checkpoint")?;
    if args.json {
        json_out::print_json(&json_out::checkpoint_json(
            &imported,
            args.message.as_deref().map(str::as_bytes),
            args.tag.as_deref(),
        ));
    } else if let Some(tag_name) = &args.tag {
        println!(
            "checkpointed {} files ({} bytes) as view {} as operation {} (tag {tag_name})",
            imported.file_count, imported.content_bytes, imported.view_id, imported.operation_id
        );
    } else if args.message.is_some() {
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

/// Resolve the user-supplied `--view` argument: checkpoint tag name or 8–64 hex prefix.
#[cfg(unix)]
fn resolve_view_argument(store: &RecoveryStore, raw: &str) -> anyhow::Result<ContentId> {
    store
        .resolve_view_ref(raw)
        .with_context(|| format!("could not resolve --view {raw}"))
}

#[cfg(unix)]
pub(crate) fn run_restore(args: &RestoreArgs) -> anyhow::Result<()> {
    run_restore_impl(args, false)
}

/// Forward `git checkout <tree-ish> -- <pathspec>` to path restore without deleting index-only
/// paths, matching Git's checkout semantics.
#[cfg(unix)]
pub(crate) fn run_restore_source_only(args: &RestoreArgs) -> anyhow::Result<()> {
    run_restore_impl(args, true)
}

#[cfg(unix)]
fn run_restore_impl(args: &RestoreArgs, source_only: bool) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let mut repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    if args.view.is_none() {
        repository.set_filter_policy(args.filters.policy_override());
    }
    if args.patch {
        let cwd =
            std::env::current_dir().context("could not determine current working directory")?;
        let options = PatchRestoreOptions {
            staged: args.staged,
            worktree: args.worktree,
            source: args.source.clone(),
        };
        run_restore_patch(&repository, &cwd, &options, &args.paths)
            .context("could not restore hunks")?;
        return Ok(());
    }
    if let Some(raw_view) = &args.view {
        let store = RecoveryStore::open(repository.git_dir())
            .context("repository is not adopted")?
            .with_format(repository.object_format());
        let view = resolve_view_argument(&store, raw_view)?;
        return run_restore_view(&repository, args, view);
    }

    if args.paths.is_empty() {
        anyhow::bail!(
            "usage: git2 restore [--staged] [--worktree] [-s <source>] [--] <path>... (or --view <id>)"
        );
    }
    let cwd = std::env::current_dir().context("could not determine current working directory")?;
    let options = PathRestoreOptions {
        staged: args.staged,
        worktree: args.worktree,
        source: args.source.clone(),
        source_only,
    };
    if args.dry_run {
        let plan = restore_path::plan(&repository, &cwd, &options, &args.paths)
            .context("could not plan path restore")?;
        if args.json {
            json_out::print_json(&json_out::preview_changes_json("restore", plan.changes()));
        } else {
            print_preview_changes(plan.changes());
        }
        return Ok(());
    }

    let outcome = run_restore_path_apply(&repository, &cwd, &options, &args.paths)
        .context("could not restore paths")?;
    if args.json {
        json_out::print_json(&json_out::restore_paths_json(&outcome));
    } else {
        println!(
            "restored {} path(s) at view {} as operation {}",
            outcome.matched_paths, outcome.after_view, outcome.operation_id
        );
    }
    Ok(())
}

#[cfg(unix)]
fn run_restore_view(
    repository: &LocalRepository,
    args: &RestoreArgs,
    view: ContentId,
) -> anyhow::Result<()> {
    if !args.paths.is_empty() {
        let cwd =
            std::env::current_dir().context("could not determine current working directory")?;
        if args.dry_run {
            let plan = restore_view_path::plan(repository, &cwd, view, &args.paths)
                .with_context(|| format!("could not plan path restore from view {view}"))?;
            if args.json {
                json_out::print_json(&json_out::preview_changes_json("restore", plan.changes()));
            } else {
                print_preview_changes(plan.changes());
            }
            return Ok(());
        }
        let outcome = run_restore_view_path_apply(repository, &cwd, view, &args.paths)
            .with_context(|| format!("could not restore paths from view {view}"))?;
        if args.json {
            json_out::print_json(&json_out::restore_view_paths_json(view, &outcome));
        } else {
            println!(
                "restored {} path(s) from view {} at view {} as operation {}",
                outcome.matched_paths, view, outcome.after_view, outcome.operation_id
            );
        }
        return Ok(());
    }
    if args.dry_run {
        let plan = restore::plan(repository, view)
            .with_context(|| format!("could not plan restore to view {view}"))?;
        if args.json {
            json_out::print_json(&json_out::preview_changes_json("restore", plan.changes()));
        } else {
            print_preview_changes(plan.changes());
        }
        return Ok(());
    }

    let operation_id = run_restore_apply(repository, view)
        .with_context(|| format!("could not restore view {view}"))?;
    if args.json {
        json_out::print_json(&json_out::restore_view_json(view, operation_id));
    } else {
        println!("restored view {view} as operation {operation_id}");
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn run_undo(dry_run: bool, json: bool) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    if dry_run {
        let plan = undo::plan(&repository).context("could not plan undo")?;
        if json {
            json_out::print_json(&json_out::preview_changes_json("undo", plan.changes()));
        } else {
            print_preview_changes(plan.changes());
        }
        return Ok(());
    }
    let outcome = run_undo_apply(&repository).context("could not undo latest operation")?;
    if json {
        json_out::print_json(&json_out::undo_json(&outcome));
    } else {
        println!(
            "undid operation to view {} as operation {}",
            outcome.restored_view, outcome.operation_id
        );
        for name in &outcome.kept_submodule_modules {
            eprintln!(
                "note: kept .git/modules/{} and its nested history; re-adding needs `git2 submodule add --force` or manual removal of that directory",
                String::from_utf8_lossy(name.as_slice())
            );
        }
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn run_redo(dry_run: bool, json: bool) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    if dry_run {
        let plan = redo::plan(&repository).context("could not plan redo")?;
        if json {
            json_out::print_json(&json_out::preview_changes_json("redo", plan.changes()));
        } else {
            print_preview_changes(plan.changes());
        }
        return Ok(());
    }
    let outcome = run_redo_apply(&repository).context("could not redo latest operation")?;
    if json {
        json_out::print_json(&json_out::redo_json(&outcome));
    } else {
        println!(
            "redid operation to view {} as operation {}",
            outcome.restored_view, outcome.operation_id
        );
    }
    Ok(())
}

#[cfg(all(unix, debug_assertions))]
fn run_restore_patch(
    repository: &LocalRepository,
    cwd: &std::path::Path,
    options: &PatchRestoreOptions,
    paths: &[OsString],
) -> git2_core::Result<patch::PatchOutcome> {
    let palette = super::local::patch_palette(repository);
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    patch::restore_with_hook_colored(
        repository,
        cwd,
        options,
        paths,
        &git2_core::editor::EditorEnv::from_process(),
        &mut stdin,
        &mut stdout,
        &mut stderr,
        palette.as_ref(),
        test_failpoint_hook(),
    )
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_restore_patch(
    repository: &LocalRepository,
    cwd: &std::path::Path,
    options: &PatchRestoreOptions,
    paths: &[OsString],
) -> git2_core::Result<patch::PatchOutcome> {
    let palette = super::local::patch_palette(repository);
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    patch::restore_with_hook_colored(
        repository,
        cwd,
        options,
        paths,
        &git2_core::editor::EditorEnv::from_process(),
        &mut stdin,
        &mut stdout,
        &mut stderr,
        palette.as_ref(),
        |_| Ok(()),
    )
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
pub(crate) fn run_recover(status: bool, rollback: bool, json: bool) -> anyhow::Result<()> {
    let recovery = RecoveryRepository::open(".").context("repository is not adopted")?;
    if status {
        let summary =
            transaction::pending(&recovery).context("could not inspect pending transaction")?;
        if json {
            let conflicts = match &summary {
                Some(item) if item.conflict_state => transaction::unmerged_paths(&recovery)
                    .context("could not inspect conflicted paths")?,
                _ => Vec::new(),
            };
            json_out::print_json(&json_out::recover_status_json(summary.as_ref(), &conflicts));
            return Ok(());
        }
        let Some(summary) = summary else {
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
                "conflict state: present (stage resolutions with `git2 add <path>`, then run `git2 recover` or the matching `--continue`; abort with `git2 recover --rollback`)"
            );
        }
        return Ok(());
    }

    let outcome = if rollback {
        transaction::rollback(&recovery).context("could not roll back pending transaction")?
    } else {
        run_transaction_recover(&recovery).context("could not recover pending transaction")?
    };
    if json {
        json_out::print_json(&json_out::recover_outcome_json(&outcome));
        return Ok(());
    }
    match outcome {
        RecoveryOutcome::Clean => println!("no pending transaction"),
        RecoveryOutcome::Aborted { before_view } => {
            println!("aborted unapplied transaction; pre-operation view {before_view} intact");
        }
        RecoveryOutcome::RolledBack {
            before_view,
            rescue_view,
        } => {
            println!("rolled back pending transaction to pre-operation view {before_view}");
            if let Some(rescue) = rescue_view {
                println!(
                    "saved the pre-rollback live state as view {rescue}; restore it with `git2 restore --view {rescue}`"
                );
            }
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
        Pathspec::default()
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
    let pending_summary =
        transaction::pending(&recovery).context("could not inspect pending transaction")?;
    let store = if let Some(summary) = &pending_summary {
        if !args.json {
            eprintln!(
                "warning: pending transaction {} ({}); showing last durable history",
                summary.tx_id,
                phase_label(summary.phase)
            );
        }
        recovery.store().clone()
    } else {
        let repository = LocalRepository::discover_read_only(".")
            .context("could not open this supported Git repository")?;
        repository
            .import_external_changes_if_safe()
            .context("could not import changes made outside git2")?;
        RecoveryStore::open(repository.git_dir()).context("repository is not adopted")?
    };
    let entries = oplog::read(&store, &options).context("could not read operation history")?;
    if args.json {
        let horizon = store
            .horizon()
            .context("could not inspect collection horizon")?;
        let tags = store
            .list_tags()
            .context("could not inspect checkpoint tags")?;
        json_out::print_json(&json_out::oplog_json(
            &entries,
            pending_summary.as_ref(),
            horizon,
            &tags,
        ));
        return Ok(());
    }
    let color_repository = LocalRepository::discover_read_only(".").ok();
    let enabled = crate::color::resolve_color(
        args.color,
        args.no_color,
        crate::color::ColorKind::Oplog,
        color_repository.as_ref(),
        false,
    );
    let palette = crate::color::palette(color_repository.as_ref(), enabled);
    let _pager = crate::pager::start("oplog", true)?;
    let mut stdout = io::stdout().lock();
    for entry in &entries {
        if args.oneline {
            if let Some(palette) = palette.as_ref() {
                stdout.write_all(&oplog::format_oneline_colored(entry, palette))?;
                stdout.write_all(b"\n")?;
            } else {
                writeln!(stdout, "{}", oplog::format_oneline(entry))?;
            }
        } else {
            if let Some(palette) = palette.as_ref() {
                stdout.write_all(&oplog::format_default_line_colored(entry, palette))?;
                stdout.write_all(b"\n")?;
            } else {
                writeln!(stdout, "{}", oplog::format_default_line(entry))?;
            }
            if let Some(palette) = palette.as_ref() {
                stdout.write_all(&oplog::format_summary_line_colored(&entry.summary, palette))?;
                stdout.write_all(b"\n")?;
            } else {
                writeln!(stdout, "{}", oplog::format_summary_line(&entry.summary))?;
            }
            if let Some(palette) = palette.as_ref() {
                if let Some(line) = oplog::format_message_line_colored(&entry.operation, palette) {
                    stdout.write_all(&line)?;
                    stdout.write_all(b"\n")?;
                }
            } else if let Some(line) = oplog::format_message_line(&entry.operation) {
                writeln!(stdout, "{line}")?;
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn run_storage(porcelain: bool, json: bool) -> anyhow::Result<()> {
    let recovery = RecoveryRepository::open(".").context("repository is not adopted")?;
    let store = recovery.store();
    let report = gc::storage(store).context("could not inspect the recovery store")?;
    if json {
        json_out::print_json(&json_out::storage_json(&report));
        return Ok(());
    }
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
        println!("pseudo_count {}", report.pseudo_count);
        println!("pseudo_bytes {}", report.pseudo_bytes);
        println!("top_count {}", report.top_count);
        println!("top_bytes {}", report.top_bytes);
        println!("total_count {}", report.total_count);
        println!("total_bytes {}", report.total_bytes);
        println!("reachable_bytes {}", report.reachable_bytes);
        println!("unreachable_bytes {}", report.unreachable_bytes);
        println!("packed_cas_bytes {}", report.packed_cas_bytes);
        println!("pack_count {}", report.pack_count);
        println!("recipe_count {}", report.recipe_count);
        println!("dedup_logical_bytes {}", report.dedup_logical_bytes);
    } else {
        println!(
            "cas: {} files, {} bytes",
            report.cas_count, report.cas_bytes
        );
        if report.pack_count > 0 || report.recipe_count > 0 {
            println!(
                "packed cas: {} packs, {} recipes, {} bytes ({} logical bytes)",
                report.pack_count,
                report.recipe_count,
                report.packed_cas_bytes,
                report.dedup_logical_bytes
            );
        }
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
        if report.tags_count > 0 {
            println!(
                "tags: {} files, {} bytes",
                report.tags_count, report.tags_bytes
            );
        }
        if report.pseudo_count > 0 {
            println!(
                "pseudo: {} files, {} bytes",
                report.pseudo_count, report.pseudo_bytes
            );
        }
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
#[allow(clippy::fn_params_excessive_bools)]
pub(crate) fn run_gc(
    dry_run: bool,
    keep_last: Option<usize>,
    keep_days: Option<u64>,
    pack: bool,
    porcelain: bool,
    json: bool,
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
    let (before, deletions, horizon, after_actual) = if dry_run {
        let plan = gc::plan(store, options).context("garbage collection refused")?;
        (plan.before, plan.deletions, plan.horizon, None)
    } else {
        let hook = gc_failpoint_hook();
        let outcome = gc::apply_packed_with_hook(store, options, pack, hook)
            .context("garbage collection refused or interrupted")?;
        (
            outcome.before,
            outcome.deletions,
            outcome.horizon,
            Some(outcome.after),
        )
    };
    let operations = gc::count_namespace(&deletions, "operations");
    let views = gc::count_namespace(&deletions, "views");
    let content = gc::count_namespace(&deletions, "cas");
    let bytes: u64 = deletions.iter().fold(0, |total, item| total + item.bytes);
    let horizon_added = horizon.is_some() && !had_horizon;
    let (after_count, after_bytes) = if let Some(after) = after_actual {
        (after.total_count, after.total_bytes)
    } else {
        (
            before
                .total_count
                .saturating_sub(u64::try_from(deletions.len())?)
                .saturating_add(u64::from(horizon_added)),
            before
                .total_bytes
                .saturating_sub(bytes)
                .saturating_add(if horizon_added { 65 } else { 0 }),
        )
    };
    if json {
        json_out::print_json(&json_out::gc_json(
            dry_run,
            &before,
            &deletions,
            horizon,
            after_count,
            after_bytes,
        ));
        return Ok(());
    }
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
pub(crate) fn run_verify(json: bool) -> anyhow::Result<()> {
    let recovery = RecoveryRepository::open(".").context("repository is not adopted")?;
    let report = verify::verify(&recovery).context("could not verify the recovery store")?;
    if json {
        json_out::print_json(&json_out::verify_json(&report));
        if !report.is_ok() {
            return Err(CliHandledError {
                code: EXIT_CORRUPT,
                message: format!("verification failed with {} issue(s)", report.issues.len()),
                already_printed: true,
            }
            .into());
        }
        return Ok(());
    }
    for warning in &report.warnings {
        eprintln!("warning: {warning}");
    }
    if !report.is_ok() {
        for issue in &report.issues {
            eprintln!("error [{}]: {}", issue.scope, issue.message);
        }
        return Err(CliHandledError {
            code: EXIT_CORRUPT,
            message: format!("verification failed with {} issue(s)", report.issues.len()),
            already_printed: false,
        }
        .into());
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
        "verified recovery store ({format_label}): {} operations, {} views, {} CAS payloads ({} packs, {} recipes, {} retained objects), chain {}, pending: {pending_label}",
        report.operations_checked,
        report.views_checked,
        report.cas_checked,
        report.packs_checked,
        report.recipes_checked,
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
            ensure_no_pending()?;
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
        SidecarCommand::Migrate {
            pack,
            dry_run,
            json,
        } => {
            let repository = LocalRepository::discover_read_only(".")
                .context("could not open this supported Git repository")?;
            let outcome = migrate::migrate_sidecar(
                repository.git_dir(),
                MigrateOptions {
                    dry_run: *dry_run,
                    pack_existing: *pack,
                },
            )
            .context("could not migrate recovery sidecar")?;
            if *json {
                json_out::print_json(&json_out::migrate_json(&outcome, *dry_run));
                return Ok(());
            }
            if outcome.already_migrated {
                println!(
                    "sidecar already at format {} ({} packed records, {} bytes)",
                    outcome.to_format, outcome.packed_records, outcome.bytes_after
                );
            } else if *dry_run {
                println!(
                    "dry-run: sidecar format {} -> {} (would pack {} records, {} -> {} bytes)",
                    outcome.from_format,
                    outcome.to_format,
                    outcome.packed_records,
                    outcome.bytes_before,
                    outcome.bytes_after
                );
            } else {
                println!(
                    "migrated sidecar format {} -> {} ({} packed records, {} -> {} bytes)",
                    outcome.from_format,
                    outcome.to_format,
                    outcome.packed_records,
                    outcome.bytes_before,
                    outcome.bytes_after
                );
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
#[allow(clippy::fn_params_excessive_bools)]
pub(crate) fn run_repack(
    all: bool,
    prune_loose: bool,
    dry_run: bool,
    window: usize,
    depth: usize,
    json: bool,
) -> anyhow::Result<()> {
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let report = repack::repack(
        &repository,
        &RepackOptions {
            all,
            prune_loose,
            dry_run,
            window,
            depth,
        },
    )
    .context("native repack failed")?;
    if json {
        json_out::print_json(&json_out::repack_json(&report, dry_run));
        return Ok(());
    }
    let pack_label = report
        .pack_id
        .as_ref()
        .map_or_else(|| "none".to_owned(), ToString::to_string);
    if dry_run {
        println!(
            "repack dry-run: would pack {} objects ({} deltas) across {} loose and {} existing packs",
            report.objects_packed,
            report.delta_objects,
            report.loose_pruned,
            report.old_packs_pruned
        );
    } else {
        println!(
            "repacked {} objects ({} deltas, pack {pack_label}, {} bytes; pruned {} loose, {} old packs)",
            report.objects_packed,
            report.delta_objects,
            report.bytes_written,
            report.loose_pruned,
            report.old_packs_pruned
        );
    }
    Ok(())
}

#[cfg(unix)]
#[allow(clippy::fn_params_excessive_bools)]
pub(crate) fn run_maintenance(
    no_repack: bool,
    no_pack_sidecar: bool,
    verify: bool,
    no_verify: bool,
    dry_run: bool,
    json: bool,
) -> anyhow::Result<()> {
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let report = repack::run_maintenance(
        &repository,
        &MaintenanceOptions {
            repack_git: !no_repack,
            pack_sidecar: !no_pack_sidecar,
            verify_sidecar: verify || !no_verify,
            dry_run,
        },
    )
    .context("maintenance failed")?;
    if json {
        json_out::print_json(&json_out::maintenance_json(&report, dry_run));
        return Ok(());
    }
    let verb = if dry_run {
        "maintenance dry-run"
    } else {
        "maintenance"
    };
    let repack_summary = report.repack.as_ref().map_or_else(
        || "repack skipped".to_owned(),
        |r| {
            format!(
                "{} git objects ({} deltas, {} loose pruned)",
                r.objects_packed, r.delta_objects, r.loose_pruned
            )
        },
    );
    println!(
        "{verb}: {repack_summary}; sidecar packed {} records ({} -> {} bytes); verified: {}",
        report.sidecar_packed_records,
        report.sidecar_bytes_before,
        report.sidecar_bytes_after,
        report.verified
    );
    Ok(())
}

#[cfg(unix)]
#[allow(clippy::fn_params_excessive_bools)]
pub(crate) fn run_watch(
    debounce_ms: u64,
    max_checkpoints_per_min: u32,
    no_checkpoint: bool,
    status: bool,
    stop: bool,
    json: bool,
) -> anyhow::Result<()> {
    let cwd = std::path::Path::new(".");
    if status {
        let st = watch::watch_status(cwd).context("could not query git2 watch status")?;
        if json {
            json_out::print_json(&json_out::watch_status_json(&st));
        } else if st.running {
            println!(
                "git2 watch running (pid {}, epoch {}, {} checkpoints, {} queries, {} watches)",
                st.pid.map_or_else(|| "?".to_owned(), |p| p.to_string()),
                st.epoch,
                st.checkpoints_recorded,
                st.queries_served,
                st.watch_count
            );
        } else {
            println!("git2 watch is not running");
        }
        return Ok(());
    }
    if stop {
        let stopped = watch::watch_stop(cwd).context("could not stop git2 watch daemon")?;
        if json {
            json_out::print_json(&json_out::watch_stop_json(stopped));
        } else if stopped {
            println!("stopped git2 watch daemon");
        } else {
            println!("no git2 watch daemon is running");
        }
        return Ok(());
    }
    let summary = watch::run_watch(
        cwd,
        WatchOptions {
            debounce_ms,
            max_checkpoints_per_min,
            no_checkpoint,
        },
    )
    .context("git2 watch daemon failed")?;
    if json {
        json_out::print_json(&json_out::watch_summary_json(&summary));
    } else {
        println!(
            "git2 watch stopped: {} checkpoint(s), {} quer(ies), {} overflow(s)",
            summary.checkpoints_recorded, summary.queries_served, summary.overflows
        );
    }
    Ok(())
}
