//! Native standard and interactive `git2 rebase` engine.
//!
//! Executes standard rebases (`--onto`, `--root`, branch checkout), interactive rebases
//! (`pick`, `reword`, `edit`, `squash`, `fixup [-C|-c]`, `drop`, `exec`, `break`, `label`,
//! `reset`, `merge`, `update-ref`), `--autosquash`, `--update-refs`, `--rebase-merges`,
//! `--edit-todo`, `--continue`, `--skip`, and programmatic todo sequences (for M33
//! `absorb`, `restack`, `split`, `squash`) 100% natively without invoking `git`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Command, Stdio};

use bstr::BString;

use crate::commit::{self, CleanupMode};
use crate::delegate::{self, DelegateOutcome};
use crate::editor::{self, EditorEnv};
use crate::history::RebaseOptions;
use crate::merge_engine::{self, MergeTreeOptions, MergedIndexEntry};
use crate::network::format_delegated_argv;
use crate::object::{Commit, GitOid, ObjectKind, Signature};
use crate::plumbing::merge_base;
use crate::recovery::{MAX_CAS_BYTES, RefStorage};
use crate::refs;
use crate::repository::LocalRepository;
use crate::sequencer::{
    advance_head_ref, append_conflicts_comment, append_loose_reflog, apply_worktree_and_index,
    check_worktree_safe_for_tree_transition, collect_commits_in_range, ensure_index_resolved,
    flatten_commit_tree, materialize_tree_writes, persist_new_objects, read_expanded_index,
    read_head_state, read_shallow_set, remove_git_file_if_exists, reset_worktree_and_index_to_head,
    resolve_commit_strict, resolve_committer, write_atomic, write_commit_object, write_git_file,
    write_orig_head, write_tree_from_stage0_index,
};
use crate::signing::SignRequest;
use crate::store::ObjectStore;
use crate::transaction::{self, DelegatedExit, Failpoint, RecoveryRepository};
use crate::{Error, Result};

const MAX_OBJECT_BYTES: usize = MAX_CAS_BYTES;
const MAX_TODO_BYTES: usize = 4 * 1024 * 1024;
const MAX_TODO_ITEMS: usize = 50_000;

/// One parsed instruction in `.git/rebase-merge/git-rebase-todo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TodoItem {
    Pick {
        oid: String,
        subject: String,
    },
    Reword {
        oid: String,
        subject: String,
    },
    Edit {
        oid: String,
        subject: String,
    },
    Squash {
        oid: String,
        subject: String,
    },
    Fixup {
        oid: String,
        subject: String,
        /// `fixup -C`: replace target message with this commit's message (no editor).
        replace_message: bool,
        /// `fixup -c`: replace target message and open editor.
        open_editor: bool,
    },
    Drop {
        oid: String,
        subject: String,
    },
    Exec {
        command: String,
    },
    Break,
    Label {
        name: String,
    },
    Reset {
        target: String,
    },
    Merge {
        /// Optional `-C <oid>` / `-c <oid>` original merge commit whose message/author to reuse.
        original: Option<String>,
        /// True for `-c` (open editor), false for `-C`.
        edit_message: bool,
        /// Parent label(s) to merge into HEAD.
        parents: Vec<String>,
        /// Optional oneline comment / fallback subject.
        oneline: String,
    },
    UpdateRef {
        refname: String,
    },
}

/// Programmatic rebase plan used by M33 workflows (`absorb`, `restack`, `split`, `squash`).
#[derive(Debug, Clone)]
pub(crate) struct ProgrammaticTodoPlan {
    /// Target commit OID to rebase onto (`None` for orphan/root).
    pub onto: Option<GitOid>,
    /// Branch ref to reattach and update on completion (`None` for detached HEAD).
    pub head_name: Option<BString>,
    /// Original HEAD commit OID before the rebase.
    pub orig_head: GitOid,
    /// Ordered todo instructions to execute without opening an editor.
    pub items: Vec<TodoItem>,
    /// Recorded command name in the recovery oplog (e.g. `"restack"`, `"absorb"`, `"split"`).
    pub command_kind: String,
}

/// Parse `.git/rebase-merge/git-rebase-todo` text into validated [`TodoItem`] instructions.
///
/// Rejects NUL bytes, oversized inputs, malformed OIDs/labels/refs, and unknown commands.
///
/// # Errors
///
/// Returns an error if the todo text violates bounds or syntax rules.
pub fn parse_todo(input: &[u8], comment_char: u8) -> Result<Vec<TodoItem>> {
    if input.len() > MAX_TODO_BYTES {
        return Err(Error::CorruptRecovery(
            "rebase todo exceeds maximum size".to_owned(),
        ));
    }
    if input.contains(&0) {
        return Err(Error::CorruptRecovery(
            "rebase todo contains NUL byte".to_owned(),
        ));
    }
    let text = std::str::from_utf8(input)
        .map_err(|_| Error::CorruptRecovery("rebase todo is not valid UTF-8".to_owned()))?;

    let mut items = Vec::new();
    for (line_no, raw_line) in text.lines().enumerate() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.as_bytes()[0] == comment_char {
            continue;
        }
        if items.len() >= MAX_TODO_ITEMS {
            return Err(Error::CorruptRecovery(
                "rebase todo exceeds maximum item count".to_owned(),
            ));
        }
        let item = parse_todo_line(trimmed, line_no + 1)?;
        items.push(item);
    }
    Ok(items)
}

fn parse_todo_line(line: &str, line_no: usize) -> Result<TodoItem> {
    let mut parts = line.splitn(2, char::is_whitespace);
    let cmd = parts.next().unwrap_or("");
    let rest = parts.next().unwrap_or("").trim_start();
    match cmd {
        "pick" | "p" => {
            let (oid, subject) = split_oid_and_subject(rest, line_no)?;
            Ok(TodoItem::Pick { oid, subject })
        }
        "reword" | "r" => {
            let (oid, subject) = split_oid_and_subject(rest, line_no)?;
            Ok(TodoItem::Reword { oid, subject })
        }
        "edit" | "e" => {
            let (oid, subject) = split_oid_and_subject(rest, line_no)?;
            Ok(TodoItem::Edit { oid, subject })
        }
        "squash" | "s" => {
            let (oid, subject) = split_oid_and_subject(rest, line_no)?;
            Ok(TodoItem::Squash { oid, subject })
        }
        "fixup" | "f" => {
            let (replace_message, open_editor, tail) = if let Some(after) = rest.strip_prefix("-C")
                && after.starts_with(char::is_whitespace)
            {
                (true, false, after.trim_start())
            } else if let Some(after) = rest.strip_prefix("-c")
                && after.starts_with(char::is_whitespace)
            {
                (true, true, after.trim_start())
            } else {
                (false, false, rest)
            };
            let (oid, subject) = split_oid_and_subject(tail, line_no)?;
            Ok(TodoItem::Fixup {
                oid,
                subject,
                replace_message,
                open_editor,
            })
        }
        "drop" | "d" => {
            let (oid, subject) = split_oid_and_subject(rest, line_no)?;
            Ok(TodoItem::Drop { oid, subject })
        }
        "exec" | "x" => {
            if rest.is_empty() {
                return Err(Error::CorruptRecovery(format!(
                    "rebase todo line {line_no}: `exec` requires a command"
                )));
            }
            Ok(TodoItem::Exec {
                command: rest.to_owned(),
            })
        }
        "break" | "b" => {
            if !rest.is_empty() && !rest.starts_with('#') {
                return Err(Error::CorruptRecovery(format!(
                    "rebase todo line {line_no}: `break` takes no arguments"
                )));
            }
            Ok(TodoItem::Break)
        }
        "label" | "l" => {
            let name = rest.split_whitespace().next().unwrap_or("");
            validate_label_name(name, line_no)?;
            Ok(TodoItem::Label {
                name: name.to_owned(),
            })
        }
        "reset" | "t" => {
            let target = rest.split_whitespace().next().unwrap_or("");
            validate_label_name(target, line_no)?;
            Ok(TodoItem::Reset {
                target: target.to_owned(),
            })
        }
        "merge" | "m" => parse_merge_todo(rest, line_no),
        "update-ref" | "u" => {
            let refname = rest.split_whitespace().next().unwrap_or("");
            if refname.is_empty() || !refname.starts_with("refs/") || refname.contains("..") {
                return Err(Error::CorruptRecovery(format!(
                    "rebase todo line {line_no}: invalid update-ref target {refname:?}"
                )));
            }
            Ok(TodoItem::UpdateRef {
                refname: refname.to_owned(),
            })
        }
        "noop" => Ok(TodoItem::Break), // handled safely if present alone; caller strips noop
        other => Err(Error::CorruptRecovery(format!(
            "rebase todo line {line_no}: unknown command {other:?}"
        ))),
    }
}

fn parse_merge_todo(rest: &str, line_no: usize) -> Result<TodoItem> {
    let mut s = rest.trim_start();
    let mut original = None;
    let mut edit_message = false;
    if let Some(after) = s.strip_prefix("-C")
        && after.starts_with(char::is_whitespace)
    {
        let after = after.trim_start();
        let (oid, tail) = split_first_word(after);
        validate_oid_token(oid, line_no)?;
        original = Some(oid.to_owned());
        s = tail.trim_start();
    } else if let Some(after) = s.strip_prefix("-c")
        && after.starts_with(char::is_whitespace)
    {
        let after = after.trim_start();
        let (oid, tail) = split_first_word(after);
        validate_oid_token(oid, line_no)?;
        original = Some(oid.to_owned());
        edit_message = true;
        s = tail.trim_start();
    }
    let (before_hash, oneline) = match s.find('#') {
        Some(idx) => (s[..idx].trim(), s[idx + 1..].trim().to_owned()),
        None => (s.trim(), String::new()),
    };
    let parents: Vec<String> = before_hash.split_whitespace().map(str::to_owned).collect();
    if parents.is_empty() {
        return Err(Error::CorruptRecovery(format!(
            "rebase todo line {line_no}: `merge` requires at least one parent label"
        )));
    }
    for p in &parents {
        validate_label_name(p, line_no)?;
    }
    Ok(TodoItem::Merge {
        original,
        edit_message,
        parents,
        oneline,
    })
}

