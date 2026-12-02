//! Command-line entry point for the experimental git2 client.

mod cli;
mod commands;
#[cfg(unix)]
mod failpoints;

use clap::Parser;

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
use self::commands::local::{
    run_add, run_branch, run_clean, run_commit, run_diff, run_log, run_reset, run_show, run_stash,
    run_status, run_switch, run_tag,
};
#[cfg(unix)]
use self::commands::recovery::{
    run_adopt, run_checkpoint, run_gc, run_oplog, run_recover, run_redo, run_restore, run_sidecar,
    run_storage, run_undo, run_verify,
};

// One arm per subcommand: the dispatch table is long by nature.
#[allow(clippy::too_many_lines)]
fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        #[cfg(unix)]
        Command::Adopt { max_file_mib } => run_adopt(max_file_mib),
        #[cfg(unix)]
        Command::Checkpoint { message } => run_checkpoint(message.as_deref()),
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
        Command::Undo { dry_run } => run_undo(dry_run),
        #[cfg(unix)]
        Command::Redo { dry_run } => run_redo(dry_run),
        #[cfg(unix)]
        Command::Recover { status, rollback } => run_recover(status, rollback),
        #[cfg(unix)]
        Command::Oplog(args) => run_oplog(&args),
        #[cfg(unix)]
        Command::Storage { porcelain } => run_storage(porcelain),
        #[cfg(unix)]
        Command::Verify => run_verify(),
        #[cfg(unix)]
        Command::Sidecar(args) => run_sidecar(&args),
        #[cfg(unix)]
        Command::Gc {
            dry_run,
            keep_last,
            keep_days,
            porcelain,
        } => run_gc(dry_run, keep_last, keep_days, porcelain),
        #[cfg(unix)]
        Command::Status { nul, find_renames } => run_status(nul, find_renames),
        #[cfg(unix)]
        Command::Diff {
            staged,
            view,
            stat,
            args,
            paths,
        } => run_diff(staged, view.as_deref(), stat, &args, &paths),
        #[cfg(unix)]
        Command::Show { view, object } => run_show(view.as_deref(), object.as_deref()),
        other => run_remote_and_native(other),
    }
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
