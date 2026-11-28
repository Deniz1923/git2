//! Command-line entry point for the experimental git2 client.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Read, Write};
use std::path::PathBuf;

use anyhow::{Context, bail};
use clap::{Args, Parser, Subcommand};
#[cfg(unix)]
use git2_core::branch::{self, BranchOutcome};
#[cfg(unix)]
use git2_core::commit::{self, CommitOutcome};
#[cfg(unix)]
use git2_core::gc::{self, Options as GcOptions};
#[cfg(unix)]
use git2_core::log::{self, DEFAULT_LOG_COUNT, LogOptions};
#[cfg(unix)]
use git2_core::network::{
    self, CloneOptions, FetchOptions, FetchOutcome, PullMode, PullOptions, PullOutcome,
    PushOptions, PushOutcome,
};
use git2_core::object::{GitOid, ObjectKind, hash_object};
#[cfg(unix)]
use git2_core::recovery::{ContentId, OperationKind, RecoveryStore};
#[cfg(unix)]
use git2_core::remote::{self, RemoteAction, RemoteOutput};
#[cfg(unix)]
use git2_core::repository::{AdoptOptions, LocalRepository};
#[cfg(unix)]
use git2_core::reset::{self, ResetMode, ResetOutcome};
#[cfg(unix)]
use git2_core::restore;
#[cfg(unix)]
use git2_core::stage::{self, AddOutcome};
use git2_core::store::ObjectStore;
#[cfg(unix)]
use git2_core::switch::{self, SwitchOutcome, SwitchTarget};
#[cfg(unix)]
use git2_core::tag::{self, TagOutcome};
#[cfg(unix)]
use git2_core::transaction::{
    self, Change, PendingPhase, RecoveryOutcome, RecoveryRepository, format_change_line,
};
#[cfg(unix)]
use git2_core::undo::{self, UndoOutcome};
#[cfg(all(unix, debug_assertions))]
use git2_core::{Error, transaction::Failpoint};

#[cfg(unix)]
const WARN_STORE_BYTES: u64 = 5 * 1024 * 1024 * 1024;

