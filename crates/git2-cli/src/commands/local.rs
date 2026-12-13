//! Native local Git workflow commands.

use std::ffi::{OsStr, OsString};
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use anyhow::{Context, bail};
use git2_core::amend::{self, AmendMessage};
use git2_core::branch::{self, BranchList, BranchOutcome, BranchUpstream, InProgressHead};
use git2_core::checkout as checkout_core;
use git2_core::clean::{self, CleanOptions};
use git2_core::commit::{self, CommitOptions, CommitOutcome};
use git2_core::delegate::{self, ConflictRoute, GitOperationKind};
use git2_core::diff::{DiffOptions, RewriteMode};
use git2_core::hooks::HookOptions;
use git2_core::log::{DateMode, Decorate, LogFormat, LogQuery};
use git2_core::mv::{self, MvOptions};
use git2_core::pathspec::looks_like_pathspec;
use git2_core::recovery::RecoveryStore;
use git2_core::repository::LocalRepository;
use git2_core::reset::{self, ResetMode, ResetOutcome};
use git2_core::rm::{self, RmOptions, RmOutcome};
use git2_core::show::ShowOptions;
use git2_core::signing::SignRequest;
use git2_core::stage::{self, AddOutcome};
use git2_core::stash::{self, StashOptions};
use git2_core::status::{
    IgnoreMode, StatusFormat, StatusOptions, StatusRenderOptions, UntrackedMode,
};
use git2_core::switch::{self, SwitchOutcome, SwitchTarget};
use git2_core::tag::{self, TagOutcome};
use git2_core::transaction::RecoveryRepository;
use git2_core::view_inspect::{self, ViewDiffOptions, ViewRenderOptions};

use super::recovery::{run_restore, run_restore_source_only};
use super::{CliHandledError, ensure_no_pending, ensure_no_pending_read_only};
use crate::cli::{
    BranchArgs, CheckoutArgs, DiffCliArgs, FilterCliFlags, HookCliFlags, RenameThreshold,
    RestoreArgs, StashArgs, StashCommand, SwitchArgs, TagArgs,
};
use crate::failpoints::test_failpoint_hook;
use crate::json_out;

#[cfg(unix)]
#[allow(
    clippy::fn_params_excessive_bools,
    clippy::too_many_arguments,
    clippy::too_many_lines
)]
pub(crate) fn run_status(
    nul: bool,
    find_renames: Option<RenameThreshold>,
    json: bool,
    paths: &[OsString],
    color: Option<git2_core::color::ColorWhen>,
    no_color: bool,
    short: bool,
    long: bool,
    porcelain: Option<&str>,
    branch: bool,
    ignored: Option<&str>,
    untracked_files: Option<&str>,
) -> anyhow::Result<()> {
    ensure_no_pending_read_only()?;
    let repository = LocalRepository::discover_read_only(".")
        .context("could not open this supported Git repository")?;
    if RecoveryStore::exists(repository.git_dir()).context("could not check for recovery data")? {
        repository
            .import_external_changes_if_safe()
            .context("could not import changes made outside git2")?;
    }
    let ignored = match ignored {
        None | Some("no") => IgnoreMode::No,
        Some("traditional") => IgnoreMode::Traditional,
        Some("matching") => IgnoreMode::Matching,
        Some(other) => bail!("invalid ignored mode {other:?}"),
    };
    if ignored == IgnoreMode::Matching && untracked_files == Some("no") {
        eprintln!("fatal: Unsupported combination of ignored and untracked-files arguments");
        return Err(CliHandledError {
            code: 128,
            message: String::new(),
            already_printed: true,
        }
        .into());
    }
    let explicit_format = porcelain.is_some() || short || long || nul;
    let config_short =
        !explicit_format && repository.config_boolean("status.short").unwrap_or(false);
    let format = if let Some(porcelain) = porcelain {
        if porcelain == "v2" {
            StatusFormat::PorcelainV2
        } else {
            StatusFormat::PorcelainV1
        }
    } else if short || config_short {
        StatusFormat::Short
    } else if nul {
        StatusFormat::PorcelainV1
    } else {
        StatusFormat::Long
    };
    let untracked = match untracked_files {
        Some("no") => UntrackedMode::No,
        Some("normal") => UntrackedMode::Normal,
        Some("all") => UntrackedMode::All,
        Some(other) => bail!("invalid untracked-files mode {other:?}"),
        None => configured_untracked(&repository)?,
    };
    // `status.branch` is a default for human and short output; `--porcelain` ignores it.
    let branch = branch
        || (porcelain.is_none()
            && !nul
            && repository.config_boolean("status.branch").unwrap_or(false));
    let rename_threshold = find_renames.map(|threshold| threshold.0);
    let find_renames = find_renames.is_some() || (!json && status_renames_enabled(&repository));
    let compute_untracked =
        if !json && format == StatusFormat::Long && untracked == UntrackedMode::No {
            UntrackedMode::Normal
        } else if json {
            UntrackedMode::All
        } else {
            untracked
        };
    let options = StatusOptions {
        find_renames,
        rename_threshold,
        untracked: compute_untracked,
        ignored: if json { IgnoreMode::No } else { ignored },
    };
    let status = if paths.is_empty() {
        repository
            .status_with_options(options)
            .context("could not calculate status")?
    } else {
        let cwd =
            std::env::current_dir().context("could not determine current working directory")?;
        repository
            .status_with_pathspec(options, &cwd, paths)
            .context("could not calculate status")?
    };
    if json {
        json_out::print_json(&json_out::status_json(&status));
        return Ok(());
    }
    let enabled = crate::color::resolve_color(
        color,
        no_color,
        crate::color::ColorKind::Status,
        Some(&repository),
        false,
    );
    let palette = crate::color::palette(Some(&repository), enabled);
    let _pager = crate::pager::start("status", false)?;
    let colored = if nul
        || matches!(
            format,
            StatusFormat::PorcelainV1 | StatusFormat::PorcelainV2
        ) {
        None
    } else {
        palette.as_ref()
    };
    let quote_high_bytes = repository
        .config_string("core.quotePath")
        .is_none_or(|value| {
            !matches!(
                value.as_slice(),
                b"" | b"0" | b"false" | b"False" | b"FALSE" | b"no" | b"off"
            )
        });
    let relative_paths =
        !nul && matches!(
            format,
            StatusFormat::Long | StatusFormat::Short | StatusFormat::PorcelainV2
        ) && repository
            .config_boolean("status.relativePaths")
            .unwrap_or(true);
    let current_dir = if relative_paths {
        Some(std::env::current_dir().context("could not determine current working directory")?)
    } else {
        None
    };
    let render = StatusRenderOptions {
        format,
        nul,
        branch,
        untracked,
        ignored,
        current_dir: current_dir.as_deref(),
        color: colored,
        quote_high_bytes,
    };
    let output = repository
        .render_status(&status, &render)
        .context("could not render status")?;
    io::stdout()
        .lock()
        .write_all(&output)
        .context("could not write status to standard output")
}

fn configured_untracked(
    repository: &git2_core::repository::ReadOnlyRepository,
) -> anyhow::Result<UntrackedMode> {
    let Some(value) = repository.config_string("status.showUntrackedFiles") else {
        return Ok(UntrackedMode::Normal);
    };
    match value.as_slice() {
        b"no" => Ok(UntrackedMode::No),
        b"normal" => Ok(UntrackedMode::Normal),
        b"all" => Ok(UntrackedMode::All),
        other => bail!(
            "invalid status.showUntrackedFiles value {:?}",
            String::from_utf8_lossy(other)
        ),
    }
}

/// Resolve `status.renames`, defaulting to `diff.renames` and then to enabled.
fn status_renames_enabled(repository: &git2_core::repository::ReadOnlyRepository) -> bool {
    match repository.config_string("status.renames") {
        Some(value) => !matches!(
            value.as_slice(),
            b"" | b"0" | b"false" | b"False" | b"FALSE" | b"no" | b"off"
        ),
        None => repository.configured_rewrites() != RewriteMode::Off,
    }
}

#[cfg(unix)]
#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
pub(crate) fn run_diff(
    staged: bool,
    view: Option<&str>,
    format: &DiffCliArgs,
    json: bool,
    filters: FilterCliFlags,
    args: &[OsString],
    paths: &[OsString],
) -> anyhow::Result<()> {
    ensure_no_pending_read_only()?;
    let cwd = std::env::current_dir().context("could not determine current working directory")?;
    let separator = crate::effective_has_separator();
    if let Some(raw_view) = view {
        let recovery = RecoveryRepository::open(".").context("repository is not adopted")?;
        let store = view_inspect::bound_store(&recovery);
        let base_view = view_inspect::resolve_view_id(&store, raw_view)
            .with_context(|| format!("could not resolve --view {raw_view}"))?;
        let (target_view, resolved_paths) = view_inspect::resolve_view_diff_args(
            &recovery, &cwd, base_view, args, paths, separator,
        )
        .context("could not resolve view diff arguments")?;
        let mut render_options = DiffOptions::default();
        format
            .apply(&mut render_options)
            .map_err(anyhow::Error::msg)?;
        if render_options.stat && render_options.stat_width == 0 {
            render_options.stat_width = crate::color::terminal_width();
        }
        let renames = format
            .explicit_renames()
            .unwrap_or_else(|| apply_rename_config(&recovery));
        let color_repository = LocalRepository::discover(recovery.workdir()).ok();
        let word_diff_color = matches!(format.word_diff, Some(crate::cli::WordDiffArg::Color));
        let enabled = crate::color::resolve_color(
            format.color,
            format.no_color,
            crate::color::ColorKind::Diff,
            color_repository.as_ref(),
            word_diff_color,
        );
        let palette = crate::color::palette(color_repository.as_ref(), enabled);
        let render = ViewRenderOptions {
            stat_width: render_options.stat_width,
            format: render_options.format,
            patch: render_options.patch,
            summary: render_options.summary,
            shortstat: render_options.shortstat,
            unified: render_options.unified,
            renames,
            rename_threshold: render_options.rename_threshold,
            copy_threshold: render_options.copy_threshold,
            word_diff: render_options.word_diff,
            word_diff_regex: render_options.word_diff_regex,
            algorithm: render_options.algorithm,
            palette: palette.as_ref(),
        };
        let options = ViewDiffOptions {
            base_view,
            target_view,
            stat: render_options.stat,
            paths: &resolved_paths,
            render,
        };
        if json {
            let report = view_inspect::diff_views_stat(&recovery, &cwd, &options)
                .context("could not calculate view diff")?;
            json_out::print_json(&json_out::diff_view_stat_json(&report));
            return Ok(());
        }
        let output = view_inspect::diff_views(&recovery, &cwd, &options)
            .context("could not calculate view diff")?;
        let _pager = crate::pager::start("diff", true)?;
        return io::stdout()
            .lock()
            .write_all(&output)
            .context("could not write diff to standard output");
    }
    let mut repository = LocalRepository::discover_read_only(".")
        .context("could not open this supported Git repository")?;
    repository.set_filter_policy(filters.policy_override());
    let (commits, paths) = repository
        .resolve_diff_args(&cwd, args, paths, separator)
        .context("could not resolve diff arguments")?;
    let mut options = DiffOptions {
        staged,
        commits: &commits,
        paths: &paths,
        ..DiffOptions::default()
    };
    format.apply(&mut options).map_err(anyhow::Error::msg)?;
    if options.stat && options.stat_width == 0 {
        options.stat_width = crate::color::terminal_width();
    }
    options.renames = format
        .explicit_renames()
        .unwrap_or_else(|| repository.configured_rewrites());
    if json {
        let report = repository
            .diff_stat(&cwd, &options)
            .context("could not calculate diff")?;
        json_out::print_json(&json_out::diff_git_stat_json(&report));
        return Ok(());
    }
    let word_diff_color = matches!(format.word_diff, Some(crate::cli::WordDiffArg::Color));
    let enabled = crate::color::resolve_color(
        format.color,
        format.no_color,
        crate::color::ColorKind::Diff,
        Some(&repository),
        word_diff_color,
    );
    let palette = crate::color::palette(Some(&repository), enabled);
    options.palette = palette.as_ref();
    let output = repository
        .diff(&cwd, &options)
        .context("could not calculate diff")?;
    let _pager = crate::pager::start("diff", true)?;
    io::stdout()
        .lock()
        .write_all(&output)
        .context("could not write diff to standard output")
}