fn split_first_word(s: &str) -> (&str, &str) {
    match s.find(char::is_whitespace) {
        Some(idx) => (&s[..idx], &s[idx..]),
        None => (s, ""),
    }
}

fn split_oid_and_subject(rest: &str, line_no: usize) -> Result<(String, String)> {
    let (oid, tail) = split_first_word(rest);
    validate_oid_token(oid, line_no)?;
    let subject = tail.trim_start().trim_start_matches("# ").to_owned();
    Ok((oid.to_owned(), subject))
}

fn validate_oid_token(oid: &str, line_no: usize) -> Result<()> {
    if oid.len() < 4 || oid.len() > 64 || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::CorruptRecovery(format!(
            "rebase todo line {line_no}: invalid commit id {oid:?}"
        )));
    }
    Ok(())
}

fn validate_label_name(name: &str, line_no: usize) -> Result<()> {
    if name.is_empty()
        || name.len() > 256
        || name.contains("..")
        || name.starts_with('/')
        || name.ends_with('/')
        || name.bytes().any(|b| b < 0x20 || b == 0x7f || b == b' ')
    {
        return Err(Error::CorruptRecovery(format!(
            "rebase todo line {line_no}: invalid label {name:?}"
        )));
    }
    Ok(())
}

/// Format [`TodoItem`] entries back into canonical `.git/rebase-merge/git-rebase-todo` text.
#[must_use]
pub fn format_todo(items: &[TodoItem]) -> String {
    let mut out = String::new();
    for item in items {
        match item {
            TodoItem::Pick { oid, subject } => {
                let _ = writeln!(out, "pick {oid} {subject}");
            }
            TodoItem::Reword { oid, subject } => {
                let _ = writeln!(out, "reword {oid} {subject}");
            }
            TodoItem::Edit { oid, subject } => {
                let _ = writeln!(out, "edit {oid} {subject}");
            }
            TodoItem::Squash { oid, subject } => {
                let _ = writeln!(out, "squash {oid} {subject}");
            }
            TodoItem::Fixup {
                oid,
                subject,
                replace_message,
                open_editor,
            } => {
                let flag = if *replace_message && *open_editor {
                    " -c"
                } else if *replace_message {
                    " -C"
                } else {
                    ""
                };
                let _ = writeln!(out, "fixup{flag} {oid} {subject}");
            }
            TodoItem::Drop { oid, subject } => {
                let _ = writeln!(out, "drop {oid} {subject}");
            }
            TodoItem::Exec { command } => {
                let _ = writeln!(out, "exec {command}");
            }
            TodoItem::Break => {
                out.push_str("break\n");
            }
            TodoItem::Label { name } => {
                let _ = writeln!(out, "label {name}");
            }
            TodoItem::Reset { target } => {
                let _ = writeln!(out, "reset {target}");
            }
            TodoItem::Merge {
                original,
                edit_message,
                parents,
                oneline,
            } => {
                out.push_str("merge");
                if let Some(orig) = original {
                    let flag = if *edit_message { "-c" } else { "-C" };
                    let _ = write!(out, " {flag} {orig}");
                }
                for p in parents {
                    let _ = write!(out, " {p}");
                }
                if !oneline.is_empty() {
                    let _ = write!(out, " # {oneline}");
                }
                out.push('\n');
            }
            TodoItem::UpdateRef { refname } => {
                let _ = writeln!(out, "update-ref {refname}");
            }
        }
    }
    out
}

type AutosquashGroup = (Option<(String, String)>, Vec<TodoItem>);

/// Apply Git's `--autosquash` reordering for `fixup!`, `squash!`, and `amend!` subjects.
#[must_use]
pub fn apply_autosquash(items: Vec<TodoItem>) -> Vec<TodoItem> {
    // Track each pick's (oid, subject) and attach matching autosquash entries right after it.
    let mut groups: Vec<AutosquashGroup> = Vec::new();
    for item in items {
        if let TodoItem::Pick { oid, subject } = &item
            && let Some((kind, target_prefix)) = parse_autosquash_prefix(subject)
            && let Some(idx) = find_autosquash_target(&groups, target_prefix)
        {
            let rewritten = match kind {
                AutosquashKind::Fixup => TodoItem::Fixup {
                    oid: oid.clone(),
                    subject: subject.clone(),
                    replace_message: false,
                    open_editor: false,
                },
                AutosquashKind::Squash => TodoItem::Squash {
                    oid: oid.clone(),
                    subject: subject.clone(),
                },
                AutosquashKind::Amend => TodoItem::Fixup {
                    oid: oid.clone(),
                    subject: subject.clone(),
                    replace_message: true,
                    open_editor: true,
                },
            };
            groups[idx].1.push(rewritten);
            continue;
        }
        let key = match &item {
            TodoItem::Pick { oid, subject }
            | TodoItem::Reword { oid, subject }
            | TodoItem::Edit { oid, subject } => Some((oid.clone(), subject.clone())),
            _ => None,
        };
        groups.push((key, vec![item]));
    }
    groups.into_iter().flat_map(|(_, g)| g).collect()
}

enum AutosquashKind {
    Fixup,
    Squash,
    Amend,
}

fn parse_autosquash_prefix(subject: &str) -> Option<(AutosquashKind, &str)> {
    let (kind, rest) = if let Some(r) = subject.strip_prefix("fixup! ") {
        (AutosquashKind::Fixup, r)
    } else if let Some(r) = subject.strip_prefix("squash! ") {
        (AutosquashKind::Squash, r)
    } else {
        let r = subject.strip_prefix("amend! ")?;
        (AutosquashKind::Amend, r)
    };
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some((kind, trimmed))
    }
}

fn find_autosquash_target(groups: &[AutosquashGroup], needle: &str) -> Option<usize> {
    // Match by commit OID prefix first if hex, otherwise by subject prefix.
    if needle.len() >= 4 && needle.bytes().all(|b| b.is_ascii_hexdigit()) {
        for (i, (key, _)) in groups.iter().enumerate() {
            if let Some((oid, _)) = key
                && oid.starts_with(needle)
            {
                return Some(i);
            }
        }
    }
    for (i, (key, _)) in groups.iter().enumerate() {
        if let Some((_, subject)) = key
            && subject.starts_with(needle)
        {
            return Some(i);
        }
    }
    None
}

/// Panic-free fuzz entrypoint exercising `parse_todo`, `format_todo`, and `apply_autosquash`.
pub(crate) fn fuzz_rebase_todo_bytes(data: &[u8]) {
    if let Ok(items) = parse_todo(data, b'#') {
        let formatted = format_todo(&items);
        let reparsed = parse_todo(formatted.as_bytes(), b'#')
            .expect("formatted TodoItem list must parse cleanly");
        assert_eq!(reparsed, items);
        let squashed = apply_autosquash(items);
        let formatted_sq = format_todo(&squashed);
        let reparsed_sq = parse_todo(formatted_sq.as_bytes(), b'#')
            .expect("autosquashed TodoItem list must parse cleanly");
        assert_eq!(reparsed_sq, squashed);
    }
}

// =============================================================================
// Public Native Rebase Entrypoints
// =============================================================================

/// Run `git2 rebase` natively through the conflict-recoverable journal.
#[allow(clippy::too_many_lines)]
pub(crate) fn native_rebase_with_hook(
    repo: &LocalRepository,
    options: &RebaseOptions,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    // Validate arguments up front before creating any journal record.
    let mut args = vec![OsString::from("rebase")];
    if options.interactive {
        args.push(OsString::from("-i"));
    }
    if options.autosquash {
        args.push(OsString::from("--autosquash"));
    }
    if options.root {
        args.push(OsString::from("--root"));
    }
    if options.update_refs {
        args.push(OsString::from("--update-refs"));
    }
    if let Some(mode) = &options.rebase_merges {
        if mode.is_empty() {
            args.push(OsString::from("--rebase-merges"));
        } else {
            args.push(OsString::from(format!("--rebase-merges={mode}")));
        }
    }
    for command in &options.exec {
        if command.contains('\0') {
            return Err(Error::UnsupportedRepository(
                "rebase --exec command cannot contain NUL bytes".to_owned(),
            ));
        }
        args.push(OsString::from("--exec"));
        args.push(OsString::from(command));
    }
    if let Some(newbase) = &options.onto {
        delegate::validate_token("rebase --onto", newbase)?;
        args.push(OsString::from("--onto"));
        args.push(OsString::from(newbase));
    }
    if let Some(upstream) = &options.upstream {
        delegate::validate_token("rebase upstream", upstream)?;
        args.push(OsString::from("--"));
        args.push(OsString::from(upstream));
    } else if !options.root {
        return Err(Error::UnsupportedRepository(
            "rebase requires an upstream unless --root is used".to_owned(),
        ));
    }
    if let Some(branch) = &options.branch {
        delegate::validate_token("rebase branch", branch)?;
        args.push(OsString::from(branch));
    }

    if transaction::has_git_conflict_state(repo.git_dir(), repo.object_format())? {
        return Err(Error::UnsupportedRepository(
            "a Git merge, rebase, cherry-pick, revert, or sequencer is already in progress; stage resolutions with `git2 add <path>` and continue with the tool that started it, or abort it first".to_owned(),
        ));
    }

    // Validate revisions exist before entering the pending journal.
    if let Some(onto) = &options.onto {
        let _ = resolve_commit_strict(repo, onto)?;
    }
    if let Some(upstream) = &options.upstream {
        let _ = resolve_commit_strict(repo, upstream)?;
    }
    if let Some(branch) = &options.branch {
        let _ = resolve_commit_strict(repo, branch)?;
    }

    let recorded = format_delegated_argv("rebase", &args);
    let workdir = repo.workdir().to_path_buf();
    let opts = options.clone();

    delegate::run_native_with_conflict_journal(
        repo,
        "rebase",
        recorded,
        true,
        Vec::new(),
        hook,
        move || {
            let live = LocalRepository::discover_allowing_in_progress(&workdir)?;
            execute_rebase_start(&live, &opts)
        },
    )
}

