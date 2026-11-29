//! Command-line entry point for the experimental git2 client.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::str::FromStr;

use anyhow::{Context, bail};
use clap::{Args, Parser, Subcommand};
#[cfg(unix)]
use git2_core::amend::{self, AmendMessage};
#[cfg(unix)]
use git2_core::branch::{self, BranchOutcome};
#[cfg(unix)]
use git2_core::clean::{self, CleanOptions};
#[cfg(unix)]
use git2_core::commit::{self, CommitOptions, CommitOutcome};
#[cfg(unix)]
use git2_core::hooks::HookOptions;

#[cfg(unix)]
#[derive(Clone, Copy)]
struct HookCliFlags {
    run_hooks: bool,
    no_verify: bool,
}
#[cfg(unix)]
use git2_core::diff::{self, DiffOptions};
#[cfg(unix)]
use git2_core::gc::{self, Options as GcOptions};
#[cfg(unix)]
use git2_core::history::{
    self, HistoryKind, HistoryOutcome, HistoryStatus, MergeOptions, PickOptions, RebaseOptions,
};
#[cfg(unix)]
use git2_core::log::{self, DEFAULT_LOG_COUNT, LogOptions};
#[cfg(unix)]
use git2_core::network::{
    self, CloneOptions, FetchOptions, FetchOutcome, PullMode, PullOptions, PullOutcome,
    PushOptions, PushOutcome,
};
use git2_core::object::{GitOid, ObjectKind, hash_object};
#[cfg(unix)]
use git2_core::oplog::{self, OplogOptions};
#[cfg(unix)]
use git2_core::recovery::{ContentId, IdPrefix, RecordKind, RecoveryStore};
#[cfg(unix)]
use git2_core::redo::{self, RedoOutcome};
#[cfg(unix)]
use git2_core::remote::{self, RemoteAction, RemoteOutput};
#[cfg(unix)]
use git2_core::repository::{AdoptOptions, LocalRepository};
#[cfg(unix)]
use git2_core::reset::{self, ResetMode, ResetOutcome};
#[cfg(unix)]
use git2_core::restore;
#[cfg(unix)]
use git2_core::restore_path::{self, PathRestoreOptions, PathRestoreOutcome};
#[cfg(unix)]
use git2_core::show;
#[cfg(unix)]
use git2_core::signing::SignRequest;
#[cfg(unix)]
use git2_core::stage::{self, AddOutcome};
#[cfg(unix)]
use git2_core::stash::{self, StashOptions};
use git2_core::status::StatusOptions;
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

/// Similarity threshold accepted by `git2 status -M` / `--find-renames`.
///
/// The value is a fraction in `0.0..=1.0`, parsed exactly like Git's
/// `parse_rename_score`: digits form `num / 10^digits` (so `-M9` is `0.9` and
/// `-M100` is `0.1`), a `.` restarts the fraction, and `%` sets the scale to
/// `100` (`100%` therefore requires an exact rename).
#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
struct RenameThreshold(f32);