/// A learning-first Git-compatible client with local recovery.
#[derive(Parser)]
#[command(name = "git2", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Capture a recovery baseline for an existing supported Git repository.
    #[cfg(unix)]
    Adopt {
        /// Refuse eligible files larger than this many MiB.
        #[arg(long, default_value_t = 100)]
        max_file_mib: u64,
    },

    /// Save an explicit checkpoint of an adopted repository.
    #[cfg(unix)]
    Checkpoint,

    /// Stage literal file or directory paths (including deletions) or `--all` into the index.
    #[cfg(unix)]
    Add {
        /// Stage all non-ignored and tracked changes, including deletions, across the repository.
        #[arg(short = 'A', long, conflicts_with = "paths")]
        all: bool,

        /// Literal files or directories relative to the current directory (use `--` for leading `-`).
        #[arg(value_name = "PATH")]
        paths: Vec<OsString>,
    },

    /// Record staged changes as a new commit on HEAD or the current branch.
    #[cfg(unix)]
    Commit {
        /// Commit message describing the staged snapshot.
        #[arg(short = 'm', long = "message", value_name = "MESSAGE")]
        message: String,
    },

    /// Show bounded first-parent commit history reachable from HEAD.
    #[cfg(unix)]
    Log {
        /// Limit the number of commits shown (default 50, max 10000).
        #[arg(short = 'n', long = "max-count", default_value_t = DEFAULT_LOG_COUNT)]
        max_count: usize,
    },

    /// List, create, rename, or delete local branches.
    #[cfg(unix)]
    Branch(BranchArgs),

    /// Switch branches or detach HEAD safely with dirty-worktree overwrite protection.
    #[cfg(unix)]
    Switch(SwitchArgs),

    /// List, create (lightweight or annotated), or delete tags.
    #[cfg(unix)]
    Tag(TagArgs),

    /// Preview or restore a previously recorded recovery view.
    #[cfg(unix)]
    Restore {
        /// Full 64-character recovery view identifier.
        #[arg(long)]
        view: ContentId,

        /// Preview changes without modifying Git state or recovery history.
        #[arg(long)]
        dry_run: bool,
    },

    /// Move HEAD (or the current branch), optionally resetting index and worktree paths.
    #[cfg(unix)]
    Reset {
        /// Move only HEAD or the current branch without changing index or working tree.
        #[arg(long, group = "mode")]
        soft: bool,

        /// Reset HEAD (or its branch) and the index without changing working tree (default).
        #[arg(long, group = "mode")]
        mixed: bool,

        /// Reset HEAD (or its branch), index, and tracked working tree paths.
        #[arg(long, group = "mode")]
        hard: bool,

        /// Commit target (`HEAD`, local branch, full commit ID, and optional `~N`).
        #[arg(default_value = "HEAD")]
        commit: String,
    },

    /// Undo the latest eligible completed git2 mutation (or undo an undo to redo).
    #[cfg(unix)]
    Undo {
        /// Preview changes without modifying Git state or recovery history.
        #[arg(long)]
        dry_run: bool,
    },

    /// Inspect, reconcile, or roll back an interrupted pending transaction.
    #[cfg(unix)]
    Recover {
        /// Inspect pending transaction status without modifying anything.
        #[arg(long, conflicts_with = "rollback")]
        status: bool,

        /// Roll back an un-selected pending transaction to its pre-operation view.
        #[arg(long, conflicts_with = "status")]
        rollback: bool,
    },

    /// Show the immutable local operation history, newest first.
    #[cfg(unix)]
    Oplog,

    /// Report the on-disk footprint of the private recovery sidecar.
    #[cfg(unix)]
    Storage {
        /// Emit stable `key value` lines for scripts.
        #[arg(long)]
        porcelain: bool,
    },

    /// Remove unreachable recovery records, optionally past a retention horizon.
    #[cfg(unix)]
    Gc {
        /// Preview removals without writing anything or taking the advisory lock.
        #[arg(long)]
        dry_run: bool,

        /// Keep only the newest N operations (never drops the selected operation).
        #[arg(long, group = "horizon", value_name = "N")]
        keep_last: Option<usize>,

        /// Keep operations newer than this many days (never drops the selected operation).
        #[arg(long, group = "horizon", value_name = "DAYS")]
        keep_days: Option<u64>,

        /// Emit stable `key value` lines for scripts.
        #[arg(long)]
        porcelain: bool,
    },

    /// Show changes between HEAD, the index, and the working tree.
    #[cfg(unix)]
    Status {
        /// Terminate records with NUL for byte-safe scripting.
        #[arg(short = 'z', long)]
        nul: bool,
    },

    /// Manage configured remote repositories (`list`, `add`, `remove`, `rename`, `get-url`, `set-url`).
    #[cfg(unix)]
    Remote(RemoteArgs),

    /// Clone a repository and adopt it into local `.git/git2/` recovery storage.
    #[cfg(unix)]
    Clone {
        /// Check out this branch instead of the remote's HEAD branch.
        #[arg(short = 'b', long)]
        branch: Option<String>,

        /// Name to assign the upstream remote instead of `origin`.
        #[arg(short = 'o', long, value_name = "NAME")]
        origin: Option<String>,

        /// Skip automatic `.git/git2/` recovery adoption after cloning.
        #[arg(long)]
        no_adopt: bool,

        /// Refuse eligible files larger than this many MiB when auto-adopting.
        #[arg(long, default_value_t = 100)]
        max_file_mib: u64,

        /// Source repository URL or path.
        #[arg(value_name = "URL")]
        url: String,

        /// Destination working directory.
        #[arg(value_name = "DIRECTORY")]
        directory: Option<PathBuf>,
    },

    /// Fetch objects and refs from a remote into an adopted repository.
    #[cfg(unix)]
    Fetch {
        /// Fetch from all configured remotes.
        #[arg(long)]
        all: bool,

        /// Prune deleted remote-tracking branches.
        #[arg(short = 'p', long)]
        prune: bool,

        /// Fetch all tags from the remote.
        #[arg(short = 't', long)]
        tags: bool,

        /// Remote name or URL to fetch from.
        #[arg(value_name = "REMOTE")]
        remote: Option<String>,

        /// Explicit refspecs to fetch.
        #[arg(value_name = "REFSPEC")]
        refspecs: Vec<String>,
    },

    /// Fetch and update the current branch (`--ff-only` by default; `--merge`/`--rebase` are conflict-recoverable).
    #[cfg(unix)]
    Pull(PullArgs),

    /// Push local refs to a remote repository (not undoable by local `git2 undo`).
    #[cfg(unix)]
    Push(PushArgs),

    /// Inspect the object layer while the user-facing commands are built.
    Debug(DebugArgs),
}

