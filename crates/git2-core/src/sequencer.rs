//! Native merge, cherry-pick, revert, and conflict-resolution sequencer.
//!
//! Runs 100% in-process using [`crate::merge_engine`], [`crate::store::ObjectStore`],
//! and standard Git state files (`MERGE_HEAD`, `MERGE_MSG`, `MERGE_MODE`, `ORIG_HEAD`,
//! `CHERRY_PICK_HEAD`, `REVERT_HEAD`, `sequencer/{todo,head,opts}`) so ordinary `git`
//! and `git2` interoperate bidirectionally with zero `git` subprocess calls.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use bstr::{BString, ByteSlice};
use gix::index::entry::{Flags, Mode, Stat};

use crate::commit::{self, CleanupMode};
use crate::delegate::{self, DelegateOutcome, DelegatedStep};
use crate::history::{HistoryKind, MergeOptions, PickOptions};
use crate::merge_engine::{
    self, MergeTreeOptions, MergeTreeResult, MergedIndexEntry, MergedWorktreeEntry,
};
use crate::network::format_delegated_argv;
use crate::object::{
    Commit, GitOid, ObjectFormat, ObjectKind, RawObject, Signature, TreeMode, hash_object_in,
};
use crate::paths::CheckedRoot;
use crate::pathspec::Pathspec;
use crate::plumbing::merge_base;
use crate::recovery::{MAX_CAS_BYTES, RefStorage};
use crate::refs;
use crate::repository::{LocalRepository, decode_index_in, expand_index_from_git_dir};
use crate::signing::{self, SignRequest};
use crate::store::ObjectStore;
use crate::transaction::{self, DelegatedExit, Failpoint, RecoveryRepository};
use crate::{Error, Result};

const MAX_OBJECT_BYTES: usize = MAX_CAS_BYTES;

/// Native options for conflict-resolution `git2 commit` inside an owned stopped operation.
#[derive(Debug, Clone)]
pub struct ConflictCommitOptions<'a> {
    /// `--amend`.
    pub amend: bool,
    /// Explicit `-m` messages (joined by blank lines).
    pub messages: &'a [String],
    /// Optional `-F <file>` path.
    pub file: Option<&'a OsStr>,
    /// Force editor (`-e` / `--edit`).
    pub edit: bool,
    /// Skip editor (`--no-edit`).
    pub no_edit: bool,
    /// Cleanup mode (`--cleanup=...`).
    pub cleanup: Option<CleanupMode>,
    /// GPG/SSH signing request (`-S` / `--no-gpg-sign`).
    pub sign: SignRequest<'a>,
}

impl Default for ConflictCommitOptions<'_> {
    fn default() -> Self {
        Self {
            amend: false,
            messages: &[],
            file: None,
            edit: false,
            no_edit: false,
            cleanup: None,
            sign: SignRequest::Configured,
        }
    }
}

/// Entry describing one step in `.git/sequencer/todo`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SeqTodoItem {
    action: SeqAction,
    oid: GitOid,
    subject: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SeqAction {
    Pick,
    Revert,
}

impl SeqAction {
    const fn word(self) -> &'static str {
        match self {
            Self::Pick => "pick",
            Self::Revert => "revert",
        }
    }
}

/// Run `git2 merge` natively through the conflict-recoverable journal.
///
/// # Errors
///
/// Returns an error if preconditions fail, arguments are unsafe, `--ff-only` cannot fast-forward,
/// uncommitted changes would be overwritten, or object/ref I/O fails.
pub(crate) fn native_merge_with_hook(
    repo: &LocalRepository,
    options: &MergeOptions,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    if options.ff_only && options.no_ff {
        return Err(Error::UnsupportedRepository(
            "git merge: --ff-only and --no-ff cannot be combined".to_owned(),
        ));
    }
    delegate::validate_token("merge commit", &options.commit)?;
    if let Some(message) = &options.message {
        delegate::validate_token("merge message", message)?;
    }

    // Validate revision & preconditions before opening the pending journal so invalid
    // arguments never leave a journal or mutate repository state.
    ensure_no_foreign_conflict_state(repo)?;
    let theirs_oid = resolve_commit_strict(repo, &options.commit)?;
    let (_, head_oid_opt) = read_head_state(repo)?;
    let head_oid = head_oid_opt.ok_or_else(|| {
        Error::UnsupportedRepository("git merge: cannot merge into an unborn HEAD".to_owned())
    })?;

    let mut args = vec![OsString::from("merge")];
    if options.ff_only {
        args.push(OsString::from("--ff-only"));
    }
    if options.no_ff {
        args.push(OsString::from("--no-ff"));
    }
    if let Some(message) = &options.message {
        args.push(OsString::from("-m"));
        args.push(OsString::from(message));
    }
    args.push(OsString::from("--"));
    args.push(OsString::from(&options.commit));
    let recorded = format_delegated_argv("merge", &args);

    let workdir = repo.workdir().to_path_buf();
    let opts_owned = options.clone();
    delegate::run_native_with_conflict_journal(
        repo,
        "merge",
        recorded,
        true,
        Vec::new(),
        hook,
        move || {
            let live = LocalRepository::discover_allowing_in_progress(&workdir)?;
            execute_merge(&live, head_oid, theirs_oid, &opts_owned)
        },
    )
}

/// Run `git2 cherry-pick` natively through the conflict-recoverable journal.
pub(crate) fn native_cherry_pick_with_hook(
    repo: &LocalRepository,
    options: &PickOptions,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    native_pick_or_revert_with_hook(repo, HistoryKind::CherryPick, options, hook)
}

/// Run `git2 revert` natively through the conflict-recoverable journal.
pub(crate) fn native_revert_with_hook(
    repo: &LocalRepository,
    options: &PickOptions,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    native_pick_or_revert_with_hook(repo, HistoryKind::Revert, options, hook)
}

fn native_pick_or_revert_with_hook(
    repo: &LocalRepository,
    kind: HistoryKind,
    options: &PickOptions,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    if options.commits.is_empty() {
        return Err(Error::UnsupportedRepository(format!(
            "{} requires at least one commit",
            kind.as_str()
        )));
    }
    for commit in &options.commits {
        delegate::validate_token("commit", commit)?;
    }
    ensure_no_foreign_conflict_state(repo)?;

    // Resolve all commits / ranges up front before creating any pending record.
    let action = match kind {
        HistoryKind::CherryPick => SeqAction::Pick,
        HistoryKind::Revert => SeqAction::Revert,
        _ => unreachable!("only cherry-pick and revert enter native_pick_or_revert_with_hook"),
    };
    let resolved_oids = resolve_commit_specs(repo, &options.commits)?;
    if resolved_oids.is_empty() {
        return Err(Error::UnsupportedRepository(format!(
            "{}: revision range resolved to no commits",
            kind.as_str()
        )));
    }

    let mut args = vec![OsString::from(kind.as_str()), OsString::from("--")];
    args.extend(options.commits.iter().map(OsString::from));
    let recorded = format_delegated_argv(kind.as_str(), &args);

    let workdir = repo.workdir().to_path_buf();
    delegate::run_native_with_conflict_journal(
        repo,
        kind.as_str(),
        recorded,
        true,
        Vec::new(),
        hook,
        move || {
            let live = LocalRepository::discover_allowing_in_progress(&workdir)?;
            execute_sequencer_start(&live, action, &resolved_oids)
        },
    )
}

/// Continue a stopped native `merge`, `cherry-pick`, or `revert`.
pub(crate) fn native_continue_with_hook(
    recovery: &RecoveryRepository,
    kind: HistoryKind,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    let workdir = recovery.workdir().to_path_buf();
    delegate::resume_native_with_conflict_journal(
        recovery,
        kind.as_str(),
        "continue",
        hook,
        move || {
            let live = LocalRepository::discover_allowing_in_progress(&workdir)?;
            match kind {
                HistoryKind::Merge => finish_merge_continue(&live),
                HistoryKind::CherryPick => continue_sequencer(&live, SeqAction::Pick),
                HistoryKind::Revert => continue_sequencer(&live, SeqAction::Revert),
                HistoryKind::Rebase => Err(Error::UnsupportedRepository(
                    "rebase continuation is handled by the rebase engine".to_owned(),
                )),
            }
        },
    )
}

/// Skip the current step of a stopped native `cherry-pick` or `revert` (or refuse for `merge`).
pub(crate) fn native_skip_with_hook(
    recovery: &RecoveryRepository,
    kind: HistoryKind,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    let workdir = recovery.workdir().to_path_buf();
    delegate::resume_native_with_conflict_journal(
        recovery,
        kind.as_str(),
        "skip",
        hook,
        move || {
            let live = LocalRepository::discover_allowing_in_progress(&workdir)?;
            match kind {
            HistoryKind::Merge => Err(Error::UnsupportedRepository(
                "git merge does not support --skip; resolve conflicts and run `git2 merge --continue`, or `git2 merge --abort`".to_owned(),
            )),
            HistoryKind::CherryPick => skip_sequencer(&live, SeqAction::Pick),
            HistoryKind::Revert => skip_sequencer(&live, SeqAction::Revert),
            HistoryKind::Rebase => Err(Error::UnsupportedRepository(
                "rebase skip is handled by the rebase engine".to_owned(),
            )),
        }
        },
    )
}

/// Native `git2 add` inside a stopped owned operation (resolving conflicted stages to stage 0).
///
/// # Errors
///
/// Returns an error if no owned conflict operation is pending, pathspecs are invalid or match
/// nothing, or index/object writes fail.
pub fn conflict_add_with_hook(
    recovery: &RecoveryRepository,
    cwd: &Path,
    all: bool,
    paths: &[OsString],
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegatedStep> {
    let summary = require_owned_conflict_pending(recovery)?;
    let kind = first_command_word(&summary.command);
    let workdir = recovery.workdir().to_path_buf();
    let cwd_buf = cwd.to_path_buf();
    let paths_owned = paths.to_vec();

    let outcome =
        transaction::run_delegated_step_with_hook(recovery, kind.as_bytes(), hook, move || {
            let repo = LocalRepository::discover_allowing_in_progress(&workdir)?;
            execute_conflict_add(&repo, &cwd_buf, all, &paths_owned)
        })?;
    if !outcome.still_conflicted {
        crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::SequencerStep {
            event: "resolve_conflict",
            state: "PausedConflict",
            conflict: false,
            refs_published: false,
            steps_remaining: 0,
        });
    }

    Ok(DelegatedStep {
        kind,
        before_view: summary.before_view,
        after_view: outcome.after_view,
        operation_id: outcome.operation_id,
        still_active: outcome.still_conflicted || outcome.stopped_clean,
    })
}