#[cfg(unix)]
impl FromStr for RenameThreshold {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        // Direct port of Git's `parse_rename_score` in diff.c.
        let bytes = value.as_bytes();
        let mut num: u64 = 0;
        let mut scale: u64 = 1;
        let mut dot = false;
        let mut index = 0;
        while index < bytes.len() {
            let byte = bytes[index];
            if !dot && byte == b'.' {
                scale = 1;
                dot = true;
            } else if byte == b'%' {
                scale = if dot { scale * 100 } else { 100 };
                index += 1;
                break;
            } else if byte.is_ascii_digit() {
                if scale < 100_000 {
                    scale *= 10;
                    num = num * 10 + u64::from(byte - b'0');
                }
            } else {
                break;
            }
            index += 1;
        }
        if index != bytes.len() {
            return Err(format!(
                "invalid rename similarity '{value}'; expected a percentage"
            ));
        }
        // Git's internal score is `num >= scale ? MAX_SCORE : num * MAX_SCORE / scale`.
        // Permille keeps sub-percent thresholds exact and converts losslessly to f32.
        let permille = if num >= scale {
            1000_u16
        } else {
            u16::try_from(num * 1000 / scale).expect("num < scale bounds the quotient")
        };
        // Git treats a parsed score of zero as "unset" and falls back to its
        // 50% default, so `-M0` and `-M0%` behave like a bare `-M`.
        let permille = if permille == 0 { 500 } else { permille };
        Ok(Self(f32::from(permille) / 1000.0))
    }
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

    /// Remove captured non-ignored untracked files (dry run unless `-f` is given).
    #[cfg(unix)]
    Clean {
        /// Preview removals without touching the worktree (implied without `-f`).
        #[arg(short = 'n', long)]
        dry_run: bool,

        /// Actually remove the in-scope untracked entries.
        #[arg(short = 'f', long)]
        force: bool,

        /// Include wholly-untracked directories recursively.
        #[arg(short = 'd')]
        dirs: bool,

        /// Literal files or directories relative to the current directory (use `--` for leading `-`).
        #[arg(value_name = "PATH")]
        paths: Vec<OsString>,
    },

    /// Stash local changes, or manage the stash list (`push`, `list`, `show`, `apply`, `pop`, `drop`).
    #[cfg(unix)]
    Stash(StashArgs),

    /// Record staged changes as a new commit, or amend the current commit.
    #[cfg(unix)]
    #[allow(clippy::struct_excessive_bools)]
    Commit {
        /// Replace the current commit instead of creating a new one.
        #[arg(long)]
        amend: bool,

        /// Commit message describing the staged snapshot.
        #[arg(
            short = 'm',
            long = "message",
            value_name = "MESSAGE",
            required_unless_present_any = ["amend", "no_edit"]
        )]
        message: Option<String>,

        /// Reuse the current commit's message without opening an editor (requires --amend).
        #[arg(long)]
        no_edit: bool,

        /// Sign the commit with GPG or SSH, optionally using the given key ID.
        ///
        /// Three states matter: absent (follow config), present without a value (`-S`), and
        /// present with a key (`-S<keyid>`).
        #[allow(clippy::option_option)]
        #[arg(short = 'S', long = "gpg-sign", value_name = "KEYID", num_args = 0..=1)]
        gpg_sign: Option<Option<String>>,

        /// Do not sign, overriding `commit.gpgSign`.
        #[arg(long = "no-gpg-sign", conflicts_with = "gpg_sign")]
        no_gpg_sign: bool,

        /// Run opt-in client hooks (also enabled by `git2.runHooks = true`).
        #[arg(long)]
        run_hooks: bool,

        /// Skip all commit hooks without needing an opt-in (like git commit --no-verify).
        #[arg(long)]
        no_verify: bool,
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

    /// Restore literal paths from the index or a revision, or a recorded recovery view.
    #[cfg(unix)]
    Restore(RestoreArgs),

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

    /// Redo the latest undone operation by re-applying its view as a new operation.
    #[cfg(unix)]
    Redo {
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
    Oplog(OplogArgs),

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

        /// Detect renames between HEAD and the index (default 50% similarity).
        ///
        /// Values follow Git: `-M9` is 90%, `-M100` is 10%, and only a trailing
        /// `%` makes the number a literal percentage (`-M100%` is exact).
        /// Examples: `-M90`, `-M90%`, `--find-renames=90`, `-M.9`.
        #[arg(
            short = 'M',
            long = "find-renames",
            num_args = 0..=1,
            default_missing_value = "50",
            value_name = "n"
        )]
        find_renames: Option<RenameThreshold>,
    },

    /// Show Git-style unified diffs or a compact change summary.
    #[cfg(unix)]
    Diff {
        /// Compare HEAD (or the given commit) with the index instead of the working tree.
        #[arg(long, visible_alias = "cached")]
        staged: bool,

        /// Show a compact diffstat instead of the full patch.
        #[arg(long)]
        stat: bool,

        /// Commit revisions or literal paths; Git-style disambiguation applies without `--`.
        #[arg(value_name = "ARG")]
        args: Vec<OsString>,

        /// Literal files or directories relative to the current directory (after `--`).
        #[arg(last = true, value_name = "PATH")]
        paths: Vec<OsString>,
    },

    /// Inspect a commit, tag, tree, or blob object (defaults to HEAD).
    #[cfg(unix)]
    Show {
        /// Revision or object ID to inspect.
        #[arg(value_name = "OBJECT")]
        object: Option<String>,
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

    /// Merge a commit into the current branch (delegated to Git, conflict-recoverable).
    #[cfg(unix)]
    Merge(MergeArgs),

    /// Rebase the current branch onto an upstream (delegated to Git, conflict-recoverable).
    #[cfg(unix)]
    Rebase(RebaseArgs),

    /// Cherry-pick commits onto the current branch (delegated to Git, conflict-recoverable).
    #[cfg(unix)]
    CherryPick(PickArgs),

    /// Revert commits on the current branch (delegated to Git, conflict-recoverable).
    #[cfg(unix)]
    Revert(PickArgs),

    /// Inspect the object layer while the user-facing commands are built.
    Debug(DebugArgs),
}

