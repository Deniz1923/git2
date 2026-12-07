//! Delegated remote/networking and multi-step history commands.

use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;

use anyhow::Context;
use git2_core::bisect::{self, BisectAction, BisectQuery, BisectStart, BisectTerm};
use git2_core::delegate::{DelegateOutcome, DelegateStatus};
use git2_core::history::{
    self, HistoryKind, HistoryOutcome, HistoryStatus, MergeOptions, PickOptions, RebaseOptions,
};
use git2_core::network::{
    self, CloneOptions, FetchOptions, FetchOutcome, PullMode, PullOptions, PullOutcome,
    PushOptions, PushOutcome,
};
use git2_core::patches::{self, AmAction, ApplyMode};
use git2_core::range_diff;
use git2_core::remote::{self, RemoteAction, RemoteOutput};
use git2_core::repository::LocalRepository;
use git2_core::submodule;
use git2_core::transaction::RecoveryRepository;
use git2_core::worktree::{self, PruneOptions, RemoveOptions};

use super::{CliHandledError, EXIT_CONFLICT, ensure_no_pending};
use crate::cli::{
    BisectArgs, BisectCommand, ContinueAbortArgs, MergeArgs, PickArgs, PullArgs, PushArgs,
    RebaseArgs, RemoteArgs, RemoteCommand, SubmoduleArgs, SubmoduleCommand, WorktreeArgs,
    WorktreeCommand,
};
use crate::failpoints::test_failpoint_hook;
use crate::json_out;

/// Convert a passthrough child exit code into a CLI result without printing another error.
///
/// The child inherited stdio and has already reported its own diagnostics; a non-zero status only
/// needs to become this process's exit code.
#[cfg(unix)]
pub(crate) fn passthrough_exit(code: i32) -> anyhow::Result<()> {
    if code == 0 {
        return Ok(());
    }
    let code = u8::try_from(code).unwrap_or(1);
    Err(CliHandledError {
        code,
        message: String::new(),
        already_printed: true,
    }
    .into())
}

#[cfg(unix)]
pub(crate) fn run_remote(args: RemoteArgs) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let action = match args.command {
        None => RemoteAction::List {
            verbose: args.verbose,
        },
        Some(RemoteCommand::Add { name, url }) => RemoteAction::Add { name, url },
        Some(RemoteCommand::Remove { name }) => RemoteAction::Remove { name },
        Some(RemoteCommand::Rename { old, new }) => RemoteAction::Rename { old, new },
        Some(RemoteCommand::GetUrl { push, all, name }) => RemoteAction::GetUrl { name, push, all },
        Some(RemoteCommand::SetUrl {
            push,
            name,
            new_url,
            old_url,
        }) => RemoteAction::SetUrl {
            name,
            new_url,
            old_url,
            push,
        },
    };
    let output = run_remote_apply(&repository, &action).context("remote command failed")?;
    if !output.stdout.is_empty() {
        io::stdout()
            .lock()
            .write_all(&output.stdout)
            .context("could not write remote output to standard output")?;
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn run_submodule(args: SubmoduleArgs) -> anyhow::Result<()> {
    let cwd = std::env::current_dir().context("could not determine current working directory")?;
    match args.command {
        SubmoduleCommand::Status(args) => passthrough_exit(submodule::status(&cwd, &args.args)?),
        SubmoduleCommand::Summary(args) => passthrough_exit(submodule::summary(&cwd, &args.args)?),
        SubmoduleCommand::Init(args) => passthrough_exit(submodule::init(&cwd, &args.args)?),
        SubmoduleCommand::Sync(args) => passthrough_exit(submodule::sync(&cwd, &args.args)?),
        SubmoduleCommand::Add(args) => {
            run_submodule_mutation(&cwd, "submodule add", &args.args, false)
        }
        SubmoduleCommand::Update(args) => {
            run_submodule_mutation(&cwd, "submodule update", &args.args, true)
        }
        SubmoduleCommand::Foreach(_) => Err(submodule::refuse("foreach").into()),
        SubmoduleCommand::Deinit(_) => Err(submodule::refuse("deinit").into()),
        SubmoduleCommand::AbsorbGitdirs(_) => Err(submodule::refuse("absorbgitdirs").into()),
    }
}

#[cfg(unix)]
fn run_submodule_mutation(
    cwd: &std::path::Path,
    action: &str,
    args: &[OsString],
    update: bool,
) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let outcome = if update {
        run_submodule_update_apply(cwd, &repository, args)
            .with_context(|| format!("could not {action} through Git"))?
    } else {
        run_submodule_add_apply(cwd, &repository, args)
            .with_context(|| format!("could not {action} through Git"))?
    };
    if let Some(operation_id) = outcome.operation_id {
        println!(
            "{action} at view {} as operation {operation_id}",
            outcome.after_view
        );
    } else {
        println!(
            "{action}: no superproject changes recorded at view {}",
            outcome.after_view
        );
    }
    if !update {
        eprintln!(
            "note: nested submodule repository contents (.git/modules/... and the submodule worktree) are outside recovery views"
        );
    }
    Ok(())
}