fn apply_rename_config(recovery: &RecoveryRepository) -> git2_core::diff::RewriteMode {
    LocalRepository::discover_read_only(recovery.workdir())
        .map(|repo| repo.configured_rewrites())
        .unwrap_or_default()
}

#[cfg(unix)]
#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    clippy::fn_params_excessive_bools
)]
pub(crate) fn run_show(
    view: Option<&str>,
    format: &DiffCliArgs,
    oneline: bool,
    pretty: Option<&str>,
    separate: bool,
    first_parent: bool,
    cc: bool,
    json: bool,
    args: &[OsString],
    paths: &[OsString],
) -> anyhow::Result<()> {
    ensure_no_pending_read_only()?;
    if let Some(raw_view) = view {
        let recovery = RecoveryRepository::open(".").context("repository is not adopted")?;
        let store = view_inspect::bound_store(&recovery);
        let view_id = view_inspect::resolve_view_id(&store, raw_view)
            .with_context(|| format!("could not resolve --view {raw_view}"))?;
        if !paths.is_empty() {
            bail!("usage: git2 show --view <view> [<path>] (one path, no `--` separator)");
        }
        if args.len() > 1 {
            bail!("usage: git2 show --view <view> [<path>]");
        }
        let object = args.first().map(OsString::as_os_str);
        if json {
            if let Some(path) = object {
                let cwd = std::env::current_dir()
                    .context("could not determine current working directory")?;
                let report = view_inspect::inspect_view_path(
                    &store,
                    recovery.workdir(),
                    &cwd,
                    view_id,
                    path,
                )
                .with_context(|| format!("could not show path from view {view_id}"))?;
                json_out::print_json(&json_out::show_view_path_json(&report));
            } else {
                let report = view_inspect::inspect_view_metadata(&store, view_id)
                    .with_context(|| format!("could not inspect view {view_id}"))?;
                json_out::print_json(&json_out::show_view_metadata_json(&report));
            }
            return Ok(());
        }
        let _pager = crate::pager::start("show", true)?;
        let mut stdout = io::stdout().lock();
        if let Some(path) = object {
            let cwd =
                std::env::current_dir().context("could not determine current working directory")?;
            view_inspect::show_view_path(
                &store,
                recovery.workdir(),
                &cwd,
                view_id,
                path,
                &mut stdout,
            )
            .with_context(|| format!("could not show path from view {view_id}"))?;
        } else {
            let output = view_inspect::show_view_metadata(&store, view_id)
                .with_context(|| format!("could not inspect view {view_id}"))?;
            stdout
                .write_all(&output)
                .context("could not write view metadata to standard output")?;
        }
        return Ok(());
    }
    let cwd = std::env::current_dir().context("could not determine current working directory")?;
    let repository = LocalRepository::discover_read_only(".")
        .context("could not open this supported Git repository")?;
    let separator = crate::effective_has_separator();
    let (commits, resolved_paths) = repository
        .resolve_show_args(&cwd, args, paths, separator)
        .context("could not resolve show arguments")?;
    if commits.len() > 1 {
        bail!("git2 show accepts at most one revision");
    }
    let object = commits.first().map(String::as_str);
    let mut diff_options = DiffOptions::default();
    format
        .apply(&mut diff_options)
        .map_err(anyhow::Error::msg)?;
    if diff_options.stat && diff_options.stat_width == 0 {
        diff_options.stat_width = crate::color::terminal_width();
    }
    diff_options.renames = format
        .explicit_renames()
        .unwrap_or_else(|| repository.configured_rewrites());
    let word_diff_color = matches!(format.word_diff, Some(crate::cli::WordDiffArg::Color));
    let enabled = crate::color::resolve_color(
        format.color,
        format.no_color,
        crate::color::ColorKind::Diff,
        Some(&repository),
        word_diff_color,
    );
    let palette = crate::color::palette(Some(&repository), enabled);
    diff_options.palette = palette.as_ref();
    let options = ShowOptions {
        oneline,
        format: pretty,
        separate,
        first_parent,
        no_patch: format.no_patch,
        cc,
        paths: &resolved_paths,
        diff: diff_options,
    };
    let output = repository
        .show_with_paths(&cwd, object, &options)
        .context("could not show object")?;
    let _pager = crate::pager::start("show", true)?;
    io::stdout()
        .lock()
        .write_all(&output)
        .context("could not write object to standard output")
}

#[cfg(unix)]
pub(crate) fn run_reset(
    soft: bool,
    _mixed: bool,
    hard: bool,
    commit: &str,
    filters: FilterCliFlags,
) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let mode = if soft {
        ResetMode::Soft
    } else if hard {
        ResetMode::Hard
    } else {
        ResetMode::Mixed
    };
    let mut repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    repository.set_filter_policy(filters.policy_override());
    let outcome = run_reset_apply(&repository, mode, commit)
        .with_context(|| format!("could not reset ({}) to {commit}", mode.as_str()))?;
    println!(
        "reset ({}) to {} at view {} as operation {}",
        mode.as_str(),
        outcome.target_commit,
        outcome.after_view,
        outcome.operation_id
    );
    Ok(())
}

#[cfg(unix)]
pub(crate) fn run_add(
    all: bool,
    patch: bool,
    filters: FilterCliFlags,
    paths: &[OsString],
) -> anyhow::Result<()> {
    if patch {
        ensure_no_pending()?;
        let cwd =
            std::env::current_dir().context("could not determine current working directory")?;
        let mut repository = LocalRepository::discover(".")
            .context("could not open this supported Git repository")?;
        repository.set_filter_policy(filters.policy_override());
        return run_add_patch(&repository, &cwd, paths);
    }
    ensure_no_pending_read_only()?;
    if let Some(route) = current_conflict_route()? {
        return match route {
            ConflictRoute::Owned { .. } => run_conflict_add(all, paths),
            ConflictRoute::Foreign { .. } => run_foreign_add(all, paths),
        };
    }
    ensure_no_pending()?;
    let cwd = std::env::current_dir().context("could not determine current working directory")?;
    let mut repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    repository.set_filter_policy(filters.policy_override());
    let outcome =
        run_add_apply(&repository, &cwd, all, paths).context("could not stage changes")?;
    println!(
        "staged {} entries (removed {}) at view {} as operation {}",
        outcome.staged_count, outcome.removed_count, outcome.after_view, outcome.operation_id
    );
    Ok(())
}

/// Detect a stopped merge/rebase/cherry-pick/revert/am for the resolution commands.
#[cfg(unix)]
fn current_conflict_route() -> anyhow::Result<Option<ConflictRoute>> {
    let repository = LocalRepository::discover_read_only(".")
        .context("could not open this supported Git repository")?;
    delegate::conflict_route(&repository).context("could not inspect the in-progress operation")
}

#[cfg(unix)]
fn run_conflict_add(all: bool, paths: &[OsString]) -> anyhow::Result<()> {
    let cwd = std::env::current_dir().context("could not determine current working directory")?;
    let recovery =
        RecoveryRepository::open(".").context("repository is not adopted or is unsafe")?;
    if !paths.is_empty() {
        git2_core::pathspec::Pathspec::parse(recovery.workdir(), &cwd, paths)
            .context("could not validate paths")?;
    }
    let step = git2_core::sequencer::conflict_add_with_hook(
        &recovery,
        &cwd,
        all,
        paths,
        test_failpoint_hook(),
    )
    .context("could not stage conflict resolutions")?;
    if let Some(operation_id) = step.operation_id {
        println!(
            "staged conflict resolutions at view {} as operation {operation_id}",
            step.after_view
        );
    }
    Ok(())
}

#[cfg(unix)]
fn run_foreign_add(all: bool, paths: &[OsString]) -> anyhow::Result<()> {
    let cwd = std::env::current_dir().context("could not determine current working directory")?;
    let mut args = vec![OsString::from("add")];
    if all {
        args.push(OsString::from("-A"));
    }
    if !paths.is_empty() {
        args.push(OsString::from("--"));
        args.extend(paths.iter().cloned());
    }
    let code = delegate::run_git_passthrough(&cwd, &args).context("could not run `git add`")?;
    super::delegated::passthrough_exit(code)
}