#[cfg(unix)]
#[derive(Args)]
#[allow(clippy::struct_excessive_bools)]
struct BranchArgs {
    /// Show commit hash and subject alongside each branch.
    #[arg(short = 'v', long, conflicts_with_all = ["delete", "force_delete", "move_branch"])]
    verbose: bool,

    /// Delete a fully merged branch.
    #[arg(short = 'd', long, conflicts_with_all = ["force_delete", "move_branch"])]
    delete: bool,

    /// Force-delete a branch regardless of merge status.
    #[arg(short = 'D', conflicts_with_all = ["delete", "move_branch"])]
    force_delete: bool,

    /// Rename a branch (`[<old>] <new>`).
    #[arg(short = 'm', long = "move", conflicts_with_all = ["delete", "force_delete"])]
    move_branch: bool,

    /// Branch name(s) or start point.
    #[arg(value_name = "ARG")]
    args: Vec<String>,
}

#[cfg(unix)]
#[derive(Args)]
struct SwitchArgs {
    /// Create a new branch at `<start-point>` (or `HEAD`) and switch to it.
    #[arg(short = 'c', long, value_name = "NEW_BRANCH", conflicts_with_all = ["force_create", "detach"])]
    create: Option<String>,

    /// Create or reset `<NEW_BRANCH>` to `<start-point>` (or `HEAD`) and switch to it.
    #[arg(short = 'C', long, value_name = "NEW_BRANCH", conflicts_with_all = ["create", "detach"])]
    force_create: Option<String>,

    /// Detach `HEAD` at a commit, branch, or tag instead of switching to a branch.
    #[arg(short = 'd', long, conflicts_with_all = ["create", "force_create"])]
    detach: bool,

    /// Target branch or commit/tag revision.
    #[arg(value_name = "TARGET")]
    target: Option<String>,
}

#[cfg(unix)]
#[derive(Args)]
struct TagArgs {
    /// List tags.
    #[arg(short = 'l', long, conflicts_with_all = ["annotate", "message", "delete"])]
    list: bool,

    /// Create an unsigned annotated tag object (requires `-m`).
    #[arg(short = 'a', long, conflicts_with = "delete")]
    annotate: bool,

    /// Tag message for an annotated tag.
    #[arg(
        short = 'm',
        long = "message",
        value_name = "MESSAGE",
        conflicts_with = "delete"
    )]
    message: Option<String>,

    /// Delete a tag.
    #[arg(short = 'd', long, conflicts_with_all = ["annotate", "message", "list"])]
    delete: bool,

    /// Tag name and optional target commit/object.
    #[arg(value_name = "ARG")]
    args: Vec<String>,
}

#[cfg(unix)]
#[derive(Args)]
#[allow(clippy::struct_excessive_bools)]
struct PullArgs {
    /// Only allow fast-forward updates (default).
    #[arg(long, group = "pull_mode")]
    ff_only: bool,

    /// Allow non-fast-forward merge commits (conflict-recoverable).
    #[arg(long, group = "pull_mode")]
    merge: bool,

    /// Rebase local commits onto upstream (conflict-recoverable).
    #[arg(long, group = "pull_mode")]
    rebase: bool,

    /// Prune deleted remote-tracking branches during fetch.
    #[arg(short = 'p', long)]
    prune: bool,

    /// Remote name or URL to pull from.
    #[arg(value_name = "REMOTE")]
    remote: Option<String>,

    /// Explicit refspecs to pull.
    #[arg(value_name = "REFSPEC")]
    refspecs: Vec<String>,
}

#[cfg(unix)]
#[derive(Args)]
#[allow(clippy::struct_excessive_bools)]
struct PushArgs {
    /// Set upstream tracking reference for pushed branches.
    #[arg(short = 'u', long)]
    set_upstream: bool,

