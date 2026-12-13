//! Native `git2 commit -m <message>` built on the durable pending journal.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::ffi::OsStrExt;
use std::time::SystemTime;

use bstr::{BStr, BString, ByteSlice};
use gix::index::entry::{Flags, Mode};

use crate::editor::{self, EditorEnv};
use crate::hooks::{self, HookOptions};
use crate::object::{
    Commit, GitOid, ObjectFormat, ObjectKind, RawObject, Signature, Tree, TreeEntry, TreeMode,
};
use crate::paths::checked_split;
use crate::recovery::{ContentId, MAX_CAS_BYTES, RecoveryStore, View};
use crate::reflog;
use crate::repository::{LocalRepository, decode_index_in, known_cas_for_view, validate_index};
use crate::reset::trim_newline;
use crate::restore::{decode_view_index_readonly, ensure_no_foreign_locks};
use crate::retention::{self, MAX_OBJECT_BYTES};
use crate::signing::{self, SignRequest};
use crate::store::{BoundedReader, ObjectStore};
use crate::transaction::{self, Action, Failpoint, MutationPlan, escape_path_bytes};
use crate::{Error, Result};

/// Summary returned after a durable `git2 commit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitOutcome {
    pub operation_id: ContentId,
    pub commit_oid: GitOid,
    pub tree_oid: GitOid,
    pub after_view: ContentId,
    /// Warnings from post-success hooks that failed without aborting the commit.
    pub warnings: Vec<String>,
}

/// Combined signing and hook inputs for a commit or amend operation.
///
/// [`CommitOptions::default`] follows the repository's signing configuration and leaves client
/// hooks off. [`CommitOptions::for_repo`] additionally honors a `git2.runHooks = true` setting.
#[derive(Debug, Clone, Copy)]
pub struct CommitOptions<'a> {
    /// Signing override (`-S[<key>]` / `--no-gpg-sign`), or follow configuration.
    pub sign: SignRequest<'a>,
    /// Client hook opt-in policy.
    pub hooks: HookOptions,
}

impl Default for CommitOptions<'_> {
    fn default() -> Self {
        Self {
            sign: SignRequest::Configured,
            hooks: HookOptions::default(),
        }
    }
}

impl CommitOptions<'_> {
    /// Resolve the default options, honoring `git2.runHooks` from repository configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if the repository configuration cannot be read.
    pub fn for_repo(repo: &LocalRepository) -> Result<Self> {
        Ok(Self {
            sign: SignRequest::Configured,
            hooks: HookOptions::resolve(repo, false, false)?,
        })
    }
}

/// Record a new commit from the current staged index on `HEAD` or the current branch.
///
/// Signing follows repository configuration and client hooks stay refused unless the repository
/// opts in with `git2.runHooks = true`; use [`apply_with_options`] to override either policy.
///
/// # Errors
///
/// Returns an error if the repository is not adopted, has a pending transaction, has a blank
/// commit message, has no staged changes relative to `HEAD`, activates an unopted-in commit hook,
/// lacks Git author/committer identity, has unsupported staged index entries (such as
/// intent-to-add), has a conflicting foreign lock, has a failing signer, or fails durable
/// execution.
pub fn apply(repo: &LocalRepository, message: &str) -> Result<CommitOutcome> {
    apply_with_options(repo, message, CommitOptions::for_repo(repo)?)
}

/// Record a new commit with explicit signing and hook policies.
///
/// Client hooks run before the commit is built and the signature covers the final, hook-edited
/// message. Signing happens before any object, ref, index, or journal write.
///
/// # Errors
///
/// Returns the same precondition, hook, identity, signing, and durability errors as [`apply`].
pub fn apply_with_options(
    repo: &LocalRepository,
    message: &str,
    options: CommitOptions<'_>,
) -> Result<CommitOutcome> {
    apply_with_options_with_hook(repo, message, options, |_| Ok(()))
}

/// Record a new commit from already-cleaned message bytes.
///
/// This is the byte-safe entry point used by interactive `commit`/`commit --amend` flows after
/// their chosen cleanup mode has run. The bytes are stored exactly (a trailing newline is not
/// added), so `--cleanup=verbatim` can preserve Git's exact object bytes.
///
/// # Errors
///
/// Returns the same errors as [`apply`], plus a refusal for a NUL or empty message.
pub fn apply_bytes_with_options(
    repo: &LocalRepository,
    message: &[u8],
    options: CommitOptions<'_>,
) -> Result<CommitOutcome> {
    apply_bytes_with_options_with_hook(repo, message, options, |_| Ok(()))
}

#[doc(hidden)]
pub fn apply_bytes_with_options_with_hook(
    repo: &LocalRepository,
    message: &[u8],
    options: CommitOptions<'_>,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<CommitOutcome> {
    let normalized = validate_message_bytes(message)?;
    apply_normalized_with_hook(repo, normalized, options, hook)
}

#[doc(hidden)]
pub fn apply_with_options_with_hook(
    repo: &LocalRepository,
    message: &str,
    options: CommitOptions<'_>,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<CommitOutcome> {
    let normalized = normalize_message(message)?;
    apply_normalized_with_hook(repo, normalized, options, hook)
}

