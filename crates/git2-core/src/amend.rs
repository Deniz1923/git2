//! Native `git2 commit --amend` built on the durable pending journal.
//!
//! Amending replaces the current `HEAD` commit with a new commit that keeps the original
//! parent list and author line, takes a fresh committer, and uses the current staged index
//! as its tree. The old commit and its tree stay reachable from the durable `before` view,
//! so `git2 undo` can restore them even after ordinary Git pruning.

use bstr::BString;

pub use crate::commit::CommitOptions;
use crate::commit::{
    CommitOutcome, build_trees_from_index, check_commit_config_and_hooks, normalize_message,
    persist_commit_view, persist_pending_objects, resolve_signature,
};
use crate::hooks;
use crate::object::{
    Commit, GitOid, ObjectFormat, ObjectKind, RawObject, Signature, hash_object_in,
};
use crate::paths::CheckedRoot;
use crate::recovery::{RecoveryStore, View};
use crate::reflog;
use crate::repository::{LocalRepository, known_cas_for_view};
use crate::reset::{plan_head_update, resolve_ref_chain, trim_newline};
use crate::restore::{decode_view_index_readonly, ensure_no_foreign_locks};
use crate::retention::MAX_OBJECT_BYTES;
use crate::signing::{self, SigningChoice};
use crate::store::{BoundedReader, ObjectStore};
use crate::transaction::{self, Failpoint};
use crate::{Error, Result};