    /// Push all local tags.
    #[arg(long)]
    tags: bool,

    /// Delete the named remote refs.
    #[arg(short = 'd', long)]
    delete: bool,

    /// Protect remote branch tips with `--force-with-lease`.
    #[arg(long, conflicts_with = "force")]
    force_with_lease: bool,

    /// Force-update remote refs without lease protection.
    #[arg(short = 'f', long, conflicts_with = "force_with_lease")]
    force: bool,

    /// Preview push updates without sending refs to the remote.
    #[arg(short = 'n', long)]
    dry_run: bool,

    /// Remote name or URL to push to.
    #[arg(value_name = "REMOTE")]
    remote: Option<String>,

    /// Explicit refspecs to push.
    #[arg(value_name = "REFSPEC")]
    refspecs: Vec<String>,
}

#[cfg(unix)]
#[derive(Args)]
struct RemoteArgs {
    /// Show URLs alongside remote names when listing remotes.
    #[arg(short = 'v', long)]
    verbose: bool,

    #[command(subcommand)]
    command: Option<RemoteCommand>,
}

#[cfg(unix)]
#[derive(Subcommand)]
enum RemoteCommand {
    /// Add a new remote repository.
    Add { name: String, url: String },
    /// Remove a configured remote repository.
    Remove { name: String },
    /// Rename a configured remote repository.
    Rename { old: String, new: String },
    /// Print configured URLs for a remote repository.
    GetUrl {
        #[arg(long)]
        push: bool,
        #[arg(long)]
        all: bool,
        name: String,
    },
    /// Change the URL of an existing remote repository.
    SetUrl {
        #[arg(long)]
        push: bool,
        name: String,
        new_url: String,
        old_url: Option<String>,
    },
}

#[derive(Args)]
struct DebugArgs {
    #[command(subcommand)]
    command: DebugCommand,
}

#[derive(Subcommand)]
enum DebugCommand {
    /// Hash a file as a blob without modifying the repository.
    HashObject {
        /// Read object data from standard input.
        #[arg(long, conflicts_with = "path")]
        stdin: bool,

        /// File whose bytes should be hashed.
        path: Option<PathBuf>,
    },

    /// Print an object from the current repository.
    CatObject {
        /// Print only the object's type.
        #[arg(short = 't', long)]
        type_only: bool,

        /// Full 40-character object identifier.
        oid: GitOid,
    },
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        #[cfg(unix)]
        Command::Adopt { max_file_mib } => run_adopt(max_file_mib),
        #[cfg(unix)]
        Command::Checkpoint => run_checkpoint(),
        #[cfg(unix)]
        Command::Add { all, paths } => run_add(all, &paths),
        #[cfg(unix)]
        Command::Commit { message } => run_commit(&message),
        #[cfg(unix)]
        Command::Log { max_count } => run_log(max_count),
        #[cfg(unix)]
        Command::Branch(args) => run_branch(&args),
        #[cfg(unix)]
        Command::Switch(args) => run_switch(args),
        #[cfg(unix)]
        Command::Tag(args) => run_tag(&args),
        #[cfg(unix)]
        Command::Restore { view, dry_run } => run_restore(view, dry_run),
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
        Command::Recover { status, rollback } => run_recover(status, rollback),
        #[cfg(unix)]
        Command::Oplog => run_oplog(),
        #[cfg(unix)]
        Command::Storage { porcelain } => run_storage(porcelain),
        #[cfg(unix)]
        Command::Gc {
            dry_run,
            keep_last,
            keep_days,
            porcelain,
        } => run_gc(dry_run, keep_last, keep_days, porcelain),
        #[cfg(unix)]
        Command::Status { nul } => run_status(nul),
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
        Command::Debug(args) => run_debug(args.command),
    }
}

#[cfg(unix)]
fn run_adopt(max_file_mib: u64) -> anyhow::Result<()> {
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
fn run_checkpoint() -> anyhow::Result<()> {
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let imported = repository
        .checkpoint()
        .context("could not save a checkpoint")?;
    println!(
        "checkpointed {} files ({} bytes) as view {}",
        imported.file_count, imported.content_bytes, imported.view_id
    );
    Ok(())
}

#[cfg(unix)]
fn run_status(nul: bool) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    if RecoveryStore::exists(repository.git_dir()).context("could not check for recovery data")? {
        repository
            .import_external_changes()
            .context("could not import changes made outside git2")?;
    }
    let status = repository.status().context("could not calculate status")?;
    io::stdout()
        .lock()
        .write_all(&status.porcelain_v1(nul))
        .context("could not write status to standard output")
}

