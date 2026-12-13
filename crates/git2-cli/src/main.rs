//! Command-line entry point for the experimental git2 client.

mod cli;
mod color;
mod commands;
#[cfg(unix)]
mod failpoints;
#[cfg(unix)]
mod json_out;
mod pager;

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::OnceLock;

use clap::{CommandFactory, Parser};
use git2_core::Error as CoreError;
use git2_core::context::{self, ConfigOverride, Context, PagerChoice};

#[cfg(unix)]
use self::cli::HookCliFlags;
use self::cli::{Cli, Command, SidecarCommand};
use self::commands::debug::run_debug;
#[cfg(unix)]
use self::commands::delegated::{
    run_am, run_apply, run_bisect, run_cherry_pick, run_clone, run_fetch, run_format_patch,
    run_merge, run_pull, run_push, run_range_diff, run_rebase, run_remote, run_revert,
    run_submodule, run_worktree,
};
use self::commands::docs::{run_completion, run_manpage};
#[cfg(unix)]
use self::commands::init::run_init;
#[cfg(unix)]
use self::commands::local::{
    run_absorb, run_add, run_branch, run_checkout, run_clean, run_commit, run_diff, run_log,
    run_mv, run_rerere, run_reset, run_restack, run_rm, run_show, run_split, run_squash, run_stash,
    run_status, run_switch, run_tag,
};
#[cfg(unix)]
use self::commands::plumbing::run_plumbing;
#[cfg(unix)]
use self::commands::recovery::{
    run_adopt, run_checkpoint, run_gc, run_maintenance, run_oplog, run_recover, run_redo,
    run_repack, run_restore, run_sidecar, run_storage, run_undo, run_verify, run_watch,
};
#[cfg(unix)]
use self::commands::{
    CliHandledError, EXIT_CONFLICT, EXIT_CORRUPT, EXIT_DIVERGED, EXIT_HORIZON, EXIT_PENDING,
};

static EFFECTIVE_ARGS: OnceLock<Vec<OsString>> = OnceLock::new();

/// Return the argument vector after global-option normalization and `[alias]` expansion.
///
/// Commands that need to recover information clap consumed (such as an explicit `--` separator)
/// must consult this shared source instead of the raw process arguments.
pub(crate) fn effective_args() -> &'static [OsString] {
    EFFECTIVE_ARGS.get().map_or(&[], Vec::as_slice)
}

/// Return true when the effective command line contains an explicit `--` separator.
pub(crate) fn effective_has_separator() -> bool {
    effective_args()
        .iter()
        .any(|argument| argument == OsStr::new("--"))
}

fn main() -> ExitCode {
    install_broken_pipe_hook();
    let args = normalized_args(std::env::args_os().collect());
    let cli = Cli::parse_from(args.clone());
    if let Err(message) = initialize_globals(&cli) {
        eprintln!("git2: {message}");
        return ExitCode::from(1);
    }
    let (cli, effective) = match resolve_alias(cli, args) {
        Ok(resolved) => resolved,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(1);
        }
    };
    let _ = EFFECTIVE_ARGS.set(effective);
    #[cfg(unix)]
    let (cmd_name, wants_json) = command_json_meta(&cli.command);
    match dispatch(cli.command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            if is_broken_pipe_error(&err) {
                return ExitCode::from(if pager::was_used() { 0 } else { 141 });
            }
            #[cfg(unix)]
            {
                handle_cli_error(cmd_name, wants_json, &err)
            }
            #[cfg(not(unix))]
            {
                eprintln!("Error: {err:?}");
                ExitCode::from(1)
            }
        }
    }
}

/// Turn a closed stdout pipe into a quiet SIGPIPE-style exit instead of a panic report.
fn install_broken_pipe_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if is_broken_pipe_panic(info.payload()) {
            let code = if pager::was_used() { 0 } else { 141 };
            std::process::exit(code);
        }
        previous(info);
    }));
}

fn is_broken_pipe_panic(payload: &(dyn std::any::Any + Send)) -> bool {
    let message = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied());
    message.is_some_and(|message| {
        message.contains("failed printing to stdout") && message.contains("Broken pipe")
    })
}

fn is_broken_pipe_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::BrokenPipe)
            || cause.downcast_ref::<CoreError>().is_some_and(|error| {
                matches!(
                    error,
                    CoreError::Io(io) if io.kind() == std::io::ErrorKind::BrokenPipe
                )
            })
    })
}