#[cfg(unix)]
#[derive(Args)]
struct StashArgs {
    /// Include non-ignored untracked files in the stash (default push only).
    #[arg(short = 'u', long = "include-untracked")]
    include_untracked: bool,

    /// Stash message, producing `On <branch>: <msg>` instead of `WIP on ...`.
    #[arg(short = 'm', long = "message", value_name = "MESSAGE")]
    message: Option<String>,

    #[command(subcommand)]
    command: Option<StashCommand>,
}

#[cfg(unix)]
#[derive(Subcommand)]
enum StashCommand {
    /// Save local changes to a new stash entry (the default).
    Push {
        /// Include non-ignored untracked files.
        #[arg(short = 'u', long = "include-untracked")]
        include_untracked: bool,
        /// Stash message.
        #[arg(short = 'm', long = "message", value_name = "MESSAGE")]
        message: Option<String>,
    },
    /// List stash entries, newest first.
    List,
    /// Show a stash's diffstat (default) or unified patch.
    Show {
        /// Print the patch instead of the diffstat.
        #[arg(short = 'p')]
        patch: bool,
        /// Stash entry (`stash@{N}` or `N`); defaults to `stash@{0}`.
        stash: Option<String>,
    },
    /// Apply a stash without dropping it.
    Apply {
        /// Stash entry (`stash@{N}` or `N`); defaults to `stash@{0}`.
        stash: Option<String>,
    },
    /// Apply a stash and drop it in one journaled transaction.
    Pop {
        /// Stash entry (`stash@{N}` or `N`); defaults to `stash@{0}`.
        stash: Option<String>,
    },
    /// Drop a stash entry from the stash list.
    Drop {
        /// Stash entry (`stash@{N}` or `N`); defaults to `stash@{0}`.
        stash: Option<String>,
    },
}

#[cfg(unix)]
#[derive(Args)]
struct OplogArgs {
    /// Limit the number of matching operations shown (newest first).
    #[arg(short = 'n', long = "max-count", value_name = "N")]
    max_count: Option<usize>,

    /// Print one abbreviated line per operation.
    #[arg(long)]
    oneline: bool,

    /// Show only this exact kind (`reset` also matches `git2:reset`).
    #[arg(long, value_name = "KIND")]
    kind: Option<String>,

    /// Show operations at or after Unix seconds, YYYY-MM-DD, or YYYY-MM-DDTHH:MM:SSZ.
    #[arg(long, value_name = "TIME")]
    since: Option<String>,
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
#[allow(clippy::struct_excessive_bools)]
struct RestoreArgs {
    /// Recovery view identifier: full 64-character ID or a unique prefix of at least 8 hex
    /// characters (mutually exclusive with paths and flags).
    #[arg(
        long,
        value_name = "VIEW",
        conflicts_with_all = ["staged", "worktree", "source", "paths"]
    )]
    view: Option<String>,

    /// Restore index entries for the matched paths (source defaults to HEAD).
    #[arg(long, conflicts_with = "view")]
    staged: bool,

    /// Restore worktree files for the matched paths (source defaults to the index).
    #[arg(long, conflicts_with = "view")]
    worktree: bool,

    /// Revision whose tree supplies the restored blobs.
    #[arg(short = 's', long, value_name = "REV", conflicts_with = "view")]
    source: Option<String>,

    /// Preview changes without modifying Git state or recovery history.
    #[arg(long)]
    dry_run: bool,

    /// Literal files or directories relative to the current directory (use `--` for leading `-`).
    #[arg(value_name = "PATH")]
    paths: Vec<OsString>,
}

#[cfg(unix)]
#[derive(Args)]
struct SwitchArgs {
    /// Run opt-in client hooks such as `post-checkout` (also enabled by `git2.runHooks = true`).
    #[arg(long)]
    run_hooks: bool,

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
#[allow(clippy::struct_excessive_bools)]
struct TagArgs {
    /// List tags.
    #[arg(short = 'l', long, conflicts_with_all = ["annotate", "message", "delete"])]
    list: bool,