/// Native `git2 rm` inside a stopped owned operation (removing stage 0/1/2/3 entries).
///
/// # Errors
///
/// Returns an error if no owned conflict operation is pending, pathspecs are unsafe or match
/// nothing (unless `ignore_unmatch`), or index/worktree updates fail.
#[allow(clippy::fn_params_excessive_bools, clippy::too_many_arguments)]
pub fn conflict_rm_with_hook(
    recovery: &RecoveryRepository,
    cwd: &Path,
    recursive: bool,
    force: bool,
    cached: bool,
    dry_run: bool,
    quiet: bool,
    ignore_unmatch: bool,
    paths: &[OsString],
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegatedStep> {
    let summary = require_owned_conflict_pending(recovery)?;
    let kind = first_command_word(&summary.command);
    let workdir = recovery.workdir().to_path_buf();
    let cwd_buf = cwd.to_path_buf();
    let paths_owned = paths.to_vec();

    let outcome =
        transaction::run_delegated_step_with_hook(recovery, kind.as_bytes(), hook, move || {
            let repo = LocalRepository::discover_allowing_in_progress(&workdir)?;
            execute_conflict_rm(
                &repo,
                &cwd_buf,
                recursive,
                force,
                cached,
                dry_run,
                quiet,
                ignore_unmatch,
                &paths_owned,
            )
        })?;

    Ok(DelegatedStep {
        kind,
        before_view: summary.before_view,
        after_view: outcome.after_view,
        operation_id: outcome.operation_id,
        still_active: outcome.still_conflicted || outcome.stopped_clean,
    })
}

/// Native `git2 commit` inside a stopped owned operation (`merge`, `cherry-pick`, `revert`, `rebase`).
///
/// # Errors
///
/// Returns an error if unresolved conflicts remain, the worktree is uncapturable, commit
/// preparation fails, or object/ref writes fail.
pub fn conflict_commit_with_hook(
    recovery: &RecoveryRepository,
    cwd: &Path,
    options: &ConflictCommitOptions<'_>,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegatedStep> {
    let summary = require_owned_conflict_pending(recovery)?;
    let kind = first_command_word(&summary.command);

    // Prove the live worktree is capturable before writing a commit that could finalize the record.
    let live_ro = LocalRepository::discover_read_only(recovery.workdir())?;
    live_ro.ensure_worktree_capturable(recovery.store().policy()?)?;

    let workdir = recovery.workdir().to_path_buf();
    let cwd_buf = cwd.to_path_buf();
    let amend = options.amend;
    let messages = options.messages.to_vec();
    let file = options.file.map(OsStr::to_os_string);
    let edit = options.edit;
    let no_edit = options.no_edit;
    let cleanup = options.cleanup;
    let sign_owned = match options.sign {
        SignRequest::Configured => (0u8, None),
        SignRequest::NoSign => (1u8, None),
        SignRequest::Sign(k) => (2u8, k.map(str::to_owned)),
    };

    let outcome =
        transaction::run_delegated_step_with_hook(recovery, kind.as_bytes(), hook, move || {
            let repo = LocalRepository::discover_allowing_in_progress(&workdir)?;
            let sign = match sign_owned.0 {
                1 => SignRequest::NoSign,
                2 => SignRequest::Sign(sign_owned.1.as_deref()),
                _ => SignRequest::Configured,
            };
            let opts = ConflictCommitOptions {
                amend,
                messages: &messages,
                file: file.as_deref(),
                edit,
                no_edit,
                cleanup,
                sign,
            };
            execute_conflict_commit(&repo, &cwd_buf, &opts)
        })?;

    Ok(DelegatedStep {
        kind,
        before_view: summary.before_view,
        after_view: outcome.after_view,
        operation_id: outcome.operation_id,
        still_active: outcome.still_conflicted || outcome.stopped_clean,
    })
}

fn require_owned_conflict_pending(
    recovery: &RecoveryRepository,
) -> Result<transaction::PendingSummary> {
    let Some(summary) = transaction::pending(recovery)? else {
        return Err(Error::UnsupportedRepository(
            "no stopped delegated operation to continue".to_owned(),
        ));
    };
    if summary.phase != transaction::PendingPhase::Delegated || !summary.conflict_state {
        return Err(Error::UnsupportedRepository(
            "no stopped delegated operation to continue".to_owned(),
        ));
    }
    Ok(summary)
}

fn first_command_word(cmd: &BString) -> String {
    cmd.split(|b| *b == b' ')
        .next()
        .map(|w| String::from_utf8_lossy(w).into_owned())
        .unwrap_or_default()
}

fn ensure_no_foreign_conflict_state(repo: &LocalRepository) -> Result<()> {
    if transaction::has_git_conflict_state(repo.git_dir(), repo.object_format())? {
        return Err(Error::UnsupportedRepository(
            "a Git merge, rebase, cherry-pick, revert, or sequencer is already in progress; stage resolutions with `git2 add <path>` and continue with the tool that started it, or abort it first".to_owned(),
        ));
    }
    Ok(())
}

// =============================================================================
// Core Merge Execution
// =============================================================================

#[allow(clippy::too_many_lines)]
fn execute_merge(
    repo: &LocalRepository,
    head_oid: GitOid,
    theirs_oid: GitOid,
    options: &MergeOptions,
) -> Result<DelegatedExit> {
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let shallow_set = read_shallow_set(repo)?;

    // Already up to date?
    if head_oid == theirs_oid
        || merge_base::is_ancestor(&mut reader, &shallow_set, theirs_oid, head_oid)?
    {
        return Ok(DelegatedExit::Success);
    }

    let head_is_ancestor =
        merge_base::is_ancestor(&mut reader, &shallow_set, head_oid, theirs_oid)?;
    let committer = resolve_committer(repo)?;

    // Fast-forward path.
    if head_is_ancestor && !options.no_ff {
        let head_tree = flatten_commit_tree(&mut reader, head_oid)?;
        let theirs_tree = flatten_commit_tree(&mut reader, theirs_oid)?;
        let current_index = read_expanded_index(repo)?;
        check_worktree_safe_for_tree_transition(
            repo,
            &head_tree,
            &current_index,
            &theirs_tree,
            "merge",
        )?;
        let wt_writes = materialize_tree_writes(&mut reader, &theirs_tree)?;
        let idx_entries: Vec<MergedIndexEntry> = theirs_tree
            .iter()
            .map(|(path, &(mode, oid))| MergedIndexEntry {
                path: path.clone(),
                mode,
                oid,
                stage: 0,
            })
            .collect();
        apply_worktree_and_index(repo, &head_tree, &wt_writes, &idx_entries, &BTreeSet::new())?;
        write_orig_head(repo, head_oid)?;
        let reflog_msg = format!("merge {}: Fast-forward", options.commit);
        advance_head_ref(repo, &committer, Some(head_oid), theirs_oid, &reflog_msg)?;
        return Ok(DelegatedExit::Success);
    }

    if options.ff_only {
        return Ok(DelegatedExit::Failed(
            "git merge: not possible to fast-forward, aborting".to_owned(),
        ));
    }

    // Three-way ORT merge.
    let head_label = current_branch_short_name(repo)?.unwrap_or_else(|| "HEAD".to_owned());
    let merge_opts = MergeTreeOptions {
        conflict_style: merge_engine::read_conflict_style(repo),
        ..MergeTreeOptions::default()
    };
    let result = merge_engine::merge_commits(
        repo,
        head_oid,
        theirs_oid,
        Some(("base", &head_label, &options.commit)),
        &merge_opts,
    )?;

    let head_tree = flatten_commit_tree(&mut reader, head_oid)?;
    let current_index = read_expanded_index(repo)?;
    check_worktree_safe_for_merge_result(repo, &head_tree, &current_index, &result, "merge")?;

    // Persist newly synthesized objects into `.git/objects/` before touching worktree/index.
    persist_new_objects(&objects, &result.new_objects)?;

    let conflict_paths: BTreeSet<BString> = result
        .index_entries
        .iter()
        .filter(|e| e.stage > 0)
        .map(|e| e.path.clone())
        .collect();
    apply_worktree_and_index(
        repo,
        &head_tree,
        &result.worktree_writes,
        &result.index_entries,
        &conflict_paths,
    )?;
    write_orig_head(repo, head_oid)?;

    let merge_msg = build_merge_message(repo, options, theirs_oid, &conflict_paths);

    if result.clean {
        let tree_oid = result
            .tree_oid
            .ok_or_else(|| Error::CorruptRecovery("clean merge missing tree oid".to_owned()))?;
        let author = resolve_author(repo)?;
        let commit_oid = write_commit_object(
            repo,
            &objects,
            tree_oid,
            vec![head_oid, theirs_oid],
            author,
            committer.clone(),
            merge_msg.as_bytes(),
            SignRequest::Configured,
        )?;
        let reflog_msg = format!(
            "merge {}: Merge made by the 'ort' strategy.",
            options.commit
        );
        advance_head_ref(repo, &committer, Some(head_oid), commit_oid, &reflog_msg)?;
        Ok(DelegatedExit::Success)
    } else {
        write_git_file(
            repo.git_dir(),
            "MERGE_HEAD",
            format!("{}\n", theirs_oid.to_hex()).as_bytes(),
        )?;
        write_git_file(repo.git_dir(), "MERGE_MSG", merge_msg.as_bytes())?;
        write_git_file(repo.git_dir(), "MERGE_MODE", b"")?;
        let _ = crate::rerere::record_and_auto_resolve(repo);
        Ok(DelegatedExit::Failed(
            "CONFLICT: Automatic merge failed; fix conflicts and then commit the result."
                .to_owned(),
        ))
    }
}

fn finish_merge_continue(repo: &LocalRepository) -> Result<()> {
    let git_dir = repo.git_dir();
    if !git_dir.join("MERGE_HEAD").exists() {
        return Err(Error::UnsupportedRepository(
            "fatal: There is no merge in progress (MERGE_HEAD missing).".to_owned(),
        ));
    }
    let index = read_expanded_index(repo)?;
    ensure_index_resolved(&index, "merge --continue")?;

    let (_, head_oid_opt) = read_head_state(repo)?;
    let head_oid = head_oid_opt.ok_or_else(|| {
        Error::UnsupportedRepository("cannot finish merge on unborn HEAD".to_owned())
    })?;
    let merge_heads = read_oid_list_file(&git_dir.join("MERGE_HEAD"), repo.object_format())?;
    let mut parents = Vec::with_capacity(1 + merge_heads.len());
    parents.push(head_oid);
    parents.extend(merge_heads);

    let raw_msg =
        fs::read(git_dir.join("MERGE_MSG")).unwrap_or_else(|_| b"Merge branch\n".to_vec());
    let comment_prefix = commit::comment_prefix(repo)?;
    let cleaned = commit::cleanup_message(&raw_msg, CleanupMode::Strip, comment_prefix.as_slice());
    let msg = commit::normalize_message_bytes(cleaned.as_slice())?;

    let objects = ObjectStore::open(git_dir)?;
    let tree_oid = write_tree_from_stage0_index(&objects, &index, repo.object_format())?;
    let author = resolve_author(repo)?;
    let committer = resolve_committer(repo)?;
    let commit_oid = write_commit_object(
        repo,
        &objects,
        tree_oid,
        parents,
        author,
        committer.clone(),
        msg.as_slice(),
        SignRequest::Configured,
    )?;

    let subject = crate::reflog::subject(msg.as_slice());
    let reflog_msg = format!(
        "commit (merge): {}",
        String::from_utf8_lossy(subject.as_slice())
    );
    advance_head_ref(repo, &committer, Some(head_oid), commit_oid, &reflog_msg)?;
    let _ = crate::rerere::record_postimages(repo);
    clear_merge_state_files(git_dir)?;
    Ok(())
}

// =============================================================================
// Core Cherry-Pick & Revert Sequencer
// =============================================================================

fn execute_sequencer_start(
    repo: &LocalRepository,
    action: SeqAction,
    oids: &[GitOid],
) -> Result<DelegatedExit> {
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;

    // Build todo items & reject merge commits without mainline.
    let mut items = Vec::with_capacity(oids.len());
    for &oid in oids {
        let raw = reader.read_expected(oid, ObjectKind::Commit)?;
        let commit = Commit::parse(&raw)?;
        if commit.parents.len() > 1 {
            return Ok(DelegatedExit::Failed(format!(
                "error: commit {oid} is a merge but no -m option was given."
            )));
        }
        let subject = first_line_string(commit.message.as_slice());
        items.push(SeqTodoItem {
            action,
            oid,
            subject,
        });
    }

    let (_, head_oid_opt) = read_head_state(repo)?;
    let Some(head_oid) = head_oid_opt else {
        return Ok(DelegatedExit::Failed(format!(
            "cannot {} onto an unborn HEAD",
            action.word()
        )));
    };

    if items.len() > 1 {
        let seq_dir = repo.git_dir().join("sequencer");
        fs::create_dir_all(&seq_dir)?;
        write_git_file(
            repo.git_dir(),
            "sequencer/head",
            format!("{}\n", head_oid.to_hex()).as_bytes(),
        )?;
        write_git_file(repo.git_dir(), "sequencer/opts", b"")?;
    }

    run_sequencer_items(repo, &items)
}

fn run_sequencer_items(repo: &LocalRepository, items: &[SeqTodoItem]) -> Result<DelegatedExit> {
    let objects = ObjectStore::open(repo.git_dir())?;
    for (idx, item) in items.iter().enumerate() {
        let remaining = &items[idx + 1..];
        let step_result = apply_single_sequencer_item(repo, &objects, item)?;
        if !step_result {
            // Conflict! Persist remaining items in `.git/sequencer/todo` if any remain or
            // if sequencer dir was already created for a multi-commit pick/revert.
            if !remaining.is_empty() || repo.git_dir().join("sequencer").exists() {
                write_sequencer_todo(repo.git_dir(), remaining)?;
            }
            return Ok(DelegatedExit::Failed(format!(
                "CONFLICT: could not apply {}... {}",
                &item.oid.to_hex()[..7],
                item.subject
            )));
        }
    }
    clear_sequencer_dir(repo.git_dir())?;
    Ok(DelegatedExit::Success)
}

/// Apply one `pick` or `revert` commit onto current HEAD. Returns `Ok(true)` if cleanly
/// committed, or `Ok(false)` if stopped on conflict (with `CHERRY_PICK_HEAD`/`REVERT_HEAD`
/// and `MERGE_MSG` written).
#[allow(clippy::too_many_lines)]
fn apply_single_sequencer_item(
    repo: &LocalRepository,
    objects: &ObjectStore,
    item: &SeqTodoItem,
) -> Result<bool> {
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let (_, head_oid_opt) = read_head_state(repo)?;
    let head_oid = head_oid_opt.ok_or_else(|| {
        Error::UnsupportedRepository("cannot apply commit onto unborn HEAD".to_owned())
    })?;
    let head_commit = Commit::parse(&reader.read_expected(head_oid, ObjectKind::Commit)?)?;
    let target_commit = Commit::parse(&reader.read_expected(item.oid, ObjectKind::Commit)?)?;

    let parent_tree = match target_commit.parents.first().copied() {
        Some(parent_oid) => {
            let parent_commit =
                Commit::parse(&reader.read_expected(parent_oid, ObjectKind::Commit)?)?;
            Some(parent_commit.tree)
        }
        None => None,
    };

    let short_oid = &item.oid.to_hex()[..7];
    let theirs_label = format!("{short_oid} ({})", item.subject);
    let merge_opts = MergeTreeOptions {
        conflict_style: merge_engine::read_conflict_style(repo),
        ..MergeTreeOptions::default()
    };

    let result = match item.action {
        SeqAction::Pick => merge_engine::merge_trees(
            repo,
            parent_tree,
            head_commit.tree,
            target_commit.tree,
            ("parent", "HEAD", &theirs_label),
            &merge_opts,
        )?,
        SeqAction::Revert => merge_engine::merge_trees(
            repo,
            Some(target_commit.tree),
            head_commit.tree,
            parent_tree.unwrap_or_else(|| merge_engine::empty_tree_oid(repo.object_format())),
            (&theirs_label, "HEAD", "parent"),
            &merge_opts,
        )?,
    };

    let head_tree = flatten_commit_tree(&mut reader, head_oid)?;
    let current_index = read_expanded_index(repo)?;
    let cmd_name = match item.action {
        SeqAction::Pick => "cherry-pick",
        SeqAction::Revert => "revert",
    };
    check_worktree_safe_for_merge_result(repo, &head_tree, &current_index, &result, cmd_name)?;
    persist_new_objects(objects, &result.new_objects)?;

    let conflict_paths: BTreeSet<BString> = result
        .index_entries
        .iter()
        .filter(|e| e.stage > 0)
        .map(|e| e.path.clone())
        .collect();
    apply_worktree_and_index(
        repo,
        &head_tree,
        &result.worktree_writes,
        &result.index_entries,
        &conflict_paths,
    )?;

    let commit_msg = match item.action {
        SeqAction::Pick => target_commit.message.clone(),
        SeqAction::Revert => BString::from(format!(
            "Revert \"{}\"\n\nThis reverts commit {}.\n",
            item.subject,
            item.oid.to_hex()
        )),
    };

    if result.clean {
        let tree_oid = result
            .tree_oid
            .ok_or_else(|| Error::CorruptRecovery("clean merge missing tree oid".to_owned()))?;
        let committer = resolve_committer(repo)?;
        let author = match item.action {
            SeqAction::Pick => target_commit.author.clone(),
            SeqAction::Revert => resolve_author(repo)?,
        };
        let commit_oid = write_commit_object(
            repo,
            objects,
            tree_oid,
            vec![head_oid],
            author,
            committer.clone(),
            commit_msg.as_slice(),
            SignRequest::Configured,
        )?;
        let subject = crate::reflog::subject(commit_msg.as_slice());
        let reflog_msg = format!(
            "{cmd_name}: {}",
            String::from_utf8_lossy(subject.as_slice())
        );
        advance_head_ref(repo, &committer, Some(head_oid), commit_oid, &reflog_msg)?;
        Ok(true)
    } else {
        let marker = match item.action {
            SeqAction::Pick => "CHERRY_PICK_HEAD",
            SeqAction::Revert => "REVERT_HEAD",
        };
        write_git_file(
            repo.git_dir(),
            marker,
            format!("{}\n", item.oid.to_hex()).as_bytes(),
        )?;
        let mut msg_with_conflicts = commit_msg.to_vec();
        if !msg_with_conflicts.ends_with(b"\n") {
            msg_with_conflicts.push(b'\n');
        }
        append_conflicts_comment(&mut msg_with_conflicts, &conflict_paths);
        write_git_file(repo.git_dir(), "MERGE_MSG", &msg_with_conflicts)?;
        let _ = crate::rerere::record_and_auto_resolve(repo);
        Ok(false)
    }
}

fn continue_sequencer(repo: &LocalRepository, action: SeqAction) -> Result<()> {
    let git_dir = repo.git_dir();
    let marker = match action {
        SeqAction::Pick => "CHERRY_PICK_HEAD",
        SeqAction::Revert => "REVERT_HEAD",
    };
    let index = read_expanded_index(repo)?;
    let cmd_name = match action {
        SeqAction::Pick => "cherry-pick",
        SeqAction::Revert => "revert",
    };
    ensure_index_resolved(&index, &format!("{cmd_name} --continue"))?;

    // If the user hasn't already committed the conflicted step via `git2 commit`, commit it now.
    if git_dir.join(marker).exists() {
        commit_in_progress_pick_or_revert(repo, action, None, SignRequest::Configured)?;
    }

    // Drain any remaining todo entries in `.git/sequencer/todo`.
    let remaining = read_sequencer_todo(git_dir, repo.object_format())?;
    if remaining.is_empty() {
        clear_sequencer_dir(git_dir)?;
        return Ok(());
    }
    match run_sequencer_items(repo, &remaining)? {
        DelegatedExit::Success => Ok(()),
        DelegatedExit::Failed(reason) => Err(Error::UnsupportedRepository(reason)),
    }
}

fn skip_sequencer(repo: &LocalRepository, action: SeqAction) -> Result<()> {
    let git_dir = repo.git_dir();
    let marker = match action {
        SeqAction::Pick => "CHERRY_PICK_HEAD",
        SeqAction::Revert => "REVERT_HEAD",
    };
    if !git_dir.join(marker).exists() && !git_dir.join("sequencer/todo").exists() {
        return Err(Error::UnsupportedRepository(format!(
            "no {} in progress to skip",
            action.word()
        )));
    }
    // Reset tracked files and index cleanly to HEAD.
    reset_worktree_and_index_to_head(repo)?;
    remove_git_file_if_exists(git_dir, marker)?;
    remove_git_file_if_exists(git_dir, "MERGE_MSG")?;

    let remaining = read_sequencer_todo(git_dir, repo.object_format())?;
    if remaining.is_empty() {
        clear_sequencer_dir(git_dir)?;
        return Ok(());
    }
    match run_sequencer_items(repo, &remaining)? {
        DelegatedExit::Success => Ok(()),
        DelegatedExit::Failed(reason) => Err(Error::UnsupportedRepository(reason)),
    }
}

fn commit_in_progress_pick_or_revert(
    repo: &LocalRepository,
    action: SeqAction,
    explicit_message: Option<&[u8]>,
    sign: SignRequest<'_>,
) -> Result<()> {
    let git_dir = repo.git_dir();
    let marker = match action {
        SeqAction::Pick => "CHERRY_PICK_HEAD",
        SeqAction::Revert => "REVERT_HEAD",
    };
    let picked_oids = read_oid_list_file(&git_dir.join(marker), repo.object_format())?;
    let picked_oid = picked_oids
        .first()
        .copied()
        .ok_or_else(|| Error::CorruptRecovery(format!("missing OID in {marker}")))?;

    let objects = ObjectStore::open(git_dir)?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let target_commit = Commit::parse(&reader.read_expected(picked_oid, ObjectKind::Commit)?)?;
    let (_, head_oid_opt) = read_head_state(repo)?;
    let head_oid = head_oid_opt
        .ok_or_else(|| Error::UnsupportedRepository("cannot commit on unborn HEAD".to_owned()))?;

    let index = read_expanded_index(repo)?;
    ensure_index_resolved(&index, "commit")?;
    let tree_oid = write_tree_from_stage0_index(&objects, &index, repo.object_format())?;

    let msg = if let Some(explicit) = explicit_message {
        commit::normalize_message_bytes(explicit)?
    } else {
        let raw_msg =
            fs::read(git_dir.join("MERGE_MSG")).unwrap_or_else(|_| target_commit.message.to_vec());
        let comment_prefix = commit::comment_prefix(repo)?;
        let cleaned =
            commit::cleanup_message(&raw_msg, CleanupMode::Strip, comment_prefix.as_slice());
        commit::normalize_message_bytes(cleaned.as_slice())?
    };

    let author = match action {
        SeqAction::Pick => target_commit.author,
        SeqAction::Revert => resolve_author(repo)?,
    };
    let committer = resolve_committer(repo)?;
    let commit_oid = write_commit_object(
        repo,
        &objects,
        tree_oid,
        vec![head_oid],
        author,
        committer.clone(),
        msg.as_slice(),
        sign,
    )?;

    let cmd_name = match action {
        SeqAction::Pick => "cherry-pick",
        SeqAction::Revert => "revert",
    };
    let subject = crate::reflog::subject(msg.as_slice());
    let reflog_msg = format!(
        "{cmd_name}: {}",
        String::from_utf8_lossy(subject.as_slice())
    );
    advance_head_ref(repo, &committer, Some(head_oid), commit_oid, &reflog_msg)?;
    let _ = crate::rerere::record_postimages(repo);
    remove_git_file_if_exists(git_dir, marker)?;
    remove_git_file_if_exists(git_dir, "MERGE_MSG")?;
    Ok(())
}

// =============================================================================
// Native Conflict Resolution Commands (`add`, `rm`, `commit`)
// =============================================================================

#[allow(clippy::too_many_lines)]
fn execute_conflict_add(
    repo: &LocalRepository,
    cwd: &Path,
    all: bool,
    paths: &[OsString],
) -> Result<()> {
    if !all && paths.is_empty() {
        return Err(Error::UnsupportedRepository(
            "nothing specified, nothing added".to_owned(),
        ));
    }
    let specs = Pathspec::parse(repo.workdir(), cwd, paths)?;
    let index = read_expanded_index(repo)?;
    let objects = ObjectStore::open(repo.git_dir())?;
    let worktree = CheckedRoot::open(repo.workdir())?;

    // Collect existing entries indexed by path.
    let mut by_path: BTreeMap<BString, Vec<MergedIndexEntry>> = BTreeMap::new();
    let mut skip_worktree = BTreeSet::new();
    for entry in index.entries() {
        let p = BString::from(entry.path(&index).as_bytes());
        if entry.flags.contains(Flags::SKIP_WORKTREE) {
            skip_worktree.insert(p.clone());
        }
        let oid = GitOid::from_raw(entry.id.as_slice(), repo.object_format())?;
        by_path
            .entry(p.clone())
            .or_default()
            .push(MergedIndexEntry {
                path: p,
                mode: entry.mode.bits(),
                oid,
                stage: u8::try_from(entry.stage_raw()).unwrap_or(0),
            });
    }

    // Collect candidate worktree paths matching specs (or all when `all` is set).
    let mut candidates: BTreeSet<BString> = BTreeSet::new();
    for path in by_path.keys() {
        if all || specs.matches(path.as_slice(), false) {
            candidates.insert(path.clone());
        }
    }
    if all || !paths.is_empty() {
        collect_worktree_files(repo.workdir(), b"", &mut |rel| {
            if all || specs.matches(rel, false) {
                candidates.insert(BString::from(rel));
            }
            Ok(())
        })?;
    }

    if candidates.is_empty() && !all {
        return Err(Error::UnsupportedRepository(format!(
            "pathspec {} did not match any files",
            paths
                .iter()
                .map(|p| p.to_string_lossy())
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }

    let mut matched_any = false;
    for path in candidates {
        let exists_in_index = by_path.contains_key(&path);
        match worktree.read_entry(path.as_slice(), crate::recovery::MAX_CAS_BYTES as u64)? {
            Some(captured) => {
                let mode = match captured.kind {
                    crate::recovery::FileKind::Regular => 0o100_644,
                    crate::recovery::FileKind::Executable => 0o100_755,
                    crate::recovery::FileKind::Symlink => 0o120_000,
                };
                let raw = RawObject {
                    kind: ObjectKind::Blob,
                    data: captured.bytes,
                };
                let oid = objects.write(&raw)?;
                by_path.insert(
                    path.clone(),
                    vec![MergedIndexEntry {
                        path,
                        mode,
                        oid,
                        stage: 0,
                    }],
                );
                matched_any = true;
            }
            None => {
                if exists_in_index {
                    // Deleted on disk: `git add <deleted>` / `git add -A` stages the deletion,
                    // resolving delete/modify conflicts too!
                    by_path.remove(&path);
                    matched_any = true;
                }
            }
        }
    }

    if !matched_any && !all {
        return Err(Error::UnsupportedRepository(
            "pathspec did not match any files".to_owned(),
        ));
    }

    let flattened: Vec<MergedIndexEntry> = by_path.into_values().flatten().collect();
    write_index_with_stats(repo, &flattened, &skip_worktree)?;
    Ok(())
}

#[allow(clippy::fn_params_excessive_bools, clippy::too_many_arguments)]
fn execute_conflict_rm(
    repo: &LocalRepository,
    cwd: &Path,
    recursive: bool,
    _force: bool,
    cached: bool,
    dry_run: bool,
    quiet: bool,
    ignore_unmatch: bool,
    paths: &[OsString],
) -> Result<()> {
    if paths.is_empty() {
        return Err(Error::UnsupportedRepository(
            "git2 rm requires at least one path".to_owned(),
        ));
    }
    let specs = Pathspec::parse(repo.workdir(), cwd, paths)?;
    let index = read_expanded_index(repo)?;
    let mut by_path: BTreeMap<BString, Vec<MergedIndexEntry>> = BTreeMap::new();
    let mut skip_worktree = BTreeSet::new();
    for entry in index.entries() {
        let p = BString::from(entry.path(&index).as_bytes());
        if entry.flags.contains(Flags::SKIP_WORKTREE) {
            skip_worktree.insert(p.clone());
        }
        let oid = GitOid::from_raw(entry.id.as_slice(), repo.object_format())?;
        by_path
            .entry(p.clone())
            .or_default()
            .push(MergedIndexEntry {
                path: p,
                mode: entry.mode.bits(),
                oid,
                stage: u8::try_from(entry.stage_raw()).unwrap_or(0),
            });
    }

    let mut matched: Vec<BString> = by_path
        .keys()
        .filter(|path| specs.matches(path.as_slice(), false))
        .cloned()
        .collect();

    if matched.is_empty() {
        if ignore_unmatch {
            return Ok(());
        }
        return Err(Error::UnsupportedRepository(
            "pathspec did not match any files".to_owned(),
        ));
    }

    // Refuse removing directory prefix without `-r`.
    if !recursive {
        for raw_arg in paths {
            let rel = crate::pathspec::resolve_literal_args(
                repo.workdir(),
                cwd,
                std::slice::from_ref(raw_arg),
            );
            if let Ok(resolved) = rel
                && let Some(dir_rel) = resolved.first()
                && !dir_rel.is_empty()
                && !by_path.contains_key(dir_rel)
                && matched.iter().any(|m| {
                    m.as_slice().starts_with(dir_rel.as_slice())
                        && m.as_slice().get(dir_rel.len()) == Some(&b'/')
                })
            {
                return Err(Error::UnsupportedRepository(format!(
                    "not removing '{}' recursively without -r",
                    String::from_utf8_lossy(dir_rel.as_slice())
                )));
            }
        }
    }

    matched.sort();
    matched.dedup();
    if !quiet {
        let mut out = std::io::stdout().lock();
        for p in &matched {
            let _ = writeln!(out, "rm '{}'", String::from_utf8_lossy(p.as_slice()));
        }
    }
    if dry_run {
        return Ok(());
    }

    for p in &matched {
        by_path.remove(p);
        skip_worktree.remove(p);
        if !cached {
            let full = repo.workdir().join(OsStr::from_bytes(p.as_slice()));
            if full.symlink_metadata().is_ok() {
                let _ = fs::remove_file(&full);
                prune_empty_dirs(repo.workdir(), full.parent());
            }
        }
    }

    let flattened: Vec<MergedIndexEntry> = by_path.into_values().flatten().collect();
    write_index_with_stats(repo, &flattened, &skip_worktree)?;
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn execute_conflict_commit(
    repo: &LocalRepository,
    cwd: &Path,
    options: &ConflictCommitOptions<'_>,
) -> Result<()> {
    let git_dir = repo.git_dir();
    let index = read_expanded_index(repo)?;
    ensure_index_resolved(&index, "commit")?;

    let is_merge = git_dir.join("MERGE_HEAD").exists();
    let is_cherry_pick = git_dir.join("CHERRY_PICK_HEAD").exists();
    let is_revert = git_dir.join("REVERT_HEAD").exists();

    if options.amend && is_merge {
        return Err(Error::UnsupportedRepository(
            "fatal: You are in the middle of a merge -- cannot amend.".to_owned(),
        ));
    }

    // Prepare commit message.
    let explicit_initial = if !options.messages.is_empty() {
        Some(options.messages.join("\n\n").into_bytes())
    } else if let Some(file_arg) = options.file {
        let p = Path::new(file_arg);
        let resolved = if p.is_absolute() {
            p.to_path_buf()
        } else {
            cwd.join(p)
        };
        Some(fs::read(&resolved).map_err(|e| {
            Error::UnsupportedRepository(format!(
                "could not read message file '{}': {e}",
                resolved.display()
            ))
        })?)
    } else if is_merge || is_cherry_pick || is_revert {
        fs::read(git_dir.join("MERGE_MSG")).ok()
    } else if options.amend {
        let objects = ObjectStore::open(git_dir)?;
        let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
        let (_, head_oid) = read_head_state(repo)?;
        let head = head_oid
            .ok_or_else(|| Error::UnsupportedRepository("cannot amend without HEAD".to_owned()))?;
        let c = Commit::parse(&reader.read_expected(head, ObjectKind::Commit)?)?;
        Some(c.message.to_vec())
    } else {
        None
    };

    let has_explicit = !options.messages.is_empty() || options.file.is_some();
    let open_editor = options.edit || (!options.no_edit && !has_explicit);
    let cleanup = options.cleanup.unwrap_or(if open_editor {
        CleanupMode::Strip
    } else {
        CleanupMode::Whitespace
    });

    let final_msg = if open_editor {
        commit::prepare_commit_message(
            repo,
            explicit_initial.as_deref(),
            options.amend,
            true,
            Some(cleanup),
        )?
    } else {
        let raw = explicit_initial.ok_or_else(|| {
            Error::UnsupportedRepository("aborting commit due to empty commit message".to_owned())
        })?;
        let prefix = commit::comment_prefix(repo)?;
        let cleaned = commit::cleanup_message(&raw, cleanup, prefix.as_slice());
        commit::normalize_message_bytes(cleaned.as_slice())?
    };

    if is_merge {
        let (_, head_oid_opt) = read_head_state(repo)?;
        let head_oid = head_oid_opt.ok_or_else(|| {
            Error::UnsupportedRepository("cannot finish merge on unborn HEAD".to_owned())
        })?;
        let merge_heads = read_oid_list_file(&git_dir.join("MERGE_HEAD"), repo.object_format())?;
        let mut parents = Vec::with_capacity(1 + merge_heads.len());
        parents.push(head_oid);
        parents.extend(merge_heads);
        let objects = ObjectStore::open(git_dir)?;
        let tree_oid = write_tree_from_stage0_index(&objects, &index, repo.object_format())?;
        let author = resolve_author(repo)?;
        let committer = resolve_committer(repo)?;
        let commit_oid = write_commit_object(
            repo,
            &objects,
            tree_oid,
            parents,
            author,
            committer.clone(),
            final_msg.as_slice(),
            options.sign,
        )?;
        let subject = crate::reflog::subject(final_msg.as_slice());
        let reflog_msg = format!(
            "commit (merge): {}",
            String::from_utf8_lossy(subject.as_slice())
        );
        advance_head_ref(repo, &committer, Some(head_oid), commit_oid, &reflog_msg)?;
        let _ = crate::rerere::record_postimages(repo);
        clear_merge_state_files(git_dir)?;
        return Ok(());
    }

    if is_cherry_pick {
        commit_in_progress_pick_or_revert(
            repo,
            SeqAction::Pick,
            Some(final_msg.as_slice()),
            options.sign,
        )?;
        let remaining = read_sequencer_todo(git_dir, repo.object_format())?;
        if remaining.is_empty() {
            clear_sequencer_dir(git_dir)?;
        }
        return Ok(());
    }

    if is_revert {
        commit_in_progress_pick_or_revert(
            repo,
            SeqAction::Revert,
            Some(final_msg.as_slice()),
            options.sign,
        )?;
        let remaining = read_sequencer_todo(git_dir, repo.object_format())?;
        if remaining.is_empty() {
            clear_sequencer_dir(git_dir)?;
        }
        return Ok(());
    }

    // Rebase or other in-progress state (e.g., `edit` stop with `git2 commit` or `git2 commit --amend`).
    let objects = ObjectStore::open(git_dir)?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let (_, head_oid_opt) = read_head_state(repo)?;
    let tree_oid = write_tree_from_stage0_index(&objects, &index, repo.object_format())?;
    let committer = resolve_committer(repo)?;
    let (parents, author, reflog_prefix) = if options.amend {
        let head = head_oid_opt
            .ok_or_else(|| Error::UnsupportedRepository("cannot amend without HEAD".to_owned()))?;
        let head_commit = Commit::parse(&reader.read_expected(head, ObjectKind::Commit)?)?;
        (head_commit.parents, head_commit.author, "commit (amend): ")
    } else {
        let author = resolve_author(repo)?;
        (
            head_oid_opt.into_iter().collect(),
            author,
            if head_oid_opt.is_some() {
                "commit: "
            } else {
                "commit (initial): "
            },
        )
    };
    let commit_oid = write_commit_object(
        repo,
        &objects,
        tree_oid,
        parents,
        author,
        committer.clone(),
        final_msg.as_slice(),
        options.sign,
    )?;
    let subject = crate::reflog::subject(final_msg.as_slice());
    let reflog_msg = format!(
        "{reflog_prefix}{}",
        String::from_utf8_lossy(subject.as_slice())
    );
    advance_head_ref(repo, &committer, head_oid_opt, commit_oid, &reflog_msg)?;
    Ok(())
}

// =============================================================================
// Shared Low-Level Git Primitives (SHA-1/SHA-256, Files/Reftable)
// =============================================================================

pub(crate) fn resolve_commit_strict(repo: &LocalRepository, rev: &str) -> Result<GitOid> {
    let oid = refs::resolve_revision_oid(repo, rev, true).map_err(|_| {
        Error::UnsupportedRepository(format!("revision {rev:?} does not name a commit"))
    })?;
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    refs::peel_to_commit(&mut reader, oid).map_err(|_| {
        Error::UnsupportedRepository(format!("revision {rev:?} does not name a commit"))
    })
}

/// Resolve a list of single commits and `A..B` ranges into chronological (oldest-first) commit OIDs.
pub(crate) fn resolve_commit_specs(
    repo: &LocalRepository,
    specs: &[String],
) -> Result<Vec<GitOid>> {
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let mut out = Vec::new();
    for spec in specs {
        if let Some((left, right)) = spec.split_once("..") {
            if right.starts_with('.') {
                return Err(Error::UnsupportedRepository(format!(
                    "symmetric range {spec:?} is not supported here"
                )));
            }
            let exclude = if left.is_empty() {
                resolve_commit_strict(repo, "HEAD")?
            } else {
                resolve_commit_strict(repo, left)?
            };
            let include = if right.is_empty() {
                resolve_commit_strict(repo, "HEAD")?
            } else {
                resolve_commit_strict(repo, right)?
            };
            let range = collect_commits_in_range(&mut reader, Some(exclude), include)?;
            out.extend(range);
        } else {
            out.push(resolve_commit_strict(repo, spec)?);
        }
    }
    Ok(out)
}

/// Collect commits reachable from `include` excluding commits reachable from `exclude`,
/// returned in topological oldest-first order (parent before child).
pub(crate) fn collect_commits_in_range(
    reader: &mut crate::store::BoundedReader,
    exclude: Option<GitOid>,
    include: GitOid,
) -> Result<Vec<GitOid>> {
    let mut excluded = BTreeSet::new();
    if let Some(ex) = exclude {
        let mut stack = vec![ex];
        while let Some(oid) = stack.pop() {
            if !excluded.insert(oid) {
                continue;
            }
            let raw = reader.read_expected(oid, ObjectKind::Commit)?;
            let commit = Commit::parse(&raw)?;
            for parent in commit.parents {
                if !excluded.contains(&parent) {
                    stack.push(parent);
                }
            }
        }
    }

    // DFS post-order over non-excluded commits yields parents before children!
    let mut visited = BTreeSet::new();
    let mut order = Vec::new();
    let mut stack: Vec<(GitOid, bool)> = vec![(include, false)];
    while let Some((oid, expanded)) = stack.pop() {
        if excluded.contains(&oid) {
            continue;
        }
        if expanded {
            order.push(oid);
            continue;
        }
        if !visited.insert(oid) {
            continue;
        }
        stack.push((oid, true));
        let raw = reader.read_expected(oid, ObjectKind::Commit)?;
        let commit = Commit::parse(&raw)?;
        // Push parents in reverse so first parent is visited first.
        for parent in commit.parents.into_iter().rev() {
            if !excluded.contains(&parent) && !visited.contains(&parent) {
                stack.push((parent, false));
            }
        }
    }
    Ok(order)
}

pub(crate) fn read_head_state(repo: &LocalRepository) -> Result<(Option<BString>, Option<GitOid>)> {
    let symref = if repo.ref_storage() == RefStorage::Reftable {
        let stack = crate::reftable::read_stack_scoped(repo.git_dir(), repo.common_dir())?;
        crate::reftable::synthesize_head(&stack)
            .and_then(|raw| refs::direct_head_symref(raw.as_slice()))
    } else {
        let raw = fs::read(repo.git_dir().join("HEAD"))?;
        refs::direct_head_symref(raw.trim_ascii_end())
    };
    let oid = refs::resolve_revision_oid(repo, "HEAD", true).ok();
    Ok((symref, oid))
}

fn current_branch_short_name(repo: &LocalRepository) -> Result<Option<String>> {
    let (symref, _) = read_head_state(repo)?;
    Ok(symref.map(|r| {
        let s = String::from_utf8_lossy(r.as_slice());
        s.strip_prefix("refs/heads/").unwrap_or(&s).to_owned()
    }))
}

pub(crate) fn read_expanded_index(repo: &LocalRepository) -> Result<gix::index::State> {
    let idx_path = repo.git_dir().join("index");
    if !idx_path.exists() {
        return Ok(gix::index::State::new(repo.object_format().to_gix()));
    }
    let bytes = fs::read(&idx_path)?;
    let idx = decode_index_in(&bytes, repo.object_format())?;
    expand_index_from_git_dir(repo.git_dir(), &idx)
}

pub(crate) fn read_shallow_set(repo: &LocalRepository) -> Result<BTreeSet<GitOid>> {
    Ok(
        crate::shallow::read_shallow_file(repo.common_dir(), repo.object_format())?
            .map(|(_, oids)| oids.into_iter().collect())
            .unwrap_or_default(),
    )
}

pub(crate) fn ensure_index_resolved(index: &gix::index::State, action: &str) -> Result<()> {
    let mut unmerged = BTreeSet::new();
    for entry in index.entries() {
        if entry.stage_raw() != 0 {
            unmerged.insert(String::from_utf8_lossy(entry.path(index).as_bytes()).into_owned());
        }
    }
    if !unmerged.is_empty() {
        return Err(Error::UnsupportedRepository(format!(
            "cannot {action}: unresolved conflicts remain in {}",
            unmerged.into_iter().collect::<Vec<_>>().join(", ")
        )));
    }
    Ok(())
}

pub(crate) fn flatten_commit_tree(
    reader: &mut crate::store::BoundedReader,
    commit_oid: GitOid,
) -> Result<BTreeMap<BString, (u32, GitOid)>> {
    let raw = reader.read_expected(commit_oid, ObjectKind::Commit)?;
    let commit = Commit::parse(&raw)?;
    let mut out = BTreeMap::new();
    flatten_tree_recursive(reader, commit.tree, b"", &mut out)?;
    Ok(out)
}

pub(crate) fn flatten_tree_recursive(
    reader: &mut crate::store::BoundedReader,
    tree_oid: GitOid,
    prefix: &[u8],
    out: &mut BTreeMap<BString, (u32, GitOid)>,
) -> Result<()> {
    let raw = reader.read_expected(tree_oid, ObjectKind::Tree)?;
    let tree = crate::object::Tree::parse_in(&raw, reader.format())?;
    for entry in tree.entries {
        let mut path = Vec::with_capacity(prefix.len() + 1 + entry.name.len());
        if !prefix.is_empty() {
            path.extend_from_slice(prefix);
            path.push(b'/');
        }
        path.extend_from_slice(entry.name.as_slice());
        let mode = match entry.mode {
            TreeMode::File => 0o100_644,
            TreeMode::Executable => 0o100_755,
            TreeMode::Symlink => 0o120_000,
            TreeMode::Directory => 0o040_000,
            TreeMode::Gitlink => 0o160_000,
        };
        if mode == 0o040_000 {
            flatten_tree_recursive(reader, entry.oid, &path, out)?;
        } else {
            out.insert(BString::from(path), (mode, entry.oid));
        }
    }
    Ok(())
}

pub(crate) fn materialize_tree_writes(
    reader: &mut crate::store::BoundedReader,
    tree_map: &BTreeMap<BString, (u32, GitOid)>,
) -> Result<BTreeMap<BString, MergedWorktreeEntry>> {
    let mut out = BTreeMap::new();
    for (path, &(mode, oid)) in tree_map {
        let data = if mode == 0o160_000 {
            Vec::new()
        } else {
            reader.read_expected(oid, ObjectKind::Blob)?
        };
        out.insert(path.clone(), MergedWorktreeEntry { mode, oid, data });
    }
    Ok(out)
}

pub(crate) fn check_worktree_safe_for_tree_transition(
    repo: &LocalRepository,
    head_tree: &BTreeMap<BString, (u32, GitOid)>,
    current_index: &gix::index::State,
    target_tree: &BTreeMap<BString, (u32, GitOid)>,
    command: &str,
) -> Result<()> {
    let mut changed = BTreeSet::new();
    let mut removed = BTreeSet::new();
    let mut added = BTreeSet::new();
    for (path, &old_val) in head_tree {
        match target_tree.get(path) {
            None => {
                removed.insert(path.clone());
            }
            Some(&new_val) if new_val != old_val => {
                changed.insert(path.clone());
            }
            Some(_) => {}
        }
    }
    for path in target_tree.keys() {
        if !head_tree.contains_key(path) {
            added.insert(path.clone());
        }
    }
    check_worktree_dirty_and_untracked(
        repo,
        head_tree,
        current_index,
        &changed,
        &removed,
        &added,
        command,
    )
}

pub(crate) fn check_worktree_safe_for_merge_result(
    repo: &LocalRepository,
    head_tree: &BTreeMap<BString, (u32, GitOid)>,
    current_index: &gix::index::State,
    result: &MergeTreeResult,
    command: &str,
) -> Result<()> {
    let conflicted: BTreeSet<&BString> = result
        .index_entries
        .iter()
        .filter(|e| e.stage > 0)
        .map(|e| &e.path)
        .collect();
    let mut changed = BTreeSet::new();
    let mut removed = BTreeSet::new();
    let mut added = BTreeSet::new();

    for (path, &(old_mode, old_oid)) in head_tree {
        if conflicted.contains(path) {
            changed.insert(path.clone());
            continue;
        }
        match result.worktree_writes.get(path) {
            None => {
                removed.insert(path.clone());
            }
            Some(entry) if entry.mode != old_mode || entry.oid != old_oid => {
                changed.insert(path.clone());
            }
            Some(_) => {}
        }
    }
    for path in result.worktree_writes.keys() {
        if !head_tree.contains_key(path) {
            added.insert(path.clone());
        }
    }
    check_worktree_dirty_and_untracked(
        repo,
        head_tree,
        current_index,
        &changed,
        &removed,
        &added,
        command,
    )
}

fn check_worktree_dirty_and_untracked(
    repo: &LocalRepository,
    head_tree: &BTreeMap<BString, (u32, GitOid)>,
    current_index: &gix::index::State,
    changed: &BTreeSet<BString>,
    removed: &BTreeSet<BString>,
    added: &BTreeSet<BString>,
    command: &str,
) -> Result<()> {
    let format = repo.object_format();
    let mut idx_map: BTreeMap<BString, (u32, GitOid)> = BTreeMap::new();
    for entry in current_index.entries() {
        if entry.stage_raw() == 0 {
            let oid = GitOid::from_raw(entry.id.as_slice(), format)?;
            idx_map.insert(
                BString::from(entry.path(current_index).as_bytes()),
                (entry.mode.bits(), oid),
            );
        }
    }
    let worktree = CheckedRoot::open(repo.workdir())?;

    let mut dirty_paths = Vec::new();
    for path in changed.union(removed) {
        let head_val = head_tree.get(path).copied();
        let idx_val = idx_map.get(path).copied();
        if head_val != idx_val {
            dirty_paths.push(String::from_utf8_lossy(path.as_slice()).into_owned());
            continue;
        }
        if let Some((mode, oid)) = idx_val {
            if mode == 0o160_000 {
                continue;
            }
            match worktree.read_entry(path.as_slice(), crate::recovery::MAX_CAS_BYTES as u64)? {
                None => dirty_paths.push(String::from_utf8_lossy(path.as_slice()).into_owned()),
                Some(captured) => {
                    let live_mode = match captured.kind {
                        crate::recovery::FileKind::Regular => 0o100_644,
                        crate::recovery::FileKind::Executable => 0o100_755,
                        crate::recovery::FileKind::Symlink => 0o120_000,
                    };
                    let live_oid = hash_object_in(ObjectKind::Blob, &captured.bytes, format);
                    let mode_mismatch = repo.trust_filemode() && live_mode != mode;
                    if live_oid != oid || mode_mismatch {
                        dirty_paths.push(String::from_utf8_lossy(path.as_slice()).into_owned());
                    }
                }
            }
        }
    }
    if !dirty_paths.is_empty() {
        return Err(Error::UnsupportedRepository(format!(
            "error: Your local changes to the following files would be overwritten by {command}:\n\t{}\nPlease commit your changes or stash them before you {command}.",
            dirty_paths.join("\n\t")
        )));
    }

    let mut untracked_collisions = Vec::new();
    for path in added {
        if idx_map.contains_key(path) {
            // Staged new file colliding with incoming added path.
            untracked_collisions.push(String::from_utf8_lossy(path.as_slice()).into_owned());
            continue;
        }
        if worktree.entry_kind(path.as_slice())?.is_some() {
            untracked_collisions.push(String::from_utf8_lossy(path.as_slice()).into_owned());
        }
    }
    if !untracked_collisions.is_empty() {
        return Err(Error::UnsupportedRepository(format!(
            "error: The following untracked working tree files would be overwritten by {command}:\n\t{}\nPlease move or remove them before you {command}.",
            untracked_collisions.join("\n\t")
        )));
    }
    Ok(())
}

pub(crate) fn persist_new_objects(
    objects: &ObjectStore,
    new_objects: &BTreeMap<GitOid, RawObject>,
) -> Result<()> {
    for raw in new_objects.values() {
        let _ = objects.write(raw)?;
    }
    Ok(())
}

pub(crate) fn apply_worktree_and_index(
    repo: &LocalRepository,
    old_tree: &BTreeMap<BString, (u32, GitOid)>,
    target_writes: &BTreeMap<BString, MergedWorktreeEntry>,
    target_index_entries: &[MergedIndexEntry],
    conflict_paths: &BTreeSet<BString>,
) -> Result<()> {
    let workdir = repo.workdir();

    // 1. Remove files that existed in `old_tree` but not in `target_writes`.
    for (path, &(old_mode, _)) in old_tree {
        if !target_writes.contains_key(path) && old_mode != 0o160_000 {
            let full = workdir.join(OsStr::from_bytes(path.as_slice()));
            if let Ok(meta) = full.symlink_metadata() {
                if meta.is_dir() && !meta.file_type().is_symlink() {
                    let _ = fs::remove_dir_all(&full);
                } else {
                    let _ = fs::remove_file(&full);
                }
                prune_empty_dirs(workdir, full.parent());
            }
        }
    }

    // 2. Write changed, added, or conflicted paths.
    for (path, entry) in target_writes {
        if entry.mode == 0o160_000 {
            let full = workdir.join(OsStr::from_bytes(path.as_slice()));
            if !full.exists() {
                fs::create_dir_all(&full)?;
            }
            continue;
        }
        let unchanged = !conflict_paths.contains(path)
            && old_tree
                .get(path)
                .is_some_and(|&(m, o)| m == entry.mode && o == entry.oid);
        let full = workdir.join(OsStr::from_bytes(path.as_slice()));
        if unchanged && full.symlink_metadata().is_ok() {
            continue;
        }
        // Clear any D/F obstruction along ancestors or at target path.
        clear_df_obstructions(workdir, path.as_slice())?;
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent)?;
        }
        if full.symlink_metadata().is_ok() {
            let meta = full.symlink_metadata()?;
            if meta.is_dir() && !meta.file_type().is_symlink() {
                fs::remove_dir_all(&full)?;
            } else {
                fs::remove_file(&full)?;
            }
        }
        if entry.mode == 0o120_000 {
            std::os::unix::fs::symlink(OsStr::from_bytes(&entry.data), &full)?;
        } else {
            fs::write(&full, &entry.data)?;
            if entry.mode == 0o100_755 {
                let cur = full.symlink_metadata()?.permissions().mode() & 0o777;
                fs::set_permissions(&full, fs::Permissions::from_mode(cur | 0o111))?;
            }
        }
    }

    // 3. Write updated index with live stat cache for stage-0 entries.
    write_index_with_stats(repo, target_index_entries, &BTreeSet::new())?;
    Ok(())
}

pub(crate) fn write_index_with_stats(
    repo: &LocalRepository,
    entries: &[MergedIndexEntry],
    skip_worktree: &BTreeSet<BString>,
) -> Result<()> {
    let format = repo.object_format();
    let mut sorted = entries.to_vec();
    sorted.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.stage.cmp(&b.stage)));
    sorted.dedup_by(|a, b| a.path == b.path && a.stage == b.stage);

    let mut state = gix::index::State::new(format.to_gix());
    let workdir = repo.workdir();
    for entry in &sorted {
        let mode = index_mode_from_u32(entry.mode)?;
        let mut flags = match entry.stage {
            0 => Flags::empty(),
            1 => Flags::STAGE_MASK & Flags::from_bits_retain(1 << 12),
            2 => Flags::STAGE_MASK & Flags::from_bits_retain(2 << 12),
            3 => Flags::STAGE_MASK & Flags::from_bits_retain(3 << 12),
            s => {
                return Err(Error::CorruptRecovery(format!("invalid index stage {s}")));
            }
        };
        if entry.stage == 0 && skip_worktree.contains(&entry.path) {
            flags |= Flags::SKIP_WORKTREE;
        }
        let stat = if entry.stage == 0 && entry.mode != 0o160_000 {
            let full = workdir.join(OsStr::from_bytes(entry.path.as_slice()));
            match full.symlink_metadata() {
                Ok(meta) => stat_from_metadata(&meta),
                Err(_) => Stat::default(),
            }
        } else {
            Stat::default()
        };
        let gix_id = gix::ObjectId::from_bytes_or_panic(entry.oid.as_slice());
        state.dangerously_push_entry(stat, gix_id, flags, mode, entry.path.as_bstr());
    }
    let out = crate::reset::serialize_index(&mut state, format)?;
    write_git_file(repo.git_dir(), "index", &out)?;
    Ok(())
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn stat_from_metadata(meta: &fs::Metadata) -> Stat {
    Stat {
        mtime: gix::index::entry::stat::Time {
            secs: meta.mtime() as u32,
            nsecs: meta.mtime_nsec() as u32,
        },
        ctime: gix::index::entry::stat::Time {
            secs: meta.ctime() as u32,
            nsecs: meta.ctime_nsec() as u32,
        },
        dev: meta.dev() as u32,
        ino: meta.ino() as u32,
        uid: meta.uid(),
        gid: meta.gid(),
        size: meta.len() as u32,
    }
}

fn index_mode_from_u32(mode: u32) -> Result<Mode> {
    match mode {
        0o100_644 => Ok(Mode::FILE),
        0o100_755 => Ok(Mode::FILE_EXECUTABLE),
        0o120_000 => Ok(Mode::SYMLINK),
        0o160_000 => Ok(Mode::COMMIT),
        other => Err(Error::CorruptRecovery(format!(
            "unsupported index entry mode 0o{other:o}"
        ))),
    }
}

pub(crate) fn write_tree_from_stage0_index(
    objects: &ObjectStore,
    index: &gix::index::State,
    format: ObjectFormat,
) -> Result<GitOid> {
    // Strip any REUC extension by constructing a clean stage-0 State so `commit::build_trees_from_index`
    // builds canonical trees cleanly even when mixed tools left REUC in `.git/index`.
    let mut clean = gix::index::State::new(format.to_gix());
    for entry in index.entries() {
        if entry.stage_raw() != 0 {
            return Err(Error::UnsupportedRepository(
                "cannot write tree with unresolved conflicts".to_owned(),
            ));
        }
        clean.dangerously_push_entry(
            entry.stat,
            entry.id,
            entry.flags & !Flags::STAGE_MASK,
            entry.mode,
            entry.path(index),
        );
    }
    clean.sort_entries();
    let trees = commit::build_trees_from_index(Some(&clean), format)?;
    let root_oid = trees.last().expect("root tree is always produced").0;
    for (_, raw) in trees {
        let _ = objects.write(&raw)?;
    }
    Ok(root_oid)
}

#[allow(clippy::too_many_arguments, clippy::needless_pass_by_value)]
pub(crate) fn write_commit_object(
    repo: &LocalRepository,
    objects: &ObjectStore,
    tree: GitOid,
    parents: Vec<GitOid>,
    author: Signature,
    committer: Signature,
    message: &[u8],
    sign_request: SignRequest<'_>,
) -> Result<GitOid> {
    let mut msg = message.to_vec();
    if !msg.ends_with(b"\n") {
        msg.push(b'\n');
    }
    let mut commit = Commit {
        tree,
        parents,
        author,
        committer: committer.clone(),
        extra_headers: Vec::new(),
        message: BString::from(msg),
    };
    let unsigned = commit.serialize();
    let choice = signing::resolve_commit_signing(repo, sign_request);
    if choice != signing::SigningChoice::Unsigned {
        let signature = signing::sign_payload(repo, &unsigned, &choice, &committer, "commit")?;
        commit
            .extra_headers
            .push((BString::from("gpgsig"), signature));
    }
    let raw = RawObject {
        kind: ObjectKind::Commit,
        data: commit.serialize(),
    };
    objects.write(&raw)
}

pub(crate) fn resolve_author(repo: &LocalRepository) -> Result<Signature> {
    let now = gix::date::Time::now_local_or_utc();
    commit::resolve_signature(
        repo,
        "author",
        "GIT_AUTHOR_NAME",
        "GIT_AUTHOR_EMAIL",
        "GIT_AUTHOR_DATE",
        now,
    )
}

pub(crate) fn resolve_committer(repo: &LocalRepository) -> Result<Signature> {
    let now = gix::date::Time::now_local_or_utc();
    commit::resolve_signature(
        repo,
        "committer",
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
        "GIT_COMMITTER_DATE",
        now,
    )
}

pub(crate) fn write_orig_head(repo: &LocalRepository, oid: GitOid) -> Result<()> {
    if repo.ref_storage() == RefStorage::Reftable {
        let update = crate::reftable::RefUpdate {
            name: BString::from("ORIG_HEAD"),
            value: Some(crate::reftable::RefValue::Oid { oid, peeled: None }),
        };
        let expected = vec![(BString::from("ORIG_HEAD"), None)];
        crate::reftable::append_updates_scoped(
            repo.git_dir(),
            repo.common_dir(),
            repo.object_format(),
            &expected,
            &[update],
            &[],
        )?;
        return Ok(());
    }
    write_git_file(
        repo.git_dir(),
        "ORIG_HEAD",
        format!("{}\n", oid.to_hex()).as_bytes(),
    )
}

pub(crate) fn advance_head_ref(
    repo: &LocalRepository,
    committer: &Signature,
    old_oid: Option<GitOid>,
    new_oid: GitOid,
    reflog_msg: &str,
) -> Result<()> {
    let format = repo.object_format();
    let old_oid_eff = old_oid.unwrap_or_else(|| crate::reflog::zero_oid_in(format));
    if repo.ref_storage() == RefStorage::Reftable {
        let stack = crate::reftable::read_stack_scoped(repo.git_dir(), repo.common_dir())?;
        let head_raw = crate::reftable::synthesize_head(&stack)
            .ok_or_else(|| Error::CorruptRecovery("missing HEAD in reftable".to_owned()))?;
        let symref = refs::direct_head_symref(head_raw.as_slice());
        let mut updates = Vec::new();
        let mut logs = Vec::new();
        let ref_val = crate::reftable::RefValue::Oid {
            oid: new_oid,
            peeled: None,
        };
        let log_val = crate::reftable::LogValue::Update {
            old_oid: old_oid_eff,
            new_oid,
            name: committer.name.clone(),
            email: committer.email.clone(),
            time: u64::try_from(committer.timestamp).unwrap_or(0),
            tz_offset: committer.timezone_offset_minutes,
            message: BString::from(reflog_msg.as_bytes()),
        };
        if let Some(branch) = &symref {
            updates.push(crate::reftable::RefUpdate {
                name: branch.clone(),
                value: Some(ref_val.clone()),
            });
            logs.push(crate::reftable::LogRecord {
                refname: branch.clone(),
                update_index: 0,
                value: log_val.clone(),
            });
        } else {
            updates.push(crate::reftable::RefUpdate {
                name: BString::from("HEAD"),
                value: Some(ref_val),
            });
        }
        logs.push(crate::reftable::LogRecord {
            refname: BString::from("HEAD"),
            update_index: 0,
            value: log_val,
        });
        let expected: Vec<(BString, Option<BString>)> =
            updates.iter().map(|u| (u.name.clone(), None)).collect();
        crate::reftable::append_updates_scoped(
            repo.git_dir(),
            repo.common_dir(),
            format,
            &expected,
            &updates,
            &logs,
        )?;
        return Ok(());
    }

    let head_raw = fs::read(repo.git_dir().join("HEAD"))?;
    let symref = refs::direct_head_symref(head_raw.trim_ascii_end());
    let new_hex_line = format!("{}\n", new_oid.to_hex());
    if let Some(ref_name) = &symref {
        let rel = OsStr::from_bytes(ref_name.as_slice());
        let target = repo.common_dir().join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        write_atomic(&target, new_hex_line.as_bytes())?;
        append_loose_reflog(
            &repo.common_dir().join("logs").join(rel),
            old_oid_eff,
            new_oid,
            committer,
            reflog_msg,
        )?;
    } else {
        write_atomic(&repo.git_dir().join("HEAD"), new_hex_line.as_bytes())?;
    }
    append_loose_reflog(
        &repo.git_dir().join("logs/HEAD"),
        old_oid_eff,
        new_oid,
        committer,
        reflog_msg,
    )?;
    Ok(())
}

pub(crate) fn append_loose_reflog(
    path: &Path,
    old_oid: GitOid,
    new_oid: GitOid,
    committer: &Signature,
    message: &str,
) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut line = Vec::new();
    line.extend_from_slice(old_oid.to_hex().as_bytes());
    line.push(b' ');
    line.extend_from_slice(new_oid.to_hex().as_bytes());
    line.push(b' ');
    line.extend_from_slice(&committer.serialize());
    line.push(b'\t');
    line.extend_from_slice(message.as_bytes());
    line.push(b'\n');
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(&line)?;
    file.flush()?;
    Ok(())
}

pub(crate) fn reset_worktree_and_index_to_head(repo: &LocalRepository) -> Result<()> {
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let (_, head_oid_opt) = read_head_state(repo)?;
    let existing = read_expanded_index(repo)?;
    let mut old_map = BTreeMap::new();
    for entry in existing.entries() {
        let oid = GitOid::from_raw(entry.id.as_slice(), repo.object_format())?;
        old_map.insert(
            BString::from(entry.path(&existing).as_bytes()),
            (entry.mode.bits(), oid),
        );
    }
    let target_tree = match head_oid_opt {
        Some(oid) => flatten_commit_tree(&mut reader, oid)?,
        None => BTreeMap::new(),
    };
    let wt_writes = materialize_tree_writes(&mut reader, &target_tree)?;
    let idx_entries: Vec<MergedIndexEntry> = target_tree
        .iter()
        .map(|(path, &(mode, oid))| MergedIndexEntry {
            path: path.clone(),
            mode,
            oid,
            stage: 0,
        })
        .collect();
    // Force rewriting every tracked path so conflict markers are overwritten back to HEAD.
    let force_paths: BTreeSet<BString> = target_tree.keys().cloned().collect();
    apply_worktree_and_index(repo, &old_map, &wt_writes, &idx_entries, &force_paths)?;
    Ok(())
}

// =============================================================================
// Formatting, Filesystem & Sequencer State Helpers
// =============================================================================

fn build_merge_message(
    repo: &LocalRepository,
    options: &MergeOptions,
    theirs_oid: GitOid,
    conflict_paths: &BTreeSet<BString>,
) -> String {
    let mut msg = if let Some(explicit) = &options.message {
        explicit.clone()
    } else {
        let current = current_branch_short_name(repo).ok().flatten();
        let commit_ref = &options.commit;
        let is_branch = repo
            .common_dir()
            .join("refs/heads")
            .join(commit_ref)
            .exists()
            || refs::resolve_revision_oid(repo, &format!("refs/heads/{commit_ref}"), true).is_ok();
        let target_desc = if is_branch {
            format!("branch '{commit_ref}'")
        } else {
            format!("commit '{}'", &theirs_oid.to_hex()[..7])
        };
        match current.as_deref() {
            Some("main" | "master") | None => format!("Merge {target_desc}\n"),
            Some(branch) => format!("Merge {target_desc} into {branch}\n"),
        }
    };
    if !msg.ends_with('\n') {
        msg.push('\n');
    }
    if !conflict_paths.is_empty() {
        let mut bytes = msg.into_bytes();
        append_conflicts_comment(&mut bytes, conflict_paths);
        return String::from_utf8_lossy(&bytes).into_owned();
    }
    msg
}

pub(crate) fn append_conflicts_comment(out: &mut Vec<u8>, conflict_paths: &BTreeSet<BString>) {
    if conflict_paths.is_empty() {
        return;
    }
    out.extend_from_slice(b"\n# Conflicts:\n");
    for path in conflict_paths {
        out.extend_from_slice(b"#\t");
        out.extend_from_slice(path.as_slice());
        out.push(b'\n');
    }
}

fn write_sequencer_todo(git_dir: &Path, items: &[SeqTodoItem]) -> Result<()> {
    let seq_dir = git_dir.join("sequencer");
    fs::create_dir_all(&seq_dir)?;
    let mut buf = String::new();
    for item in items {
        use std::fmt::Write as _;
        let _ = writeln!(
            buf,
            "{} {} {}",
            item.action.word(),
            item.oid.to_hex(),
            item.subject
        );
    }
    write_git_file(git_dir, "sequencer/todo", buf.as_bytes())
}

fn read_sequencer_todo(git_dir: &Path, format: ObjectFormat) -> Result<Vec<SeqTodoItem>> {
    let path = git_dir.join("sequencer/todo");
    if !path.exists() {
        return Ok(Vec::new());
    }
    let raw = fs::read_to_string(&path)?;
    let mut items = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.splitn(3, char::is_whitespace);
        let cmd = parts.next().unwrap_or("");
        let oid_hex = parts.next().unwrap_or("").trim();
        let subject = parts.next().unwrap_or("").trim().to_owned();
        let action = match cmd {
            "pick" | "p" => SeqAction::Pick,
            "revert" => SeqAction::Revert,
            other => {
                return Err(Error::CorruptRecovery(format!(
                    "unknown sequencer todo command {other:?}"
                )));
            }
        };
        let oid = GitOid::from_hex_for(oid_hex.as_bytes(), format)?;
        items.push(SeqTodoItem {
            action,
            oid,
            subject,
        });
    }
    Ok(items)
}