/// Apply `-C`, `-c`, `--git-dir`, `--work-tree`, and pager choices to the process context.
fn initialize_globals(cli: &Cli) -> Result<(), String> {
    for directory in &cli.change_directory {
        if directory.is_empty() {
            continue;
        }
        std::env::set_current_dir(directory).map_err(|error| {
            format!(
                "cannot change to '{}': {error}",
                Path::new(directory).display()
            )
        })?;
    }

    let mut overrides = Vec::with_capacity(cli.config.len());
    for raw in &cli.config {
        let Some(parsed) = config_override_from_os(raw) else {
            return Err("empty configuration name in -c".to_owned());
        };
        overrides.push(parsed);
    }

    let git_dir = cli.git_dir.as_deref().map(absolute_path).transpose()?;
    let work_tree = cli.work_tree.as_deref().map(absolute_path).transpose()?;
    let pager = if cli.no_pager {
        PagerChoice::Never
    } else if cli.paginate {
        PagerChoice::Always
    } else {
        PagerChoice::Default
    };
    if !context::set(Context::new(overrides, git_dir, work_tree, pager)) {
        return Err("internal error: command context was already initialized".to_owned());
    }
    Ok(())
}

fn absolute_path(path: &Path) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty() {
        return Ok(path.to_path_buf());
    }
    std::path::absolute(path)
        .map_err(|error| format!("cannot resolve '{}': {error}", path.display()))
}

#[cfg(unix)]
fn config_override_from_os(value: &OsStr) -> Option<ConfigOverride> {
    use std::os::unix::ffi::OsStrExt as _;
    ConfigOverride::parse(value.as_bytes())
}

#[cfg(not(unix))]
fn config_override_from_os(value: &OsStr) -> Option<ConfigOverride> {
    ConfigOverride::parse(value.to_string_lossy().as_bytes())
}

/// Replace an unknown subcommand with its `[alias]` expansion, recursively.
fn resolve_alias(cli: Cli, original: Vec<OsString>) -> Result<(Cli, Vec<OsString>), String> {
    let Command::External(tokens) = cli.command else {
        return Ok((cli, original));
    };
    let tokens = expand_alias_tokens(tokens)?;
    let mut reparsed = Vec::with_capacity(tokens.len() + 1);
    reparsed.push(OsString::from("git2"));
    reparsed.extend(tokens);
    let reparsed = normalized_args(reparsed);
    match Cli::try_parse_from(reparsed.clone()) {
        Ok(cli) => Ok((cli, reparsed)),
        Err(error) => error.exit(),
    }
}

#[cfg(unix)]
fn expand_alias_tokens(mut tokens: Vec<OsString>) -> Result<Vec<OsString>, String> {
    let mut seen: Vec<OsString> = Vec::new();
    loop {
        let Some(first) = tokens.first() else {
            return Err(unknown_command(None));
        };
        let Some(name) = first.to_str() else {
            return Err(unknown_command(Some(first)));
        };
        if Cli::command().find_subcommand(name).is_some() {
            return Ok(tokens);
        }
        if seen.iter().any(|seen| seen == first) || seen.len() >= 100 {
            return Err(format!(
                "git2: alias loop detected: expansion of '{name}' does not terminate"
            ));
        }
        let Some(value) = alias_value(name) else {
            return Err(unknown_command(Some(first)));
        };
        if value.starts_with(b"!") {
            return Err(format!(
                "git2: alias '{name}' is a shell alias; git2 does not run shell aliases because they bypass recovery. Use 'git {name}' instead."
            ));
        }
        let expanded = crate::cli::split_alias(&value)
            .ok_or_else(|| format!("git2: alias '{name}' has an unterminated quote"))?;
        if expanded.is_empty() {
            return Err(unknown_command(Some(first)));
        }
        if expanded
            .first()
            .and_then(|token| token.as_encoded_bytes().first())
            == Some(&b'-')
        {
            return Err(format!(
                "git2: alias '{name}' starts with a global option, which git2 cannot apply; place the global option before the alias name"
            ));
        }
        seen.push(first.clone());
        let mut next = expanded;
        next.extend(tokens.into_iter().skip(1));
        tokens = next;
    }
}