#[cfg(all(unix, debug_assertions))]
fn run_add_patch(
    repository: &LocalRepository,
    cwd: &std::path::Path,
    paths: &[OsString],
) -> anyhow::Result<()> {
    let palette = patch_palette(repository);
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    git2_core::patch::add_with_hook_colored(
        repository,
        cwd,
        paths,
        &git2_core::editor::EditorEnv::from_process(),
        &mut stdin,
        &mut stdout,
        &mut stderr,
        palette.as_ref(),
        test_failpoint_hook(),
    )
    .context("could not stage hunks")?;
    Ok(())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_add_patch(
    repository: &LocalRepository,
    cwd: &std::path::Path,
    paths: &[OsString],
) -> anyhow::Result<()> {
    let palette = patch_palette(repository);
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    git2_core::patch::add_with_hook_colored(
        repository,
        cwd,
        paths,
        &git2_core::editor::EditorEnv::from_process(),
        &mut stdin,
        &mut stdout,
        &mut stderr,
        palette.as_ref(),
        |_| Ok(()),
    )
    .context("could not stage hunks")?;
    Ok(())
}

#[cfg(unix)]
pub(crate) fn patch_palette(repository: &LocalRepository) -> Option<git2_core::color::Palette> {
    // Git only colors interactive prompts when stdout is a terminal.
    if !crate::color::stdout_is_tty() {
        return None;
    }
    let diff = crate::color::resolve_color(
        None,
        false,
        crate::color::ColorKind::Diff,
        Some(repository),
        false,
    );
    let interactive = crate::color::resolve_color(
        None,
        false,
        crate::color::ColorKind::Interactive,
        Some(repository),
        false,
    );
    crate::color::palette(Some(repository), diff || interactive)
}

#[cfg(unix)]
#[allow(clippy::fn_params_excessive_bools, clippy::too_many_arguments)]
pub(crate) fn run_rm(
    recursive: bool,
    force: bool,
    cached: bool,
    dry_run: bool,
    quiet: bool,
    ignore_unmatch: bool,
    filters: FilterCliFlags,
    paths: &[OsString],
) -> anyhow::Result<()> {
    ensure_no_pending_read_only()?;
    if let Some(route) = current_conflict_route()? {
        return match route {
            ConflictRoute::Owned { kind, .. } => run_conflict_rm(
                &kind,
                recursive,
                force,
                cached,
                dry_run,
                quiet,
                ignore_unmatch,
                paths,
            ),
            ConflictRoute::Foreign { kind } => Err(foreign_operation_hint("rm", kind)),
        };
    }
    ensure_no_pending()?;
    let cwd = std::env::current_dir().context("could not determine current working directory")?;
    let mut repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    repository.set_filter_policy(filters.policy_override());
    let options = RmOptions {
        recursive,
        force,
        cached,
        dry_run,
        quiet,
        ignore_unmatch,
        paths: paths.to_vec(),
    };
    if dry_run {
        let plan = rm_git_error(rm::plan(&repository, &cwd, &options))?;
        return write_rm_entries(
            plan.entries.iter().map(|entry| entry.path.as_slice()),
            quiet,
        );
    }
    let outcome = rm_git_error(run_rm_apply(&repository, &cwd, &options))?;
    write_rm_entries(
        outcome.entries.iter().map(|entry| entry.path.as_slice()),
        quiet,
    )
}

#[cfg(unix)]
#[allow(clippy::fn_params_excessive_bools, clippy::too_many_arguments)]
fn run_conflict_rm(
    _kind: &str,
    recursive: bool,
    force: bool,
    cached: bool,
    dry_run: bool,
    quiet: bool,
    ignore_unmatch: bool,
    paths: &[OsString],
) -> anyhow::Result<()> {
    let cwd = std::env::current_dir().context("could not determine current working directory")?;
    let recovery =
        RecoveryRepository::open(".").context("repository is not adopted or is unsafe")?;
    delegate::ensure_conflict_rm_safe(&recovery, &cwd, paths, cached || dry_run)
        .context("could not remove conflicted paths safely")?;
    git2_core::sequencer::conflict_rm_with_hook(
        &recovery,
        &cwd,
        recursive,
        force,
        cached,
        dry_run,
        quiet,
        ignore_unmatch,
        paths,
        test_failpoint_hook(),
    )
    .context("could not remove conflicted paths")?;
    Ok(())
}

#[cfg(unix)]
fn foreign_operation_hint(action: &str, kind: GitOperationKind) -> anyhow::Error {
    let continue_hint = kind.continue_command().map_or_else(String::new, |command| {
        format!(" or `git {command} --continue`")
    });
    anyhow::anyhow!(
        "a {} is in progress that git2 did not start; `git2 {action}` is only supported inside a git2-started operation; finish it with `git {}`{continue_hint}",
        kind.as_str(),
        kind.as_str()
    )
}

#[cfg(unix)]
fn write_rm_entries<'a>(
    entries: impl Iterator<Item = &'a [u8]>,
    quiet: bool,
) -> anyhow::Result<()> {
    if quiet {
        return Ok(());
    }
    let mut stdout = io::stdout().lock();
    for path in entries {
        stdout.write_all(&rm::format_rm_line(path))?;
    }
    Ok(())
}