#[cfg(unix)]
fn ensure_no_pending() -> anyhow::Result<()> {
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
fn print_preview_changes(changes: &[Change]) {
    if changes.is_empty() {
        println!("no changes");
    } else {
        for change in changes {
            println!("{}", format_change_line(change));
        }
    }
}

#[cfg(unix)]
fn run_restore(view: ContentId, dry_run: bool) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    if dry_run {
        let plan = restore::plan(&repository, view)
            .with_context(|| format!("could not plan restore to view {view}"))?;
        print_preview_changes(plan.changes());
        return Ok(());
    }

    let operation_id = run_restore_apply(&repository, view)
        .with_context(|| format!("could not restore view {view}"))?;
    println!("restored view {view} as operation {operation_id}");
    Ok(())
}

#[cfg(unix)]
fn run_reset(soft: bool, _mixed: bool, hard: bool, commit: &str) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let mode = if soft {
        ResetMode::Soft
    } else if hard {
        ResetMode::Hard
    } else {
        ResetMode::Mixed
    };
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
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
fn run_add(all: bool, paths: &[OsString]) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let cwd = std::env::current_dir().context("could not determine current working directory")?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let outcome =
        run_add_apply(&repository, &cwd, all, paths).context("could not stage changes")?;
    println!(
        "staged {} entries (removed {}) at view {} as operation {}",
        outcome.staged_count, outcome.removed_count, outcome.after_view, outcome.operation_id
    );
    Ok(())
}

#[cfg(unix)]
fn run_commit(message: &str) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let outcome = run_commit_apply(&repository, message).context("could not create commit")?;
    println!(
        "committed {} (tree {}) at view {} as operation {}",
        outcome.commit_oid, outcome.tree_oid, outcome.after_view, outcome.operation_id
    );
    Ok(())
}

#[cfg(unix)]
fn run_log(max_count: usize) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let entries = log::walk(&repository, LogOptions { max_count })
        .context("could not walk commit history")?;
    let mut stdout = io::stdout().lock();
    for entry in entries {
        stdout
            .write_all(&entry.format_text())
            .context("could not write commit log to standard output")?;
    }
    Ok(())
}

