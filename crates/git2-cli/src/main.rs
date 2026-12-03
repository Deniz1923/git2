//! Command-line entry point for the experimental git2 client.

mod cli;
mod commands;
#[cfg(unix)]
mod failpoints;
#[cfg(unix)]
mod json_out;

use std::process::ExitCode;

use clap::Parser;
use git2_core::Error as CoreError;

#[cfg(unix)]
use self::cli::HookCliFlags;
use self::cli::{Cli, Command};
use self::commands::debug::run_debug;
#[cfg(unix)]
use self::commands::delegated::{
    run_cherry_pick, run_clone, run_fetch, run_merge, run_pull, run_push, run_rebase, run_remote,
    run_revert,
};
#[cfg(unix)]
use self::commands::init::run_init;
#[cfg(unix)]
use self::commands::local::{
    run_add, run_branch, run_clean, run_commit, run_diff, run_log, run_reset, run_show, run_stash,
    run_status, run_switch, run_tag,
};
#[cfg(unix)]
use self::commands::recovery::{
    run_adopt, run_checkpoint, run_gc, run_oplog, run_recover, run_redo, run_restore, run_sidecar,
    run_storage, run_undo, run_verify,
};
#[cfg(unix)]
use self::commands::{
    CliHandledError, EXIT_CONFLICT, EXIT_CORRUPT, EXIT_DIVERGED, EXIT_HORIZON, EXIT_PENDING,
};

fn main() -> ExitCode {
    let cli = Cli::parse_from(normalized_args());
    #[cfg(unix)]
    let (cmd_name, wants_json) = command_json_meta(&cli);
    match dispatch(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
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
fn command_json_meta(cli: &Cli) -> (&'static str, bool) {
    match &cli.command {
        Command::Adopt { .. } => ("adopt", false),
        Command::Init(_) => ("init", false),
        Command::Checkpoint(args) => ("checkpoint", args.json),
        Command::Add { .. } => ("add", false),
        Command::Clean { .. } => ("clean", false),
        Command::Stash(_) => ("stash", false),
        Command::Commit { .. } => ("commit", false),
        Command::Log { .. } => ("log", false),
        Command::Branch(_) => ("branch", false),
        Command::Switch(_) => ("switch", false),
        Command::Tag(_) => ("tag", false),
        Command::Restore(args) => ("restore", args.json),
        Command::Reset { .. } => ("reset", false),
        Command::Undo { json, .. } => ("undo", *json),
        Command::Redo { json, .. } => ("redo", *json),
        Command::Recover { json, .. } => ("recover", *json),
        Command::Oplog(args) => ("oplog", args.json),
        Command::Storage { json, .. } => ("storage", *json),
        Command::Verify { json } => ("verify", *json),
        Command::Sidecar(_) => ("sidecar", false),
        Command::Gc { json, .. } => ("gc", *json),
        Command::Status { json, .. } => ("status", *json),
        Command::Diff { json, .. } => ("diff", *json),
        Command::Show { json, .. } => ("show", *json),
        Command::Remote(_) => ("remote", false),
        Command::Clone { .. } => ("clone", false),
        Command::Fetch { .. } => ("fetch", false),
        Command::Pull(_) => ("pull", false),
        Command::Push(_) => ("push", false),
        Command::Merge(args) => ("merge", args.json),
        Command::Rebase(args) => ("rebase", args.json),
        Command::CherryPick(args) => ("cherry-pick", args.json),
        Command::Revert(args) => ("revert", args.json),
        Command::Debug(_) => ("debug", false),
    }
}

// One arm per subcommand: the dispatch table is long by nature.
#[allow(clippy::too_many_lines)]
fn dispatch(cli: Cli) -> anyhow::Result<()> {
    match cli.command {
        #[cfg(unix)]
        Command::Adopt { max_file_mib } => run_adopt(max_file_mib),
        #[cfg(unix)]
        Command::Init(args) => run_init(&args),
        #[cfg(unix)]
        Command::Checkpoint(args) => run_checkpoint(&args),
        #[cfg(unix)]
        Command::Add { all, paths } => run_add(all, &paths),
        #[cfg(unix)]
        Command::Clean {
            dry_run,
            force,
            dirs,
            paths,
        } => run_clean(dry_run, force, dirs, &paths),
        #[cfg(unix)]
        Command::Stash(args) => run_stash(args),
        #[cfg(unix)]
        Command::Commit {
            amend,
            message,
            no_edit,
            gpg_sign,
            no_gpg_sign,
            run_hooks,
            no_verify,
        } => run_commit(
            amend,
            message.as_deref(),
            no_edit,
            gpg_sign.as_ref(),
            no_gpg_sign,
            HookCliFlags {
                run_hooks,
                no_verify,
            },
        ),
        #[cfg(unix)]
        Command::Log { max_count } => run_log(max_count),
        #[cfg(unix)]
        Command::Branch(args) => run_branch(&args),
        #[cfg(unix)]
        Command::Switch(args) => run_switch(args),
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
        } => run_reset(soft, mixed, hard, &commit),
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
            porcelain,
            json,
        } => run_gc(dry_run, keep_last, keep_days, porcelain, json),
        #[cfg(unix)]
        Command::Status {
            nul,
            find_renames,
            json,
            paths,
        } => run_status(nul, find_renames, json, &paths),
        #[cfg(unix)]
        Command::Diff {
            staged,
            view,
            format,
            json,
            args,
            paths,
        } => run_diff(staged, view.as_deref(), &format, json, &args, &paths),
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
            object,
        } => run_show(
            view.as_deref(),
            &format,
            oneline,
            pretty.as_deref(),
            separate,
            first_parent,
            cc,
            json,
            object.as_deref(),
        ),
        other => run_remote_and_native(other),
    }
}

/// Rewrite bare optional-value rename flags so a following revision is not swallowed as a value.
fn normalized_args() -> Vec<std::ffi::OsString> {
    use std::ffi::{OsStr, OsString};
    let args: Vec<OsString> = std::env::args_os().collect();
    let rewrite = matches!(
        args.get(1).and_then(|arg| arg.to_str()),
        Some("diff" | "show")
    );
    if !rewrite {
        return args;
    }
    let mut out = Vec::with_capacity(args.len());
    let mut after_separator = false;
    for (index, arg) in args.into_iter().enumerate() {
        if index == 0 {
            out.push(arg);
            continue;
        }
        if after_separator {
            out.push(arg);
            continue;
        }
        if arg == OsStr::new("--") {
            after_separator = true;
            out.push(arg);
            continue;
        }
        let replacement = if arg == OsStr::new("-M") || arg == OsStr::new("--find-renames") {
            Some("--find-renames=50")
        } else if arg == OsStr::new("-C") || arg == OsStr::new("--find-copies") {
            Some("--find-copies=50")
        } else {
            None
        };
        match replacement {
            Some(value) => out.push(OsString::from(value)),
            None => out.push(arg),
        }
    }
    out
}

/// Dispatch the remote-protocol commands and the always-available debug command.
fn run_remote_and_native(command: Command) -> anyhow::Result<()> {
    match command {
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
        Command::Debug(args) => run_debug(args.command),
        _ => unreachable!("main handles every other command"),
    }
}