#[allow(clippy::too_many_lines)]
fn apply_normalized_with_hook(
    repo: &LocalRepository,
    mut normalized_message: BString,
    options: CommitOptions<'_>,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<CommitOutcome> {
    let store = RecoveryStore::open(repo.git_dir())?.with_format(repo.object_format());
    let lock = store.try_lock()?;
    if store.has_pending()? {
        return Err(Error::UnsupportedRepository(
            "a pending transaction exists; reconcile or inspect it with `recover` first".to_owned(),
        ));
    }

    check_commit_config_and_hooks(repo, options.hooks)?;
    let now = gix::date::Time::now_local_or_utc();
    let author = resolve_signature(
        repo,
        "author",
        "GIT_AUTHOR_NAME",
        "GIT_AUTHOR_EMAIL",
        "GIT_AUTHOR_DATE",
        now,
    )?;
    let committer = resolve_signature(
        repo,
        "committer",
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
        "GIT_COMMITTER_DATE",
        now,
    )?;

    repo.import_external_changes_locked(&store, &lock)?;
    if let Some(hook_message) = hooks::run_commit_hooks(
        repo,
        &store,
        &lock,
        normalized_message.as_slice(),
        options.hooks,
    )? {
        normalized_message = hook_message;
    }

    let expected_head = store.head()?;
    let policy = store.policy()?;
    let (live_view_id, live_view) = repo.capture_live_view_readonly(policy)?;
    let live_index = decode_view_index_readonly(repo.git_dir(), &live_view)?;

    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let parent = resolve_parent_commit(repo, &mut reader, live_view.head.as_slice())?;

    let mut generated = build_trees_from_index(live_index.as_ref(), repo.object_format())?;
    let root_tree_oid = generated.last().expect("root tree is always produced").0;
    ensure_commit_has_changes(parent, root_tree_oid, live_index.as_ref())?;

    let mut commit = Commit {
        tree: root_tree_oid,
        parents: parent.map(|(oid, _)| oid).into_iter().collect(),
        author,
        committer: committer.clone(),
        extra_headers: Vec::new(),
        message: normalized_message.clone(),
    };
    // The signature covers the unsigned commit bytes and is added as a `gpgsig` header after
    // the committer (and after any other headers, such as `encoding`), exactly like Git.
    let unsigned = commit.serialize();
    let choice = signing::resolve_commit_signing(repo, options.sign);
    if choice != signing::SigningChoice::Unsigned {
        let signature = signing::sign_payload(repo, &unsigned, &choice, &committer, "commit")?;
        commit
            .extra_headers
            .push((BString::from("gpgsig"), signature));
    }
    let commit_raw = RawObject {
        kind: ObjectKind::Commit,
        data: commit.serialize(),
    };
    let commit_oid = commit_raw.id_in(repo.object_format());
    generated.push((commit_oid, commit_raw));

    let head_plan = crate::reset::plan_head_update(&live_view, commit_oid)?;
    let known_cas = known_cas_for_view(&live_view);
    let (pending_objects, mut actions) =
        persist_pending_objects(&store, &mut reader, &known_cas, generated)?;

    let head_ref = crate::refs::view_head_target_ref(&live_view)?;
    let old_oid = parent.map_or_else(|| reflog::zero_oid_in(repo.object_format()), |(oid, _)| oid);
    let subject = reflog::subject(normalized_message.as_slice());
    let mut reflog_message = BString::from(if parent.is_some() {
        b"commit: ".to_vec()
    } else {
        b"commit (initial): ".to_vec()
    });
    reflog_message.extend_from_slice(subject.as_slice());
    actions.extend(reflog::commit_actions(
        repo,
        head_ref.as_deref().map(Vec::as_slice),
        old_oid,
        commit_oid,
        reflog_message.as_slice(),
        &committer,
    )?);
    actions.extend(head_plan.actions);
    ensure_no_foreign_locks(&repo.meta_root()?, &actions)?;

    let target_view_id = persist_commit_view(
        &store,
        &objects,
        &known_cas,
        &live_view,
        live_index.as_ref(),
        head_plan.head,
        head_plan.refs,
        &pending_objects,
    )?;

    let plan = MutationPlan {
        expected_head,
        before_view: live_view_id,
        target_view: target_view_id,
        command: BString::from("commit"),
        changes: MutationPlan::changes_for_actions(&actions),
        actions,
    };
    let operation_id = transaction::run_locked_with_hook(repo, &store, &lock, &plan, hook)?;
    drop(lock);
    let warnings = if options.hooks.enabled() {
        hooks::run_post_hook(repo, "post-commit", &[], true)?
            .into_iter()
            .collect()
    } else {
        Vec::new()
    };
    Ok(CommitOutcome {
        operation_id,
        commit_oid,
        tree_oid: root_tree_oid,
        after_view: target_view_id,
        warnings,
    })
}

fn ensure_commit_has_changes(
    parent: Option<(GitOid, GitOid)>,
    root_tree_oid: GitOid,
    live_index: Option<&gix::index::State>,
) -> Result<()> {
    match parent {
        None => {
            if live_index.is_none_or(|state| state.entries().is_empty()) {
                return Err(Error::UnsupportedRepository(
                    "nothing to commit (initial commit requires at least one staged file)"
                        .to_owned(),
                ));
            }
        }
        Some((_, parent_tree)) if parent_tree == root_tree_oid => {
            return Err(Error::UnsupportedRepository(
                "nothing to commit; staged tree matches HEAD".to_owned(),
            ));
        }
        Some(_) => {}
    }
    Ok(())
}

pub(crate) type PendingObjectMap = BTreeMap<GitOid, (RawObject, ContentId)>;

pub(crate) fn persist_pending_objects(
    store: &RecoveryStore,
    reader: &mut BoundedReader,
    known_cas: &BTreeSet<ContentId>,
    generated: Vec<(GitOid, RawObject)>,
) -> Result<(PendingObjectMap, Vec<Action>)> {
    let mut pending_objects = BTreeMap::new();
    let mut actions = Vec::new();
    for (oid, raw) in generated {
        let content = retention::persist_cas_with_known(store, &raw.canonical_bytes(), known_cas)?;
        let already_present = match reader.read_physical(oid) {
            Ok(_) => true,
            Err(Error::ObjectNotFound(_)) => false,
            Err(error) => return Err(error),
        };
        if !already_present && !pending_objects.contains_key(&oid) {
            actions.push(Action::RehydrateObject { oid, content });
        }
        pending_objects.entry(oid).or_insert((raw, content));
    }
    Ok((pending_objects, actions))
}