/// Continue a stopped native rebase inline (used by `restack --continue`).
pub(crate) fn execute_rebase_continue_inline(repo: &LocalRepository) -> Result<()> {
    execute_rebase_continue(repo)
}

/// Execute a programmatic todo plan inline inside an already-open native conflict journal.
pub(crate) fn execute_programmatic_inline(
    repo: &LocalRepository,
    plan: &ProgrammaticTodoPlan,
) -> Result<DelegatedExit> {
    execute_programmatic_start(repo, plan)
}

/// Continue a stopped native rebase (`--continue`).
pub(crate) fn native_rebase_continue_with_hook(
    recovery: &RecoveryRepository,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    let workdir = recovery.workdir().to_path_buf();
    delegate::resume_native_with_conflict_journal(recovery, "rebase", "continue", hook, move || {
        let live = LocalRepository::discover_allowing_in_progress(&workdir)?;
        execute_rebase_continue(&live)
    })
}

/// Skip the current commit of a stopped native rebase (`--skip`).
pub(crate) fn native_rebase_skip_with_hook(
    recovery: &RecoveryRepository,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    let workdir = recovery.workdir().to_path_buf();
    delegate::resume_native_with_conflict_journal(recovery, "rebase", "skip", hook, move || {
        let live = LocalRepository::discover_allowing_in_progress(&workdir)?;
        execute_rebase_skip(&live)
    })
}

/// Edit `.git/rebase-merge/git-rebase-todo` in the configured sequence editor (`--edit-todo`).
pub(crate) fn native_edit_todo(recovery: &RecoveryRepository) -> Result<()> {
    delegate::pending_for(recovery, "rebase", "edit-todo")?;
    let store = crate::recovery::RecoveryStore::open(recovery.git_dir())?
        .with_format(recovery.object_format()?);
    let _lock = store.try_lock()?;
    delegate::pending_for(recovery, "rebase", "edit-todo")?;
    let live = LocalRepository::discover_allowing_in_progress(recovery.workdir())?;
    let todo_path = live.git_dir().join("rebase-merge/git-rebase-todo");
    if !todo_path.exists() {
        return Err(Error::UnsupportedRepository(
            "no interactive rebase todo list to edit".to_owned(),
        ));
    }
    run_sequence_editor(&live, &todo_path)?;
    // Validate the edited todo list right away.
    let bytes = fs::read(&todo_path)?;
    let comment_char = comment_byte(&live);
    let _ = parse_todo(&bytes, comment_char)?;
    Ok(())
}

// =============================================================================
// Core Rebase Execution Engine
// =============================================================================

#[allow(clippy::too_many_lines)]
fn execute_rebase_start(repo: &LocalRepository, options: &RebaseOptions) -> Result<DelegatedExit> {
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let shallow_set = read_shallow_set(repo)?;

    // Determine target branch (checkout `<branch>` if specified).
    let (mut head_name, orig_head) = if let Some(branch) = &options.branch {
        let branch_oid = resolve_commit_strict(repo, branch)?;
        let full_ref = resolve_local_branch_ref(repo, branch);
        // Checkout branch cleanly before starting rebase.
        let (_, cur_head) = read_head_state(repo)?;
        if let Some(cur) = cur_head
            && cur != branch_oid
        {
            checkout_tree_clean(repo, &mut reader, cur, branch_oid, "rebase")?;
        }
        let committer = resolve_committer(repo)?;
        if let Some(ref_name) = &full_ref {
            set_head_symbolic(
                repo,
                ref_name.as_slice(),
                cur_head,
                branch_oid,
                &committer,
                &format!("checkout: moving to {branch}"),
            )?;
        } else {
            detach_head_to(
                repo,
                cur_head,
                branch_oid,
                &committer,
                &format!("checkout: moving to {branch}"),
            )?;
        }
        (full_ref, branch_oid)
    } else {
        let (sym, oid_opt) = read_head_state(repo)?;
        let oid = oid_opt.ok_or_else(|| {
            Error::UnsupportedRepository("cannot rebase an unborn HEAD".to_owned())
        })?;
        (sym, oid)
    };
    let _ = &mut head_name;

    let upstream_oid = match &options.upstream {
        Some(u) => Some(resolve_commit_strict(repo, u)?),
        None => None,
    };
    let onto_oid = match &options.onto {
        Some(o) => Some(resolve_commit_strict(repo, o)?),
        None => upstream_oid,
    };

    // Check clean worktree/index before starting rebase (Git refuses dirty tracked changes).
    ensure_worktree_clean_for_rebase(repo, &mut reader, orig_head)?;

    // Fast-forward / already-up-to-date short-circuits for non-interactive standard rebase.
    let needs_replay = options.interactive
        || options.root
        || options.autosquash
        || !options.exec.is_empty()
        || options.rebase_merges.is_some()
        || options.update_refs;
    if !needs_replay
        && let (Some(onto), Some(upstream)) = (onto_oid, upstream_oid)
        && onto == upstream
    {
        if onto == orig_head || merge_base::is_ancestor(&mut reader, &shallow_set, onto, orig_head)?
        {
            // Current branch is already up to date.
            return Ok(DelegatedExit::Success);
        }
        if merge_base::is_ancestor(&mut reader, &shallow_set, orig_head, onto)? {
            // Fast-forward directly to `onto`.
            let committer = resolve_committer(repo)?;
            checkout_tree_clean(repo, &mut reader, orig_head, onto, "rebase")?;
            write_orig_head(repo, orig_head)?;
            let reflog_msg = format!(
                "rebase (finish): returning to {}",
                head_name.as_deref().map_or_else(
                    || "HEAD".to_owned(),
                    |r| String::from_utf8_lossy(r).into_owned()
                )
            );
            advance_head_ref(repo, &committer, Some(orig_head), onto, &reflog_msg)?;
            return Ok(DelegatedExit::Success);
        }
    }

    // Collect commit sequence to replay.
    let mut todo = if options.rebase_merges.is_some() {
        build_rebase_merges_todo(repo, &mut reader, upstream_oid, orig_head, options)?
    } else {
        build_linear_todo(repo, &mut reader, upstream_oid, orig_head, options)?
    };

    if options.autosquash {
        todo = apply_autosquash(todo);
    }

    if !options.exec.is_empty() {
        let mut with_exec = Vec::new();
        for item in todo {
            let is_commit_step = matches!(
                item,
                TodoItem::Pick { .. }
                    | TodoItem::Reword { .. }
                    | TodoItem::Edit { .. }
                    | TodoItem::Squash { .. }
                    | TodoItem::Fixup { .. }
                    | TodoItem::Merge { .. }
            );
            with_exec.push(item);
            if is_commit_step {
                for cmd in &options.exec {
                    with_exec.push(TodoItem::Exec {
                        command: cmd.clone(),
                    });
                }
            }
        }
        todo = with_exec;
    }

    // Write initial `.git/rebase-merge/` state before opening sequence editor (if `-i`).
    init_rebase_merge_dir(
        repo,
        head_name.as_deref().map(Vec::as_slice),
        orig_head,
        onto_oid,
        &todo,
        options.interactive,
    )?;

    if options.interactive {
        let todo_path = repo.git_dir().join("rebase-merge/git-rebase-todo");
        if let Err(err) = run_sequence_editor(repo, &todo_path) {
            let _ = clear_rebase_merge_dir(repo.git_dir());
            return Ok(DelegatedExit::Failed(err.to_string()));
        }
        let edited_bytes = fs::read(&todo_path)?;
        let comment_char = comment_byte(repo);
        todo = match parse_todo(&edited_bytes, comment_char) {
            Ok(parsed) => parsed,
            Err(err) => {
                let _ = clear_rebase_merge_dir(repo.git_dir());
                return Ok(DelegatedExit::Failed(err.to_string()));
            }
        };
        if todo.is_empty() {
            // Empty todo in Git aborts the interactive rebase cleanly as a no-op.
            let _ = clear_rebase_merge_dir(repo.git_dir());
            return Ok(DelegatedExit::Success);
        }
        write_git_file(
            repo.git_dir(),
            "rebase-merge/git-rebase-todo",
            format_todo(&todo).as_bytes(),
        )?;
        write_git_file(
            repo.git_dir(),
            "rebase-merge/end",
            format!("{}\n", todo.len()).as_bytes(),
        )?;
    }

    // Detach HEAD onto `onto_oid` (or empty worktree/index for `--root` without `--onto`).
    write_orig_head(repo, orig_head)?;
    let committer = resolve_committer(repo)?;
    if let Some(onto) = onto_oid {
        if onto != orig_head {
            checkout_tree_clean(repo, &mut reader, orig_head, onto, "rebase")?;
        }
        detach_head_to(
            repo,
            Some(orig_head),
            onto,
            &committer,
            &format!("rebase (start): checkout {}", &onto.to_hex()[..7]),
        )?;
        write_label(repo.git_dir(), "onto", onto)?;
    } else {
        // `--root` without `--onto`: clear tracked files and set unborn detached start marker.
        let head_tree = flatten_commit_tree(&mut reader, orig_head)?;
        apply_worktree_and_index(repo, &head_tree, &BTreeMap::new(), &[], &BTreeSet::new())?;
        write_git_file(repo.git_dir(), "rebase-merge/unborn-root", b"1\n")?;
    }

    run_rebase_loop(repo)
}