/// Print Git-format rm refusals without the generic `Error:` prefix and preserve Git's exit
/// status: `fatal:` pathspec/recursion errors use 128, safety refusals use 1.
#[cfg(unix)]
fn rm_git_error<T>(result: git2_core::Result<T>) -> anyhow::Result<T> {
    match result {
        Ok(value) => Ok(value),
        Err(git2_core::Error::UnsupportedRepository(message))
            if message.starts_with("fatal:") || message.starts_with("error:") =>
        {
            let code = if message.starts_with("fatal:") {
                128
            } else {
                1
            };
            eprintln!("{message}");
            Err(CliHandledError {
                code,
                message,
                already_printed: true,
            }
            .into())
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(unix)]
pub(crate) fn run_clean(
    dry_run: bool,
    force: bool,
    dirs: bool,
    paths: &[OsString],
) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let cwd = std::env::current_dir().context("could not determine current working directory")?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let options = CleanOptions {
        dry_run,
        force,
        dirs,
        paths: paths.to_vec(),
    };
    let cwd_rel = clean::cwd_relative(&repository, &cwd)?;
    if dry_run || !force {
        let plan = clean::plan(&repository, &cwd, &options).context("could not plan clean")?;
        let mut stdout = io::stdout().lock();
        for entry in &plan.entries {
            writeln!(
                stdout,
                "{}",
                clean::format_clean_line("Would remove ", entry, cwd_rel.as_slice())
            )?;
        }
        return Ok(());
    }
    let outcome =
        run_clean_apply(&repository, &cwd, &options).context("could not clean untracked files")?;
    let mut stdout = io::stdout().lock();
    for entry in &outcome.entries {
        writeln!(
            stdout,
            "{}",
            clean::format_clean_line("Removing ", entry, cwd_rel.as_slice())
        )?;
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn run_mv(options: &MvOptions, verbose: bool) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let cwd = std::env::current_dir().context("could not determine current working directory")?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let dry_run = options.dry_run;
    let plan = mv::plan(&repository, &cwd, options).context("could not plan move")?;
    let mut stdout = io::stdout().lock();
    if dry_run {
        for moved in &plan.checked {
            write_checking_line(&mut stdout, moved)?;
        }
    }
    if let Some(issue) = &plan.issue {
        let mut stderr = io::stderr().lock();
        stderr.write_all(b"fatal: ")?;
        stderr.write_all(issue)?;
        stderr.write_all(b"\n")?;
        stderr.flush()?;
        return Err(super::CliHandledError {
            code: 128,
            message: String::new(),
            already_printed: true,
        }
        .into());
    }
    if dry_run {
        for moved in &plan.renamed {
            write_renaming_line(&mut stdout, moved)?;
        }
        return Ok(());
    }
    let outcome = run_mv_apply(&repository, &cwd, options).context("could not move files")?;
    if verbose {
        for moved in &outcome.moves {
            write_renaming_line(&mut stdout, moved)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn write_checking_line(out: &mut impl Write, moved: &git2_core::mv::MvMove) -> std::io::Result<()> {
    out.write_all(b"Checking rename of '")?;
    out.write_all(&moved.source)?;
    out.write_all(b"' to '")?;
    out.write_all(&moved.destination)?;
    out.write_all(b"'\n")
}

#[cfg(unix)]
fn write_renaming_line(out: &mut impl Write, moved: &git2_core::mv::MvMove) -> std::io::Result<()> {
    out.write_all(b"Renaming ")?;
    out.write_all(&moved.source)?;
    out.write_all(b" to ")?;
    out.write_all(&moved.destination)?;
    out.write_all(b"\n")
}

#[cfg(unix)]
pub(crate) fn run_stash(args: StashArgs) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let mut repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    repository.set_filter_policy(args.filters.policy_override());
    match args.command {
        None | Some(StashCommand::Push { .. }) => {
            let (include_untracked, message) = match &args.command {
                Some(StashCommand::Push {
                    include_untracked,
                    message,
                }) => (*include_untracked, message.clone()),
                _ => (args.include_untracked, args.message.clone()),
            };
            let options = StashOptions {
                include_untracked,
                message,
            };
            let outcome = stash::push_with_hook(&repository, &options, test_failpoint_hook())
                .context("could not stash local changes")?;
            let Some(outcome) = outcome else {
                println!("No local changes to save");
                return Ok(());
            };
            let mut stdout = io::stdout().lock();
            stdout.write_all(&outcome.message)?;
            stdout.write_all(b"\n")?;
        }
        Some(StashCommand::List) => {
            let entries = stash::list(&repository).context("could not list stash entries")?;
            let mut stdout = io::stdout().lock();
            for entry in entries {
                stdout.write_all(format!("stash@{{{}}}: ", entry.position).as_bytes())?;
                stdout.write_all(&entry.message)?;
                stdout.write_all(b"\n")?;
            }
        }
        Some(StashCommand::Show { patch, stash }) => {
            let output = stash::show(&repository, stash.as_deref(), patch)
                .context("could not show the stash")?;
            io::stdout().lock().write_all(&output)?;
        }
        Some(StashCommand::Apply { index, stash }) => {
            stash::apply_with_hook(
                &repository,
                stash.as_deref(),
                false,
                index,
                test_failpoint_hook(),
            )
            .context("could not apply the stash")?;
        }
        Some(StashCommand::Pop { index, stash }) => {
            let outcome = stash::apply_with_hook(
                &repository,
                stash.as_deref(),
                true,
                index,
                test_failpoint_hook(),
            )
            .context("could not pop the stash")?;
            io::stdout().lock().write_all(&outcome.message)?;
            println!();
        }
        Some(StashCommand::Drop { stash }) => {
            let outcome =
                stash::drop_with_hook(&repository, stash.as_deref(), test_failpoint_hook())
                    .context("could not drop the stash entry")?;
            io::stdout().lock().write_all(&outcome.message)?;
            println!();
        }
    }
    Ok(())
}

#[cfg(unix)]
#[allow(clippy::fn_params_excessive_bools, clippy::too_many_arguments)]
pub(crate) fn run_commit(
    amend: bool,
    messages: &[String],
    file: Option<&OsStr>,
    edit: bool,
    no_edit: bool,
    cleanup: Option<&str>,
    gpg_sign: Option<&Option<String>>,
    no_gpg_sign: bool,
    flags: HookCliFlags,
) -> anyhow::Result<()> {
    ensure_no_pending_read_only()?;
    if let Some(route) = current_conflict_route()? {
        return match route {
            ConflictRoute::Owned { .. } => run_conflict_commit(
                amend,
                messages,
                file,
                edit,
                no_edit,
                cleanup,
                gpg_sign,
                no_gpg_sign,
                flags,
            ),
            ConflictRoute::Foreign { kind } => Err(foreign_operation_hint("commit", kind)),
        };
    }
    if no_edit && !amend {
        bail!("--no-edit requires --amend");
    }
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let options = CommitOptions {
        sign: commit_sign_request(gpg_sign, no_gpg_sign),
        hooks: HookOptions::resolve(&repository, flags.run_hooks, flags.no_verify)
            .context("could not resolve hook policy")?,
    };
    let has_message = !messages.is_empty() || file.is_some();

    if amend {
        let prepared = if no_edit && !has_message && !edit {
            None
        } else {
            let initial = if !messages.is_empty() {
                join_messages(messages)
            } else if let Some(file) = file {
                read_message_source(file)?
            } else {
                amend::head_message(&repository)
                    .context("could not read the current commit message")?
                    .to_vec()
            };
            let open_editor = edit || (!has_message && !no_edit);
            let cleanup = resolve_cleanup(cleanup, open_editor)?;
            let message = commit::prepare_commit_message(
                &repository,
                Some(&initial),
                true,
                open_editor,
                cleanup,
            )
            .context("could not prepare the commit message")?;
            Some(message)
        };
        let selection = match prepared.as_ref() {
            Some(message) => AmendMessage::Bytes(message.as_slice()),
            None => AmendMessage::NoEdit,
        };
        let outcome = run_commit_amend_apply(&repository, selection, options)
            .context("could not amend commit")?;
        println!(
            "amended {} (tree {}) at view {} as operation {}",
            outcome.commit_oid, outcome.tree_oid, outcome.after_view, outcome.operation_id
        );
        for warning in &outcome.warnings {
            eprintln!("{warning}");
        }
    } else {
        let initial = if !messages.is_empty() {
            Some(join_messages(messages))
        } else if let Some(file) = file {
            Some(read_message_source(file)?)
        } else {
            None
        };
        let open_editor = edit || initial.is_none();
        let cleanup = resolve_cleanup(cleanup, open_editor)?;
        let message = commit::prepare_commit_message(
            &repository,
            initial.as_deref(),
            false,
            open_editor,
            cleanup,
        )
        .context("could not prepare the commit message")?;
        let outcome = run_commit_apply(&repository, message.as_slice(), options)
            .context("could not create commit")?;
        println!(
            "committed {} (tree {}) at view {} as operation {}",
            outcome.commit_oid, outcome.tree_oid, outcome.after_view, outcome.operation_id
        );
        for warning in &outcome.warnings {
            eprintln!("{warning}");
        }
    }
    Ok(())
}

#[cfg(unix)]
#[allow(clippy::fn_params_excessive_bools, clippy::too_many_arguments)]
fn run_conflict_commit(
    amend: bool,
    messages: &[String],
    file: Option<&OsStr>,
    edit: bool,
    no_edit: bool,
    cleanup: Option<&str>,
    gpg_sign: Option<&Option<String>>,
    no_gpg_sign: bool,
    _flags: HookCliFlags,
) -> anyhow::Result<()> {
    let cwd = std::env::current_dir().context("could not determine current working directory")?;
    let recovery =
        RecoveryRepository::open(".").context("repository is not adopted or is unsafe")?;
    let interactive = edit || (!no_edit && messages.is_empty() && file.is_none());
    let resolved_cleanup = resolve_cleanup(cleanup, interactive)?;
    let options = git2_core::sequencer::ConflictCommitOptions {
        amend,
        messages,
        file,
        edit,
        no_edit,
        cleanup: resolved_cleanup,
        sign: commit_sign_request(gpg_sign, no_gpg_sign),
    };
    let step = git2_core::sequencer::conflict_commit_with_hook(
        &recovery,
        &cwd,
        &options,
        test_failpoint_hook(),
    )
    .context("could not commit conflict resolutions")?;
    if let Some(operation_id) = step.operation_id {
        println!(
            "committed at view {} as operation {operation_id}",
            step.after_view
        );
    } else if step.still_active {
        let (finish, _) = delegate::finish_and_abort_commands(recovery.git_dir())?;
        println!(
            "commit recorded; the {} is still active; run `{finish}` when ready",
            step.kind
        );
    }
    Ok(())
}

#[cfg(unix)]
fn resolve_cleanup(
    cleanup: Option<&str>,
    open_editor: bool,
) -> anyhow::Result<Option<commit::CleanupMode>> {
    match cleanup {
        None => Ok(None),
        // `default` ignores `commit.cleanup` and restores Git's built-in edit/no-edit choice.
        Some("default") => Ok(Some(if open_editor {
            commit::CleanupMode::Strip
        } else {
            commit::CleanupMode::Whitespace
        })),
        Some(value) => commit::CleanupMode::parse(value)
            .map(Some)
            .context("invalid --cleanup mode"),
    }
}

#[cfg(unix)]
fn join_messages(messages: &[String]) -> Vec<u8> {
    let mut out = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        if index > 0 {
            out.push(b'\n');
        }
        out.extend_from_slice(message.as_bytes());
        if !out.ends_with(b"\n") {
            out.push(b'\n');
        }
    }
    out
}

#[cfg(unix)]
fn read_message_source(path: &OsStr) -> anyhow::Result<Vec<u8>> {
    if path == OsStr::new("-") {
        let mut bytes = Vec::new();
        std::io::stdin()
            .read_to_end(&mut bytes)
            .context("could not read the commit message from standard input")?;
        return Ok(bytes);
    }
    std::fs::read(path).with_context(|| format!("could not read message file {}", path.display()))
}

#[cfg(unix)]
fn commit_sign_request(gpg_sign: Option<&Option<String>>, no_gpg_sign: bool) -> SignRequest<'_> {
    if no_gpg_sign {
        SignRequest::NoSign
    } else if let Some(key) = gpg_sign {
        SignRequest::Sign(key.as_deref())
    } else {
        SignRequest::Configured
    }
}

#[cfg(unix)]
#[allow(clippy::too_many_lines)] // One field per LogQuery flag keeps the mapping auditable.
pub(crate) fn run_log(args: &crate::cli::LogArgs) -> anyhow::Result<()> {
    ensure_no_pending_read_only()?;
    let repository = LocalRepository::discover_read_only(".")
        .context("could not open this supported Git repository")?;
    let cwd = std::env::current_dir().context("could not determine current working directory")?;
    let separator = crate::effective_has_separator();
    let (revisions, paths) = repository
        .resolve_log_args(&cwd, &args.args, &args.paths, separator)
        .context("could not resolve log arguments")?;

    let format = if let Some(raw) = args.format.as_deref().or(args.pretty.as_deref()) {
        parse_log_format(raw)?
    } else if args.oneline {
        LogFormat::Oneline
    } else {
        LogFormat::Medium
    };
    let date = args
        .date
        .as_deref()
        .map(parse_date_mode)
        .transpose()?
        .unwrap_or(DateMode::Default);
    let decorate = if args.no_decorate {
        Decorate::None
    } else if let Some(raw) = args.decorate.as_deref() {
        match raw.to_ascii_lowercase().as_str() {
            "short" | "true" | "yes" | "1" | "on" => Decorate::Short,
            "full" => Decorate::Full,
            "no" | "false" | "0" | "off" => Decorate::None,
            "auto" => Decorate::Auto,
            other => bail!("invalid --decorate value {other:?}"),
        }
    } else {
        Decorate::Auto
    };
    let enabled = crate::color::resolve_color(
        args.color,
        args.no_color,
        crate::color::ColorKind::Diff,
        Some(&repository),
        false,
    );
    let palette = crate::color::palette(Some(&repository), enabled);
    let query = LogQuery {
        revisions,
        paths,
        max_count: args.max_count,
        skip: args.skip.unwrap_or(0),
        all: args.all,
        branches: args.branches,
        tags: args.tags,
        remotes: args.remotes,
        first_parent: args.first_parent,
        merges: args.merges,
        no_merges: args.no_merges,
        reverse: args.reverse,
        topo_order: args.topo_order,
        date_order: args.date_order,
        full_history: args.full_history,
        walk_reflogs: args.walk_reflogs,
        grep_reflog: args.grep_reflog.clone(),
        format,
        date,
        date_explicit: args.date.is_some(),
        abbrev: args.abbrev.unwrap_or(7),
        oneline_full: args.no_abbrev_commit,
        abbrev_header: args.abbrev_commit,
        decorate,
        stdout_is_tty: io::stdout().is_terminal(),
        graph: args.graph,
        stat: args.stat,
        stat_width: crate::color::terminal_width(),
        patch: args.patch,
        name_only: args.name_only,
        name_status: args.name_status,
        numstat: args.numstat,
        raw: args.raw,
        author: args.author.clone(),
        committer: args.committer.clone(),
        grep: args.grep.clone(),
        all_match: args.all_match,
        ignore_case: args.ignore_case,
        since: args.since.clone(),
        until: args.until.clone(),
        renames: if args.no_renames {
            RewriteMode::Off
        } else if args.find_copies_harder {
            RewriteMode::CopiesHarder
        } else if args.find_copies.is_some() {
            RewriteMode::Copies
        } else {
            RewriteMode::Renames
        },
        rename_threshold: args.find_renames.map(|value| value.0),
        copy_threshold: args
            .find_copies
            .map(|value| value.0)
            .or(args.find_renames.map(|value| value.0)),
        palette,
    };
    let _pager = crate::pager::start("log", true)?;
    let mut stdout = io::stdout().lock();
    repository
        .run_log(&cwd, &query, &mut stdout)
        .context("could not walk commit history")?;
    Ok(())
}

#[cfg(unix)]
fn parse_log_format(raw: &str) -> anyhow::Result<LogFormat> {
    if let Some(template) = raw.strip_prefix("format:") {
        return Ok(LogFormat::Pretty {
            template: template.to_owned(),
            separator: true,
        });
    }
    if let Some(template) = raw.strip_prefix("tformat:") {
        return Ok(LogFormat::Pretty {
            template: template.to_owned(),
            separator: false,
        });
    }
    Ok(match raw {
        "oneline" => LogFormat::OnelinePretty,
        "short" => LogFormat::Short,
        "medium" => LogFormat::Medium,
        "full" => LogFormat::Full,
        "fuller" => LogFormat::Fuller,
        "raw" => LogFormat::Raw,
        "" => LogFormat::Pretty {
            template: String::new(),
            separator: false,
        },
        other if other.contains('%') => LogFormat::Pretty {
            template: other.to_owned(),
            separator: false,
        },
        other => bail!("invalid --pretty/--format value {other:?}"),
    })
}

#[cfg(unix)]
fn parse_date_mode(raw: &str) -> anyhow::Result<DateMode> {
    Ok(match raw {
        "default" => DateMode::Default,
        "iso" | "iso8601" => DateMode::Iso,
        "iso-strict" | "iso8601-strict" => DateMode::IsoStrict,
        "relative" => DateMode::Relative,
        "local" => DateMode::Local,
        "short" => DateMode::Short,
        "raw" => DateMode::Raw,
        "unix" => DateMode::Unix,
        other => bail!("invalid --date value {other:?}"),
    })
}

#[cfg(unix)]
#[allow(clippy::too_many_lines)]
pub(crate) fn run_branch(args: &BranchArgs) -> anyhow::Result<()> {
    if args.list
        || (args.args.is_empty() && !args.delete && !args.force_delete && !args.move_branch)
    {
        ensure_no_pending_read_only()?;
        let repository = LocalRepository::discover_read_only(".")
            .context("could not open this supported Git repository")?;
        let listing = repository
            .list_branches()
            .context("could not list branches")?;
        let enabled = crate::color::resolve_color(
            args.color,
            args.no_color,
            crate::color::ColorKind::Branch,
            Some(&repository),
            false,
        );
        let palette = crate::color::palette(Some(&repository), enabled);
        let mut stdout = io::stdout().lock();
        let mut rows = branch_rows(&listing, args.all, args.remotes);
        if args.list && !args.args.is_empty() {
            rows.retain(|row| {
                args.args
                    .iter()
                    .any(|pattern| branch::name_matches(pattern.as_bytes(), &row.name))
            });
        }
        let width = if args.verbose > 0 {
            rows.iter().map(|row| row.name.len()).max().unwrap_or(0)
        } else {
            0
        };
        for row in &rows {
            stdout.write_all(if row.current {
                b"* "
            } else if row.checked_out_elsewhere {
                b"+ "
            } else {
                b"  "
            })?;
            let mut label = row.name.clone();
            while label.len() < width {
                label.push(b' ');
            }
            if let Some(palette) = palette.as_ref() {
                let slot = if row.current {
                    &palette.branch_current
                } else if row.remote {
                    &palette.branch_remote
                } else {
                    &palette.branch_local
                };
                let mut painted = Vec::new();
                git2_core::color::Palette::paint(&mut painted, slot, &label);
                stdout.write_all(&painted)?;
            } else {
                stdout.write_all(&label)?;
            }
            if let Some(alias) = &row.alias {
                stdout.write_all(b" -> ")?;
                stdout.write_all(alias)?;
                writeln!(stdout)?;
                continue;
            }
            if args.verbose > 0 {
                if let Some(oid) = row.oid {
                    write!(stdout, " {}", &oid.to_hex()[..7])?;
                }
                if let Some(upstream) = row.upstream.as_ref() {
                    #[allow(clippy::option_if_let_else)]
                    if let Some(palette) = palette.as_ref() {
                        append_branch_upstream(&mut stdout, upstream, args.verbose, Some(palette))?;
                    } else {
                        append_branch_upstream(&mut stdout, upstream, args.verbose, None)?;
                    }
                }
                if let Some(subject) = &row.subject {
                    stdout.write_all(b" ")?;
                    stdout.write_all(subject.as_slice())?;
                }
            }
            writeln!(stdout)?;
        }
        return Ok(());
    }
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    if args.delete || args.force_delete {
        let [name] = args.args.as_slice() else {
            bail!("usage: git2 branch (-d | -D) <branch-name>");
        };
        let force = args.force_delete;
        let outcome =
            run_branch_delete(&repository, name, force).context("could not delete branch")?;
        let short_oid = &outcome.target_commit.to_hex()[..7];
        println!(
            "deleted branch {name} (was {short_oid}) at view {} as operation {}",
            outcome.after_view, outcome.operation_id
        );
        return Ok(());
    }
    if args.move_branch {
        let (old_name, new_name) = match args.args.as_slice() {
            [new_name] => (None, new_name.as_str()),
            [old_name, new_name] => (Some(old_name.as_str()), new_name.as_str()),
            _ => bail!("usage: git2 branch -m [<old-branch>] <new-branch>"),
        };
        let outcome = run_branch_rename(&repository, old_name, new_name)
            .context("could not rename branch")?;
        if outcome.changed {
            println!(
                "renamed branch to {new_name} at view {} as operation {}",
                outcome.after_view, outcome.operation_id
            );
        } else {
            println!("branch {new_name} already has that name");
        }
        return Ok(());
    }
    if args.args.is_empty() {
        bail!("internal error: branch listing should have been handled read-only");
    }
    if args.verbose > 0 {
        bail!("--verbose cannot be combined with branch creation");
    }
    let (name, start_point) = match args.args.as_slice() {
        [name] => (name.as_str(), None),
        [name, start_point] => (name.as_str(), Some(start_point.as_str())),
        _ => bail!("usage: git2 branch <name> [<start-point>]"),
    };
    let outcome =
        run_branch_create(&repository, name, start_point).context("could not create branch")?;
    let short_oid = &outcome.target_commit.to_hex()[..7];
    println!(
        "created branch {name} at {short_oid} (view {} as operation {})",
        outcome.after_view, outcome.operation_id
    );
    Ok(())
}

struct BranchRow {
    name: Vec<u8>,
    oid: Option<git2_core::object::GitOid>,
    subject: Option<Vec<u8>>,
    current: bool,
    checked_out_elsewhere: bool,
    remote: bool,
    upstream: Option<BranchUpstream>,
    alias: Option<Vec<u8>>,
}

fn branch_rows(listing: &BranchList, all: bool, remotes: bool) -> Vec<BranchRow> {
    let mut rows = Vec::new();
    if !remotes {
        if let Some(state) = &listing.in_progress_head {
            let mut name = b"(no branch".to_vec();
            match state {
                InProgressHead::Rebase {
                    branch: Some(branch),
                } => {
                    name.extend_from_slice(b", rebasing ");
                    name.extend_from_slice(branch.as_slice());
                }
                InProgressHead::Bisect {
                    branch: Some(branch),
                } => {
                    name.extend_from_slice(b", bisect started on ");
                    name.extend_from_slice(branch.as_slice());
                }
                InProgressHead::Rebase { branch: None }
                | InProgressHead::Bisect { branch: None } => {}
            }
            name.push(b')');
            rows.push(BranchRow {
                name,
                oid: listing.detached_head.as_ref().map(|(oid, _)| *oid),
                subject: listing
                    .detached_head
                    .as_ref()
                    .map(|(_, subject)| subject.to_vec()),
                current: true,
                checked_out_elsewhere: false,
                remote: false,
                upstream: None,
                alias: None,
            });
        } else if let Some((oid, subject)) = &listing.detached_head {
            rows.push(BranchRow {
                name: format!("(HEAD detached at {})", &oid.to_hex()[..7]).into_bytes(),
                oid: Some(*oid),
                subject: Some(subject.to_vec()),
                current: true,
                checked_out_elsewhere: false,
                remote: false,
                upstream: None,
                alias: None,
            });
        }
    }
    if !remotes || all {
        for entry in &listing.branches {
            rows.push(BranchRow {
                name: entry.name.to_vec(),
                oid: Some(entry.oid),
                subject: Some(entry.subject.to_vec()),
                current: entry.is_current,
                checked_out_elsewhere: entry.checked_out_elsewhere,
                remote: false,
                upstream: entry.upstream.clone(),
                alias: entry.alias.clone().map(|alias| alias.to_vec()),
            });
        }
    }
    if all || remotes {
        for entry in &listing.remote_branches {
            let mut name = Vec::new();
            if all {
                name.extend_from_slice(b"remotes/");
            }
            name.extend_from_slice(entry.name.as_slice());
            rows.push(BranchRow {
                name,
                oid: Some(entry.oid),
                subject: Some(entry.subject.to_vec()),
                current: false,
                checked_out_elsewhere: false,
                remote: true,
                upstream: None,
                alias: entry.alias.clone().map(|alias| alias.to_vec()),
            });
        }
    }
    rows
}

fn branch_tracking_state(upstream: &BranchUpstream) -> Option<String> {
    if upstream.gone {
        return Some("gone".to_owned());
    }
    if upstream.ahead == 0 && upstream.behind == 0 {
        return None;
    }
    let mut parts = Vec::with_capacity(2);
    if upstream.ahead != 0 {
        parts.push(format!("ahead {}", upstream.ahead));
    }
    if upstream.behind != 0 {
        parts.push(format!("behind {}", upstream.behind));
    }
    Some(parts.join(", "))
}

fn append_branch_upstream(
    out: &mut impl Write,
    upstream: &BranchUpstream,
    verbose: u8,
    palette: Option<&git2_core::color::Palette>,
) -> io::Result<()> {
    let state = branch_tracking_state(upstream);
    let mut bytes = Vec::new();
    if verbose < 2 {
        if let Some(state) = state {
            bytes.extend_from_slice(b" [");
            bytes.extend_from_slice(state.as_bytes());
            bytes.push(b']');
        }
    } else {
        bytes.push(b' ');
        bytes.push(b'[');
        if let Some(palette) = palette {
            git2_core::color::Palette::paint(
                &mut bytes,
                &palette.branch_upstream,
                upstream.name.as_slice(),
            );
        } else {
            bytes.extend_from_slice(upstream.name.as_slice());
        }
        if let Some(state) = state {
            bytes.extend_from_slice(b": ");
            bytes.extend_from_slice(state.as_bytes());
        }
        bytes.push(b']');
    }
    out.write_all(&bytes)
}

#[cfg(unix)]
pub(crate) fn run_switch(args: SwitchArgs) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let target = if let Some(name) = args.create {
        SwitchTarget::Create {
            name,
            start_point: args.target,
            force: false,
        }
    } else if let Some(name) = args.force_create {
        SwitchTarget::Create {
            name,
            start_point: args.target,
            force: true,
        }
    } else if args.detach {
        SwitchTarget::Detach {
            commit: args.target,
        }
    } else {
        let Some(name) = args.target else {
            bail!(
                "usage: git2 switch (<branch> | -c <new-branch> | -C <new-branch> | --detach [<commit>])"
            );
        };
        SwitchTarget::Branch(name)
    };

    let mut repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    repository.set_filter_policy(args.filters.policy_override());
    let options = HookOptions::resolve(&repository, args.run_hooks, false)
        .context("could not resolve hook policy")?;
    let outcome = run_switch_apply(&repository, &target, options).context("could not switch")?;
    for warning in &outcome.warnings {
        eprintln!("{warning}");
    }
    let short_oid = &outcome.target_commit.to_hex()[..7];
    if !outcome.changed {
        if let Some(branch) = &outcome.branch {
            let mut stdout = io::stdout().lock();
            stdout.write_all(b"Already on '")?;
            stdout.write_all(branch.as_slice())?;
            writeln!(stdout, "'")?;
        } else {
            println!("HEAD is already at {short_oid}");
        }
        return Ok(());
    }
    if outcome.detached {
        println!(
            "HEAD is now at {short_oid} (view {} as operation {})",
            outcome.after_view, outcome.operation_id
        );
    } else if let Some(branch) = &outcome.branch {
        let mut stdout = io::stdout().lock();
        stdout.write_all(b"Switched to branch '")?;
        stdout.write_all(branch.as_slice())?;
        writeln!(
            stdout,
            "' (view {} as operation {})",
            outcome.after_view, outcome.operation_id
        )?;
    }
    Ok(())
}

/// A strict, unambiguous `git2 checkout` compatibility shim.
///
/// Only forms with one obvious `switch`/`restore` equivalent are forwarded. Everything else is
/// refused with exit code 2 and a runnable hint before any repository state is touched.
#[cfg(unix)]
#[allow(clippy::too_many_lines)]
pub(crate) fn run_checkout(args: &CheckoutArgs) -> anyhow::Result<()> {
    let mut tokens = args.args.clone();
    let Some((split, separator_was_parsed)) = checkout_separator(&tokens) else {
        strip_quiet(&mut tokens);
        let filters = extract_checkout_filters(&mut tokens)?;
        return run_checkout_arguments(&tokens, filters);
    };
    if separator_was_parsed && tokens.get(split).is_some_and(|token| token == "--") {
        tokens.remove(split);
    }
    let paths = tokens.split_off(split);
    let filters = extract_checkout_filters(&mut tokens)?;
    forward_checkout_paths(&tokens, &paths, filters)
}

#[cfg(unix)]
fn extract_checkout_filters(tokens: &mut Vec<OsString>) -> anyhow::Result<FilterCliFlags> {
    let mut flags = FilterCliFlags::default();
    tokens.retain(|token| {
        if token == OsStr::new("--run-filters") {
            flags.run_filters = true;
            false
        } else if token == OsStr::new("--no-filters") {
            flags.no_filters = true;
            false
        } else {
            true
        }
    });
    if flags.run_filters && flags.no_filters {
        return Err(checkout_refusal(
            "cannot combine `--run-filters` with `--no-filters`",
        ));
    }
    Ok(flags)
}

/// Locate the `--` barrier in the argument list clap produced and in the raw process arguments.
///
/// Clap sometimes consumes the first `--` and sometimes keeps it beside a variadic positional,
/// so the raw process arguments provide the authoritative count of values after the barrier.
#[cfg(unix)]
fn checkout_separator(tokens: &[OsString]) -> Option<(usize, bool)> {
    let raw: Vec<OsString> = crate::effective_args().iter().skip(1).cloned().collect();
    let position = raw
        .iter()
        .position(|argument| argument == OsStr::new("--"))?;
    let after = raw.len() - position - 1;
    if let Some(separator) = tokens.iter().position(|token| token == OsStr::new("--"))
        && tokens.len() - separator - 1 == after
    {
        return Some((separator, true));
    }
    Some((tokens.len().saturating_sub(after), false))
}

#[cfg(unix)]
fn forward_checkout_paths(
    head: &[OsString],
    paths: &[OsString],
    filters: FilterCliFlags,
) -> anyhow::Result<()> {
    if paths.is_empty() {
        return Err(checkout_refusal(
            "usage: git2 checkout [<tree-ish>] -- <pathspec>... (nothing specified)",
        ));
    }
    let mut head = head.to_vec();
    strip_quiet(&mut head);
    match head.as_slice() {
        [] => run_restore(&RestoreArgs {
            view: None,
            staged: false,
            worktree: true,
            patch: false,
            source: None,
            dry_run: false,
            json: false,
            filters,
            paths: paths.to_vec(),
        }),
        [source] => {
            if source.as_bytes().starts_with(b"-") {
                return Err(unsupported_checkout_option(source));
            }
            let Some(source) = source.to_str() else {
                return Err(checkout_refusal(
                    "checkout <tree-ish> must be valid UTF-8; use `git2 restore --source <tree-ish> --staged --worktree -- <path>...`",
                ));
            };
            run_restore_source_only(&RestoreArgs {
                view: None,
                staged: true,
                worktree: true,
                patch: false,
                source: Some(source.to_owned()),
                dry_run: false,
                json: false,
                filters,
                paths: paths.to_vec(),
            })
        }
        _ => Err(checkout_refusal(
            "checkout accepts at most one <tree-ish> before `--`; use `git2 restore --source <tree-ish> --staged --worktree -- <path>...`",
        )),
    }
}

#[cfg(unix)]
#[allow(clippy::too_many_lines)]
fn run_checkout_arguments(tokens: &[OsString], filters: FilterCliFlags) -> anyhow::Result<()> {
    if tokens.is_empty() {
        return Err(checkout_refusal(
            "usage: git2 checkout (<branch> | - | <commit-ish> | -b <new> [<start>] | -B <new> [<start>] | --detach [<commit>] | [<tree-ish>] -- <path>...)",
        ));
    }
    if tokens.len() == 1 && tokens[0] == OsStr::new("-") {
        return checkout_previous(filters);
    }

    let mut create: Option<(String, bool)> = None;
    let mut detach = false;
    let mut positional = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let token = &tokens[index];
        let bytes = token.as_bytes();
        if bytes.starts_with(b"-") && bytes != b"-" {
            match bytes {
                b"-b" | b"-B" => {
                    let Some(name) = tokens.get(index + 1) else {
                        return Err(checkout_refusal(
                            "checkout -b/-B requires a new branch name",
                        ));
                    };
                    let Some(name) = name.to_str() else {
                        return Err(checkout_refusal(
                            "checkout branch names must be valid UTF-8; use `git2 switch -c <name>`",
                        ));
                    };
                    if create.is_some() {
                        return Err(checkout_refusal("checkout accepts only one of -b and -B"));
                    }
                    create = Some((name.to_owned(), bytes == b"-B"));
                    index += 2;
                    continue;
                }
                b"--detach" => {
                    detach = true;
                    index += 1;
                    continue;
                }
                _ => return Err(unsupported_checkout_option(token)),
            }
        }
        positional.push(token.clone());
        index += 1;
    }

    if detach && create.is_some() {
        return Err(checkout_refusal(
            "cannot combine -b/-B with --detach; use `git2 switch -c <branch>` or `git2 switch --detach <commit>`",
        ));
    }
    if let Some((name, force)) = create {
        if positional.len() > 1 {
            return Err(checkout_refusal(
                "checkout -b/-B accepts only one start point; use `git2 switch -c <branch> <start>`",
            ));
        }
        let target = positional
            .first()
            .map(|token| {
                token.to_str().map(str::to_owned).ok_or_else(|| {
                    checkout_refusal(
                        "checkout start points must be valid UTF-8; use `git2 switch -c <branch> <start>`",
                    )
                })
            })
            .transpose()?;
        let (create, force_create) = if force {
            (None, Some(name))
        } else {
            (Some(name), None)
        };
        return run_switch(SwitchArgs {
            run_hooks: false,
            filters,
            create,
            force_create,
            detach: false,
            target,
        });
    }
    if detach {
        if positional.len() > 1 {
            return Err(checkout_refusal(
                "checkout --detach accepts at most one commit; use `git2 switch --detach <commit>`",
            ));
        }
        let target = positional
            .first()
            .map(|token| {
                token.to_str().map(str::to_owned).ok_or_else(|| {
                    checkout_refusal(
                        "checkout --detach accepts valid UTF-8 revisions; use `git2 switch --detach <commit>`",
                    )
                })
            })
            .transpose()?;
        return run_switch(SwitchArgs {
            run_hooks: false,
            filters,
            create: None,
            force_create: None,
            detach: true,
            target,
        });
    }
    match positional.as_slice() {
        [target] => checkout_single(target, filters),
        [] => Err(checkout_refusal(
            "usage: git2 checkout (<branch> | <commit-ish> | [<tree-ish>] -- <path>...)",
        )),
        _ => Err(checkout_refusal(
            "checkout accepts one argument before `--`; use `git2 checkout <tree-ish> -- <path>...` or `git2 restore -- <path>...`",
        )),
    }
}