pub(crate) fn normalize_message(message: &str) -> Result<BString> {
    if message.contains('\0') {
        return Err(Error::UnsupportedRepository(
            "commit message cannot contain NUL bytes".to_owned(),
        ));
    }
    if message.trim().is_empty() {
        return Err(Error::UnsupportedRepository(
            "aborting commit due to empty commit message".to_owned(),
        ));
    }
    Ok(finish_message(message.as_bytes()))
}

/// Normalize raw message bytes read back from `.git/COMMIT_EDITMSG`.
pub(crate) fn normalize_message_bytes(bytes: &[u8]) -> Result<BString> {
    if bytes.contains(&0) {
        return Err(Error::UnsupportedRepository(
            "commit message cannot contain NUL bytes".to_owned(),
        ));
    }
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Err(Error::UnsupportedRepository(
            "aborting commit due to empty commit message".to_owned(),
        ));
    }
    Ok(finish_message(bytes))
}

/// Validate already-cleaned commit message bytes without changing them.
///
/// Unlike [`normalize_message_bytes`] this does not add a trailing newline, which keeps
/// `--cleanup=verbatim` byte-identical to Git.
pub(crate) fn validate_message_bytes(bytes: &[u8]) -> Result<BString> {
    if bytes.contains(&0) {
        return Err(Error::UnsupportedRepository(
            "commit message cannot contain NUL bytes".to_owned(),
        ));
    }
    if bytes.is_empty() {
        return Err(Error::UnsupportedRepository(
            "Aborting commit due to empty commit message.".to_owned(),
        ));
    }
    Ok(BString::from(bytes))
}

/// How `--cleanup` transforms a commit or tag message, following Git's modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanupMode {
    /// Remove comment lines, trailing whitespace, and leading/trailing blank lines.
    Strip,
    /// Remove trailing whitespace and leading/trailing blank lines but keep comment lines.
    Whitespace,
    /// Keep the message bytes exactly as written.
    Verbatim,
    /// Like `Whitespace`, truncated at Git's scissors line.
    Scissors,
}

impl CleanupMode {
    /// Parse a `--cleanup=<mode>` value.
    ///
    /// # Errors
    ///
    /// Returns an error for an unknown mode.
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "strip" => Ok(Self::Strip),
            "whitespace" => Ok(Self::Whitespace),
            "verbatim" => Ok(Self::Verbatim),
            "scissors" => Ok(Self::Scissors),
            other => Err(Error::UnsupportedRepository(format!(
                "unknown cleanup mode {other:?}; expected strip, whitespace, verbatim, or scissors"
            ))),
        }
    }
}

/// The comment prefix from `core.commentChar` (`auto` resolves to `#`).
///
/// # Errors
///
/// Returns an error if repository configuration cannot be read.
pub fn comment_prefix(repo: &LocalRepository) -> Result<BString> {
    commit_comment_prefix(repo, b"")
}

/// Clean message bytes exactly like Git's `strbuf_stripspace` plus scissors handling.
#[must_use]
pub fn cleanup_message(bytes: &[u8], mode: CleanupMode, comment_prefix: &[u8]) -> BString {
    match mode {
        CleanupMode::Verbatim => BString::from(bytes),
        CleanupMode::Strip => BString::from(stripspace(bytes, Some(comment_prefix))),
        CleanupMode::Whitespace => BString::from(stripspace(bytes, None)),
        CleanupMode::Scissors => {
            let cut = scissors_prefix(comment_prefix);
            let truncated = match find_line(bytes, &cut) {
                Some(offset) => &bytes[..offset],
                None => bytes,
            };
            BString::from(stripspace(truncated, None))
        }
    }
}

fn scissors_prefix(comment_prefix: &[u8]) -> Vec<u8> {
    let mut prefix = comment_prefix.to_vec();
    prefix.extend_from_slice(b" ------------------------ >8 ------------------------\n");
    prefix
}