fn execute_programmatic_start(
    repo: &LocalRepository,
    plan: &ProgrammaticTodoPlan,
) -> Result<DelegatedExit> {
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    ensure_worktree_clean_for_rebase(repo, &mut reader, plan.orig_head)?;

    init_rebase_merge_dir(
        repo,
        plan.head_name.as_deref().map(Vec::as_slice),
        plan.orig_head,
        plan.onto,
        &plan.items,
        false,
    )?;
    write_orig_head(repo, plan.orig_head)?;
    let committer = resolve_committer(repo)?;
    if let Some(onto) = plan.onto {
        if onto != plan.orig_head {
            checkout_tree_clean(repo, &mut reader, plan.orig_head, onto, &plan.command_kind)?;
        }
        detach_head_to(
            repo,
            Some(plan.orig_head),
            onto,
            &committer,
            &format!(
                "{} (start): checkout {}",
                plan.command_kind,
                &onto.to_hex()[..7]
            ),
        )?;
        write_label(repo.git_dir(), "onto", onto)?;
    } else {
        let head_tree = flatten_commit_tree(&mut reader, plan.orig_head)?;
        apply_worktree_and_index(repo, &head_tree, &BTreeMap::new(), &[], &BTreeSet::new())?;
        write_git_file(repo.git_dir(), "rebase-merge/unborn-root", b"1\n")?;
    }

    run_rebase_loop(repo)
}

#[allow(clippy::too_many_lines)]
fn execute_rebase_continue(repo: &LocalRepository) -> Result<()> {
    let git_dir = repo.git_dir();
    let rm_dir = git_dir.join("rebase-merge");
    if !rm_dir.exists() {
        return Err(Error::UnsupportedRepository(
            "No rebase in progress?".to_owned(),
        ));
    }

    let index = read_expanded_index(repo)?;
    ensure_index_resolved(&index, "rebase --continue")?;

    // If we stopped on a conflict (stopped-sha + message + not clean edit), finish committing
    // the resolved changes first. If we stopped at `edit`, user may have already amended or staged changes.
    let stopped_sha_path = rm_dir.join("stopped-sha");
    let stopped_edit = rm_dir.join("stopped-edit").exists();
    if stopped_sha_path.exists() && !stopped_edit {
        let stopped_hex = fs::read_to_string(&stopped_sha_path)?.trim().to_owned();
        let stopped_oid = GitOid::from_hex_for(stopped_hex.as_bytes(), repo.object_format())?;
        let objects = ObjectStore::open(git_dir)?;
        let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
        let orig_commit = Commit::parse(&reader.read_expected(stopped_oid, ObjectKind::Commit)?)?;
        let (_, head_oid_opt) = read_head_state(repo)?;
        let is_unborn = rm_dir.join("unborn-root").exists();
        let tree_oid = write_tree_from_stage0_index(&objects, &index, repo.object_format())?;

        // Check if this was a squash/fixup conflict or a normal pick/reword/merge conflict.
        let is_amend = rm_dir.join("amend").exists();
        let committer = resolve_committer(repo)?;

        if is_amend {
            let head_oid = head_oid_opt
                .ok_or_else(|| Error::CorruptRecovery("amend stop missing HEAD".to_owned()))?;
            let head_commit = Commit::parse(&reader.read_expected(head_oid, ObjectKind::Commit)?)?;
            let raw_msg =
                fs::read(rm_dir.join("message")).unwrap_or_else(|_| head_commit.message.to_vec());
            let open_ed = rm_dir.join("open-editor").exists();
            let final_msg = finalize_rebase_message(repo, &raw_msg, open_ed)?;
            let new_oid = write_commit_object(
                repo,
                &objects,
                tree_oid,
                head_commit.parents,
                head_commit.author,
                committer.clone(),
                final_msg.as_slice(),
                SignRequest::Configured,
            )?;
            let subj = crate::reflog::subject(final_msg.as_slice());
            advance_head_ref(
                repo,
                &committer,
                Some(head_oid),
                new_oid,
                &format!(
                    "rebase (squash): {}",
                    String::from_utf8_lossy(subj.as_slice())
                ),
            )?;
            record_rewritten(git_dir, stopped_oid, new_oid)?;
        } else {
            let mut parents = Vec::new();
            if !is_unborn && let Some(h) = head_oid_opt {
                parents.push(h);
            }
            // Extra merge parents if this was a `merge` todo conflict.
            if let Ok(extra_raw) = fs::read_to_string(rm_dir.join("merge-parents")) {
                for line in extra_raw.lines() {
                    let t = line.trim();
                    if !t.is_empty() {
                        parents.push(GitOid::from_hex_for(t.as_bytes(), repo.object_format())?);
                    }
                }
            }
            let raw_msg =
                fs::read(rm_dir.join("message")).unwrap_or_else(|_| orig_commit.message.to_vec());
            let open_ed = rm_dir.join("open-editor").exists();
            let final_msg = finalize_rebase_message(repo, &raw_msg, open_ed)?;
            let new_oid = write_commit_object(
                repo,
                &objects,
                tree_oid,
                parents,
                orig_commit.author,
                committer.clone(),
                final_msg.as_slice(),
                SignRequest::Configured,
            )?;
            let subj = crate::reflog::subject(final_msg.as_slice());
            advance_head_ref(
                repo,
                &committer,
                if is_unborn { None } else { head_oid_opt },
                new_oid,
                &format!(
                    "rebase (continue): {}",
                    String::from_utf8_lossy(subj.as_slice())
                ),
            )?;
            remove_git_file_if_exists(git_dir, "rebase-merge/unborn-root")?;
            record_rewritten(git_dir, stopped_oid, new_oid)?;
        }
        let _ = crate::rerere::record_postimages(repo);
    }

    // Clear per-stop marker files before resuming the loop.
    for f in [
        "rebase-merge/stopped-sha",
        "rebase-merge/stopped-edit",
        "rebase-merge/amend",
        "rebase-merge/message",
        "rebase-merge/open-editor",
        "rebase-merge/merge-parents",
        "REBASE_HEAD",
        "MERGE_MSG",
    ] {
        remove_git_file_if_exists(git_dir, f)?;
    }

    match run_rebase_loop(repo)? {
        DelegatedExit::Success => Ok(()),
        DelegatedExit::Failed(reason) => Err(Error::UnsupportedRepository(reason)),
    }
}

fn execute_rebase_skip(repo: &LocalRepository) -> Result<()> {
    let git_dir = repo.git_dir();
    if !git_dir.join("rebase-merge").exists() {
        return Err(Error::UnsupportedRepository(
            "No rebase in progress?".to_owned(),
        ));
    }
    reset_worktree_and_index_to_head(repo)?;
    for f in [
        "rebase-merge/stopped-sha",
        "rebase-merge/stopped-edit",
        "rebase-merge/amend",
        "rebase-merge/message",
        "rebase-merge/open-editor",
        "rebase-merge/merge-parents",
        "REBASE_HEAD",
        "MERGE_MSG",
    ] {
        remove_git_file_if_exists(git_dir, f)?;
    }
    match run_rebase_loop(repo)? {
        DelegatedExit::Success => Ok(()),
        DelegatedExit::Failed(reason) => Err(Error::UnsupportedRepository(reason)),
    }
}