#[cfg(unix)]
fn checkout_single(target: &OsStr, filters: FilterCliFlags) -> anyhow::Result<()> {
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let cwd = std::env::current_dir().context("could not determine current working directory")?;
    let name = target.to_str();
    let branch = match name {
        Some(name) => checkout_core::local_branch_exists(&repository, name)
            .context("could not inspect local branches")?,
        None => false,
    };
    let resolves =
        name.is_some_and(|name| git2_core::resolve_revision_oid(&repository, name, false).is_ok());
    let path_like = looks_like_pathspec(target) || checkout_path_exists(&cwd, target);
    if path_like {
        let path = quote_checkout_hint(&target.to_string_lossy());
        if branch {
            let name = quote_checkout_hint(name.expect("branch names are UTF-8"));
            return Err(checkout_refusal(format!(
                "checkout argument {path} is both a path and a local branch; use `git2 restore -- {path}` for the path or `git2 switch {name}` for the branch"
            )));
        }
        if !resolves {
            return Err(checkout_refusal(format!(
                "checkout argument {path} is a path; use `git2 restore -- {path}`"
            )));
        }
    }

    let Some(name) = name else {
        return Err(checkout_refusal(
            "checkout revisions must be valid UTF-8; use `git2 switch --detach <commit>`",
        ));
    };
    if branch {
        return run_switch(SwitchArgs {
            run_hooks: false,
            filters,
            create: None,
            force_create: None,
            detach: false,
            target: Some(name.to_owned()),
        });
    }

    if name == "@{-1}"
        && let Some(previous) = checkout_core::previous_branch_name(&repository)
            .context("could not read the HEAD reflog")?
        && checkout_core::local_branch_exists(&repository, &previous)?
    {
        return run_switch(SwitchArgs {
            run_hooks: false,
            filters,
            create: None,
            force_create: None,
            detach: false,
            target: Some(previous),
        });
    }

    if (name == "HEAD" || name == "@")
        && let Some(current) =
            checkout_core::current_branch_name(&repository).context("could not read HEAD")?
    {
        return run_switch(SwitchArgs {
            run_hooks: false,
            filters,
            create: None,
            force_create: None,
            detach: false,
            target: Some(current),
        });
    }

    if !resolves && !name.contains('/') {
        let matches = checkout_core::remote_tracking_matches(&repository, name)
            .context("could not inspect remote-tracking branches")?;
        if let Some(remote) = matches.first() {
            let hint = format!("`git2 switch -c {name} {remote}`");
            let extra = if matches.len() > 1 {
                format!(" (candidates: {})", matches.join(", "))
            } else {
                String::new()
            };
            return Err(checkout_refusal(format!(
                "branch {name:?} exists only as a remote-tracking branch; Git would create a local tracking branch, but checkout is a strict shim; use {hint}{extra} or `git2 branch {name} {remote}`"
            )));
        }
    }

    run_switch(SwitchArgs {
        run_hooks: false,
        filters,
        create: None,
        force_create: None,
        detach: true,
        target: Some(name.to_owned()),
    })
}