#[cfg(all(unix, debug_assertions))]
fn run_submodule_add_apply(
    cwd: &std::path::Path,
    repository: &LocalRepository,
    args: &[OsString],
) -> git2_core::Result<git2_core::delegate::DelegateOutcome> {
    submodule::add_in_with_hook(cwd, repository, args, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_submodule_add_apply(
    cwd: &std::path::Path,
    repository: &LocalRepository,
    args: &[OsString],
) -> git2_core::Result<git2_core::delegate::DelegateOutcome> {
    submodule::add_in(cwd, repository, args)
}

#[cfg(all(unix, debug_assertions))]
fn run_submodule_update_apply(
    cwd: &std::path::Path,
    repository: &LocalRepository,
    args: &[OsString],
) -> git2_core::Result<git2_core::delegate::DelegateOutcome> {
    submodule::update_in_with_hook(cwd, repository, args, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_submodule_update_apply(
    cwd: &std::path::Path,
    repository: &LocalRepository,
    args: &[OsString],
) -> git2_core::Result<git2_core::delegate::DelegateOutcome> {
    submodule::update_in(cwd, repository, args)
}

#[cfg(unix)]
pub(crate) fn run_range_diff(op: Option<&str>, args: &[OsString]) -> anyhow::Result<()> {
    let cwd = std::env::current_dir().context("could not determine current working directory")?;
    let is_help = args
        .iter()
        .take_while(|a| a.as_os_str().as_encoded_bytes() != b"--")
        .any(|a| matches!(a.as_os_str().as_encoded_bytes(), b"-h" | b"--help"));
    let pager = if is_help {
        None
    } else {
        Some(crate::pager::start("range-diff", true)?)
    };
    let code = if let Some(operation) = op {
        if args.len() > 1 {
            return Err(anyhow::anyhow!(
                "range-diff --op accepts at most one <ref> argument"
            ));
        }
        let recovery = RecoveryRepository::open(".")
            .context("range-diff --op requires an adopted repository")?;
        range_diff::run_operation(
            &cwd,
            &recovery,
            operation,
            args.first().map(OsString::as_os_str),
        )?
    } else {
        range_diff::run_passthrough(&cwd, args)?
    };
    drop(pager);
    passthrough_exit(code)
}

#[cfg(unix)]
pub(crate) fn run_worktree(args: &WorktreeArgs) -> anyhow::Result<()> {
    let cwd = std::env::current_dir().context("could not determine current working directory")?;
    match &args.command {
        WorktreeCommand::Add { no_adopt, args } => {
            let outcome = worktree::add_with_hook(&cwd, args, !no_adopt, test_failpoint_hook())
                .context("could not add worktree")?;
            for created in &outcome.created {
                if let Some(adoption) = &created.adoption {
                    println!(
                        "adopted worktree {} ({} files, {} bytes) as view {}",
                        created.path.display(),
                        adoption.file_count,
                        adoption.content_bytes,
                        adoption.view_id
                    );
                } else {
                    println!("added worktree {} without adoption", created.path.display());
                }
            }
        }
        WorktreeCommand::List { args } => {
            passthrough_exit(worktree::passthrough(&cwd, &with_subcommand("list", args))?)?;
        }
        WorktreeCommand::Remove {
            force,
            discard_recovery,
            worktree,
        } => {
            worktree::remove_with_hook(
                &cwd,
                worktree,
                RemoveOptions {
                    force: *force,
                    discard_recovery: *discard_recovery,
                },
                test_failpoint_hook(),
                print_archive_notice,
            )
            .context("could not remove worktree")?;
        }
        WorktreeCommand::Move { args } => {
            passthrough_exit(worktree::passthrough(&cwd, &with_subcommand("move", args))?)?;
        }
        WorktreeCommand::Prune {
            discard_recovery,
            args,
        } => {
            worktree::prune_with_hook(
                &cwd,
                args,
                PruneOptions {
                    discard_recovery: *discard_recovery,
                },
                test_failpoint_hook(),
                print_archive_notice,
            )
            .context("could not prune worktrees")?;
        }
        WorktreeCommand::Lock { args } => {
            passthrough_exit(worktree::passthrough(&cwd, &with_subcommand("lock", args))?)?;
        }
        WorktreeCommand::Unlock { args } => {
            passthrough_exit(worktree::passthrough(
                &cwd,
                &with_subcommand("unlock", args),
            )?)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn with_subcommand(subcommand: &str, args: &[OsString]) -> Vec<OsString> {
    let mut command_args = Vec::with_capacity(args.len() + 1);
    command_args.push(OsString::from(subcommand));
    command_args.extend(args.iter().cloned());
    command_args
}

#[cfg(unix)]
fn print_archive_notice(archive: &std::path::Path) {
    println!("archived recovery sidecar to {}", archive.display());
    println!("restore with: git2 sidecar import {}", archive.display());
}

#[cfg(unix)]
pub(crate) fn run_clone(
    branch: Option<String>,
    origin: Option<String>,
    no_adopt: bool,
    max_file_mib: u64,
    url: String,
    directory: Option<PathBuf>,
) -> anyhow::Result<()> {
    let max_file_bytes = max_file_mib
        .checked_mul(1024 * 1024)
        .context("--max-file-mib is too large")?;
    let cwd = std::env::current_dir().context("could not determine current working directory")?;
    let outcome = network::clone_repo(
        &cwd,
        &CloneOptions {
            url,
            directory,
            branch,
            origin,
            adopt: !no_adopt,
            max_file_bytes,
        },
    )
    .context("could not clone repository")?;
    if let Some(adoption) = outcome.adoption {
        println!(
            "cloned {} and adopted {} files ({} bytes) as view {}",
            outcome.workdir.display(),
            adoption.file_count,
            adoption.content_bytes,
            adoption.view_id
        );
    } else {
        println!("cloned {} without adoption", outcome.workdir.display());
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn run_fetch(
    all: bool,
    prune: bool,
    tags: bool,
    remote: Option<String>,
    refspecs: Vec<String>,
) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let outcome = run_fetch_apply(
        &repository,
        &FetchOptions {
            remote,
            refspecs,
            all,
            prune,
            tags,
        },
    )
    .context("could not fetch from remote")?;
    if let Some(op_id) = outcome.operation_id {
        println!(
            "fetched at view {} as operation {}",
            outcome.after_view, op_id
        );
    } else {
        println!(
            "fetch complete; already up to date at view {}",
            outcome.after_view
        );
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn run_pull(args: PullArgs) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let mode = if args.merge {
        PullMode::Merge
    } else if args.rebase {
        PullMode::Rebase
    } else {
        PullMode::FfOnly
    };
    let _ = args.ff_only;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let outcome = run_pull_apply(
        &repository,
        &PullOptions {
            mode,
            prune: args.prune,
            remote: args.remote,
            refspecs: args.refspecs,
        },
    )
    .context("could not pull from remote")?;
    if let Some(op_id) = outcome.operation_id {
        println!(
            "pulled at view {} as operation {}",
            outcome.after_view, op_id
        );
    } else {
        println!("already up to date at view {}", outcome.after_view);
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn run_push(args: PushArgs) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    if !args.dry_run {
        if args.force {
            eprintln!(
                "warning: force-pushing rewrites remote history and cannot be undone by local `git2 undo`"
            );
        } else {
            eprintln!("note: remote pushes cannot be undone by local `git2 undo`");
        }
    }
    let outcome = run_push_apply(
        &repository,
        &PushOptions {
            remote: args.remote,
            refspecs: args.refspecs,
            set_upstream: args.set_upstream,
            tags: args.tags,
            delete: args.delete,
            force_with_lease: args.force_with_lease,
            force: args.force,
            dry_run: args.dry_run,
        },
    )
    .context("could not push to remote")?;
    if let (Some(op_id), Some(after_view)) = (outcome.operation_id, outcome.after_view) {
        println!("pushed at view {after_view} as operation {op_id}");
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn run_merge(args: MergeArgs) -> anyhow::Result<()> {
    if let Some(outcome) = history_action(&args.action, HistoryKind::Merge, args.json)? {
        return report_history(&outcome, &args.commit.unwrap_or_default(), args.json);
    }
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let commit = args.commit.clone().unwrap_or_default();
    let outcome = run_merge_apply(
        &repository,
        &MergeOptions {
            ff_only: args.ff_only,
            no_ff: args.no_ff,
            message: args.message.clone(),
            commit: commit.clone(),
            quiet: args.json,
        },
    )
    .context("could not merge through Git")?;
    report_history(&outcome, &commit, args.json)
}

#[cfg(unix)]
pub(crate) fn run_rebase(args: &RebaseArgs) -> anyhow::Result<()> {
    if args.quit {
        return Err(anyhow::anyhow!(
            "`git2 rebase --quit` is refused; use `git2 rebase --abort` to restore the pre-rebase view, or run `git rebase --quit` to keep the current HEAD"
        ));
    }
    if args.json && (args.interactive || args.edit_todo) {
        return Err(CliHandledError {
            code: 2,
            message: "`--json` cannot be combined with an interactive rebase".to_owned(),
            already_printed: false,
        }
        .into());
    }
    let (upstream, branch) = if args.root {
        if args.branch.is_some() {
            return Err(anyhow::anyhow!(
                "`--root` accepts at most one branch argument"
            ));
        }
        (None, args.upstream.clone())
    } else {
        (args.upstream.clone(), args.branch.clone())
    };
    let detail = rebase_detail(args, upstream.as_deref(), branch.as_deref());
    if args.edit_todo {
        let recovery =
            RecoveryRepository::open(".").context("repository is not adopted or is unsafe")?;
        history::edit_todo(&recovery).context("could not edit the rebase todo list")?;
        println!(
            "edited the rebase todo list; the pending rebase is still active; run `git2 rebase --continue`"
        );
        return Ok(());
    }
    if args.skip {
        let recovery =
            RecoveryRepository::open(".").context("repository is not adopted or is unsafe")?;
        let outcome = run_history_skip_apply(&recovery, HistoryKind::Rebase)
            .context("could not skip the current rebase step")?;
        return report_history(&outcome, &detail, args.json);
    }
    if let Some(outcome) = history_action(&args.action, HistoryKind::Rebase, args.json)? {
        return report_history(&outcome, &detail, args.json);
    }
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let outcome = run_rebase_apply(
        &repository,
        &RebaseOptions {
            onto: args.onto.clone(),
            upstream,
            branch,
            interactive: args.interactive,
            autosquash: args.autosquash,
            exec: args.exec.clone(),
            root: args.root,
            update_refs: args.update_refs,
            rebase_merges: args.rebase_merges.clone(),
            quiet: args.json,
        },
    )
    .context("could not rebase through Git")?;
    report_history(&outcome, &detail, args.json)
}

#[cfg(unix)]
fn rebase_detail(args: &RebaseArgs, upstream: Option<&str>, branch: Option<&str>) -> String {
    let mut parts = Vec::new();
    if args.interactive {
        parts.push("-i");
    }
    if args.root {
        parts.push("--root");
    }
    if let Some(newbase) = &args.onto {
        parts.extend(["--onto", newbase.as_str()]);
    }
    parts.extend(upstream);
    parts.extend(branch);
    parts.join(" ")
}

#[cfg(unix)]
pub(crate) fn run_cherry_pick(args: &PickArgs) -> anyhow::Result<()> {
    if let Some(outcome) = history_action(&args.action, HistoryKind::CherryPick, args.json)? {
        return report_history(&outcome, &args.commits.join(" "), args.json);
    }
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let detail = args.commits.join(" ");
    let outcome = run_pick_apply(
        &repository,
        HistoryKind::CherryPick,
        &PickOptions {
            commits: args.commits.clone(),
            quiet: args.json,
        },
    )
    .context("could not cherry-pick through Git")?;
    report_history(&outcome, &detail, args.json)
}

#[cfg(unix)]
pub(crate) fn run_revert(args: &PickArgs) -> anyhow::Result<()> {
    if let Some(outcome) = history_action(&args.action, HistoryKind::Revert, args.json)? {
        return report_history(&outcome, &args.commits.join(" "), args.json);
    }
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let detail = args.commits.join(" ");
    let outcome = run_pick_apply(
        &repository,
        HistoryKind::Revert,
        &PickOptions {
            commits: args.commits.clone(),
            quiet: args.json,
        },
    )
    .context("could not revert through Git")?;
    report_history(&outcome, &detail, args.json)
}

#[cfg(unix)]
pub(crate) fn run_apply(args: &[OsString]) -> anyhow::Result<()> {
    let cwd = std::env::current_dir().context("could not determine current directory")?;
    if patches::apply_mode(args).context("could not classify apply arguments")?
        == ApplyMode::Inspect
    {
        let code = patches::apply_passthrough(&cwd, args).context("read-only git apply failed")?;
        return passthrough_exit(code);
    }
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let outcome =
        run_apply_apply(&cwd, &repository, args).context("could not apply patch through Git")?;
    report_apply(&outcome)
}

#[cfg(unix)]
pub(crate) fn run_format_patch(args: &[OsString]) -> anyhow::Result<()> {
    let cwd = std::env::current_dir().context("could not determine current directory")?;
    let code = patches::format_patch(&cwd, args).context("git format-patch failed")?;
    passthrough_exit(code)
}

#[cfg(unix)]
pub(crate) fn run_am(args: &[OsString]) -> anyhow::Result<()> {
    let cwd = std::env::current_dir().context("could not determine current directory")?;
    match patches::am_action(args).context("could not classify am arguments")? {
        AmAction::ShowCurrentPatch => {
            let code = patches::am_show_current_patch(&cwd, args)
                .context("git am --show-current-patch failed")?;
            passthrough_exit(code)
        }
        AmAction::Start => {
            ensure_no_pending()?;
            let repository = LocalRepository::discover(".")
                .context("could not open this supported Git repository")?;
            let outcome = run_am_start_apply(&cwd, &repository, args)
                .context("could not apply mailbox through Git")?;
            report_am(&outcome)
        }
        AmAction::Continue => {
            let recovery =
                RecoveryRepository::open(".").context("repository is not adopted or is unsafe")?;
            let outcome =
                run_am_continue_apply(&recovery).context("could not continue am through Git")?;
            report_am(&outcome)
        }
        AmAction::Skip => {
            let recovery =
                RecoveryRepository::open(".").context("repository is not adopted or is unsafe")?;
            let outcome =
                run_am_skip_apply(&recovery).context("could not skip the current am patch")?;
            report_am(&outcome)
        }
        AmAction::Abort => {
            let recovery =
                RecoveryRepository::open(".").context("repository is not adopted or is unsafe")?;
            let outcome = patches::am_abort(&recovery).context("could not abort am")?;
            report_am(&outcome)
        }
    }
}

#[cfg(unix)]
fn report_apply(outcome: &DelegateOutcome) -> anyhow::Result<()> {
    match outcome.status {
        DelegateStatus::Applied => println!(
            "applied patch at view {} as operation {}",
            outcome.after_view,
            outcome
                .operation_id
                .context("applied patch has no operation")?
        ),
        DelegateStatus::UpToDate => {
            println!("apply: no changes at view {}", outcome.after_view);
        }
        DelegateStatus::Aborted => println!(
            "aborted apply; restored pre-operation view {}",
            outcome.before_view
        ),
        DelegateStatus::Stopped => {
            report_conflicts(outcome, "apply")?;
            {
                let mut stderr = io::stderr().lock();
                writeln!(
                    stderr,
                    "Run `git2 recover --rollback` to undo, or stage resolutions with `git2 add <path>` and run `git2 recover` to finalize."
                )?;
            }
            std::process::exit(1);
        }
    }
    Ok(())
}

#[cfg(unix)]
fn report_am(outcome: &DelegateOutcome) -> anyhow::Result<()> {
    match outcome.status {
        DelegateStatus::Applied => println!(
            "am at view {} as operation {}",
            outcome.after_view,
            outcome
                .operation_id
                .context("applied am has no operation")?
        ),
        DelegateStatus::UpToDate => {
            println!("am: no changes at view {}", outcome.after_view);
        }
        DelegateStatus::Aborted => println!(
            "aborted am; restored pre-operation view {}",
            outcome.before_view
        ),
        DelegateStatus::Stopped => {
            report_conflicts(outcome, "am")?;
            {
                let mut stderr = io::stderr().lock();
                writeln!(
                    stderr,
                    "Resolve them with `git2 add <path>`, then run `git2 am --continue`; run `git2 am --skip` to drop this patch; or run `git2 am --abort` to restore view {}",
                    outcome.before_view
                )?;
            }
            std::process::exit(1);
        }
    }
    Ok(())
}

#[cfg(unix)]
fn report_conflicts(outcome: &DelegateOutcome, label: &str) -> anyhow::Result<()> {
    let mut stderr = io::stderr().lock();
    if outcome.conflicts.is_empty() {
        writeln!(stderr, "{label} stopped with conflicts")?;
    } else {
        writeln!(stderr, "{label} stopped with conflicts in:")?;
        for path in &outcome.conflicts {
            stderr.write_all(b"  ")?;
            stderr.write_all(path.as_slice())?;
            stderr.write_all(b"\n")?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn history_action(
    action: &ContinueAbortArgs,
    kind: HistoryKind,
    json: bool,
) -> anyhow::Result<Option<HistoryOutcome>> {
    if !action.continue_op && !action.abort {
        return Ok(None);
    }
    let recovery =
        RecoveryRepository::open(".").context("repository is not adopted or is unsafe")?;
    let outcome = if action.continue_op {
        run_history_continue_apply(&recovery, kind, json)
            .with_context(|| format!("could not continue {kind} through Git"))?
    } else {
        history::abort(&recovery, kind).with_context(|| format!("could not abort {kind}"))?
    };
    Ok(Some(outcome))
}

#[cfg(unix)]
fn report_history(outcome: &HistoryOutcome, detail: &str, json: bool) -> anyhow::Result<()> {
    if json {
        json_out::print_json(&json_out::history_json(outcome));
        if outcome.status == HistoryStatus::Stopped && !outcome.stopped_clean {
            return Err(CliHandledError {
                code: EXIT_CONFLICT,
                message: format!("{} stopped with conflicts", outcome.kind),
                already_printed: true,
            }
            .into());
        }
        return Ok(());
    }
    let label = if detail.is_empty() {
        outcome.kind.to_string()
    } else {
        format!("{} {}", outcome.kind, detail)
    };
    match outcome.status {
        HistoryStatus::Applied => println!(
            "{label} at view {} as operation {}",
            outcome.after_view,
            outcome
                .operation_id
                .context("applied history has no operation")?
        ),
        HistoryStatus::UpToDate => {
            println!("{label}: already up to date at view {}", outcome.after_view);
        }
        HistoryStatus::Aborted => println!(
            "aborted {}; restored pre-operation view {}",
            outcome.kind, outcome.before_view
        ),
        HistoryStatus::Stopped if outcome.stopped_clean => {
            let mut stderr = io::stderr().lock();
            writeln!(
                stderr,
                "{label} stopped; run `git2 {} --continue` when you are ready",
                outcome.kind
            )?;
        }
        HistoryStatus::Stopped => {
            // Conflicts are an expected intermediate state, not an anyhow error: print the
            // byte-safe report ourselves and exit non-zero without an `Error:` prefix.
            {
                let mut stderr = io::stderr().lock();
                if outcome.conflicts.is_empty() {
                    writeln!(stderr, "{label} stopped with conflicts")?;
                } else {
                    writeln!(stderr, "{label} stopped with conflicts in:")?;
                    for path in &outcome.conflicts {
                        stderr.write_all(b"  ")?;
                        stderr.write_all(path.as_slice())?;
                        stderr.write_all(b"\n")?;
                    }
                }
                writeln!(
                    stderr,
                    "Resolve them with `git2 add <path>`, then run `git2 {} --continue`; or run `git2 {} --abort` to restore view {}",
                    outcome.kind, outcome.kind, outcome.before_view
                )?;
            }
            std::process::exit(1);
        }
    }
    Ok(())
}

#[cfg(all(unix, debug_assertions))]
fn run_merge_apply(
    repository: &LocalRepository,
    options: &MergeOptions,
) -> git2_core::Result<HistoryOutcome> {
    history::merge_with_hook(repository, options, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_merge_apply(
    repository: &LocalRepository,
    options: &MergeOptions,
) -> git2_core::Result<HistoryOutcome> {
    history::merge(repository, options)
}

#[cfg(all(unix, debug_assertions))]
fn run_rebase_apply(
    repository: &LocalRepository,
    options: &RebaseOptions,
) -> git2_core::Result<HistoryOutcome> {
    history::rebase_with_hook(repository, options, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_rebase_apply(
    repository: &LocalRepository,
    options: &RebaseOptions,
) -> git2_core::Result<HistoryOutcome> {
    history::rebase(repository, options)
}

#[cfg(all(unix, debug_assertions))]
fn run_pick_apply(
    repository: &LocalRepository,
    kind: HistoryKind,
    options: &PickOptions,
) -> git2_core::Result<HistoryOutcome> {
    match kind {
        HistoryKind::CherryPick => {
            history::cherry_pick_with_hook(repository, options, test_failpoint_hook())
        }
        HistoryKind::Revert => {
            history::revert_with_hook(repository, options, test_failpoint_hook())
        }
        HistoryKind::Merge | HistoryKind::Rebase => Err(git2_core::Error::UnsupportedRepository(
            "pick helper only supports cherry-pick and revert".to_owned(),
        )),
    }
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_pick_apply(
    repository: &LocalRepository,
    kind: HistoryKind,
    options: &PickOptions,
) -> git2_core::Result<HistoryOutcome> {
    match kind {
        HistoryKind::CherryPick => history::cherry_pick(repository, options),
        HistoryKind::Revert => history::revert(repository, options),
        HistoryKind::Merge | HistoryKind::Rebase => Err(git2_core::Error::UnsupportedRepository(
            "pick helper only supports cherry-pick and revert".to_owned(),
        )),
    }
}

#[cfg(all(unix, debug_assertions))]
fn run_history_continue_apply(
    recovery: &RecoveryRepository,
    kind: HistoryKind,
    quiet: bool,
) -> git2_core::Result<HistoryOutcome> {
    history::continue_operation_with_quiet_and_hook(recovery, kind, quiet, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_history_continue_apply(
    recovery: &RecoveryRepository,
    kind: HistoryKind,
    quiet: bool,
) -> git2_core::Result<HistoryOutcome> {
    history::continue_operation_quiet(recovery, kind, quiet)
}

#[cfg(all(unix, debug_assertions))]
fn run_history_skip_apply(
    recovery: &RecoveryRepository,
    kind: HistoryKind,
) -> git2_core::Result<HistoryOutcome> {
    history::skip_operation_with_hook(recovery, kind, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_history_skip_apply(
    recovery: &RecoveryRepository,
    kind: HistoryKind,
) -> git2_core::Result<HistoryOutcome> {
    history::skip_operation(recovery, kind)
}

#[cfg(all(unix, debug_assertions))]
fn run_apply_apply(
    cwd: &std::path::Path,
    repository: &LocalRepository,
    args: &[OsString],
) -> git2_core::Result<DelegateOutcome> {
    patches::apply_in_with_hook(cwd, repository, args, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_apply_apply(
    cwd: &std::path::Path,
    repository: &LocalRepository,
    args: &[OsString],
) -> git2_core::Result<DelegateOutcome> {
    patches::apply_in(cwd, repository, args)
}

#[cfg(all(unix, debug_assertions))]
fn run_am_start_apply(
    cwd: &std::path::Path,
    repository: &LocalRepository,
    args: &[OsString],
) -> git2_core::Result<DelegateOutcome> {
    patches::am_start_in_with_hook(cwd, repository, args, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_am_start_apply(
    cwd: &std::path::Path,
    repository: &LocalRepository,
    args: &[OsString],
) -> git2_core::Result<DelegateOutcome> {
    patches::am_start_in(cwd, repository, args)
}

#[cfg(all(unix, debug_assertions))]
fn run_am_continue_apply(recovery: &RecoveryRepository) -> git2_core::Result<DelegateOutcome> {
    patches::am_continue_with_hook(recovery, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_am_continue_apply(recovery: &RecoveryRepository) -> git2_core::Result<DelegateOutcome> {
    patches::am_continue(recovery)
}

#[cfg(all(unix, debug_assertions))]
fn run_am_skip_apply(recovery: &RecoveryRepository) -> git2_core::Result<DelegateOutcome> {
    patches::am_skip_with_hook(recovery, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_am_skip_apply(recovery: &RecoveryRepository) -> git2_core::Result<DelegateOutcome> {
    patches::am_skip(recovery)
}

#[cfg(all(unix, debug_assertions))]
fn run_remote_apply(
    repository: &LocalRepository,
    action: &RemoteAction,
) -> git2_core::Result<RemoteOutput> {
    remote::run_with_hook(repository, action, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_remote_apply(
    repository: &LocalRepository,
    action: &RemoteAction,
) -> git2_core::Result<RemoteOutput> {
    remote::run(repository, action)
}

#[cfg(all(unix, debug_assertions))]
fn run_fetch_apply(
    repository: &LocalRepository,
    options: &FetchOptions,
) -> git2_core::Result<FetchOutcome> {
    network::fetch_with_hook(repository, options, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_fetch_apply(
    repository: &LocalRepository,
    options: &FetchOptions,
) -> git2_core::Result<FetchOutcome> {
    network::fetch(repository, options)
}

#[cfg(all(unix, debug_assertions))]
fn run_pull_apply(
    repository: &LocalRepository,
    options: &PullOptions,
) -> git2_core::Result<PullOutcome> {
    network::pull_with_hook(repository, options, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_pull_apply(
    repository: &LocalRepository,
    options: &PullOptions,
) -> git2_core::Result<PullOutcome> {
    network::pull(repository, options)
}

#[cfg(all(unix, debug_assertions))]
fn run_push_apply(
    repository: &LocalRepository,
    options: &PushOptions,
) -> git2_core::Result<PushOutcome> {
    network::push_with_hook(repository, options, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_push_apply(
    repository: &LocalRepository,
    options: &PushOptions,
) -> git2_core::Result<PushOutcome> {
    network::push(repository, options)
}

#[cfg(unix)]
pub(crate) fn run_bisect(args: BisectArgs) -> anyhow::Result<()> {
    match args.command {
        BisectCommand::Log(args) => run_bisect_query(BisectQuery::Log, &args.args),
        BisectCommand::Terms(args) => run_bisect_query(BisectQuery::Terms, &args.args),
        BisectCommand::Visualize(args) => run_bisect_query(BisectQuery::Visualize, &args.args),
        BisectCommand::View(args) => run_bisect_query(BisectQuery::View, &args.args),
        BisectCommand::Start(args) => {
            let mut revisions = args.revisions.into_iter();
            let start = BisectStart {
                bad: revisions.next(),
                good: revisions.collect(),
                term_old: args.term_old,
                term_new: args.term_new,
                first_parent: args.first_parent,
                no_checkout: args.no_checkout,
            };
            run_bisect_mutation(&BisectAction::Start(start))
        }
        BisectCommand::Good(args) => run_bisect_mutation(&BisectAction::Mark {
            term: BisectTerm::Good,
            revisions: args.revisions,
        }),
        BisectCommand::Bad(args) => run_bisect_mutation(&BisectAction::Mark {
            term: BisectTerm::Bad,
            revisions: args.revisions,
        }),
        BisectCommand::Old(args) => run_bisect_mutation(&BisectAction::Mark {
            term: BisectTerm::Old,
            revisions: args.revisions,
        }),
        BisectCommand::New(args) => run_bisect_mutation(&BisectAction::Mark {
            term: BisectTerm::New,
            revisions: args.revisions,
        }),
        BisectCommand::Skip(args) => run_bisect_mutation(&BisectAction::Skip(args.revisions)),
        BisectCommand::Reset(args) => run_bisect_mutation(&BisectAction::Reset(args.commit)),
        BisectCommand::Replay(args) => run_bisect_mutation(&BisectAction::Replay(args.file)),
        BisectCommand::Run(args) => {
            let mut command = args.command;
            // A leading `--` is the caller's option barrier, not part of the script argv.
            if command.first().is_some_and(|argument| argument == "--") {
                command.remove(0);
            }
            run_bisect_mutation(&BisectAction::Run(command))
        }
    }
}

#[cfg(unix)]
fn run_bisect_query(query: BisectQuery, args: &[OsString]) -> anyhow::Result<()> {
    let cwd = std::env::current_dir().context("could not determine current working directory")?;
    let code = bisect::query(&cwd, query, args)
        .context("could not run delegated git bisect inspection")?;
    passthrough_exit(code)
}

#[cfg(unix)]
fn run_bisect_mutation(action: &BisectAction) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    run_bisect_apply(&repository, action).context("could not run delegated git bisect")?;
    Ok(())
}

#[cfg(all(unix, debug_assertions))]
fn run_bisect_apply(
    repository: &LocalRepository,
    action: &BisectAction,
) -> git2_core::Result<git2_core::delegate::DelegateOutcome> {
    bisect::execute_with_hook(repository, action, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_bisect_apply(
    repository: &LocalRepository,
    action: &BisectAction,
) -> git2_core::Result<git2_core::delegate::DelegateOutcome> {
    bisect::execute(repository, action)
}