fn read_oid_list_file(path: &Path, format: ObjectFormat) -> Result<Vec<GitOid>> {
    let raw = fs::read_to_string(path)?;
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        out.push(GitOid::from_hex_for(trimmed.as_bytes(), format)?);
    }
    Ok(out)
}

fn clear_merge_state_files(git_dir: &Path) -> Result<()> {
    for name in [
        "MERGE_HEAD",
        "MERGE_MSG",
        "MERGE_MODE",
        "AUTO_MERGE",
        "SQUASH_MSG",
    ] {
        remove_git_file_if_exists(git_dir, name)?;
    }
    Ok(())
}

fn clear_sequencer_dir(git_dir: &Path) -> Result<()> {
    let seq = git_dir.join("sequencer");
    if seq.exists() {
        fs::remove_dir_all(&seq)?;
    }
    Ok(())
}

pub(crate) fn write_git_file(git_dir: &Path, rel: &str, bytes: &[u8]) -> Result<()> {
    let target = git_dir.join(rel);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    write_atomic(&target, bytes)
}

pub(crate) fn write_atomic(target: &Path, bytes: &[u8]) -> Result<()> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let file_name = target
        .file_name()
        .map_or_else(|| "tmp".to_owned(), |n| n.to_string_lossy().into_owned());
    let tmp = parent.join(format!(".{file_name}.git2tmp.{}", std::process::id()));
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, target)?;
    Ok(())
}