#[cfg(unix)]
fn checkout_previous(filters: FilterCliFlags) -> anyhow::Result<()> {
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    match checkout_core::previous_branch_name(&repository)
        .context("could not read the HEAD reflog")?
    {
        Some(name) if checkout_core::local_branch_exists(&repository, &name)? => {
            run_switch(SwitchArgs {
                run_hooks: false,
                filters,
                create: None,
                force_create: None,
                detach: false,
                target: Some(name),
            })
        }
        _ => run_switch(SwitchArgs {
            run_hooks: false,
            filters,
            create: None,
            force_create: None,
            detach: true,
            target: Some("@{-1}".to_owned()),
        }),
    }
}

#[cfg(unix)]
fn checkout_path_exists(cwd: &Path, target: &OsStr) -> bool {
    let candidate = Path::new(target);
    let path = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        cwd.join(candidate)
    };
    path.symlink_metadata().is_ok()
}

#[cfg(unix)]
fn strip_quiet(tokens: &mut Vec<OsString>) {
    tokens.retain(|token| token != OsStr::new("-q") && token != OsStr::new("--quiet"));
}

#[cfg(unix)]
fn checkout_refusal(message: impl Into<String>) -> anyhow::Error {
    CliHandledError {
        code: 2,
        message: message.into(),
        already_printed: false,
    }
    .into()
}