#[cfg(not(unix))]
fn expand_alias_tokens(tokens: Vec<OsString>) -> Result<Vec<OsString>, String> {
    Err(unknown_command(tokens.first()))
}

#[cfg(unix)]
fn alias_value(name: &str) -> Option<Vec<u8>> {
    let key = format!("alias.{name}");
    if let Some(value) = context::global().config_override(key.as_bytes()) {
        return Some(value.to_vec());
    }
    if let Ok(repository) = git2_core::repository::LocalRepository::discover(".")
        && let Some(value) = repository.config_string(&key)
    {
        return Some(value.as_slice().to_vec());
    }
    git2_core::repository::global_config_string(&key).map(|value| value.as_slice().to_vec())
}

fn unknown_command(command: Option<&OsStr>) -> String {
    let rendered = command.map_or_else(String::new, |value| value.to_string_lossy().into_owned());
    format!("git2: '{rendered}' is not a git2 command. See 'git2 --help'.")
}

#[cfg(unix)]
fn handle_cli_error(command: &str, wants_json: bool, err: &anyhow::Error) -> ExitCode {
    if let Some(handled) = err.downcast_ref::<CliHandledError>() {
        if handled.already_printed {
            return ExitCode::from(handled.code);
        }
        if wants_json {
            json_out::print_json(&json_out::error_envelope(command, handled.code, err));
        } else {
            eprintln!("Error: {err:?}");
        }
        return ExitCode::from(handled.code);
    }
    let exit_code = classify_exit_code(err);
    if wants_json {
        json_out::print_json(&json_out::error_envelope(command, exit_code, err));
    } else {
        eprintln!("Error: {err:?}");
    }
    ExitCode::from(exit_code)
}

#[cfg(unix)]
fn classify_exit_code(err: &anyhow::Error) -> u8 {
    for cause in err.chain() {
        if let Some(core) = cause.downcast_ref::<CoreError>() {
            return match core {
                CoreError::PendingTransaction(_) => EXIT_PENDING,
                CoreError::Diverged(_) => EXIT_DIVERGED,
                CoreError::CorruptRecovery(_) | CoreError::CorruptObject(_) => EXIT_CORRUPT,
                CoreError::HorizonReached(_) => EXIT_HORIZON,
                _ => EXIT_CONFLICT,
            };
        }
    }
    EXIT_CONFLICT
}

#[cfg(unix)]
fn command_json_meta(command: &Command) -> (&'static str, bool) {
    match command {
        Command::Adopt { .. } => ("adopt", false),
        Command::Init(_) => ("init", false),
        Command::Checkpoint(args) => ("checkpoint", args.json),
        Command::Add { .. } => ("add", false),
        Command::Rm { .. } => ("rm", false),
        Command::Clean { .. } => ("clean", false),
        Command::Mv { .. } => ("mv", false),
        Command::Stash(_) => ("stash", false),
        Command::Commit { .. } => ("commit", false),
        Command::Log(_) => ("log", false),
        Command::Branch(_) => ("branch", false),
        Command::Switch(_) => ("switch", false),
        Command::Checkout(_) => ("checkout", false),
        Command::Tag(_) => ("tag", false),
        Command::Restore(args) => ("restore", args.json),
        Command::Reset { .. } => ("reset", false),
        Command::Undo { json, .. } => ("undo", *json),
        Command::Redo { json, .. } => ("redo", *json),
        Command::Recover { json, .. } => ("recover", *json),
        Command::Oplog(args) => ("oplog", args.json),
        Command::Storage { json, .. } => ("storage", *json),
        Command::Verify { json } => ("verify", *json),
        Command::Sidecar(args) => (
            "sidecar",
            matches!(args.command, SidecarCommand::Migrate { json: true, .. }),
        ),
        Command::Gc { json, .. } => ("gc", *json),
        #[cfg(unix)]
        Command::Repack { json, .. } => ("repack", *json),
        #[cfg(unix)]
        Command::Maintenance { json, .. } => ("maintenance", *json),
        #[cfg(unix)]
        Command::Watch { json, .. } => ("watch", *json),
        Command::Status { json, .. } => ("status", *json),
        Command::Diff { json, .. } => ("diff", *json),
        Command::Show { json, .. } => ("show", *json),
        Command::RangeDiff { .. } => ("range-diff", false),
        Command::Worktree(_) => ("worktree", false),
        Command::Remote(_) => ("remote", false),
        Command::Clone { .. } => ("clone", false),
        Command::Fetch { .. } => ("fetch", false),
        Command::Pull(_) => ("pull", false),
        Command::Push(_) => ("push", false),
        Command::Merge(args) => ("merge", args.json),
        Command::Rebase(args) => ("rebase", args.json),
        Command::CherryPick(args) => ("cherry-pick", args.json),
        Command::Revert(args) => ("revert", args.json),
        Command::Rerere(_) => ("rerere", false),
        Command::Absorb(args) => ("absorb", args.json),
        Command::Restack(args) => ("restack", args.json),
        Command::Split(args) => ("split", args.json),
        Command::Squash(args) => ("squash", args.json),
        Command::Bisect(_) => ("bisect", false),
        Command::Submodule(_) => ("submodule", false),
        Command::Config(_) => ("config", false),
        Command::RevParse(_) => ("rev-parse", false),
        Command::Reflog(_) => ("reflog", false),
        Command::Grep(_) => ("grep", false),
        Command::Blame(_) => ("blame", false),
        Command::Describe(_) => ("describe", false),
        Command::CheckIgnore(_) => ("check-ignore", false),
        Command::MergeBase(_) => ("merge-base", false),
        Command::LsFiles(_) => ("ls-files", false),
        Command::LsRemote(_) => ("ls-remote", false),
        Command::Shortlog(_) => ("shortlog", false),
        Command::Fsck(_) => ("fsck", false),
        Command::Archive(_) => ("archive", false),
        Command::Completion(_) => ("completion", false),
        Command::Manpage(_) => ("manpage", false),
        Command::Apply { .. } => ("apply", false),
        Command::FormatPatch { .. } => ("format-patch", false),
        Command::Am { .. } => ("am", false),
        Command::Debug(_) => ("debug", false),
        Command::External(_) => ("", false),
    }
}