fn find_line(bytes: &[u8], line: &[u8]) -> Option<usize> {
    let mut offset = 0;
    while offset < bytes.len() {
        let end = bytes[offset..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(bytes.len(), |position| offset + position + 1);
        if &bytes[offset..end] == line {
            return Some(offset);
        }
        offset = end;
    }
    None
}

fn stripspace(bytes: &[u8], comment_prefix: Option<&[u8]>) -> Vec<u8> {
    let comment_prefix = comment_prefix.filter(|prefix| !prefix.is_empty());
    let mut out = Vec::with_capacity(bytes.len() + 1);
    let mut empties = 0usize;
    let mut offset = 0;
    while offset < bytes.len() {
        let end = bytes[offset..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(bytes.len(), |position| offset + position + 1);
        let line = &bytes[offset..end];
        offset = end;
        if comment_prefix.is_some_and(|prefix| line.starts_with(prefix)) {
            continue;
        }
        let mut len = line.len();
        while len > 0 && line[len - 1].is_ascii_whitespace() {
            len -= 1;
        }
        if len > 0 {
            if empties > 0 && !out.is_empty() {
                out.push(b'\n');
            }
            empties = 0;
            out.extend_from_slice(&line[..len]);
            out.push(b'\n');
        } else {
            empties += 1;
        }
    }
    out
}

/// Prepare a commit message from explicit input, an optional editor, and a cleanup mode.
///
/// `initial` is `Some` for `-m`/`-F`/`-C`/`--amend` input and `None` when the message should
/// start from `commit.template` (only read when the editor opens). Explicit input already ends
/// the way the caller wants it recorded (`-m` appends a newline, `-F` does not); when an editor
/// is opened it is completed to a line and followed by Git's comment template. The cleanup mode
/// comes from `cleanup`, then `commit.cleanup`, then Git's default (`strip` when editing and
/// `whitespace` otherwise). `scissors` only truncates a message that is edited.
///
/// # Errors
///
/// Returns an error if the template or message file cannot be written, editor resolution or
/// execution fails, or the final message is empty or contains NUL.
pub fn prepare_commit_message(
    repo: &LocalRepository,
    initial: Option<&[u8]>,
    amend: bool,
    open_editor: bool,
    cleanup: Option<CleanupMode>,
) -> Result<BString> {
    prepare_commit_message_with_env(
        repo,
        initial,
        amend,
        open_editor,
        cleanup,
        &EditorEnv::from_process(),
    )
}

/// [`prepare_commit_message`] with an explicit editor environment.
///
/// # Errors
///
/// Returns the same errors as [`prepare_commit_message`].
pub fn prepare_commit_message_with_env(
    repo: &LocalRepository,
    initial: Option<&[u8]>,
    amend: bool,
    open_editor: bool,
    cleanup: Option<CleanupMode>,
    env: &EditorEnv,
) -> Result<BString> {
    let (initial, from_template) = match initial {
        Some(bytes) => (bytes.to_vec(), false),
        None if open_editor && !amend => match read_commit_template(repo)? {
            Some(bytes) => (bytes, true),
            None => (Vec::new(), false),
        },
        None => (Vec::new(), false),
    };
    // Git picks the auto comment character from the initial message only, before the status
    // comments are appended, so it is stable against template text that starts with '#'.
    let prefix = commit_comment_prefix(repo, &initial)?;
    let mut mode = match cleanup {
        Some(mode) => mode,
        None => configured_cleanup(repo)?.unwrap_or_else(|| default_cleanup(open_editor)),
    };
    if mode == CleanupMode::Scissors && !open_editor {
        mode = CleanupMode::Whitespace;
    }
    let untouched = from_template.then(|| cleanup_message(&initial, mode, prefix.as_slice()));
    let raw = if open_editor {
        let template = build_commit_template(
            repo,
            &initial,
            amend,
            !from_template,
            prefix.as_slice(),
            mode,
        )?;
        editor::write_and_edit(repo, b"COMMIT_EDITMSG", &template, env)?;
        read_message_file(repo, b"COMMIT_EDITMSG")?
    } else {
        initial
    };
    let cleaned = cleanup_message(&raw, mode, prefix.as_slice());
    if untouched.is_some_and(|template| !template.is_empty() && template == cleaned) {
        return Err(Error::UnsupportedRepository(
            "Aborting commit; you did not edit the message.".to_owned(),
        ));
    }
    validate_message_bytes(cleaned.as_slice())
}

const fn default_cleanup(open_editor: bool) -> CleanupMode {
    if open_editor {
        CleanupMode::Strip
    } else {
        CleanupMode::Whitespace
    }
}

fn configured_cleanup(repo: &LocalRepository) -> Result<Option<CleanupMode>> {
    let Some(value) = repo.inner.config_snapshot().string("commit.cleanup") else {
        return Ok(None);
    };
    let value = value.as_bytes();
    match value {
        b"strip" => Ok(Some(CleanupMode::Strip)),
        b"whitespace" => Ok(Some(CleanupMode::Whitespace)),
        b"verbatim" => Ok(Some(CleanupMode::Verbatim)),
        b"scissors" => Ok(Some(CleanupMode::Scissors)),
        b"default" => Ok(None),
        other => Err(Error::UnsupportedRepository(format!(
            "Invalid cleanup mode {}",
            BStr::new(other).to_str_lossy()
        ))),
    }
}

fn read_commit_template(repo: &LocalRepository) -> Result<Option<Vec<u8>>> {
    // Read as a path so `~/` expands; Git resolves a relative template from the worktree root.
    let Some(path) = repo
        .inner
        .config_snapshot()
        .trusted_path("commit.template")
        .transpose()
        .map_err(|error| {
            Error::UnsupportedRepository(format!("invalid commit.template: {error}"))
        })?
    else {
        return Ok(None);
    };
    let path = repo.workdir().join(path);
    let bytes = std::fs::read(&path).map_err(|error| {
        Error::UnsupportedRepository(format!("could not read '{}': {error}", path.display()))
    })?;
    Ok(Some(bytes))
}

fn commit_comment_prefix(repo: &LocalRepository, message: &[u8]) -> Result<BString> {
    let config = repo.inner.config_snapshot();
    match config.string("core.commentChar") {
        None => Ok(BString::from("#")),
        Some(value) if value.eq_ignore_ascii_case(b"auto") => auto_comment_prefix(message),
        Some(value) => Ok(BString::from(value.as_bytes())),
    }
}

fn auto_comment_prefix(message: &[u8]) -> Result<BString> {
    for candidate in b"#;@!$%^&|:" {
        let used = message.iter().enumerate().any(|(index, &byte)| {
            byte == *candidate && (index == 0 || matches!(message[index - 1], b'\n' | b'\r'))
        });
        if !used {
            return Ok(BString::from(vec![*candidate]));
        }
    }
    Err(Error::UnsupportedRepository(
        "unable to select a comment character that is not used in the current commit message"
            .to_owned(),
    ))
}

fn read_message_file(repo: &LocalRepository, name: &[u8]) -> Result<Vec<u8>> {
    repo.meta_root()?
        .read_file_raw(name, MAX_CAS_BYTES as u64)?
        .ok_or_else(|| Error::Io(std::io::Error::other("editor message file disappeared")))
}

#[allow(clippy::too_many_lines)]
fn build_commit_template(
    repo: &LocalRepository,
    initial: &[u8],
    amend: bool,
    complete_line: bool,
    prefix: &[u8],
    cleanup: CleanupMode,
) -> Result<Vec<u8>> {
    let view = repo.live_ref_view()?;
    let head_raw = view.head.clone();
    let trimmed = trim_newline(&head_raw);
    let (branch, head_oid) = if let Some(target) = trimmed.strip_prefix(b"ref: ") {
        let (name, oid) = crate::refs::resolve_view_ref(&view, target)?;
        let short = name
            .as_slice()
            .strip_prefix(b"refs/heads/")
            .unwrap_or(name.as_slice());
        (Some(BString::from(short)), oid)
    } else {
        (None, Some(GitOid::from_hex(trimmed)?))
    };

    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let head_commit = match head_oid {
        Some(oid) => {
            let object = reader.read(oid)?;
            if object.kind != ObjectKind::Commit {
                return Err(Error::CorruptObject(format!(
                    "HEAD object {oid} is {}, expected commit",
                    object.kind
                )));
            }
            Some(Commit::parse(&object.data)?)
        }
        None => None,
    };
    let baseline_tree = match &head_commit {
        Some(commit) if !amend => Some(commit.tree),
        Some(commit) => match commit.parents.first() {
            Some(parent) => {
                let object = reader.read(*parent)?;
                if object.kind != ObjectKind::Commit {
                    return Err(Error::CorruptObject(format!(
                        "parent {parent} is {}, expected commit",
                        object.kind
                    )));
                }
                Some(Commit::parse(&object.data)?.tree)
            }
            None => None,
        },
        None if amend => {
            return Err(Error::UnsupportedRepository(
                "nothing to amend (unborn HEAD)".to_owned(),
            ));
        }
        None => None,
    };

    let index = read_template_index(repo)?;
    let entries = staged_status_entries(
        &mut reader,
        baseline_tree,
        index.as_ref(),
        repo.object_format(),
    )?;

    let mut out = Vec::new();
    out.extend_from_slice(initial);
    // Git writes a template file verbatim and then its own separator newline, so a template that
    // lacks a final newline keeps one newline before the comments instead of gaining a blank line.
    if complete_line && !out.is_empty() && !out.ends_with(b"\n") {
        out.push(b'\n');
    }
    out.push(b'\n');
    if cleanup == CleanupMode::Scissors {
        // Git replaces the usual help block with a cut line before the status section, so the
        // cleanup pass truncates every status comment while preserving edits above the line.
        push_comment_text(
            &mut out,
            prefix,
            b"------------------------ >8 ------------------------\n",
        );
        push_comment_text(
            &mut out,
            prefix,
            b"Do not modify or remove the line above.\n",
        );
        push_comment_text(&mut out, prefix, b"Everything below it will be ignored.\n");
        push_comment_blank(&mut out, prefix);
    } else {
        push_comment_text(
            &mut out,
            prefix,
            b"Please enter the commit message for your changes. Lines starting\n",
        );
        let mut ignored = Vec::from(b"with '".as_slice());
        ignored.extend_from_slice(prefix);
        ignored.extend_from_slice(b"' will be ignored, and an empty message aborts the commit.\n");
        push_comment_text(&mut out, prefix, &ignored);
        push_comment_blank(&mut out, prefix);
    }

    if amend {
        let commit = head_commit.as_ref().ok_or_else(|| {
            Error::UnsupportedRepository("nothing to amend (unborn HEAD)".to_owned())
        })?;
        if current_identity_differs(repo, &commit.author) {
            let mut line = Vec::from(b"Author:    ".as_slice());
            line.extend_from_slice(commit.author.name.as_slice());
            line.extend_from_slice(b" <");
            line.extend_from_slice(commit.author.email.as_slice());
            line.extend_from_slice(b">\n");
            push_comment_text(&mut out, prefix, &line);
        }
        let time = gix::date::Time::new(
            commit.author.timestamp,
            i32::from(commit.author.timezone_offset_minutes) * 60,
        );
        let date = time
            .format(gix::date::time::format::DEFAULT)
            .unwrap_or_else(|_| commit.author.timestamp.to_string());
        let line = format!("Date:      {date}\n");
        push_comment_text(&mut out, prefix, line.as_bytes());
        push_comment_blank(&mut out, prefix);
    }

    if let Some(branch) = &branch {
        let mut line = Vec::from(b"On branch ".as_slice());
        line.extend_from_slice(branch.as_slice());
        line.push(b'\n');
        push_comment_text(&mut out, prefix, &line);
    } else if let Some(oid) = head_oid {
        let mut line = Vec::from(b"HEAD detached at ".as_slice());
        line.extend_from_slice(&oid.to_hex().as_bytes()[..7]);
        line.push(b'\n');
        push_comment_text(&mut out, prefix, &line);
    }

    if baseline_tree.is_none() {
        push_comment_blank(&mut out, prefix);
        push_comment_text(&mut out, prefix, b"Initial commit\n");
    }
    if !entries.is_empty() {
        push_comment_blank(&mut out, prefix);
        push_comment_text(&mut out, prefix, b"Changes to be committed:\n");
        for entry in entries {
            out.extend_from_slice(prefix);
            out.push(b'\t');
            out.extend_from_slice(entry.as_slice());
            out.push(b'\n');
        }
        push_comment_blank(&mut out, prefix);
    }
    Ok(out)
}

fn push_comment_blank(out: &mut Vec<u8>, prefix: &[u8]) {
    out.extend_from_slice(prefix);
    out.push(b'\n');
}

fn push_comment_text(out: &mut Vec<u8>, prefix: &[u8], text: &[u8]) {
    for line in text.split_inclusive(|byte| *byte == b'\n') {
        out.extend_from_slice(prefix);
        if !line.is_empty() && line[0] != b'\n' && line[0] != b'\t' {
            out.push(b' ');
        }
        out.extend_from_slice(line);
        if !line.ends_with(b"\n") {
            out.push(b'\n');
        }
    }
}

fn current_identity_differs(repo: &LocalRepository, author: &Signature) -> bool {
    let config = repo.inner.config_snapshot();
    let name = std::env::var_os("GIT_COMMITTER_NAME").map_or_else(
        || {
            config
                .string("user.name")
                .map(|value| BString::from(value.as_bytes()))
        },
        |value| Some(BString::from(value.as_bytes())),
    );
    let email = std::env::var_os("GIT_COMMITTER_EMAIL").map_or_else(
        || {
            config
                .string("user.email")
                .map(|value| BString::from(value.as_bytes()))
        },
        |value| Some(BString::from(value.as_bytes())),
    );
    name.is_none_or(|name| {
        trim_ascii_whitespace(name.as_slice()) != trim_ascii_whitespace(author.name.as_slice())
    }) || email.is_none_or(|email| {
        trim_ascii_whitespace(email.as_slice()) != trim_ascii_whitespace(author.email.as_slice())
    })
}

fn read_template_index(repo: &LocalRepository) -> Result<Option<gix::index::State>> {
    let Some(bytes) = repo
        .meta_root()?
        .read_file_raw(b"index", MAX_CAS_BYTES as u64)?
    else {
        return Ok(None);
    };
    let index = decode_index_in(&bytes, repo.object_format())?;
    Ok(Some(crate::repository::expand_index_from_git_dir(
        repo.git_dir(),
        &index,
    )?))
}

fn staged_status_entries(
    reader: &mut BoundedReader,
    baseline_tree: Option<GitOid>,
    index: Option<&gix::index::State>,
    format: ObjectFormat,
) -> Result<Vec<BString>> {
    let mut baseline = BTreeMap::<BString, (TreeMode, GitOid)>::new();
    if let Some(tree) = baseline_tree {
        flatten_tree(reader, tree, b"", &mut baseline)?;
    }
    let mut staged = BTreeMap::<BString, (TreeMode, GitOid)>::new();
    if let Some(index) = index {
        for entry in index.entries() {
            let path = entry.path(index);
            let mode = tree_mode_for_index(entry.mode)?;
            let oid = GitOid::from_raw(entry.id.as_slice(), format)?;
            staged.insert(BString::from(path.as_bytes()), (mode, oid));
        }
    }

    let mut statuses = BTreeMap::<BString, &'static str>::new();
    for (path, (mode, oid)) in &staged {
        let label = match baseline.get(path) {
            None => "new file:   ",
            Some((base_mode, base_oid)) => {
                if base_oid == oid && base_mode == mode {
                    continue;
                }
                if mode_kind(*base_mode) == mode_kind(*mode) {
                    "modified:   "
                } else {
                    "typechange: "
                }
            }
        };
        statuses.insert(path.clone(), label);
    }
    for path in baseline.keys() {
        if !staged.contains_key(path) {
            statuses.insert(path.clone(), "deleted:    ");
        }
    }
    Ok(statuses
        .into_iter()
        .map(|(path, label)| {
            let mut line = Vec::from(label.as_bytes());
            crate::status::quote_c_style(path.as_slice(), &mut line);
            BString::from(line)
        })
        .collect())
}

fn flatten_tree(
    reader: &mut BoundedReader,
    tree: GitOid,
    prefix: &[u8],
    out: &mut BTreeMap<BString, (TreeMode, GitOid)>,
) -> Result<()> {
    let object = reader.read(tree)?;
    if object.kind != ObjectKind::Tree {
        return Err(Error::CorruptObject(format!(
            "object {tree} is {}, expected tree",
            object.kind
        )));
    }
    for entry in Tree::parse(&object.data)?.entries {
        let mut path = prefix.to_vec();
        if !path.is_empty() {
            path.push(b'/');
        }
        path.extend_from_slice(entry.name.as_slice());
        if entry.mode == TreeMode::Directory {
            flatten_tree(reader, entry.oid, &path, out)?;
        } else {
            out.insert(BString::from(path), (entry.mode, entry.oid));
        }
    }
    Ok(())
}

fn mode_kind(mode: TreeMode) -> u8 {
    match mode {
        TreeMode::File | TreeMode::Executable => 0,
        TreeMode::Symlink => 1,
        TreeMode::Gitlink => 2,
        TreeMode::Directory => 3,
    }
}

fn tree_mode_for_index(mode: Mode) -> Result<TreeMode> {
    match mode {
        Mode::FILE => Ok(TreeMode::File),
        Mode::FILE_EXECUTABLE => Ok(TreeMode::Executable),
        Mode::SYMLINK => Ok(TreeMode::Symlink),
        Mode::COMMIT => Ok(TreeMode::Gitlink),
        _ => Err(Error::UnsupportedRepository(format!(
            "unsupported staged entry mode {mode:?}"
        ))),
    }
}

fn finish_message(bytes: &[u8]) -> BString {
    let mut out = Vec::with_capacity(bytes.len() + 1);
    out.extend_from_slice(bytes);
    if !bytes.ends_with(b"\n") {
        out.push(b'\n');
    }
    BString::from(out)
}

pub(crate) fn check_commit_encoding(config: &gix::config::Snapshot<'_>) -> Result<()> {
    if let Some(encoding) = config.string("i18n.commitEncoding")
        && !encoding.eq_ignore_ascii_case(b"utf-8")
        && !encoding.eq_ignore_ascii_case(b"utf8")
    {
        return Err(Error::UnsupportedRepository(format!(
            "unsupported `i18n.commitEncoding` value {:?}",
            encoding.to_str_lossy()
        )));
    }
    Ok(())
}

pub(crate) fn check_commit_config_and_hooks(
    repo: &LocalRepository,
    options: HookOptions,
) -> Result<()> {
    let config = repo.inner.config_snapshot();
    check_commit_encoding(&config)?;
    hooks::ensure_commit_hooks_permitted(repo, options)
}

pub(crate) fn resolve_signature(
    repo: &LocalRepository,
    role: &str,
    name_env: &str,
    email_env: &str,
    date_env: &str,
    default_time: gix::date::Time,
) -> Result<Signature> {
    let config = repo.inner.config_snapshot();
    let name = resolve_identity_part(
        role,
        "name",
        name_env,
        config.string("user.name").as_deref(),
    )?;
    let email = resolve_identity_part(
        role,
        "email",
        email_env,
        config.string("user.email").as_deref(),
    )?;
    let (timestamp, timezone_offset_minutes) = resolve_signature_time(date_env, default_time)?;
    Ok(Signature {
        name,
        email,
        timestamp,
        timezone_offset_minutes,
    })
}

fn resolve_identity_part(
    role: &str,
    field: &str,
    env_name: &str,
    config_val: Option<&BStr>,
) -> Result<BString> {
    let raw = if let Some(env) = std::env::var_os(env_name)
        && !env.is_empty()
    {
        BString::from(env.as_bytes())
    } else if let Some(cfg) = config_val {
        BString::from(cfg.as_bytes())
    } else {
        return Err(Error::UnsupportedRepository(format!(
            "{role} {field} is not configured; set Git `user.{field}` or `{env_name}`"
        )));
    };
    let trimmed = trim_ascii_whitespace(raw.as_slice());
    if trimmed.is_empty() {
        return Err(Error::UnsupportedRepository(format!(
            "{role} {field} cannot be blank"
        )));
    }
    if trimmed
        .iter()
        .any(|&byte| matches!(byte, b'<' | b'>' | b'\n' | b'\r' | 0))
    {
        return Err(Error::UnsupportedRepository(format!(
            "{role} {field} contains forbidden header characters"
        )));
    }
    Ok(BString::from(trimmed))
}

fn trim_ascii_whitespace(mut bytes: &[u8]) -> &[u8] {
    while bytes.first().is_some_and(u8::is_ascii_whitespace) {
        bytes = &bytes[1..];
    }
    while bytes.last().is_some_and(u8::is_ascii_whitespace) {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

fn resolve_signature_time(env_name: &str, default_time: gix::date::Time) -> Result<(i64, i16)> {
    let time = if let Some(raw) = std::env::var_os(env_name)
        && !raw.is_empty()
    {
        let text = raw.to_str().ok_or_else(|| {
            Error::UnsupportedRepository(format!("{env_name} must be valid UTF-8"))
        })?;
        gix::date::parse(text, Some(SystemTime::now())).map_err(|error| {
            Error::UnsupportedRepository(format!("invalid {env_name} value {text:?}: {error}"))
        })?
    } else {
        default_time
    };
    let offset_minutes = offset_seconds_to_minutes(time.offset)?;
    Ok((time.seconds, offset_minutes))
}

fn offset_seconds_to_minutes(offset_seconds: i32) -> Result<i16> {
    if offset_seconds % 60 != 0 {
        return Err(Error::UnsupportedRepository(format!(
            "timezone offset {offset_seconds}s is not a whole number of minutes"
        )));
    }
    let minutes = i16::try_from(offset_seconds / 60)
        .map_err(|_| Error::UnsupportedRepository("timezone offset out of range".to_owned()))?;
    if minutes.abs() > 23 * 60 + 59 {
        return Err(Error::UnsupportedRepository(format!(
            "timezone offset {minutes}m is out of range"
        )));
    }
    Ok(minutes)
}

fn resolve_parent_commit(
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    raw_head: &[u8],
) -> Result<Option<(GitOid, GitOid)>> {
    let trimmed = trim_newline(raw_head);
    let parent_oid = if let Some(target_ref) = trimmed.strip_prefix(b"ref: ") {
        let view = repo.live_ref_view()?;
        let (_, oid) = crate::refs::resolve_view_ref(&view, target_ref)?;
        let Some(oid) = oid else {
            return Ok(None);
        };
        oid
    } else {
        GitOid::from_hex(trimmed)?
    };
    let object = reader.read(parent_oid)?;
    if object.kind != ObjectKind::Commit {
        return Err(Error::CorruptObject(format!(
            "HEAD object {parent_oid} is {}, expected commit",
            object.kind
        )));
    }
    let parent_commit = Commit::parse(&object.data)?;
    Ok(Some((parent_oid, parent_commit.tree)))
}

#[derive(Default)]
struct TreeNode {
    files: BTreeMap<BString, (TreeMode, GitOid)>,
    dirs: BTreeMap<BString, TreeNode>,
}

impl TreeNode {
    fn insert(
        &mut self,
        dirs: &[&[u8]],
        leaf: &[u8],
        mode: TreeMode,
        oid: GitOid,
        full_path: &[u8],
    ) -> Result<()> {
        if let Some((head, tail)) = dirs.split_first() {
            let name = BString::from(*head);
            if self.files.contains_key(&name) {
                return Err(Error::UnsupportedRepository(format!(
                    "file/directory conflict in index at {}",
                    escape_path_bytes(full_path)
                )));
            }
            return self
                .dirs
                .entry(name)
                .or_default()
                .insert(tail, leaf, mode, oid, full_path);
        }
        let name = BString::from(leaf);
        if self.dirs.contains_key(&name) || self.files.contains_key(&name) {
            return Err(Error::UnsupportedRepository(format!(
                "conflicting index path {}",
                escape_path_bytes(full_path)
            )));
        }
        self.files.insert(name, (mode, oid));
        Ok(())
    }

    fn serialize_bottom_up(
        self,
        out: &mut Vec<(GitOid, RawObject)>,
        format: ObjectFormat,
    ) -> GitOid {
        let mut entries = Vec::with_capacity(self.files.len() + self.dirs.len());
        for (name, (mode, oid)) in self.files {
            entries.push(TreeEntry { mode, name, oid });
        }
        for (name, child) in self.dirs {
            let child_oid = child.serialize_bottom_up(out, format);
            entries.push(TreeEntry {
                mode: TreeMode::Directory,
                name,
                oid: child_oid,
            });
        }
        entries.sort_by(cmp_tree_entries);
        let raw = RawObject {
            kind: ObjectKind::Tree,
            data: Tree { entries }.serialize(),
        };
        let oid = raw.id_in(format);
        out.push((oid, raw));
        oid
    }
}

fn cmp_tree_entries(left: &TreeEntry, right: &TreeEntry) -> std::cmp::Ordering {
    let l = left.name.as_slice();
    let r = right.name.as_slice();
    let common = l.len().min(r.len());
    match l[..common].cmp(&r[..common]) {
        std::cmp::Ordering::Equal => {
            let l_ext = if l.len() > common {
                Some(l[common])
            } else if left.mode == TreeMode::Directory {
                Some(b'/')
            } else {
                None
            };
            let r_ext = if r.len() > common {
                Some(r[common])
            } else if right.mode == TreeMode::Directory {
                Some(b'/')
            } else {
                None
            };
            match (l_ext, r_ext) {
                (None, None) => std::cmp::Ordering::Equal,
                (None, Some(_)) => std::cmp::Ordering::Less,
                (Some(_), None) => std::cmp::Ordering::Greater,
                (Some(a), Some(b)) => a.cmp(&b),
            }
        }
        ordering => ordering,
    }
}

pub(crate) fn build_trees_from_index(
    index: Option<&gix::index::State>,
    format: ObjectFormat,
) -> Result<Vec<(GitOid, RawObject)>> {
    let mut root = TreeNode::default();
    if let Some(index) = index {
        validate_index(index)?;
        if index.resolve_undo().is_some() {
            return Err(Error::UnsupportedRepository(
                "indexes with resolve-undo (REUC) records are not supported".to_owned(),
            ));
        }
        for entry in index.entries() {
            let path = entry.path(index);
            if entry.flags.contains(Flags::INTENT_TO_ADD) {
                return Err(Error::UnsupportedRepository(format!(
                    "cannot commit intent-to-add entry {}; stage or unstage it first",
                    escape_path_bytes(path.as_bytes())
                )));
            }
            let mode = tree_mode_for_index(entry.mode).map_err(|_| {
                Error::UnsupportedRepository(format!(
                    "unsupported staged entry mode {:?} for {}",
                    entry.mode,
                    escape_path_bytes(path.as_bytes())
                ))
            })?;
            let oid = GitOid::from_raw(entry.id.as_slice(), format)?;
            let (dirs, leaf) = checked_split(path.as_bytes())?;
            root.insert(&dirs, leaf, mode, oid, path.as_bytes())?;
        }
    }
    let mut generated = Vec::new();
    root.serialize_bottom_up(&mut generated, format);
    Ok(generated)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn persist_commit_view(
    store: &RecoveryStore,
    objects: &ObjectStore,
    known_cas: &BTreeSet<ContentId>,
    live_view: &View,
    live_index: Option<&gix::index::State>,
    head: BString,
    refs: Vec<(BString, BString)>,
    pending_objects: &BTreeMap<GitOid, (RawObject, ContentId)>,
) -> Result<ContentId> {
    let roots = retention::roots(head.as_slice(), &refs, live_index, objects.object_format())?;
    let shallow_set: BTreeSet<GitOid> = live_view.shallow_oids.iter().copied().collect();
    crate::recovery::check_view_size_for_shallow(
        head.len(),
        &refs,
        live_view.index.is_some(),
        live_view.files.iter().map(|file| file.path.len()),
        roots.len(),
        objects.object_format(),
        live_view.ref_storage,
        live_view.shallow_oids.len(),
    )?;
    let retained_objects = retention::retain_roots_with_objects(
        store,
        objects,
        roots,
        &shallow_set,
        pending_objects,
        known_cas,
    )?;
    crate::recovery::check_view_size_for_shallow(
        head.len(),
        &refs,
        live_view.index.is_some(),
        live_view.files.iter().map(|file| file.path.len()),
        retained_objects.len(),
        objects.object_format(),
        live_view.ref_storage,
        live_view.shallow_oids.len(),
    )?;
    let view = View {
        head,
        refs,
        index: live_view.index,
        files: live_view.files.clone(),
        retained_objects,
        object_format: objects.object_format(),
        ref_storage: live_view.ref_storage,
        shallow_oids: live_view.shallow_oids.clone(),
        conflict_pseudo: Vec::new(),
    };
    store.put_view(&view)
}