    /// Create an annotated tag object (requires `-m`).
    #[arg(short = 'a', long, conflicts_with = "delete")]
    annotate: bool,

    /// Create a signed annotated tag (implies `-a`; requires `-m`).
    #[arg(short = 's', long, conflicts_with_all = ["delete", "list"])]
    sign: bool,

    /// Sign an annotated tag with the given key (implies `-s`).
    #[arg(
        short = 'u',
        long = "local-user",
        value_name = "KEYID",
        conflicts_with_all = ["delete", "list", "sign"]
    )]
    local_user: Option<String>,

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

/// Shared `--continue` / `--abort` lifecycle flags for delegated history commands.
#[cfg(unix)]
#[derive(Args)]
struct ContinueAbortArgs {
    /// Finish a stopped operation after resolving conflicts in Git.
    #[arg(long = "continue", conflicts_with = "abort")]
    continue_op: bool,

    /// Abort a stopped operation and restore the pre-command view byte-for-byte.
    #[arg(long, conflicts_with = "continue_op")]
    abort: bool,
}

#[cfg(unix)]
#[derive(Args)]
#[allow(clippy::struct_excessive_bools)]
struct MergeArgs {
    /// Refuse a non-fast-forward merge instead of creating a merge commit.
    #[arg(long, group = "merge_mode", conflicts_with_all = ["continue_op", "abort"])]
    ff_only: bool,

    /// Always create a merge commit, even for a fast-forward update.
    #[arg(long, group = "merge_mode", conflicts_with_all = ["continue_op", "abort"])]
    no_ff: bool,

    /// Merge commit message (passed to Git as `-m <msg>`).
    #[arg(short = 'm', long = "message", value_name = "MESSAGE", conflicts_with_all = ["continue_op", "abort"])]
    message: Option<String>,

    #[command(flatten)]
    action: ContinueAbortArgs,

    /// Commit, branch, tag, or revision to merge.
    #[arg(value_name = "COMMIT", required_unless_present_any = ["continue_op", "abort"])]
    commit: Option<String>,
}

#[cfg(unix)]
#[derive(Args)]
struct RebaseArgs {
    /// Replay commits onto `<NEWBASE>` instead of `<UPSTREAM>`.
    #[arg(long, value_name = "NEWBASE", conflicts_with_all = ["continue_op", "abort"])]
    onto: Option<String>,

    #[command(flatten)]
    action: ContinueAbortArgs,

    /// Upstream revision to rebase onto.
    #[arg(value_name = "UPSTREAM", required_unless_present_any = ["continue_op", "abort"])]
    upstream: Option<String>,
}

#[cfg(unix)]
#[derive(Args)]
struct PickArgs {
    #[command(flatten)]
    action: ContinueAbortArgs,

    /// Commits or commit ranges to apply, in order.
    #[arg(value_name = "COMMIT", required_unless_present_any = ["continue_op", "abort"])]
    commits: Vec<String>,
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

// One arm per subcommand: the dispatch table is long by nature.
#[allow(clippy::too_many_lines)]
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
            stat,
            args,
            paths,
        } => run_diff(staged, stat, &args, &paths),
        #[cfg(unix)]
        Command::Show { object } => run_show(object.as_deref()),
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
fn run_status(nul: bool, find_renames: Option<RenameThreshold>) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    if RecoveryStore::exists(repository.git_dir()).context("could not check for recovery data")? {
        repository
            .import_external_changes()
            .context("could not import changes made outside git2")?;
    }
    let options = StatusOptions {
        find_renames: find_renames.is_some(),
        rename_threshold: find_renames.map(|threshold| threshold.0),
    };
    let status = repository
        .status_with_options(options)
        .context("could not calculate status")?;
    io::stdout()
        .lock()
        .write_all(&status.porcelain_v1(nul))
        .context("could not write status to standard output")
}

#[cfg(unix)]
fn run_diff(staged: bool, stat: bool, args: &[OsString], paths: &[OsString]) -> anyhow::Result<()> {
    let cwd = std::env::current_dir().context("could not determine current working directory")?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let separator = std::env::args_os()
        .skip(1)
        .any(|arg| arg == OsStr::new("--"));
    let (commits, paths) = diff::resolve_diff_args(&repository, &cwd, args, paths, separator)
        .context("could not resolve diff arguments")?;
    let output = diff::diff(
        &repository,
        &cwd,
        &DiffOptions {
            staged,
            stat,
            commits: &commits,
            paths: &paths,
        },
    )
    .context("could not calculate diff")?;
    io::stdout()
        .lock()
        .write_all(&output)
        .context("could not write diff to standard output")
}