// One arm per subcommand: the dispatch table is long by nature.
#[allow(clippy::too_many_lines)]
fn dispatch(command: Command) -> anyhow::Result<()> {
    #[cfg(unix)]
    if let Some((name, args)) = command.plumbing_name() {
        return run_plumbing(name, args);
    }
    match command {
        #[cfg(unix)]
        Command::Adopt { max_file_mib } => run_adopt(max_file_mib),
        #[cfg(unix)]
        Command::Init(args) => run_init(&args),
        #[cfg(unix)]
        Command::Checkpoint(args) => run_checkpoint(&args),
        #[cfg(unix)]
        Command::Add {
            all,
            patch,
            filters,
            paths,
        } => run_add(all, patch, filters, &paths),
        #[cfg(unix)]
        Command::Rm {
            recursive,
            force,
            cached,
            dry_run,
            quiet,
            ignore_unmatch,
            filters,
            paths,
        } => run_rm(
            recursive,
            force,
            cached,
            dry_run,
            quiet,
            ignore_unmatch,
            filters,
            &paths,
        ),
        #[cfg(unix)]
        Command::Clean {
            dry_run,
            force,
            dirs,
            paths,
        } => run_clean(dry_run, force, dirs, &paths),
        #[cfg(unix)]
        Command::Mv {
            force,
            keep_going,
            dry_run,
            verbose,
            paths,
        } => run_mv(
            &git2_core::mv::MvOptions {
                force,
                keep_going,
                dry_run,
                paths,
            },
            verbose,
        ),
        #[cfg(unix)]
        Command::Stash(args) => run_stash(args),
        #[cfg(unix)]
        Command::Commit {
            amend,
            message,
            file,
            edit,
            no_edit,
            cleanup,
            gpg_sign,
            no_gpg_sign,
            run_hooks,
            no_verify,
        } => run_commit(
            amend,
            &message,
            file.as_deref(),
            edit,
            no_edit,
            cleanup.as_deref(),
            gpg_sign.as_ref(),
            no_gpg_sign,
            HookCliFlags {
                run_hooks,
                no_verify,
            },
        ),
        #[cfg(unix)]
        Command::Log(args) => run_log(&args),
        #[cfg(unix)]
        Command::Branch(args) => run_branch(&args),
        #[cfg(unix)]
        Command::Switch(args) => run_switch(args),
        #[cfg(unix)]
        Command::Checkout(args) => run_checkout(&args),
        #[cfg(unix)]
        Command::Tag(args) => run_tag(&args),
        #[cfg(unix)]
        Command::Restore(args) => run_restore(&args),
        #[cfg(unix)]
        Command::Reset {
            soft,
            mixed,
            hard,
            commit,
            filters,
        } => run_reset(soft, mixed, hard, &commit, filters),
        #[cfg(unix)]
        Command::Undo { dry_run, json } => run_undo(dry_run, json),
        #[cfg(unix)]
        Command::Redo { dry_run, json } => run_redo(dry_run, json),
        #[cfg(unix)]
        Command::Recover {
            status,
            rollback,
            json,
        } => run_recover(status, rollback, json),
        #[cfg(unix)]
        Command::Oplog(args) => run_oplog(&args),
        #[cfg(unix)]
        Command::Storage { porcelain, json } => run_storage(porcelain, json),
        #[cfg(unix)]
        Command::Verify { json } => run_verify(json),
        #[cfg(unix)]
        Command::Sidecar(args) => run_sidecar(&args),
        #[cfg(unix)]
        Command::Gc {
            dry_run,
            keep_last,
            keep_days,
            pack,
            porcelain,
            json,
        } => run_gc(dry_run, keep_last, keep_days, pack, porcelain, json),
        #[cfg(unix)]
        Command::Repack {
            all,
            prune_loose,
            dry_run,
            window,
            depth,
            json,
        } => run_repack(all, prune_loose, dry_run, window, depth, json),
        #[cfg(unix)]
        Command::Maintenance {
            no_repack,
            no_pack_sidecar,
            verify,
            no_verify,
            dry_run,
            json,
        } => run_maintenance(no_repack, no_pack_sidecar, verify, no_verify, dry_run, json),
        #[cfg(unix)]
        Command::Watch {
            debounce_ms,
            max_checkpoints_per_min,
            no_checkpoint,
            status,
            stop,
            json,
        } => run_watch(
            debounce_ms,
            max_checkpoints_per_min,
            no_checkpoint,
            status,
            stop,
            json,
        ),
        #[cfg(unix)]
        Command::Status {
            nul,
            find_renames,
            json,
            paths,
            color,
            no_color,
            short,
            long,
            porcelain,
            branch,
            ignored,
            untracked_files,
        } => run_status(
            nul,
            find_renames,
            json,
            &paths,
            color,
            no_color,
            short,
            long,
            porcelain.as_deref(),
            branch,
            ignored.as_deref(),
            untracked_files.as_deref(),
        ),
        #[cfg(unix)]
        Command::Diff {
            staged,
            view,
            format,
            cc: _,
            json,
            filters,
            args,
            paths,
        } => run_diff(
            staged,
            view.as_deref(),
            &format,
            json,
            filters,
            &args,
            &paths,
        ),
        #[cfg(unix)]
        Command::Show {
            view,
            json,
            format,
            oneline,
            pretty,
            separate,
            first_parent,
            cc,
            args,
            paths,
        } => run_show(
            view.as_deref(),
            &format,
            oneline,
            pretty.as_deref(),
            separate,
            first_parent,
            cc,
            json,
            &args,
            &paths,
        ),
        #[cfg(unix)]
        Command::RangeDiff { op, args } => run_range_diff(op.as_deref(), &args),
        Command::Completion(args) => run_completion(&args),
        Command::Manpage(args) => run_manpage(&args),
        #[cfg(unix)]
        Command::Submodule(args) => run_submodule(args),
        other => run_remote_and_native(other),
    }
}