#[cfg(unix)]
fn unsupported_checkout_option(option: &OsStr) -> anyhow::Error {
    let rendered = option.to_string_lossy();
    let detail = match option.as_bytes() {
        b"-p" | b"--patch" => {
            "interactive patch checkout is not implemented; use `git2 restore` for whole paths"
        }
        b"-m" | b"--merge" => {
            "merge checkout is not implemented; `git2 switch` already preserves non-conflicting local changes"
        }
        b"--ours" | b"--theirs" => {
            "conflict-side checkout is not implemented; resolve the conflict and use `git2 restore --staged --worktree`"
        }
        b"--orphan" => {
            "orphan checkout is not implemented; use `git2 switch -c <branch>` after removing tracked paths"
        }
        b"-f" | b"--force" => {
            "forced checkout is not implemented; use `git2 switch -C <branch>` to reset a branch"
        }
        option if option.starts_with(b"--conflict") => {
            "conflict-style checkout is not implemented; use `git2 restore`"
        }
        b"--overlay" | b"--no-overlay" => "overlay checkout is not implemented; use `git2 restore`",
        _ => {
            "this option is not implemented; use `git2 switch` for branch/HEAD changes or `git2 restore` for paths"
        }
    };
    checkout_refusal(format!(
        "unsupported checkout option {rendered:?}: {detail}; checkout is a strict shim"
    ))
}