#[cfg(unix)]
fn run_show(object: Option<&str>) -> anyhow::Result<()> {
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let output = show::show(&repository, object).context("could not show object")?;
    io::stdout()
        .lock()
        .write_all(&output)
        .context("could not write object to standard output")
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

/// Resolve the one user-supplied view ID argument, full or abbreviated.
#[cfg(unix)]
fn resolve_view_argument(store: &RecoveryStore, raw: &str) -> anyhow::Result<ContentId> {
    let prefix = IdPrefix::parse(raw.as_bytes()).context("invalid --view identifier")?;
    store
        .resolve_prefix(RecordKind::View, &prefix)
        .with_context(|| format!("could not resolve --view {raw}"))
}

#[cfg(unix)]
fn run_restore(args: &RestoreArgs) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    if let Some(raw_view) = &args.view {
        let store =
            RecoveryStore::open(repository.git_dir()).context("repository is not adopted")?;
        let view = resolve_view_argument(&store, raw_view)?;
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
fn run_clean(dry_run: bool, force: bool, dirs: bool, paths: &[OsString]) -> anyhow::Result<()> {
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
fn run_stash(args: StashArgs) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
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
        Some(StashCommand::Apply { stash }) => {
            stash::apply_with_hook(&repository, stash.as_deref(), false, test_failpoint_hook())
                .context("could not apply the stash")?;
        }
        Some(StashCommand::Pop { stash }) => {
            let outcome =
                stash::apply_with_hook(&repository, stash.as_deref(), true, test_failpoint_hook())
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
fn run_commit(
    amend: bool,
    message: Option<&str>,
    no_edit: bool,
    gpg_sign: Option<&Option<String>>,
    no_gpg_sign: bool,
    flags: HookCliFlags,
) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let options = CommitOptions {
        sign: commit_sign_request(gpg_sign, no_gpg_sign),
        hooks: HookOptions::resolve(&repository, flags.run_hooks, flags.no_verify)
            .context("could not resolve hook policy")?,
    };
    if amend {
        let selection = match (message, no_edit) {
            (Some(message), false) => AmendMessage::Message(message),
            (None, true) => AmendMessage::NoEdit,
            _ => bail!("--amend requires exactly one of -m <message> or --no-edit"),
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
        if no_edit {
            bail!("--no-edit requires --amend");
        }
        let message = message.ok_or_else(|| anyhow::anyhow!("commit requires -m <message>"))?;
        let outcome =
            run_commit_apply(&repository, message, options).context("could not create commit")?;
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
fn run_redo(dry_run: bool) -> anyhow::Result<()> {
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
        _ => bail!("usage: git2 tag [-a|-s|-u <keyid> -m <message>] <tag-name> [<commit>]"),
    };
    if args.annotate || args.message.is_some() || args.sign || args.local_user.is_some() {
        let Some(message) = args.message.as_deref() else {
            bail!("annotated tag requires `-m <message>`");
        };
        let sign = if let Some(key) = args.local_user.as_deref() {
            SignRequest::Sign(Some(key))
        } else if args.sign {
            SignRequest::Sign(None)
        } else {
            SignRequest::Configured
        };
        let outcome = run_tag_create_annotated(&repository, name, message, target, sign)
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
    message: &str,
    target: Option<&str>,
    sign: SignRequest<'_>,
) -> git2_core::Result<TagOutcome> {
    tag::create_annotated_with_sign_and_hook(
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
    message: &str,
    target: Option<&str>,
    sign: SignRequest<'_>,
) -> git2_core::Result<TagOutcome> {
    tag::create_annotated_with_sign(repository, name, message, target, sign)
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
fn run_commit_apply(
    repository: &LocalRepository,
    message: &str,
    options: CommitOptions<'_>,
) -> git2_core::Result<CommitOutcome> {
    commit::apply_with_options_with_hook(repository, message, options, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_commit_apply(
    repository: &LocalRepository,
    message: &str,
    options: CommitOptions<'_>,
) -> git2_core::Result<CommitOutcome> {
    commit::apply_with_options(repository, message, options)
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

#[cfg(all(unix, debug_assertions))]
fn run_redo_apply(repository: &LocalRepository) -> git2_core::Result<RedoOutcome> {
    redo::apply_with_hook(repository, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_redo_apply(repository: &LocalRepository) -> git2_core::Result<RedoOutcome> {
    redo::apply(repository)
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

#[cfg(unix)]
fn run_merge(args: MergeArgs) -> anyhow::Result<()> {
    if let Some(outcome) = history_action(&args.action, HistoryKind::Merge)? {
        return report_history(&outcome, &args.commit.unwrap_or_default());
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
        },
    )
    .context("could not merge through Git")?;
    report_history(&outcome, &commit)
}

#[cfg(unix)]
fn run_rebase(args: &RebaseArgs) -> anyhow::Result<()> {
    if let Some(outcome) = history_action(&args.action, HistoryKind::Rebase)? {
        return report_history(&outcome, args.upstream.as_deref().unwrap_or_default());
    }
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let upstream = args.upstream.clone().unwrap_or_default();
    let detail = match &args.onto {
        Some(newbase) => format!("--onto {newbase} {upstream}"),
        None => upstream.clone(),
    };
    let outcome = run_rebase_apply(
        &repository,
        &RebaseOptions {
            onto: args.onto.clone(),
            upstream,
        },
    )
    .context("could not rebase through Git")?;
    report_history(&outcome, &detail)
}

#[cfg(unix)]
fn run_cherry_pick(args: &PickArgs) -> anyhow::Result<()> {
    if let Some(outcome) = history_action(&args.action, HistoryKind::CherryPick)? {
        return report_history(&outcome, &args.commits.join(" "));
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
        },
    )
    .context("could not cherry-pick through Git")?;
    report_history(&outcome, &detail)
}

#[cfg(unix)]
fn run_revert(args: &PickArgs) -> anyhow::Result<()> {
    if let Some(outcome) = history_action(&args.action, HistoryKind::Revert)? {
        return report_history(&outcome, &args.commits.join(" "));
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
        },
    )
    .context("could not revert through Git")?;
    report_history(&outcome, &detail)
}

#[cfg(unix)]
fn history_action(
    action: &ContinueAbortArgs,
    kind: HistoryKind,
) -> anyhow::Result<Option<HistoryOutcome>> {
    if !action.continue_op && !action.abort {
        return Ok(None);
    }
    let recovery =
        RecoveryRepository::open(".").context("repository is not adopted or is unsafe")?;
    let outcome = if action.continue_op {
        run_history_continue_apply(&recovery, kind)
            .with_context(|| format!("could not continue {kind} through Git"))?
    } else {
        history::abort(&recovery, kind).with_context(|| format!("could not abort {kind}"))?
    };
    Ok(Some(outcome))
}

#[cfg(unix)]
fn report_history(outcome: &HistoryOutcome, detail: &str) -> anyhow::Result<()> {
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
                    "Resolve them with `git add <path>`, then run `git2 {} --continue`; or run `git2 {} --abort` to restore view {}",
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
) -> git2_core::Result<HistoryOutcome> {
    history::continue_operation_with_hook(recovery, kind, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_history_continue_apply(
    recovery: &RecoveryRepository,
    kind: HistoryKind,
) -> git2_core::Result<HistoryOutcome> {
    history::continue_operation(recovery, kind)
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
fn run_oplog(args: &OplogArgs) -> anyhow::Result<()> {
    let since = args
        .since
        .as_deref()
        .map(|value| oplog::parse_since(value.as_bytes()).context("invalid --since"))
        .transpose()?;
    let options = OplogOptions {
        max_count: args.max_count,
        kind: args.kind.as_deref().map(oplog::kind_filter),
        since,
    };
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
    let entries = oplog::read(&store, &options).context("could not read operation history")?;
    let mut stdout = io::stdout().lock();
    for entry in &entries {
        if args.oneline {
            writeln!(stdout, "{}", oplog::format_oneline(entry))?;
        } else {
            writeln!(stdout, "{}", oplog::format_default_line(entry))?;
            writeln!(stdout, "{}", oplog::format_summary_line(&entry.summary))?;
        }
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

// Release builds never honor GIT2_TEST_FAILPOINT.
#[cfg(all(unix, not(debug_assertions)))]
fn test_failpoint_hook() -> impl FnMut(git2_core::transaction::Failpoint) -> git2_core::Result<()> {
    |_| Ok(())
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