pub(crate) fn remove_git_file_if_exists(git_dir: &Path, rel: &str) -> Result<()> {
    let target = git_dir.join(rel);
    match fs::remove_file(&target) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(Error::Io(err)),
    }
}

fn clear_df_obstructions(workdir: &Path, rel_path: &[u8]) -> Result<()> {
    let mut cur = PathBuf::from(workdir);
    let parts: Vec<&[u8]> = rel_path.split(|&b| b == b'/').collect();
    for part in &parts[..parts.len().saturating_sub(1)] {
        cur.push(OsStr::from_bytes(part));
        if let Ok(meta) = cur.symlink_metadata()
            && !meta.is_dir()
        {
            fs::remove_file(&cur)?;
        }
    }
    Ok(())
}

fn prune_empty_dirs(workdir: &Path, mut dir: Option<&Path>) {
    while let Some(d) = dir {
        if d == workdir || !d.starts_with(workdir) {
            break;
        }
        if fs::remove_dir(d).is_err() {
            break;
        }
        dir = d.parent();
    }
}

fn collect_worktree_files(
    workdir: &Path,
    rel_prefix: &[u8],
    cb: &mut impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let dir = if rel_prefix.is_empty() {
        workdir.to_path_buf()
    } else {
        workdir.join(OsStr::from_bytes(rel_prefix))
    };
    let Ok(entries) = fs::read_dir(&dir) else {
        return Ok(());
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name_bytes = name.as_bytes();
        if name_bytes == b".git" {
            continue;
        }
        let mut rel = Vec::with_capacity(rel_prefix.len() + 1 + name_bytes.len());
        if !rel_prefix.is_empty() {
            rel.extend_from_slice(rel_prefix);
            rel.push(b'/');
        }
        rel.extend_from_slice(name_bytes);
        let ft = entry.file_type()?;
        if ft.is_dir() {
            // Do not descend into nested Git repositories.
            if entry.path().join(".git").exists() {
                continue;
            }
            collect_worktree_files(workdir, &rel, cb)?;
        } else {
            cb(&rel)?;
        }
    }
    Ok(())
}

fn first_line_string(bytes: &[u8]) -> String {
    let line = bytes.split(|&b| b == b'\n').next().unwrap_or_default();
    String::from_utf8_lossy(line).trim().to_owned()
}