#[allow(clippy::too_many_lines)]
fn run_rebase_loop(repo: &LocalRepository) -> Result<DelegatedExit> {
    let git_dir = repo.git_dir();
    let comment_char = comment_byte(repo);
    let objects = ObjectStore::open(git_dir)?;

    loop {
        let todo_path = git_dir.join("rebase-merge/git-rebase-todo");
        let todo_bytes = if todo_path.exists() {
            fs::read(&todo_path)?
        } else {
            Vec::new()
        };
        let items = parse_todo(&todo_bytes, comment_char)?;
        if items.is_empty() {
            finish_rebase(repo)?;
            return Ok(DelegatedExit::Success);
        }

        let item = items[0].clone();
        let remaining = &items[1..];
        let next_is_squash_or_fixup = matches!(
            remaining.first(),
            Some(TodoItem::Squash { .. } | TodoItem::Fixup { .. })
        );

        // Pop item into `done` and persist remaining todo list immediately.
        write_git_file(
            git_dir,
            "rebase-merge/git-rebase-todo",
            format_todo(remaining).as_bytes(),
        )?;
        append_done(git_dir, &item)?;
        bump_msgnum(git_dir)?;

        match item {
            TodoItem::Drop { .. } => {}
            TodoItem::Break => {
                // Clean stop: leave `rebase-merge/` intact and return Success!
                return Ok(DelegatedExit::Success);
            }
            TodoItem::Exec { command } => {
                let status = Command::new("sh")
                    .arg("-c")
                    .arg(&command)
                    .current_dir(repo.workdir())
                    .stdin(Stdio::inherit())
                    .stdout(Stdio::inherit())
                    .stderr(Stdio::inherit())
                    .status()
                    .map_err(|e| {
                        Error::UnsupportedRepository(format!(
                            "failed to run rebase --exec command {command:?}: {e}"
                        ))
                    })?;
                if !status.success() {
                    // Re-prepend failed exec command so `--edit-todo` can remove/edit it.
                    let mut restored = Vec::with_capacity(remaining.len() + 1);
                    restored.push(TodoItem::Exec {
                        command: command.clone(),
                    });
                    restored.extend_from_slice(remaining);
                    write_git_file(
                        git_dir,
                        "rebase-merge/git-rebase-todo",
                        format_todo(&restored).as_bytes(),
                    )?;
                    return Ok(DelegatedExit::Failed(format!(
                        "Execution failed: {command}"
                    )));
                }
            }
            TodoItem::Label { name } => {
                let (_, head_oid_opt) = read_head_state(repo)?;
                if let Some(h) = head_oid_opt {
                    write_label(git_dir, &name, h)?;
                }
            }
            TodoItem::Reset { target } => {
                let target_oid = resolve_label_or_commit(repo, &target)?;
                let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
                let (_, head_oid_opt) = read_head_state(repo)?;
                if let Some(cur) = head_oid_opt
                    && cur != target_oid
                {
                    checkout_tree_clean(repo, &mut reader, cur, target_oid, "rebase")?;
                }
                let committer = resolve_committer(repo)?;
                detach_head_to(
                    repo,
                    head_oid_opt,
                    target_oid,
                    &committer,
                    &format!("rebase (reset): {target}"),
                )?;
                remove_git_file_if_exists(git_dir, "rebase-merge/unborn-root")?;
            }
            TodoItem::UpdateRef { refname } => {
                let (_, head_oid_opt) = read_head_state(repo)?;
                if let Some(h) = head_oid_opt {
                    record_update_ref(git_dir, &refname, h)?;
                }
            }
            TodoItem::Pick { oid, .. } => {
                let target_oid = resolve_commit_strict(repo, &oid)?;
                if !apply_rebase_pick(repo, &objects, target_oid, false, false)? {
                    return Ok(DelegatedExit::Failed(format!(
                        "CONFLICT: could not apply {oid}"
                    )));
                }
            }
            TodoItem::Reword { oid, .. } => {
                let target_oid = resolve_commit_strict(repo, &oid)?;
                if !apply_rebase_pick(repo, &objects, target_oid, true, false)? {
                    return Ok(DelegatedExit::Failed(format!(
                        "CONFLICT: could not apply {oid}"
                    )));
                }
            }
            TodoItem::Edit { oid, .. } => {
                let target_oid = resolve_commit_strict(repo, &oid)?;
                if !apply_rebase_pick(repo, &objects, target_oid, false, true)? {
                    return Ok(DelegatedExit::Failed(format!(
                        "CONFLICT: could not apply {oid}"
                    )));
                }
                // Clean `edit` stop: write `stopped-edit` + `stopped-sha` and exit 0.
                write_git_file(
                    git_dir,
                    "rebase-merge/stopped-sha",
                    format!("{}\n", target_oid.to_hex()).as_bytes(),
                )?;
                write_git_file(git_dir, "rebase-merge/stopped-edit", b"1\n")?;
                return Ok(DelegatedExit::Success);
            }
            TodoItem::Squash { oid, .. } => {
                let target_oid = resolve_commit_strict(repo, &oid)?;
                if !apply_rebase_squash_or_fixup(
                    repo,
                    &objects,
                    target_oid,
                    SquashMode::Squash,
                    !next_is_squash_or_fixup,
                )? {
                    return Ok(DelegatedExit::Failed(format!(
                        "CONFLICT: could not apply {oid}"
                    )));
                }
            }
            TodoItem::Fixup {
                oid,
                replace_message,
                open_editor,
                ..
            } => {
                let target_oid = resolve_commit_strict(repo, &oid)?;
                let mode = if replace_message && open_editor {
                    SquashMode::FixupEdit
                } else if replace_message {
                    SquashMode::FixupReplace
                } else {
                    SquashMode::Fixup
                };
                if !apply_rebase_squash_or_fixup(
                    repo,
                    &objects,
                    target_oid,
                    mode,
                    !next_is_squash_or_fixup,
                )? {
                    return Ok(DelegatedExit::Failed(format!(
                        "CONFLICT: could not apply {oid}"
                    )));
                }
            }
            TodoItem::Merge {
                original,
                edit_message,
                parents,
                oneline,
            } => {
                if !apply_rebase_merge(
                    repo,
                    &objects,
                    original.as_deref(),
                    edit_message,
                    &parents,
                    &oneline,
                )? {
                    return Ok(DelegatedExit::Failed(
                        "CONFLICT: could not merge in rebase".to_owned(),
                    ));
                }
            }
        }
        let rem_steps = remaining.len();
        crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::SequencerStep {
            event: "step_clean",
            state: "Running",
            conflict: false,
            refs_published: false,
            steps_remaining: rem_steps,
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SquashMode {
    Squash,
    Fixup,
    FixupReplace,
    FixupEdit,
}

#[allow(clippy::too_many_lines)]
fn apply_rebase_pick(
    repo: &LocalRepository,
    objects: &ObjectStore,
    target_oid: GitOid,
    reword: bool,
    _is_edit: bool,
) -> Result<bool> {
    let git_dir = repo.git_dir();
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let target_commit = Commit::parse(&reader.read_expected(target_oid, ObjectKind::Commit)?)?;
    let is_unborn = git_dir.join("rebase-merge/unborn-root").exists();
    let (_, head_oid_opt) = read_head_state(repo)?;

    let (head_tree_oid, head_tree_map) = if is_unborn {
        (
            merge_engine::empty_tree_oid(repo.object_format()),
            BTreeMap::new(),
        )
    } else {
        let head_oid =
            head_oid_opt.ok_or_else(|| Error::CorruptRecovery("rebase missing HEAD".to_owned()))?;
        let head_commit = Commit::parse(&reader.read_expected(head_oid, ObjectKind::Commit)?)?;
        let flat = flatten_commit_tree(&mut reader, head_oid)?;
        (head_commit.tree, flat)
    };

    let parent_tree_oid = match target_commit.parents.first().copied() {
        Some(parent_oid) => {
            let p = Commit::parse(&reader.read_expected(parent_oid, ObjectKind::Commit)?)?;
            Some(p.tree)
        }
        None => None,
    };

    let short = &target_oid.to_hex()[..7];
    let subject = first_line(target_commit.message.as_slice());
    let theirs_label = format!("{short} ({subject})");
    let merge_opts = MergeTreeOptions {
        conflict_style: merge_engine::read_conflict_style(repo),
        ..MergeTreeOptions::default()
    };
    let result = merge_engine::merge_trees(
        repo,
        parent_tree_oid,
        head_tree_oid,
        target_commit.tree,
        ("parent", "HEAD", &theirs_label),
        &merge_opts,
    )?;

    persist_new_objects(objects, &result.new_objects)?;
    let conflict_paths: BTreeSet<BString> = result
        .index_entries
        .iter()
        .filter(|e| e.stage > 0)
        .map(|e| e.path.clone())
        .collect();
    apply_worktree_and_index(
        repo,
        &head_tree_map,
        &result.worktree_writes,
        &result.index_entries,
        &conflict_paths,
    )?;

    if !result.clean {
        write_git_file(
            git_dir,
            "rebase-merge/stopped-sha",
            format!("{}\n", target_oid.to_hex()).as_bytes(),
        )?;
        write_git_file(
            git_dir,
            "REBASE_HEAD",
            format!("{}\n", target_oid.to_hex()).as_bytes(),
        )?;
        write_git_file(
            git_dir,
            "rebase-merge/message",
            target_commit.message.as_slice(),
        )?;
        if reword {
            write_git_file(git_dir, "rebase-merge/open-editor", b"1\n")?;
        }
        let mut merge_msg = target_commit.message.to_vec();
        append_conflicts_comment(&mut merge_msg, &conflict_paths);
        write_git_file(git_dir, "MERGE_MSG", &merge_msg)?;
        let _ = crate::rerere::record_and_auto_resolve(repo);
        return Ok(false);
    }

    let tree_oid = result
        .tree_oid
        .ok_or_else(|| Error::CorruptRecovery("clean rebase pick missing tree".to_owned()))?;

    // Skip empty cherry-picks whose original commit was non-empty (matching Git's rebase drop of already-applied patches).
    if !is_unborn
        && tree_oid == head_tree_oid
        && parent_tree_oid.is_some_and(|p| p != target_commit.tree)
        && !reword
    {
        return Ok(true);
    }

    let final_msg = if reword {
        finalize_rebase_message(repo, target_commit.message.as_slice(), true)?
    } else {
        target_commit.message.clone()
    };

    let committer = resolve_committer(repo)?;
    let parents = if is_unborn {
        Vec::new()
    } else {
        head_oid_opt.into_iter().collect()
    };
    let new_oid = write_commit_object(
        repo,
        objects,
        tree_oid,
        parents,
        target_commit.author,
        committer.clone(),
        final_msg.as_slice(),
        SignRequest::Configured,
    )?;
    let subj = crate::reflog::subject(final_msg.as_slice());
    advance_head_ref(
        repo,
        &committer,
        if is_unborn { None } else { head_oid_opt },
        new_oid,
        &format!(
            "rebase ({}): {}",
            if reword { "reword" } else { "pick" },
            String::from_utf8_lossy(subj.as_slice())
        ),
    )?;
    remove_git_file_if_exists(git_dir, "rebase-merge/unborn-root")?;
    record_rewritten(git_dir, target_oid, new_oid)?;
    // Reset squash message accumulator whenever a fresh pick starts.
    remove_git_file_if_exists(git_dir, "rebase-merge/message-squash")?;
    Ok(true)
}

#[allow(clippy::too_many_lines)]
fn apply_rebase_squash_or_fixup(
    repo: &LocalRepository,
    objects: &ObjectStore,
    target_oid: GitOid,
    mode: SquashMode,
    is_final_in_chain: bool,
) -> Result<bool> {
    let git_dir = repo.git_dir();
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let (_, head_oid_opt) = read_head_state(repo)?;
    let head_oid = head_oid_opt.ok_or_else(|| {
        Error::UnsupportedRepository("cannot squash/fixup without a previous commit".to_owned())
    })?;
    let head_commit = Commit::parse(&reader.read_expected(head_oid, ObjectKind::Commit)?)?;
    let target_commit = Commit::parse(&reader.read_expected(target_oid, ObjectKind::Commit)?)?;

    let parent_tree_oid = match target_commit.parents.first().copied() {
        Some(p_oid) => Some(Commit::parse(&reader.read_expected(p_oid, ObjectKind::Commit)?)?.tree),
        None => None,
    };

    let head_tree_map = flatten_commit_tree(&mut reader, head_oid)?;
    let short = &target_oid.to_hex()[..7];
    let subject = first_line(target_commit.message.as_slice());
    let theirs_label = format!("{short} ({subject})");
    let merge_opts = MergeTreeOptions {
        conflict_style: merge_engine::read_conflict_style(repo),
        ..MergeTreeOptions::default()
    };
    let result = merge_engine::merge_trees(
        repo,
        parent_tree_oid,
        head_commit.tree,
        target_commit.tree,
        ("parent", "HEAD", &theirs_label),
        &merge_opts,
    )?;

    persist_new_objects(objects, &result.new_objects)?;
    let conflict_paths: BTreeSet<BString> = result
        .index_entries
        .iter()
        .filter(|e| e.stage > 0)
        .map(|e| e.path.clone())
        .collect();
    apply_worktree_and_index(
        repo,
        &head_tree_map,
        &result.worktree_writes,
        &result.index_entries,
        &conflict_paths,
    )?;

    // Build combined squash/fixup message.
    let (combined_msg, open_editor) = match mode {
        SquashMode::Fixup => (head_commit.message.to_vec(), false),
        SquashMode::FixupReplace => (target_commit.message.to_vec(), false),
        SquashMode::FixupEdit => (target_commit.message.to_vec(), is_final_in_chain),
        SquashMode::Squash => {
            let mut combined = head_commit.message.to_vec();
            if !combined.ends_with(b"\n") {
                combined.push(b'\n');
            }
            combined.push(b'\n');
            combined.extend_from_slice(target_commit.message.as_slice());
            (combined, is_final_in_chain)
        }
    };

    if !result.clean {
        write_git_file(
            git_dir,
            "rebase-merge/stopped-sha",
            format!("{}\n", target_oid.to_hex()).as_bytes(),
        )?;
        write_git_file(git_dir, "rebase-merge/amend", b"1\n")?;
        write_git_file(git_dir, "rebase-merge/message", &combined_msg)?;
        if open_editor {
            write_git_file(git_dir, "rebase-merge/open-editor", b"1\n")?;
        }
        write_git_file(
            git_dir,
            "REBASE_HEAD",
            format!("{}\n", target_oid.to_hex()).as_bytes(),
        )?;
        let mut merge_msg = combined_msg;
        append_conflicts_comment(&mut merge_msg, &conflict_paths);
        write_git_file(git_dir, "MERGE_MSG", &merge_msg)?;
        let _ = crate::rerere::record_and_auto_resolve(repo);
        return Ok(false);
    }

    let tree_oid = result
        .tree_oid
        .ok_or_else(|| Error::CorruptRecovery("clean squash missing tree".to_owned()))?;
    let final_msg = finalize_rebase_message(repo, &combined_msg, open_editor)?;
    let committer = resolve_committer(repo)?;
    let new_oid = write_commit_object(
        repo,
        objects,
        tree_oid,
        head_commit.parents,
        head_commit.author,
        committer.clone(),
        final_msg.as_slice(),
        SignRequest::Configured,
    )?;
    let subj = crate::reflog::subject(final_msg.as_slice());
    advance_head_ref(
        repo,
        &committer,
        Some(head_oid),
        new_oid,
        &format!(
            "rebase (squash): {}",
            String::from_utf8_lossy(subj.as_slice())
        ),
    )?;
    record_rewritten(git_dir, target_oid, new_oid)?;
    Ok(true)
}

#[allow(clippy::too_many_lines)]
fn apply_rebase_merge(
    repo: &LocalRepository,
    objects: &ObjectStore,
    original: Option<&str>,
    edit_message: bool,
    parent_labels: &[String],
    oneline: &str,
) -> Result<bool> {
    let git_dir = repo.git_dir();
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let (_, head_oid_opt) = read_head_state(repo)?;
    let head_oid = head_oid_opt.ok_or_else(|| {
        Error::UnsupportedRepository("cannot merge onto unborn HEAD in rebase".to_owned())
    })?;

    let mut parent_oids = Vec::with_capacity(parent_labels.len());
    for label in parent_labels {
        parent_oids.push(resolve_label_or_commit(repo, label)?);
    }
    let first_theirs = parent_oids[0];

    let orig_commit = match original {
        Some(oid_str) => {
            let oid = resolve_commit_strict(repo, oid_str)?;
            Some((
                oid,
                Commit::parse(&reader.read_expected(oid, ObjectKind::Commit)?)?,
            ))
        }
        None => None,
    };

    let merge_opts = MergeTreeOptions {
        conflict_style: merge_engine::read_conflict_style(repo),
        ..MergeTreeOptions::default()
    };
    let result = merge_engine::merge_commits(
        repo,
        head_oid,
        first_theirs,
        Some(("base", "HEAD", &parent_labels[0])),
        &merge_opts,
    )?;

    let head_tree_map = flatten_commit_tree(&mut reader, head_oid)?;
    persist_new_objects(objects, &result.new_objects)?;
    let conflict_paths: BTreeSet<BString> = result
        .index_entries
        .iter()
        .filter(|e| e.stage > 0)
        .map(|e| e.path.clone())
        .collect();
    apply_worktree_and_index(
        repo,
        &head_tree_map,
        &result.worktree_writes,
        &result.index_entries,
        &conflict_paths,
    )?;

    let raw_msg = if let Some((_, ref c)) = orig_commit {
        c.message.to_vec()
    } else if !oneline.is_empty() {
        format!("{oneline}\n").into_bytes()
    } else {
        format!("Merge {}\n", parent_labels.join(", ")).into_bytes()
    };

    if !result.clean {
        let stop_oid = orig_commit.as_ref().map_or(first_theirs, |(o, _)| *o);
        write_git_file(
            git_dir,
            "rebase-merge/stopped-sha",
            format!("{}\n", stop_oid.to_hex()).as_bytes(),
        )?;
        write_git_file(
            git_dir,
            "REBASE_HEAD",
            format!("{}\n", stop_oid.to_hex()).as_bytes(),
        )?;
        let mut mp = String::new();
        for p in &parent_oids {
            let _ = writeln!(mp, "{}", p.to_hex());
        }
        write_git_file(git_dir, "rebase-merge/merge-parents", mp.as_bytes())?;
        write_git_file(git_dir, "rebase-merge/message", &raw_msg)?;
        if edit_message {
            write_git_file(git_dir, "rebase-merge/open-editor", b"1\n")?;
        }
        let mut merge_msg = raw_msg;
        append_conflicts_comment(&mut merge_msg, &conflict_paths);
        write_git_file(git_dir, "MERGE_MSG", &merge_msg)?;
        let _ = crate::rerere::record_and_auto_resolve(repo);
        return Ok(false);
    }

    let tree_oid = result
        .tree_oid
        .ok_or_else(|| Error::CorruptRecovery("clean rebase merge missing tree".to_owned()))?;
    let final_msg = finalize_rebase_message(repo, &raw_msg, edit_message)?;
    let committer = resolve_committer(repo)?;
    let author = orig_commit.as_ref().map_or_else(
        || crate::sequencer::resolve_author(repo),
        |(_, c)| Ok(c.author.clone()),
    )?;
    let mut parents = Vec::with_capacity(1 + parent_oids.len());
    parents.push(head_oid);
    parents.extend(parent_oids);
    let new_oid = write_commit_object(
        repo,
        objects,
        tree_oid,
        parents,
        author,
        committer.clone(),
        final_msg.as_slice(),
        SignRequest::Configured,
    )?;
    let subj = crate::reflog::subject(final_msg.as_slice());
    advance_head_ref(
        repo,
        &committer,
        Some(head_oid),
        new_oid,
        &format!(
            "rebase (merge): {}",
            String::from_utf8_lossy(subj.as_slice())
        ),
    )?;
    if let Some((orig_oid, _)) = orig_commit {
        record_rewritten(git_dir, orig_oid, new_oid)?;
    }
    Ok(true)
}

fn finish_rebase(repo: &LocalRepository) -> Result<()> {
    let git_dir = repo.git_dir();
    let rm_dir = git_dir.join("rebase-merge");
    let (_, current_head_opt) = read_head_state(repo)?;
    let final_oid = current_head_opt.ok_or_else(|| {
        Error::CorruptRecovery("rebase finished without a HEAD commit".to_owned())
    })?;
    let orig_head_hex = fs::read_to_string(rm_dir.join("orig-head"))
        .unwrap_or_default()
        .trim()
        .to_owned();
    let orig_head = GitOid::from_hex_for(orig_head_hex.as_bytes(), repo.object_format()).ok();
    let head_name_bytes = fs::read(rm_dir.join("head-name")).unwrap_or_default();
    let head_name_raw = head_name_bytes
        .strip_suffix(b"\n")
        .unwrap_or(head_name_bytes.as_slice())
        .strip_suffix(b"\r")
        .unwrap_or_else(|| {
            head_name_bytes
                .strip_suffix(b"\n")
                .unwrap_or(head_name_bytes.as_slice())
        });
    let committer = resolve_committer(repo)?;

    // 1. Publish any `--update-refs` branch updates.
    if let Ok(update_raw) = fs::read_to_string(rm_dir.join("update-refs")) {
        for line in update_raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let mut parts = trimmed.splitn(2, ' ');
            let Some(refname) = parts.next() else {
                continue;
            };
            let Some(oid_hex) = parts.next() else {
                continue;
            };
            let target_oid = GitOid::from_hex_for(oid_hex.trim().as_bytes(), repo.object_format())?;
            let old_oid = refs::resolve_revision_oid(repo, refname, true).ok();
            if old_oid != Some(target_oid) {
                update_named_ref(
                    repo,
                    refname.as_bytes(),
                    old_oid,
                    target_oid,
                    &committer,
                    "rebase (finish): update-ref",
                )?;
            }
        }
    }

    // 2. Reattach `HEAD` to `head-name` (if it was a branch) and advance it to `final_oid`.
    if head_name_raw.starts_with(b"refs/") {
        let head_display = String::from_utf8_lossy(head_name_raw);
        let old_branch_oid = orig_head.or_else(|| {
            std::str::from_utf8(head_name_raw)
                .ok()
                .and_then(|s| refs::resolve_revision_oid(repo, s, true).ok())
        });
        update_named_ref(
            repo,
            head_name_raw,
            old_branch_oid,
            final_oid,
            &committer,
            &format!(
                "rebase (finish): {head_display} onto {}",
                &final_oid.to_hex()[..7]
            ),
        )?;
        set_head_symbolic(
            repo,
            head_name_raw,
            Some(final_oid),
            final_oid,
            &committer,
            &format!("rebase (finish): returning to {head_display}"),
        )?;
    }

    // 3. Remove `.git/rebase-merge/` cleanly.
    clear_rebase_merge_dir(git_dir)?;
    remove_git_file_if_exists(git_dir, "REBASE_HEAD")?;
    Ok(())
}

// =============================================================================
// Todo Construction (`linear`, `--update-refs`, `--rebase-merges`)
// =============================================================================

fn build_linear_todo(
    repo: &LocalRepository,
    reader: &mut crate::store::BoundedReader,
    upstream_oid: Option<GitOid>,
    orig_head: GitOid,
    options: &RebaseOptions,
) -> Result<Vec<TodoItem>> {
    let commits = collect_commits_in_range(reader, upstream_oid, orig_head)?;
    let branch_map = if options.update_refs {
        collect_local_branches_by_oid(repo, orig_head)?
    } else {
        BTreeMap::new()
    };

    let mut items = Vec::new();
    for oid in commits {
        let raw = reader.read_expected(oid, ObjectKind::Commit)?;
        let commit = Commit::parse(&raw)?;
        // Linear rebase skips merge commits unless `--rebase-merges` is enabled.
        if commit.parents.len() > 1 {
            continue;
        }
        let subject = first_line(commit.message.as_slice());
        items.push(TodoItem::Pick {
            oid: oid.to_hex(),
            subject,
        });
        if let Some(branches) = branch_map.get(&oid) {
            for refname in branches {
                items.push(TodoItem::UpdateRef {
                    refname: refname.clone(),
                });
            }
        }
    }
    Ok(items)
}

#[allow(clippy::too_many_lines)]
fn build_rebase_merges_todo(
    repo: &LocalRepository,
    reader: &mut crate::store::BoundedReader,
    upstream_oid: Option<GitOid>,
    orig_head: GitOid,
    options: &RebaseOptions,
) -> Result<Vec<TodoItem>> {
    let commits = collect_commits_in_range(reader, upstream_oid, orig_head)?;
    let in_range: BTreeSet<GitOid> = commits.iter().copied().collect();
    let branch_map = if options.update_refs {
        collect_local_branches_by_oid(repo, orig_head)?
    } else {
        BTreeMap::new()
    };

    // Map each commit in range to its parents.
    let mut parents_of: BTreeMap<GitOid, Vec<GitOid>> = BTreeMap::new();
    let mut subject_of: BTreeMap<GitOid, String> = BTreeMap::new();
    for &oid in &commits {
        let c = Commit::parse(&reader.read_expected(oid, ObjectKind::Commit)?)?;
        subject_of.insert(oid, first_line(c.message.as_slice()));
        parents_of.insert(oid, c.parents);
    }

    // Identify commits that need a `label` because another commit resets to them or merges them.
    let mut label_for: BTreeMap<GitOid, String> = BTreeMap::new();
    let mut label_counter = 0usize;
    let mut need_label = |oid: GitOid| -> String {
        if let Some(existing) = label_for.get(&oid) {
            return existing.clone();
        }
        label_counter += 1;
        let name = format!("branch-{label_counter}");
        label_for.insert(oid, name.clone());
        name
    };

    for &oid in &commits {
        let ps = &parents_of[&oid];
        if ps.len() > 1 {
            for &p in &ps[1..] {
                if in_range.contains(&p) {
                    let _ = need_label(p);
                }
            }
        }
    }
    // Any in-range commit with >1 in-range children also needs a label so the second branch can `reset` to it.
    let mut child_count: BTreeMap<GitOid, usize> = BTreeMap::new();
    for &oid in &commits {
        if let Some(&first_p) = parents_of[&oid].first()
            && in_range.contains(&first_p)
        {
            *child_count.entry(first_p).or_default() += 1;
        }
    }
    for (&oid, &cnt) in &child_count {
        if cnt > 1 {
            let _ = need_label(oid);
        }
    }

    let mut items = vec![TodoItem::Label {
        name: "onto".to_owned(),
    }];
    let mut current_tip: Option<GitOid> = None; // `None` means `onto`
    for &oid in &commits {
        let ps = &parents_of[&oid];
        let desired_first_parent = ps.first().copied().filter(|p| in_range.contains(p));
        if current_tip != desired_first_parent {
            let reset_target = match desired_first_parent {
                None => "onto".to_owned(),
                Some(p) => label_for.get(&p).cloned().unwrap_or_else(|| p.to_hex()),
            };
            items.push(TodoItem::Reset {
                target: reset_target,
            });
        }

        if ps.len() > 1 {
            let mut merge_parents = Vec::new();
            for &p in &ps[1..] {
                if let Some(lbl) = label_for.get(&p) {
                    merge_parents.push(lbl.clone());
                } else {
                    merge_parents.push(p.to_hex());
                }
            }
            items.push(TodoItem::Merge {
                original: Some(oid.to_hex()),
                edit_message: false,
                parents: merge_parents,
                oneline: subject_of[&oid].clone(),
            });
        } else {
            items.push(TodoItem::Pick {
                oid: oid.to_hex(),
                subject: subject_of[&oid].clone(),
            });
        }
        current_tip = Some(oid);

        if let Some(lbl) = label_for.get(&oid) {
            items.push(TodoItem::Label { name: lbl.clone() });
        }
        if let Some(branches) = branch_map.get(&oid) {
            for refname in branches {
                items.push(TodoItem::UpdateRef {
                    refname: refname.clone(),
                });
            }
        }
    }
    Ok(items)
}

fn collect_local_branches_by_oid(
    repo: &LocalRepository,
    orig_head: GitOid,
) -> Result<BTreeMap<GitOid, Vec<String>>> {
    let (head_sym, _) = read_head_state(repo)?;
    let mut map: BTreeMap<GitOid, Vec<String>> = BTreeMap::new();
    let branches = crate::branch::list(repo)?.branches;
    for branch in branches {
        let full = format!(
            "refs/heads/{}",
            String::from_utf8_lossy(branch.name.as_slice())
        );
        if head_sym.as_deref().map(Vec::as_slice) == Some(full.as_bytes()) {
            continue;
        }
        if branch.oid == orig_head && head_sym.is_some() {
            // Other branch pointing at exact same commit as current branch — update it too.
            map.entry(branch.oid).or_default().push(full);
            continue;
        }
        map.entry(branch.oid).or_default().push(full);
    }
    Ok(map)
}

// =============================================================================
// Rebase State Directory & Editor Helpers
// =============================================================================

fn init_rebase_merge_dir(
    repo: &LocalRepository,
    head_name: Option<&[u8]>,
    orig_head: GitOid,
    onto: Option<GitOid>,
    items: &[TodoItem],
    interactive: bool,
) -> Result<()> {
    let git_dir = repo.git_dir();
    fs::create_dir_all(git_dir.join("rebase-merge"))?;
    let mut head_name_bytes = head_name.map_or_else(|| b"detached HEAD".to_vec(), <[u8]>::to_vec);
    head_name_bytes.push(b'\n');
    write_git_file(git_dir, "rebase-merge/head-name", &head_name_bytes)?;
    write_git_file(
        git_dir,
        "rebase-merge/orig-head",
        format!("{}\n", orig_head.to_hex()).as_bytes(),
    )?;
    if let Some(onto_oid) = onto {
        write_git_file(
            git_dir,
            "rebase-merge/onto",
            format!("{}\n", onto_oid.to_hex()).as_bytes(),
        )?;
    }
    write_git_file(
        git_dir,
        "rebase-merge/git-rebase-todo",
        format_todo(items).as_bytes(),
    )?;
    write_git_file(git_dir, "rebase-merge/done", b"")?;
    write_git_file(git_dir, "rebase-merge/msgnum", b"0\n")?;
    write_git_file(
        git_dir,
        "rebase-merge/end",
        format!("{}\n", items.len()).as_bytes(),
    )?;
    if interactive {
        write_git_file(git_dir, "rebase-merge/interactive", b"")?;
    }
    Ok(())
}

fn clear_rebase_merge_dir(git_dir: &Path) -> Result<()> {
    let dir = git_dir.join("rebase-merge");
    if dir.exists() {
        fs::remove_dir_all(&dir)?;
    }
    Ok(())
}

fn append_done(git_dir: &Path, item: &TodoItem) -> Result<()> {
    let line = format_todo(std::slice::from_ref(item));
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(git_dir.join("rebase-merge/done"))?;
    std::io::Write::write_all(&mut file, line.as_bytes())?;
    Ok(())
}

fn bump_msgnum(git_dir: &Path) -> Result<()> {
    let path = git_dir.join("rebase-merge/msgnum");
    let cur = fs::read_to_string(&path)
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(0);
    write_git_file(
        git_dir,
        "rebase-merge/msgnum",
        format!("{}\n", cur + 1).as_bytes(),
    )
}

fn record_rewritten(git_dir: &Path, old_oid: GitOid, new_oid: GitOid) -> Result<()> {
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(git_dir.join("rebase-merge/rewritten-list"))?;
    let line = format!("{} {}\n", old_oid.to_hex(), new_oid.to_hex());
    std::io::Write::write_all(&mut file, line.as_bytes())?;
    Ok(())
}

fn record_update_ref(git_dir: &Path, refname: &str, oid: GitOid) -> Result<()> {
    let path = git_dir.join("rebase-merge/update-refs");
    let mut entries: BTreeMap<String, String> = BTreeMap::new();
    if let Ok(raw) = fs::read_to_string(&path) {
        for line in raw.lines() {
            if let Some((r, o)) = line.trim().split_once(' ') {
                entries.insert(r.to_owned(), o.to_owned());
            }
        }
    }
    entries.insert(refname.to_owned(), oid.to_hex());
    let mut buf = String::new();
    for (r, o) in entries {
        let _ = writeln!(buf, "{r} {o}");
    }
    write_git_file(git_dir, "rebase-merge/update-refs", buf.as_bytes())
}

fn write_label(git_dir: &Path, name: &str, oid: GitOid) -> Result<()> {
    let path = git_dir.join("rebase-merge/labels");
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    if let Ok(raw) = fs::read_to_string(&path) {
        for line in raw.lines() {
            if let Some((k, v)) = line.trim().split_once(' ') {
                map.insert(k.to_owned(), v.to_owned());
            }
        }
    }
    map.insert(name.to_owned(), oid.to_hex());
    let mut buf = String::new();
    for (k, v) in map {
        let _ = writeln!(buf, "{k} {v}");
    }
    write_git_file(git_dir, "rebase-merge/labels", buf.as_bytes())
}

fn resolve_label_or_commit(repo: &LocalRepository, name: &str) -> Result<GitOid> {
    let labels_path = repo.git_dir().join("rebase-merge/labels");
    if let Ok(raw) = fs::read_to_string(&labels_path) {
        for line in raw.lines() {
            if let Some((k, v)) = line.trim().split_once(' ')
                && k == name
            {
                return GitOid::from_hex_for(v.as_bytes(), repo.object_format());
            }
        }
    }
    if name == "onto"
        && let Ok(raw) = fs::read_to_string(repo.git_dir().join("rebase-merge/onto"))
    {
        return GitOid::from_hex_for(raw.trim().as_bytes(), repo.object_format());
    }
    resolve_commit_strict(repo, name)
}

fn run_sequence_editor(repo: &LocalRepository, path: &Path) -> Result<()> {
    let editor_cmd = if let Some(val) = std::env::var_os("GIT_SEQUENCE_EDITOR") {
        BString::from(val.as_bytes())
    } else if let Some(val) = repo.inner.config_snapshot().string("sequence.editor") {
        BString::from(val.as_ref())
    } else {
        editor::resolve_editor(repo, &EditorEnv::from_process())?
    };
    editor::launch_editor(editor_cmd.as_slice(), path)
}

fn finalize_rebase_message(
    repo: &LocalRepository,
    raw: &[u8],
    open_editor: bool,
) -> Result<BString> {
    if open_editor {
        let env = EditorEnv::from_process();
        editor::write_and_edit(repo, b"COMMIT_EDITMSG", raw, &env)?;
        let edited = fs::read(repo.git_dir().join("COMMIT_EDITMSG"))?;
        let prefix = commit::comment_prefix(repo)?;
        let cleaned = commit::cleanup_message(&edited, CleanupMode::Strip, prefix.as_slice());
        commit::normalize_message_bytes(cleaned.as_slice())
    } else {
        let prefix = commit::comment_prefix(repo)?;
        let cleaned = commit::cleanup_message(raw, CleanupMode::Strip, prefix.as_slice());
        commit::normalize_message_bytes(cleaned.as_slice())
    }
}

fn comment_byte(repo: &LocalRepository) -> u8 {
    commit::comment_prefix(repo)
        .ok()
        .and_then(|p| p.first().copied())
        .unwrap_or(b'#')
}

fn first_line(bytes: &[u8]) -> String {
    let line = bytes.split(|&b| b == b'\n').next().unwrap_or_default();
    String::from_utf8_lossy(line).trim().to_owned()
}

// =============================================================================
// Checkout & Ref Helpers (Files & Reftable)
// =============================================================================

fn resolve_local_branch_ref(repo: &LocalRepository, name: &str) -> Option<BString> {
    let candidate = if name.starts_with("refs/heads/") {
        name.to_owned()
    } else {
        format!("refs/heads/{name}")
    };
    if refs::resolve_revision_oid(repo, &candidate, true).is_ok() {
        Some(BString::from(candidate))
    } else {
        None
    }
}

fn ensure_worktree_clean_for_rebase(
    repo: &LocalRepository,
    reader: &mut crate::store::BoundedReader,
    head_oid: GitOid,
) -> Result<()> {
    let head_tree = flatten_commit_tree(reader, head_oid)?;
    let index = read_expanded_index(repo)?;
    // Verify no staged or unstaged modifications to tracked files.
    let mut empty_target = BTreeMap::new();
    // Passing an empty target checks every tracked path in `head_tree` for local edits!
    let _ = &mut empty_target;
    check_worktree_safe_for_tree_transition(repo, &head_tree, &index, &empty_target, "rebase")
}

fn checkout_tree_clean(
    repo: &LocalRepository,
    reader: &mut crate::store::BoundedReader,
    from_oid: GitOid,
    to_oid: GitOid,
    command: &str,
) -> Result<()> {
    let from_tree = flatten_commit_tree(reader, from_oid)?;
    let to_tree = flatten_commit_tree(reader, to_oid)?;
    let current_index = read_expanded_index(repo)?;
    check_worktree_safe_for_tree_transition(repo, &from_tree, &current_index, &to_tree, command)?;
    let writes = materialize_tree_writes(reader, &to_tree)?;
    let idx_entries: Vec<MergedIndexEntry> = to_tree
        .iter()
        .map(|(path, &(mode, oid))| MergedIndexEntry {
            path: path.clone(),
            mode,
            oid,
            stage: 0,
        })
        .collect();
    apply_worktree_and_index(repo, &from_tree, &writes, &idx_entries, &BTreeSet::new())
}

pub(crate) fn detach_head_to(
    repo: &LocalRepository,
    old_oid: Option<GitOid>,
    target_oid: GitOid,
    committer: &Signature,
    reflog_msg: &str,
) -> Result<()> {
    let format = repo.object_format();
    let old_eff = old_oid.unwrap_or_else(|| crate::reflog::zero_oid_in(format));
    if repo.ref_storage() == RefStorage::Reftable {
        let update = crate::reftable::RefUpdate {
            name: BString::from("HEAD"),
            value: Some(crate::reftable::RefValue::Oid {
                oid: target_oid,
                peeled: None,
            }),
        };
        let log = crate::reftable::LogRecord {
            refname: BString::from("HEAD"),
            update_index: 0,
            value: crate::reftable::LogValue::Update {
                old_oid: old_eff,
                new_oid: target_oid,
                name: committer.name.clone(),
                email: committer.email.clone(),
                time: u64::try_from(committer.timestamp).unwrap_or(0),
                tz_offset: committer.timezone_offset_minutes,
                message: BString::from(reflog_msg.as_bytes()),
            },
        };
        let expected = vec![(BString::from("HEAD"), None)];
        crate::reftable::append_updates_scoped(
            repo.git_dir(),
            repo.common_dir(),
            format,
            &expected,
            &[update],
            &[log],
        )?;
        return Ok(());
    }
    write_atomic(
        &repo.git_dir().join("HEAD"),
        format!("{}\n", target_oid.to_hex()).as_bytes(),
    )?;
    append_loose_reflog(
        &repo.git_dir().join("logs/HEAD"),
        old_eff,
        target_oid,
        committer,
        reflog_msg,
    )
}

pub(crate) fn set_head_symbolic(
    repo: &LocalRepository,
    target_ref: &[u8],
    old_oid: Option<GitOid>,
    new_oid: GitOid,
    committer: &Signature,
    reflog_msg: &str,
) -> Result<()> {
    let format = repo.object_format();
    let old_eff = old_oid.unwrap_or_else(|| crate::reflog::zero_oid_in(format));
    if repo.ref_storage() == RefStorage::Reftable {
        let update = crate::reftable::RefUpdate {
            name: BString::from("HEAD"),
            value: Some(crate::reftable::RefValue::Symref(BString::from(target_ref))),
        };
        let log = crate::reftable::LogRecord {
            refname: BString::from("HEAD"),
            update_index: 0,
            value: crate::reftable::LogValue::Update {
                old_oid: old_eff,
                new_oid,
                name: committer.name.clone(),
                email: committer.email.clone(),
                time: u64::try_from(committer.timestamp).unwrap_or(0),
                tz_offset: committer.timezone_offset_minutes,
                message: BString::from(reflog_msg.as_bytes()),
            },
        };
        let expected = vec![(BString::from("HEAD"), None)];
        crate::reftable::append_updates_scoped(
            repo.git_dir(),
            repo.common_dir(),
            format,
            &expected,
            &[update],
            &[log],
        )?;
        return Ok(());
    }
    let mut head_bytes = b"ref: ".to_vec();
    head_bytes.extend_from_slice(target_ref);
    head_bytes.push(b'\n');
    write_atomic(&repo.git_dir().join("HEAD"), &head_bytes)?;
    append_loose_reflog(
        &repo.git_dir().join("logs/HEAD"),
        old_eff,
        new_oid,
        committer,
        reflog_msg,
    )
}

pub(crate) fn update_named_ref(
    repo: &LocalRepository,
    refname: &[u8],
    old_oid: Option<GitOid>,
    new_oid: GitOid,
    committer: &Signature,
    reflog_msg: &str,
) -> Result<()> {
    let format = repo.object_format();
    let old_eff = old_oid.unwrap_or_else(|| crate::reflog::zero_oid_in(format));
    if repo.ref_storage() == RefStorage::Reftable {
        let update = crate::reftable::RefUpdate {
            name: BString::from(refname),
            value: Some(crate::reftable::RefValue::Oid {
                oid: new_oid,
                peeled: None,
            }),
        };
        let log = crate::reftable::LogRecord {
            refname: BString::from(refname),
            update_index: 0,
            value: crate::reftable::LogValue::Update {
                old_oid: old_eff,
                new_oid,
                name: committer.name.clone(),
                email: committer.email.clone(),
                time: u64::try_from(committer.timestamp).unwrap_or(0),
                tz_offset: committer.timezone_offset_minutes,
                message: BString::from(reflog_msg.as_bytes()),
            },
        };
        let expected = vec![(BString::from(refname), None)];
        crate::reftable::append_updates_scoped(
            repo.git_dir(),
            repo.common_dir(),
            format,
            &expected,
            &[update],
            &[log],
        )?;
        return Ok(());
    }
    let rel = std::ffi::OsStr::from_bytes(refname);
    let target = repo.common_dir().join(rel);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    write_atomic(&target, format!("{}\n", new_oid.to_hex()).as_bytes())?;
    append_loose_reflog(
        &repo.common_dir().join("logs").join(rel),
        old_eff,
        new_oid,
        committer,
        reflog_msg,
    )
}