#[cfg(unix)]
fn run_undo(dry_run: bool) -> anyhow::Result<()> {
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
fn run_branch(args: &BranchArgs) -> anyhow::Result<()> {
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
        let listing = branch::list(&repository).context("could not list branches")?;
        let mut stdout = io::stdout().lock();
        if let Some((oid, subject)) = &listing.detached_head {
            let short = &oid.to_hex()[..7];
            if args.verbose {
                write!(stdout, "* (HEAD detached at {short}) ")?;
                stdout.write_all(subject.as_slice())?;
                writeln!(stdout)?;
            } else {
                writeln!(stdout, "* (HEAD detached at {short})")?;
            }
        }
        for entry in &listing.branches {
            let marker = if entry.is_current { '*' } else { ' ' };
            write!(stdout, "{marker} ")?;
            stdout.write_all(entry.name.as_slice())?;
            if args.verbose {
                let short = &entry.oid.to_hex()[..7];
                write!(stdout, " {short} ")?;
                stdout.write_all(entry.subject.as_slice())?;
            }
            writeln!(stdout)?;
        }
        return Ok(());
    }
    if args.verbose {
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

#[cfg(unix)]
fn run_switch(args: SwitchArgs) -> anyhow::Result<()> {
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

    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let outcome = run_switch_apply(&repository, &target).context("could not switch")?;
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

#[cfg(unix)]
fn run_tag(args: &TagArgs) -> anyhow::Result<()> {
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
    if args.list || (args.args.is_empty() && !args.annotate && args.message.is_none()) {
        if !args.args.is_empty() {
            bail!("`git2 tag -l` does not accept pattern filters yet");
        }
        let tags = tag::list(&repository).context("could not list tags")?;
        let mut stdout = io::stdout().lock();
        for entry in tags {
            stdout.write_all(entry.name.as_slice())?;
            writeln!(stdout)?;
        }
        return Ok(());
    }

    let (name, target) = match args.args.as_slice() {
        [name] => (name.as_str(), None),
        [name, target] => (name.as_str(), Some(target.as_str())),
        _ => bail!("usage: git2 tag [-a -m <message>] <tag-name> [<commit>]"),
    };
    if args.annotate || args.message.is_some() {
        let Some(message) = args.message.as_deref() else {
            bail!("annotated tag requires `-m <message>`");
        };
        let outcome = run_tag_create_annotated(&repository, name, message, target)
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
) -> git2_core::Result<SwitchOutcome> {
    switch::apply_with_hook(repository, target, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_switch_apply(
    repository: &LocalRepository,
    target: &SwitchTarget,
) -> git2_core::Result<SwitchOutcome> {
    switch::apply(repository, target)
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
    message: &str,
    target: Option<&str>,
) -> git2_core::Result<TagOutcome> {
    tag::create_annotated_with_hook(repository, name, message, target, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_tag_create_annotated(
    repository: &LocalRepository,
    name: &str,
    message: &str,
    target: Option<&str>,
) -> git2_core::Result<TagOutcome> {
    tag::create_annotated(repository, name, message, target)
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
fn run_commit_apply(
    repository: &LocalRepository,
    message: &str,
) -> git2_core::Result<CommitOutcome> {
    commit::apply_with_hook(repository, message, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_commit_apply(
    repository: &LocalRepository,
    message: &str,
) -> git2_core::Result<CommitOutcome> {
    commit::apply(repository, message)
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

#[cfg(all(unix, debug_assertions))]
fn run_undo_apply(repository: &LocalRepository) -> git2_core::Result<UndoOutcome> {
    undo::apply_with_hook(repository, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_undo_apply(repository: &LocalRepository) -> git2_core::Result<UndoOutcome> {
    undo::apply(repository)
}

#[cfg(unix)]
fn run_recover(status: bool, rollback: bool) -> anyhow::Result<()> {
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
const fn phase_label(phase: PendingPhase) -> &'static str {
    match phase {
        PendingPhase::Prepared => "prepared",
        PendingPhase::Applying => "applying",
        PendingPhase::Finalizing => "finalizing",
        PendingPhase::Committed => "committed",
        PendingPhase::Delegated => "delegated",
    }
}

#[cfg(unix)]
fn run_remote(args: RemoteArgs) -> anyhow::Result<()> {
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
fn run_clone(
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
fn run_fetch(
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
fn run_pull(args: PullArgs) -> anyhow::Result<()> {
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
fn run_push(args: PushArgs) -> anyhow::Result<()> {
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
fn run_oplog() -> anyhow::Result<()> {
    let recovery = RecoveryRepository::open(".").context("repository is not adopted")?;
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
    let chain = store.chain().context("recovery history has no HEAD")?;
    for operation_id in chain {
        let operation = store
            .read_operation(operation_id)
            .with_context(|| format!("could not read operation {operation_id}"))?;
        let kind = match &operation.kind {
            OperationKind::Adopt => "adopt".to_owned(),
            OperationKind::ExternalGit => "external-git".to_owned(),
            OperationKind::Git2(command) => {
                format!("git2:{}", String::from_utf8_lossy(command.as_ref()))
            }
        };
        println!(
            "{operation_id} {} {kind} {} -> {}",
            operation.timestamp_seconds, operation.before, operation.after
        );
    }
    Ok(())
}

#[cfg(unix)]
fn run_storage(porcelain: bool) -> anyhow::Result<()> {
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
fn run_gc(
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
fn gc_failpoint_hook() -> impl FnMut(gc::CollectionFailpoint) -> git2_core::Result<()> {
    #[cfg(debug_assertions)]
    {
        let spec = std::env::var("GIT2_GC_FAILPOINT").ok();
        move |point| {
            let Some(raw) = spec.as_deref() else {
                return Ok(());
            };
            let raw = raw.strip_prefix("io:").unwrap_or(raw);
            let matches = match point {
                gc::CollectionFailpoint::AfterHorizon => raw == "after_horizon",
                gc::CollectionFailpoint::BeforeDelete(index) => {
                    raw.strip_prefix("before_delete:") == Some(index.to_string().as_str())
                }
                gc::CollectionFailpoint::AfterDelete(index) => {
                    raw.strip_prefix("after_delete:") == Some(index.to_string().as_str())
                }
                gc::CollectionFailpoint::AfterComplete => raw == "after_complete",
            };
            if matches {
                return Err(git2_core::Error::Io(io::Error::other(format!(
                    "injected gc failpoint {raw}"
                ))));
            }
            Ok(())
        }
    }
    #[cfg(not(debug_assertions))]
    {
        |_| Ok(())
    }
}

#[cfg(all(unix, debug_assertions))]
fn test_failpoint_hook() -> impl FnMut(Failpoint) -> git2_core::Result<()> {
    let spec = std::env::var("GIT2_TEST_FAILPOINT").ok();
    move |fp| {
        let Some(raw) = spec.as_deref() else {
            return Ok(());
        };
        let (mode, tag) = if let Some(tag) = raw.strip_prefix("abort:") {
            ("abort", tag)
        } else if let Some(tag) = raw.strip_prefix("io:") {
            ("io", tag)
        } else {
            return Ok(());
        };
        if failpoint_matches(tag, fp) {
            match mode {
                "abort" => std::process::abort(),
                "io" => {
                    return Err(Error::Io(io::Error::other(format!(
                        "injected failpoint {tag}"
                    ))));
                }
                _ => {}
            }
        }
        Ok(())
    }
}

#[cfg(all(unix, debug_assertions))]
fn failpoint_matches(tag: &str, fp: Failpoint) -> bool {
    match fp {
        Failpoint::BeforePendingWrite => tag == "before_pending_write",
        Failpoint::AfterPrepare => tag == "after_prepare",
        Failpoint::BeforeLockPublish(idx) => {
            tag.strip_prefix("before_lock_publish:") == Some(idx.to_string().as_str())
        }
        Failpoint::AfterLockPublish(idx) => {
            tag.strip_prefix("after_lock_publish:") == Some(idx.to_string().as_str())
        }
        Failpoint::BeforeAction(idx) => {
            tag.strip_prefix("before_action:") == Some(idx.to_string().as_str())
        }
        Failpoint::AfterAction(idx) => {
            tag.strip_prefix("after_action:") == Some(idx.to_string().as_str())
        }
        Failpoint::BeforeFinalize => tag == "before_finalize",
        Failpoint::AfterOperationWrite => tag == "after_operation_write",
        Failpoint::AfterHeadSelection => tag == "after_head_selection",
        Failpoint::BeforePendingCleanup => tag == "before_pending_cleanup",
        Failpoint::RecoverAfterOperationWrite => tag == "recover_after_operation_write",
        Failpoint::RecoverAfterHeadSelection => tag == "recover_after_head_selection",
    }
}

fn run_debug(command: DebugCommand) -> anyhow::Result<()> {
    match command {
        DebugCommand::HashObject { stdin, path } => {
            let data = read_input(stdin, path)?;
            let oid = hash_object(ObjectKind::Blob, &data);
            println!("{oid}");
        }
        DebugCommand::CatObject { type_only, oid } => {
            let object = ObjectStore::discover(".")
                .context("could not discover a Git repository")?
                .read(oid)
                .with_context(|| format!("could not read Git object {oid}"))?;
            if type_only {
                println!("{}", object.kind);
            } else {
                io::stdout()
                    .lock()
                    .write_all(&object.data)
                    .context("could not write object data to standard output")?;
            }
        }
    }
    Ok(())
}

fn read_input(stdin: bool, path: Option<PathBuf>) -> anyhow::Result<Vec<u8>> {
    if stdin {
        let mut data = Vec::new();
        io::stdin()
            .lock()
            .read_to_end(&mut data)
            .context("could not read standard input")?;
        return Ok(data);
    }

    let Some(path) = path else {
        bail!("provide a file path or pass --stdin");
    };
    fs::read(&path).with_context(|| format!("could not read {}", path.display()))
}