/// Rewrite bare optional-value rename flags so a following revision is not swallowed as a value.
///
/// Only tokens after a `diff`/`show` subcommand are touched; the subcommand is found by skipping
/// the global options first, so the global `-C <dir>` is never mistaken for `--find-copies`.
fn normalized_args(args: Vec<OsString>) -> Vec<OsString> {
    let mut index = 1;
    while let Some(arg) = args.get(index).and_then(|arg| arg.to_str()) {
        match arg {
            "-C" | "-c" | "--git-dir" | "--work-tree" => index += 2,
            "--no-pager" | "-p" | "--paginate" => index += 1,
            _ if arg.starts_with("--git-dir=") || arg.starts_with("--work-tree=") => index += 1,
            _ => break,
        }
    }
    let Some(subcommand) = args.get(index).and_then(|arg| arg.to_str()) else {
        return args;
    };
    let rename_flags = matches!(subcommand, "diff" | "show");
    let log_max_count = subcommand == "log";
    if !rename_flags && !log_max_count {
        return args;
    }
    let mut out = Vec::with_capacity(args.len());
    let mut after_separator = false;
    for (position, arg) in args.into_iter().enumerate() {
        if position > index && !after_separator {
            if arg == "--" {
                after_separator = true;
            } else if rename_flags && (arg == "-M" || arg == "--find-renames") {
                out.push(OsString::from("--find-renames=50"));
                continue;
            } else if rename_flags && (arg == "-C" || arg == "--find-copies") {
                out.push(OsString::from("--find-copies=50"));
                continue;
            } else if log_max_count && (arg == "-M" || arg == "--find-renames") {
                out.push(OsString::from("--find-renames=50"));
                continue;
            } else if log_max_count
                && let Some(value) = arg.to_str()
                && let Some(digits) = value.strip_prefix('-')
                && !digits.is_empty()
                && digits.bytes().all(|byte| byte.is_ascii_digit())
            {
                out.push(OsString::from(format!("--max-count={digits}")));
                continue;
            }
        }
        out.push(arg);
    }
    out
}