/// Which message an amend should write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AmendMessage<'a> {
    /// Use exactly one `-m <message>` value, normalized like `commit -m`.
    Message(&'a str),
    /// Reuse the current commit's raw message bytes without an editor.
    NoEdit,
    /// Use raw message bytes read back from `.git/COMMIT_EDITMSG` after hooks.
    Bytes(&'a [u8]),
}

/// Replace the current `HEAD` commit with an amended commit from the staged index.
///
/// Signing follows repository configuration and client hooks stay refused unless the repository
/// opts in with `git2.runHooks = true`; use [`apply_with_options`] to override either policy.
///
/// # Errors
///
/// Returns an error if `HEAD` is unborn, the resulting tree would be empty relative to the first
/// parent, the repository activates an unopted-in commit hook, identity is missing, staged entries
/// are unsupported, a foreign lock exists, the signer fails, or durable execution fails. An
/// existing `gpgsig` header is dropped: a new one is added only when signing is requested.
pub fn apply(repo: &LocalRepository, message: AmendMessage<'_>) -> Result<CommitOutcome> {
    apply_with_options(repo, message, CommitOptions::for_repo(repo)?)
}

/// Amend the current commit with explicit signing and hook policies.
///
/// Hooks run before the commit is built, and the signature covers the final, hook-edited message.
/// Signing happens before any object, ref, index, or journal write.
///
/// # Errors
///
/// Returns the same precondition, hook, identity, signing, and durability errors as [`apply`].
pub fn apply_with_options(
    repo: &LocalRepository,
    message: AmendMessage<'_>,
    options: CommitOptions<'_>,
) -> Result<CommitOutcome> {
    apply_with_options_with_hook(repo, message, options, |_| Ok(()))
}

#[doc(hidden)]
#[allow(clippy::too_many_lines)]
pub fn apply_with_options_with_hook(
    repo: &LocalRepository,
    message: AmendMessage<'_>,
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
    let committer = resolve_signature(
        repo,
        "committer",
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
        "GIT_COMMITTER_DATE",
        now,
    )?;

    repo.import_external_changes_locked(&store, &lock)?;
    let mut final_message = None;
    if options.hooks.enabled() {
        let policy = store.policy()?;
        let initial = match message {
            AmendMessage::Message(text) => normalize_message(text)?,
            AmendMessage::NoEdit => {
                let (_, live_view) = repo.capture_live_view_readonly(policy)?;
                read_head_message(repo, &live_view)?
            }
            AmendMessage::Bytes(bytes) => BString::from(bytes),
        };
        final_message =
            hooks::run_commit_hooks(repo, &store, &lock, initial.as_slice(), options.hooks)?;
    }
    let effective_message = match &final_message {
        Some(bytes) => AmendMessage::Bytes(bytes.as_slice()),
        None => message,
    };

    let expected_head = store.head()?;
    let policy = store.policy()?;
    let (live_view_id, live_view) = repo.capture_live_view_readonly(policy)?;
    let live_index = decode_view_index_readonly(repo.git_dir(), &live_view)?;

    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let meta = repo.meta_root()?;
    let choice = signing::resolve_commit_signing(repo, options.sign);
    // The hook-edited message (when present) is the one signed and written; the original
    // `AmendMessage` only decides how the initial hook input was derived.
    let amended = build_amended_commit(
        repo,
        &meta,
        &mut reader,
        &live_view,
        live_index.as_ref(),
        &committer,
        effective_message,
        &choice,
    )?;
    let commit_oid = amended.commit_oid;
    let root_tree_oid = amended.tree_oid;

    let head_plan = plan_head_update(&live_view, commit_oid)?;
    let known_cas = known_cas_for_view(&live_view);
    let (pending_objects, mut actions) =
        persist_pending_objects(&store, &mut reader, &known_cas, amended.generated)?;

    let old_oid = reflog::head_oid(&live_view)?;
    let head_ref = crate::refs::view_head_target_ref(&live_view)?;
    let subject = reflog::subject(amended.message.as_slice());
    let mut reflog_message = BString::from(b"commit (amend): ".to_vec());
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

    let plan = transaction::MutationPlan {
        expected_head,
        before_view: live_view_id,
        target_view: target_view_id,
        command: BString::from("commit --amend"),
        changes: transaction::MutationPlan::changes_for_actions(&actions),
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

fn read_head_message(repo: &LocalRepository, live_view: &View) -> Result<BString> {
    let meta = repo.meta_root()?;
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let head_oid = resolve_head_commit(&meta, live_view.head.as_slice(), live_view.object_format)?;
    let object = reader.read(head_oid)?;
    if object.kind != ObjectKind::Commit {
        return Err(Error::CorruptObject(format!(
            "HEAD object {head_oid} is {}, expected commit",
            object.kind
        )));
    }
    Ok(Commit::parse(&object.data)?.message)
}

struct AmendedCommit {
    commit_oid: GitOid,
    tree_oid: GitOid,
    generated: Vec<(GitOid, RawObject)>,
    message: BString,
}

#[allow(clippy::too_many_arguments)]
fn build_amended_commit(
    repo: &LocalRepository,
    meta: &CheckedRoot,
    reader: &mut BoundedReader,
    live_view: &View,
    live_index: Option<&gix::index::State>,
    committer: &Signature,
    message: AmendMessage<'_>,
    choice: &SigningChoice,
) -> Result<AmendedCommit> {
    let head_oid = resolve_head_commit(meta, live_view.head.as_slice(), live_view.object_format)?;
    let head_object = reader.read(head_oid)?;
    if head_object.kind != ObjectKind::Commit {
        return Err(Error::CorruptObject(format!(
            "HEAD object {head_oid} is {}, expected commit",
            head_object.kind
        )));
    }
    let original = Commit::parse(&head_object.data)?;
    let author_value = raw_author_value(&head_object.data)?;

    let baseline_tree = match original.parents.first() {
        Some(parent_oid) => {
            let parent_object = reader.read(*parent_oid)?;
            if parent_object.kind != ObjectKind::Commit {
                return Err(Error::CorruptObject(format!(
                    "parent {parent_oid} is {}, expected commit",
                    parent_object.kind
                )));
            }
            Commit::parse(&parent_object.data)?.tree
        }
        None => hash_object_in(ObjectKind::Tree, b"", repo.object_format()),
    };
    let mut generated = build_trees_from_index(live_index, repo.object_format())?;
    let root_tree_oid = generated.last().expect("root tree is always produced").0;
    ensure_amend_not_empty(baseline_tree, root_tree_oid)?;

    // An existing signature belongs to the old bytes and is never carried over. Git drops it
    // when amending without signing, and replaces it when amending with `-S` / gpgSign. The
    // `encoding` header only survives a true `--no-edit`; a hook-edited message counts as an
    // edit and therefore drops it, just like `-m`.
    let mut extra_headers: Vec<(BString, BString)> = original
        .extra_headers
        .iter()
        .filter(|(name, _)| !is_signature_header(name.as_slice()))
        .filter(|(name, _)| {
            matches!(message, AmendMessage::NoEdit)
                || !name.as_slice().eq_ignore_ascii_case(b"encoding")
        })
        .cloned()
        .collect();
    let message_bytes = match message {
        AmendMessage::Message(text) => normalize_message(text)?,
        AmendMessage::NoEdit => original.message.clone(),
        AmendMessage::Bytes(bytes) => BString::from(bytes),
    };
    let unsigned = serialize_amended_commit(
        &original,
        &author_value,
        committer,
        root_tree_oid,
        &extra_headers,
        &message_bytes,
    );
    if choice != &SigningChoice::Unsigned {
        let signature = signing::sign_payload(repo, &unsigned, choice, committer, "commit")?;
        extra_headers.push((BString::from("gpgsig"), signature));
    }
    let commit_raw = RawObject {
        kind: ObjectKind::Commit,
        data: serialize_amended_commit(
            &original,
            &author_value,
            committer,
            root_tree_oid,
            &extra_headers,
            &message_bytes,
        ),
    };
    let commit_oid = commit_raw.id_in(repo.object_format());
    generated.push((commit_oid, commit_raw));
    Ok(AmendedCommit {
        commit_oid,
        tree_oid: root_tree_oid,
        generated,
        message: message_bytes,
    })
}

fn resolve_head_commit(
    meta: &CheckedRoot,
    raw_head: &[u8],
    format: ObjectFormat,
) -> Result<GitOid> {
    let trimmed = trim_newline(raw_head);
    if let Some(target_ref) = trimmed.strip_prefix(b"ref: ") {
        let (_, oid) = resolve_ref_chain(meta, target_ref, format)?;
        oid.ok_or_else(|| Error::UnsupportedRepository("nothing to amend (unborn HEAD)".to_owned()))
    } else {
        GitOid::from_hex(trimmed)
    }
}

fn is_signature_header(name: &[u8]) -> bool {
    name.eq_ignore_ascii_case(b"gpgsig") || name.eq_ignore_ascii_case(b"gpgsig-sha256")
}

fn ensure_amend_not_empty(baseline_tree: GitOid, tree: GitOid) -> Result<()> {
    if baseline_tree == tree {
        return Err(Error::UnsupportedRepository(
            "nothing to amend; the resulting tree matches the first parent and would make the commit empty"
                .to_owned(),
        ));
    }
    Ok(())
}

fn raw_author_value(data: &[u8]) -> Result<BString> {
    let separator = data
        .windows(2)
        .position(|window| window == b"\n\n")
        .ok_or_else(|| Error::CorruptObject("commit has no message separator".to_owned()))?;
    for line in data[..separator].split(|byte| *byte == b'\n') {
        if let Some(value) = line.strip_prefix(b"author ") {
            return Ok(BString::from(value));
        }
    }
    Err(Error::CorruptObject(
        "commit has no author header".to_owned(),
    ))
}

#[allow(clippy::too_many_arguments)]
fn serialize_amended_commit(
    original: &Commit,
    author_value: &[u8],
    committer: &Signature,
    tree: GitOid,
    extra_headers: &[(BString, BString)],
    message: &[u8],
) -> Vec<u8> {
    let mut out = Vec::new();
    write_header(&mut out, b"tree", tree.to_hex().as_bytes());
    for parent in &original.parents {
        write_header(&mut out, b"parent", parent.to_hex().as_bytes());
    }
    out.extend_from_slice(b"author ");
    out.extend_from_slice(author_value);
    out.push(b'\n');
    write_header(&mut out, b"committer", &committer.serialize());
    for (name, value) in extra_headers {
        write_header(&mut out, name.as_ref(), value.as_ref());
    }
    out.push(b'\n');
    out.extend_from_slice(message);
    out
}

fn write_header(out: &mut Vec<u8>, name: &[u8], value: &[u8]) {
    out.extend_from_slice(name);
    out.push(b' ');
    let mut lines = value.split(|byte| *byte == b'\n');
    if let Some(first) = lines.next() {
        out.extend_from_slice(first);
    }
    for continuation in lines {
        out.extend_from_slice(b"\n ");
        out.extend_from_slice(continuation);
    }
    out.push(b'\n');
}