#[cfg(unix)]
fn quote_checkout_hint(value: &str) -> String {
    let simple = !value.is_empty()
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'.' | b'_' | b'-' | b'/' | b'+' | b'=' | b':' | b'@' | b'%' | b','
                )
        });
    if simple {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

#[cfg(unix)]
pub(crate) fn run_tag(args: &TagArgs) -> anyhow::Result<()> {
    let has_message = !args.message.is_empty() || args.file.is_some();
    let annotated =
        args.annotate || args.sign || args.local_user.is_some() || has_message || args.edit;
    if !args.delete && (args.list || (args.args.is_empty() && !annotated)) {
        ensure_no_pending_read_only()?;
        if !args.args.is_empty() {
            bail!("`git2 tag -l` does not accept pattern filters yet");
        }
        let repository = LocalRepository::discover_read_only(".")
            .context("could not open this supported Git repository")?;
        let tags = repository.list_tags().context("could not list tags")?;
        let mut stdout = io::stdout().lock();
        for entry in tags {
            stdout.write_all(entry.name.as_slice())?;
            writeln!(stdout)?;
        }
        return Ok(());
    }
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    if args.delete {
        let [name] = args.args.as_slice() else {
            bail!("usage: git2 tag -d <tag-name>");
        };
        let outcome = run_tag_delete(&repository, name).context("could not delete tag")?;
        println!(
            "deleted tag {name} (was {}) at view {} as operation {}",
            outcome.tag_oid, outcome.after_view, outcome.operation_id
        );
        return Ok(());
    }
    let (name, target) = match args.args.as_slice() {
        [name] => (name.as_str(), None),
        [name, target] => (name.as_str(), Some(target.as_str())),
        _ => bail!("usage: git2 tag [-a|-s|-u <keyid> -m <message>] <tag-name> [<commit>]"),
    };
    if annotated {
        let cleanup = args
            .cleanup
            .as_deref()
            .map(commit::CleanupMode::parse)
            .transpose()
            .context("invalid --cleanup mode")?;
        let initial = if !args.message.is_empty() {
            Some(join_messages(&args.message))
        } else if let Some(file) = args.file.as_deref() {
            Some(read_message_source(file)?)
        } else {
            None
        };
        let open_editor = args.edit || initial.is_none();
        let message = tag::prepare_annotated_message(
            &repository,
            name,
            initial.as_deref(),
            open_editor,
            cleanup,
        )
        .context("could not prepare the tag message")?;
        let sign = if let Some(key) = args.local_user.as_deref() {
            SignRequest::Sign(Some(key))
        } else if args.sign {
            SignRequest::Sign(None)
        } else {
            SignRequest::Configured
        };
        let outcome = run_tag_create_annotated(&repository, name, &message, target, sign)
            .context("could not create annotated tag")?;
        println!(
            "created annotated tag {name} ({}) at view {} as operation {}",
            outcome.tag_oid, outcome.after_view, outcome.operation_id
        );
        return Ok(());
    }
    let outcome =
        run_tag_create_lightweight(&repository, name, target).context("could not create tag")?;
    println!(
        "created tag {name} ({}) at view {} as operation {}",
        outcome.tag_oid, outcome.after_view, outcome.operation_id
    );
    Ok(())
}

#[cfg(all(unix, debug_assertions))]
fn run_branch_create(
    repository: &LocalRepository,
    name: &str,
    start_point: Option<&str>,
) -> git2_core::Result<BranchOutcome> {
    branch::create_with_hook(repository, name, start_point, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_branch_create(
    repository: &LocalRepository,
    name: &str,
    start_point: Option<&str>,
) -> git2_core::Result<BranchOutcome> {
    branch::create(repository, name, start_point)
}

#[cfg(all(unix, debug_assertions))]
fn run_branch_delete(
    repository: &LocalRepository,
    name: &str,
    force: bool,
) -> git2_core::Result<BranchOutcome> {
    branch::delete_with_hook(repository, name, force, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_branch_delete(
    repository: &LocalRepository,
    name: &str,
    force: bool,
) -> git2_core::Result<BranchOutcome> {
    branch::delete(repository, name, force)
}

#[cfg(all(unix, debug_assertions))]
fn run_branch_rename(
    repository: &LocalRepository,
    old_name: Option<&str>,
    new_name: &str,
) -> git2_core::Result<BranchOutcome> {
    branch::rename_with_hook(repository, old_name, new_name, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_branch_rename(
    repository: &LocalRepository,
    old_name: Option<&str>,
    new_name: &str,
) -> git2_core::Result<BranchOutcome> {
    branch::rename(repository, old_name, new_name)
}

#[cfg(all(unix, debug_assertions))]
fn run_switch_apply(
    repository: &LocalRepository,
    target: &SwitchTarget,
    options: HookOptions,
) -> git2_core::Result<SwitchOutcome> {
    switch::apply_with_options_with_hook(repository, target, options, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_switch_apply(
    repository: &LocalRepository,
    target: &SwitchTarget,
    options: HookOptions,
) -> git2_core::Result<SwitchOutcome> {
    switch::apply_with_options(repository, target, options)
}

#[cfg(all(unix, debug_assertions))]
fn run_tag_create_lightweight(
    repository: &LocalRepository,
    name: &str,
    target: Option<&str>,
) -> git2_core::Result<TagOutcome> {
    tag::create_lightweight_with_hook(repository, name, target, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_tag_create_lightweight(
    repository: &LocalRepository,
    name: &str,
    target: Option<&str>,
) -> git2_core::Result<TagOutcome> {
    tag::create_lightweight(repository, name, target)
}

#[cfg(all(unix, debug_assertions))]
fn run_tag_create_annotated(
    repository: &LocalRepository,
    name: &str,
    message: &[u8],
    target: Option<&str>,
    sign: SignRequest<'_>,
) -> git2_core::Result<TagOutcome> {
    tag::create_annotated_bytes_with_sign_and_hook(
        repository,
        name,
        message,
        target,
        sign,
        test_failpoint_hook(),
    )
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_tag_create_annotated(
    repository: &LocalRepository,
    name: &str,
    message: &[u8],
    target: Option<&str>,
    sign: SignRequest<'_>,
) -> git2_core::Result<TagOutcome> {
    tag::create_annotated_bytes_with_sign(repository, name, message, target, sign)
}

#[cfg(all(unix, debug_assertions))]
fn run_tag_delete(repository: &LocalRepository, name: &str) -> git2_core::Result<TagOutcome> {
    tag::delete_with_hook(repository, name, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_tag_delete(repository: &LocalRepository, name: &str) -> git2_core::Result<TagOutcome> {
    tag::delete(repository, name)
}

#[cfg(all(unix, debug_assertions))]
fn run_add_apply(
    repository: &LocalRepository,
    cwd: &std::path::Path,
    all: bool,
    paths: &[OsString],
) -> git2_core::Result<AddOutcome> {
    stage::apply_with_hook(repository, cwd, all, paths, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_add_apply(
    repository: &LocalRepository,
    cwd: &std::path::Path,
    all: bool,
    paths: &[OsString],
) -> git2_core::Result<AddOutcome> {
    stage::apply(repository, cwd, all, paths)
}

#[cfg(all(unix, debug_assertions))]
fn run_rm_apply(
    repository: &LocalRepository,
    cwd: &std::path::Path,
    options: &RmOptions,
) -> git2_core::Result<RmOutcome> {
    rm::apply_with_hook(repository, cwd, options, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_rm_apply(
    repository: &LocalRepository,
    cwd: &std::path::Path,
    options: &RmOptions,
) -> git2_core::Result<RmOutcome> {
    rm::apply(repository, cwd, options)
}

#[cfg(all(unix, debug_assertions))]
fn run_clean_apply(
    repository: &LocalRepository,
    cwd: &std::path::Path,
    options: &CleanOptions,
) -> git2_core::Result<git2_core::clean::CleanOutcome> {
    clean::apply_with_hook(repository, cwd, options, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_clean_apply(
    repository: &LocalRepository,
    cwd: &std::path::Path,
    options: &CleanOptions,
) -> git2_core::Result<git2_core::clean::CleanOutcome> {
    clean::apply(repository, cwd, options)
}

#[cfg(all(unix, debug_assertions))]
fn run_mv_apply(
    repository: &LocalRepository,
    cwd: &std::path::Path,
    options: &MvOptions,
) -> git2_core::Result<git2_core::mv::MvOutcome> {
    mv::apply_with_hook(repository, cwd, options, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_mv_apply(
    repository: &LocalRepository,
    cwd: &std::path::Path,
    options: &MvOptions,
) -> git2_core::Result<git2_core::mv::MvOutcome> {
    mv::apply(repository, cwd, options)
}

#[cfg(all(unix, debug_assertions))]
fn run_commit_apply(
    repository: &LocalRepository,
    message: &[u8],
    options: CommitOptions<'_>,
) -> git2_core::Result<CommitOutcome> {
    commit::apply_bytes_with_options_with_hook(repository, message, options, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_commit_apply(
    repository: &LocalRepository,
    message: &[u8],
    options: CommitOptions<'_>,
) -> git2_core::Result<CommitOutcome> {
    commit::apply_bytes_with_options(repository, message, options)
}

#[cfg(all(unix, debug_assertions))]
fn run_commit_amend_apply(
    repository: &LocalRepository,
    message: AmendMessage<'_>,
    options: CommitOptions<'_>,
) -> git2_core::Result<CommitOutcome> {
    amend::apply_with_options_with_hook(repository, message, options, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_commit_amend_apply(
    repository: &LocalRepository,
    message: AmendMessage<'_>,
    options: CommitOptions<'_>,
) -> git2_core::Result<CommitOutcome> {
    amend::apply_with_options(repository, message, options)
}

#[cfg(all(unix, debug_assertions))]
fn run_reset_apply(
    repository: &LocalRepository,
    mode: ResetMode,
    commit: &str,
) -> git2_core::Result<ResetOutcome> {
    reset::apply_with_hook(repository, mode, commit, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_reset_apply(
    repository: &LocalRepository,
    mode: ResetMode,
    commit: &str,
) -> git2_core::Result<ResetOutcome> {
    reset::apply(repository, mode, commit)
}

#[cfg(unix)]
pub(crate) fn run_rerere(args: &crate::cli::RerereArgs) -> anyhow::Result<()> {
    use crate::cli::RerereAction;
    use git2_core::rerere;

    let cwd = std::env::current_dir().context("could not determine current working directory")?;
    let repo = LocalRepository::discover_allowing_conflicts(".")
        .context("could not open this supported Git repository")?;
    match &args.action {
        None => {
            let outcome = rerere::run(&repo).context("could not run rerere")?;
            for path in &outcome.recorded_preimages {
                eprintln!(
                    "Recorded preimage for '{}'",
                    String::from_utf8_lossy(path.as_slice())
                );
            }
            for path in &outcome.auto_resolved {
                eprintln!(
                    "Resolved '{}' using previous resolution.",
                    String::from_utf8_lossy(path.as_slice())
                );
            }
            for path in &outcome.recorded_postimages {
                eprintln!(
                    "Recorded resolution for '{}'.",
                    String::from_utf8_lossy(path.as_slice())
                );
            }
        }
        Some(RerereAction::Clear) => {
            rerere::clear(&repo).context("could not clear rerere state")?;
        }
        Some(RerereAction::Forget { paths }) => {
            let forgotten = rerere::forget(&repo, &cwd, paths)
                .context("could not forget rerere resolutions")?;
            for path in &forgotten {
                eprintln!(
                    "Updated preimage for '{}'",
                    String::from_utf8_lossy(path.as_slice())
                );
            }
        }
        Some(RerereAction::Diff) => {
            let bytes = rerere::diff_resolutions(&repo).context("could not render rerere diff")?;
            let mut out = std::io::stdout().lock();
            out.write_all(&bytes)?;
            out.flush()?;
        }
        Some(RerereAction::Remaining) => {
            let paths =
                rerere::remaining(&repo).context("could not inspect remaining rerere paths")?;
            let mut out = std::io::stdout().lock();
            for path in paths {
                out.write_all(path.as_slice())?;
                out.write_all(b"\n")?;
            }
            out.flush()?;
        }
        Some(RerereAction::Status) => {
            let paths = rerere::status(&repo).context("could not inspect rerere status")?;
            let mut out = std::io::stdout().lock();
            for path in paths {
                out.write_all(path.as_slice())?;
                out.write_all(b"\n")?;
            }
            out.flush()?;
        }
        Some(RerereAction::Gc) => {
            let outcome = rerere::gc(&repo).context("could not prune rr-cache")?;
            println!(
                "pruned {} expired rr-cache entries ({} kept)",
                outcome.pruned_entries, outcome.kept_entries
            );
        }
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn run_absorb(args: &crate::cli::AbsorbArgs) -> anyhow::Result<()> {
    use git2_core::absorb::{self, AbsorbOptions};

    let repo =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let opts = AbsorbOptions {
        base: args.base.clone(),
        and_rebase: args.and_rebase,
        all: args.all,
        force_pushed: args.force,
        dry_run: args.dry_run,
        max_stack: args.max_stack,
    };
    let outcome = absorb::absorb_with_hook(&repo, &opts, test_failpoint_hook())
        .context("could not absorb changes")?;
    if args.json {
        crate::json_out::print_json(&crate::json_out::absorb_json(&outcome, args.dry_run));
        return Ok(());
    }
    if args.dry_run {
        println!(
            "dry-run: {} hunk(s) would be absorbed, {} skipped",
            outcome.plan.assignments.len(),
            outcome.plan.skipped.len()
        );
        for a in &outcome.plan.assignments {
            println!(
                "  {} {} -> {} {}",
                String::from_utf8_lossy(a.path.as_slice()),
                a.hunk_header,
                &a.target_commit.to_hex()[..7],
                a.target_subject
            );
        }
    } else if outcome.created_commits.is_empty() {
        println!(
            "nothing to absorb ({} hunk(s) skipped)",
            outcome.plan.skipped.len()
        );
    } else if let Some(head) = outcome.rewritten_head {
        println!(
            "absorbed {} hunk(s) and rebased onto {} as operation {}",
            outcome.plan.assignments.len(),
            &head.to_hex()[..7],
            outcome
                .operation_id
                .map_or_else(|| "none".to_owned(), git2_core::recovery::ContentId::to_hex)
        );
    } else {
        println!(
            "created {} fixup! commit(s) for {} hunk(s) ({} skipped) as operation {}",
            outcome.created_commits.len(),
            outcome.plan.assignments.len(),
            outcome.plan.skipped.len(),
            outcome
                .operation_id
                .map_or_else(|| "none".to_owned(), git2_core::recovery::ContentId::to_hex)
        );
    }
    for s in &outcome.plan.skipped {
        eprintln!(
            "skipped {} {}: {}",
            String::from_utf8_lossy(s.path.as_slice()),
            s.hunk_header,
            s.reason
        );
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn run_restack(args: &crate::cli::RestackArgs) -> anyhow::Result<()> {
    use git2_core::history::HistoryStatus;
    use git2_core::restack::{self, RestackOptions};

    let outcome = if args.abort {
        let recovery =
            RecoveryRepository::open(".").context("repository is not adopted or is unsafe")?;
        restack::abort_restack(&recovery).context("could not abort restack")?
    } else if args.continue_op {
        let recovery =
            RecoveryRepository::open(".").context("repository is not adopted or is unsafe")?;
        restack::continue_restack_with_hook(&recovery, test_failpoint_hook())
            .context("could not continue restack")?
    } else {
        let repo = LocalRepository::discover(".")
            .context("could not open this supported Git repository")?;
        let opts = RestackOptions {
            base: args.base.clone(),
            branches: args.branches.clone(),
            dry_run: args.dry_run,
        };
        restack::restack_with_hook(&repo, &opts, test_failpoint_hook())
            .context("could not restack branches")?
    };

    if args.json {
        crate::json_out::print_json(&crate::json_out::restack_json(&outcome, args.dry_run));
        if outcome.status == HistoryStatus::Stopped {
            return Err(crate::commands::CliHandledError {
                code: crate::commands::EXIT_CONFLICT,
                message: "restack stopped on conflicts".to_owned(),
                already_printed: true,
            }
            .into());
        }
        return Ok(());
    }

    match outcome.status {
        HistoryStatus::UpToDate if args.dry_run => {
            println!(
                "dry-run: {} branch(es) would be restacked",
                outcome.plan.steps.len()
            );
            for step in &outcome.plan.steps {
                println!(
                    "  {} ({} commit(s)) -> {}",
                    String::from_utf8_lossy(step.branch.as_slice()),
                    step.commits_to_replay,
                    &step.new_base.to_hex()[..7]
                );
            }
        }
        HistoryStatus::UpToDate => println!("all stacked branches are already up to date"),
        HistoryStatus::Applied => {
            println!(
                "restacked {} branch(es) as operation {}",
                outcome.updated_branches.len(),
                outcome
                    .operation_id
                    .map_or_else(|| "none".to_owned(), git2_core::recovery::ContentId::to_hex)
            );
        }
        HistoryStatus::Aborted => {
            println!("restack aborted and restored pre-restack state");
        }
        HistoryStatus::Stopped => {
            eprintln!(
                "restack stopped on conflicts; resolve conflicts, stage with `git2 add`, and run `git2 restack --continue` or `git2 restack --abort`"
            );
            return Err(crate::commands::CliHandledError {
                code: crate::commands::EXIT_CONFLICT,
                message: "restack stopped on conflicts".to_owned(),
                already_printed: true,
            }
            .into());
        }
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn run_split(args: &crate::cli::SplitArgs) -> anyhow::Result<()> {
    use git2_core::split::{self, SplitOptions};

    let cwd = std::env::current_dir().context("could not determine current working directory")?;
    let repo =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let opts = SplitOptions {
        target: args.target.clone(),
        paths: args.paths.clone(),
        first_message: args.first_message.clone(),
        second_message: args.second_message.clone(),
        update_refs: args.update_refs,
        dry_run: args.dry_run,
    };
    let outcome = split::split_with_hook(&repo, &cwd, &opts, test_failpoint_hook())
        .context("could not split commit")?;
    if args.json {
        crate::json_out::print_json(&crate::json_out::split_json(&outcome, args.dry_run));
        return Ok(());
    }
    if args.dry_run {
        println!(
            "dry-run: split {} into {} path(s) + {} path(s) ({} descendant(s) to replay)",
            &outcome.plan.target_oid.to_hex()[..7],
            outcome.plan.first_paths.len(),
            outcome.plan.second_paths.len(),
            outcome.plan.descendants_to_replay
        );
    } else {
        println!(
            "split {} into {} and {} as operation {}",
            &outcome.plan.target_oid.to_hex()[..7],
            outcome
                .first_oid
                .map_or_else(|| "none".to_owned(), |o| o.to_hex()[..7].to_owned()),
            outcome
                .second_oid
                .map_or_else(|| "none".to_owned(), |o| o.to_hex()[..7].to_owned()),
            outcome
                .operation_id
                .map_or_else(|| "none".to_owned(), git2_core::recovery::ContentId::to_hex)
        );
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn run_squash(args: &crate::cli::SquashArgs) -> anyhow::Result<()> {
    use git2_core::history::HistoryStatus;
    use git2_core::squash::{self, SquashOptions};

    let repo =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let opts = SquashOptions {
        targets: args.targets.clone(),
        into: args.into.clone(),
        message: args.message.clone(),
        no_edit: args.no_edit,
        update_refs: args.update_refs,
        dry_run: args.dry_run,
    };
    let outcome = squash::squash_with_hook(&repo, &opts, test_failpoint_hook())
        .context("could not squash commits")?;
    if args.json {
        crate::json_out::print_json(&crate::json_out::squash_json(&outcome, args.dry_run));
        if outcome.status == HistoryStatus::Stopped {
            return Err(crate::commands::CliHandledError {
                code: crate::commands::EXIT_CONFLICT,
                message: "squash stopped on conflicts".to_owned(),
                already_printed: true,
            }
            .into());
        }
        return Ok(());
    }
    if args.dry_run {
        println!(
            "dry-run: squash into {} ({} commit(s) folded, {} descendant(s) to replay)",
            &outcome.plan.base_commit.to_hex()[..7],
            outcome.plan.folded_commits.len(),
            outcome.plan.descendants_to_replay
        );
    } else if outcome.status == HistoryStatus::Stopped {
        eprintln!(
            "squash stopped on conflicts; resolve conflicts and run `git2 rebase --continue` or `git2 rebase --abort`"
        );
        return Err(crate::commands::CliHandledError {
            code: crate::commands::EXIT_CONFLICT,
            message: "squash stopped on conflicts".to_owned(),
            already_printed: true,
        }
        .into());
    } else {
        println!(
            "squashed into {} as operation {}",
            outcome
                .new_commit
                .map_or_else(|| "none".to_owned(), |o| o.to_hex()[..7].to_owned()),
            outcome
                .operation_id
                .map_or_else(|| "none".to_owned(), git2_core::recovery::ContentId::to_hex)
        );
    }
    Ok(())
}