/// Dispatch the remote-protocol commands and the always-available debug command.
fn run_remote_and_native(command: Command) -> anyhow::Result<()> {
    match command {
        #[cfg(unix)]
        Command::Worktree(args) => run_worktree(&args),
        #[cfg(unix)]
        Command::Remote(args) => run_remote(args),
        #[cfg(unix)]
        Command::Clone {
            branch,
            origin,
            no_adopt,
            max_file_mib,
            url,
            directory,
        } => run_clone(branch, origin, no_adopt, max_file_mib, url, directory),
        #[cfg(unix)]
        Command::Fetch {
            all,
            prune,
            tags,
            remote,
            refspecs,
        } => run_fetch(all, prune, tags, remote, refspecs),
        #[cfg(unix)]
        Command::Pull(args) => run_pull(args),
        #[cfg(unix)]
        Command::Push(args) => run_push(args),
        #[cfg(unix)]
        Command::Merge(args) => run_merge(args),
        #[cfg(unix)]
        Command::Rebase(args) => run_rebase(&args),
        #[cfg(unix)]
        Command::CherryPick(args) => run_cherry_pick(&args),
        #[cfg(unix)]
        Command::Revert(args) => run_revert(&args),
        #[cfg(unix)]
        Command::Rerere(args) => run_rerere(&args),
        #[cfg(unix)]
        Command::Absorb(args) => run_absorb(&args),
        #[cfg(unix)]
        Command::Restack(args) => run_restack(&args),
        #[cfg(unix)]
        Command::Split(args) => run_split(&args),
        #[cfg(unix)]
        Command::Squash(args) => run_squash(&args),
        #[cfg(unix)]
        Command::Apply { args } => run_apply(&args),
        #[cfg(unix)]
        Command::FormatPatch { args } => run_format_patch(&args),
        #[cfg(unix)]
        Command::Am { args } => run_am(&args),
        Command::Bisect(args) => run_bisect(args),
        Command::Debug(args) => run_debug(args.command),
        _ => unreachable!("main handles every other command"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn rename_flags_are_normalized_only_after_the_subcommand() {
        assert_eq!(
            normalized_args(os(&[
                "git2", "-C", "dir", "diff", "-M", "HEAD", "-C", "--", "-M"
            ])),
            os(&[
                "git2",
                "-C",
                "dir",
                "diff",
                "--find-renames=50",
                "HEAD",
                "--find-copies=50",
                "--",
                "-M"
            ])
        );
        assert_eq!(
            normalized_args(os(&["git2", "status", "-M"])),
            os(&["git2", "status", "-M"])
        );
    }

    #[test]
    fn log_count_shorthand_is_normalized_only_for_log_before_the_separator() {
        assert_eq!(
            normalized_args(os(&["git2", "-C", "dir", "log", "-3", "--", "-4"])),
            os(&["git2", "-C", "dir", "log", "--max-count=3", "--", "-4"])
        );
        assert_eq!(
            normalized_args(os(&["git2", "grep", "-3", "x"])),
            os(&["git2", "grep", "-3", "x"])
        );
    }
}
