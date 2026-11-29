//! Native `git2 tag` listing, lightweight tags, annotated tag objects, and deletion.

use std::collections::BTreeMap;

use bstr::BString;

use crate::commit;
use crate::object::{GitOid, ObjectKind, RawObject, Tag};
use crate::recovery::{ContentId, RecoveryStore};
use crate::reflog;
use crate::refs;
use crate::repository::{LocalRepository, known_cas_for_view};
use crate::reset::rebuild_refs;
use crate::restore::{decode_view_index_readonly, ensure_no_foreign_locks, split_refs};
use crate::retention::MAX_OBJECT_BYTES;
use crate::signing::{self, SignRequest};
use crate::store::ObjectStore;
use crate::transaction::{self, Action, Failpoint, MutationPlan, escape_path_bytes};
use crate::{Error, Result};

/// One tag entry returned by [`list`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagEntry {
    pub name: BString,
    pub oid: GitOid,
}

/// Summary returned after a durable `git2 tag` mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagOutcome {
    pub operation_id: ContentId,
    pub after_view: ContentId,
    pub target_oid: GitOid,
    pub tag_oid: GitOid,
}

/// List tags from `refs/tags/` and `packed-refs`, sorted by tag name.
///
/// # Errors
///
/// Returns an error if tag refs or `packed-refs` cannot be read or decoded.
pub fn list(repo: &LocalRepository) -> Result<Vec<TagEntry>> {
    let meta = repo.meta_root()?;
    let map = refs::read_refs_with_prefix(&meta, b"refs/tags/", repo.object_format())?;
    Ok(map
        .into_iter()
        .map(|(name, oid)| TagEntry { name, oid })
        .collect())
}

/// Create a lightweight tag `<name>` pointing directly at `target` (or `HEAD`).
///
/// # Errors
///
/// Returns an error if the repository is not adopted, has a pending transaction, `<name>` is
/// invalid/already exists/conflicts with another ref, `target` cannot resolve, a foreign Git
/// lock exists, or durable execution fails.
pub fn create_lightweight(
    repo: &LocalRepository,
    name: &str,
    target: Option<&str>,
) -> Result<TagOutcome> {
    create_lightweight_with_hook(repo, name, target, |_| Ok(()))
}

#[doc(hidden)]
pub fn create_lightweight_with_hook(
    repo: &LocalRepository,
    name: &str,
    target: Option<&str>,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<TagOutcome> {
    let full_ref = refs::validate_short_ref_name("tag", name, "refs/tags/")?;

    let store = RecoveryStore::open(repo.git_dir())?.with_format(repo.object_format());
    let lock = store.try_lock()?;
    if store.has_pending()? {
        return Err(Error::UnsupportedRepository(
            "a pending transaction exists; reconcile or inspect it with `recover` first".to_owned(),
        ));
    }

    repo.import_external_changes_locked(&store, &lock)?;
    let expected_head = store.head()?;
    let policy = store.policy()?;
    let (live_view_id, live_view) = repo.capture_live_view_readonly(policy)?;
    let live_index = decode_view_index_readonly(repo.git_dir(), &live_view)?;

    let lookup = refs::lookup_ref_in_view(&live_view, full_ref.as_slice())?;
    if lookup.resolved_oid.is_some() || lookup.loose_bytes.is_some() {
        return Err(Error::UnsupportedRepository(format!(
            "tag {name:?} already exists"
        )));
    }
    let existing_names = refs::collect_view_ref_names(&live_view)?;
    refs::check_ref_df_conflict(&existing_names, full_ref.as_slice(), None)?;

    let rev = target.unwrap_or("HEAD");
    let meta = repo.meta_root()?;
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let target_oid = refs::resolve_revision_oid(&meta, &mut reader, rev, false)?;

    let oid_line = BString::from(format!("{target_oid}\n"));
    let (packed, mut loose) = split_refs(&live_view.refs);
    loose.insert(full_ref.clone(), oid_line.clone());
    let new_refs = rebuild_refs(packed, loose);

    let message = reflog::tag_message(&mut reader, target_oid)?;
    let mut actions = reflog::append_action_for_ref(
        repo,
        full_ref.as_slice(),
        reflog::zero_oid_in(repo.object_format()),
        target_oid,
        message.as_slice(),
        &reflog::committer(repo)?,
    )?
    .into_iter()
    .collect::<Vec<_>>();
    actions.push(Action::WriteRef {
        name: full_ref,
        expected_before: None,
        target: oid_line,
    });
    ensure_no_foreign_locks(&repo.meta_root()?, &actions)?;

    let known_cas = known_cas_for_view(&live_view);
    let target_view_id = commit::persist_commit_view(
        &store,
        &objects,
        &known_cas,
        &live_view,
        live_index.as_ref(),
        live_view.head.clone(),
        new_refs,
        &BTreeMap::new(),
    )?;

    let command = match target {
        Some(t) => format!("tag {name} {t}"),
        None => format!("tag {name}"),
    };
    let plan = MutationPlan {
        expected_head,
        before_view: live_view_id,
        target_view: target_view_id,
        command: BString::from(command),
        changes: MutationPlan::changes_for_actions(&actions),
        actions,
    };
    let operation_id = transaction::run_locked_with_hook(repo, &store, &lock, &plan, hook)?;
    Ok(TagOutcome {
        operation_id,
        after_view: target_view_id,
        target_oid,
        tag_oid: target_oid,
    })
}

/// Create an unsigned annotated tag object and `refs/tags/<name>` ref targeting `target` (or `HEAD`).
///
/// # Errors
///
/// Returns an error if the repository is not adopted, has a pending transaction, the message is
/// blank or contains NUL, identity is missing, `<name>` is invalid/already exists/conflicts,
/// `target` cannot resolve, a foreign lock exists, the signer fails, or durable execution fails.
/// Signing follows `tag.gpgSign` / `tag.forceSignAnnotated` unless overridden.
pub fn create_annotated(
    repo: &LocalRepository,
    name: &str,
    message: &str,
    target: Option<&str>,
) -> Result<TagOutcome> {
    create_annotated_with_sign(repo, name, message, target, SignRequest::Configured)
}

/// Create an annotated tag with an explicit signing override (`-s` / `-u <keyid>`).
///
/// # Errors
///
/// Returns the same errors as [`create_annotated`], plus a clean refusal if signing is requested
/// but the configured signer cannot produce a signature. Signing happens before any repository
/// write.
pub fn create_annotated_with_sign(
    repo: &LocalRepository,
    name: &str,
    message: &str,
    target: Option<&str>,
    sign: SignRequest<'_>,
) -> Result<TagOutcome> {
    create_annotated_with_sign_and_hook(repo, name, message, target, sign, |_| Ok(()))
}

#[doc(hidden)]
#[allow(clippy::too_many_lines)]
pub fn create_annotated_with_hook(
    repo: &LocalRepository,
    name: &str,
    message: &str,
    target: Option<&str>,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<TagOutcome> {
    create_annotated_with_sign_and_hook(repo, name, message, target, SignRequest::Configured, hook)
}

#[doc(hidden)]
#[allow(clippy::too_many_lines)]
pub fn create_annotated_with_sign_and_hook(
    repo: &LocalRepository,
    name: &str,
    message: &str,
    target: Option<&str>,
    sign: SignRequest<'_>,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<TagOutcome> {
    let full_ref = refs::validate_short_ref_name("tag", name, "refs/tags/")?;
    let normalized_message = commit::normalize_message(message)?;

    let store = RecoveryStore::open(repo.git_dir())?.with_format(repo.object_format());
    let lock = store.try_lock()?;
    if store.has_pending()? {
        return Err(Error::UnsupportedRepository(
            "a pending transaction exists; reconcile or inspect it with `recover` first".to_owned(),
        ));
    }

    commit::check_commit_encoding(&repo.inner.config_snapshot())?;
    let now = gix::date::Time::now_local_or_utc();
    let tagger = commit::resolve_signature(
        repo,
        "tagger",
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
        "GIT_COMMITTER_DATE",
        now,
    )?;

    repo.import_external_changes_locked(&store, &lock)?;
    let expected_head = store.head()?;
    let policy = store.policy()?;
    let (live_view_id, live_view) = repo.capture_live_view_readonly(policy)?;
    let live_index = decode_view_index_readonly(repo.git_dir(), &live_view)?;

    let lookup = refs::lookup_ref_in_view(&live_view, full_ref.as_slice())?;
    if lookup.resolved_oid.is_some() || lookup.loose_bytes.is_some() {
        return Err(Error::UnsupportedRepository(format!(
            "tag {name:?} already exists"
        )));
    }
    let existing_names = refs::collect_view_ref_names(&live_view)?;
    refs::check_ref_df_conflict(&existing_names, full_ref.as_slice(), None)?;

    let rev = target.unwrap_or("HEAD");
    let meta = repo.meta_root()?;
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let target_oid = refs::resolve_revision_oid(&meta, &mut reader, rev, false)?;
    let target_obj = reader.read(target_oid)?;

    let mut tag = Tag {
        object: target_oid,
        object_kind: target_obj.kind,
        name: BString::from(name),
        tagger: Some(tagger.clone()),
        extra_headers: Vec::new(),
        message: normalized_message,
    };
    // Git signs the complete unsigned tag payload and appends the armor to the tag message.
    let unsigned = tag.serialize();
    let choice = signing::resolve_tag_signing(repo, sign);
    if choice != signing::SigningChoice::Unsigned {
        let signature = signing::sign_payload(repo, &unsigned, &choice, &tagger, "tag")?;
        tag.message.extend_from_slice(signature.as_slice());
        tag.message.push(b'\n');
    }
    let tag_raw = RawObject {
        kind: ObjectKind::Tag,
        data: tag.serialize(),
    };
    let tag_oid = tag_raw.id_in(repo.object_format());

    let known_cas = known_cas_for_view(&live_view);
    let (pending_objects, mut actions) =
        commit::persist_pending_objects(&store, &mut reader, &known_cas, vec![(tag_oid, tag_raw)])?;

    let oid_line = BString::from(format!("{tag_oid}\n"));
    let (packed, mut loose) = split_refs(&live_view.refs);
    loose.insert(full_ref.clone(), oid_line.clone());
    let new_refs = rebuild_refs(packed, loose);
    let message = reflog::tag_message(&mut reader, target_oid)?;
    actions.extend(reflog::append_action_for_ref(
        repo,
        full_ref.as_slice(),
        reflog::zero_oid_in(repo.object_format()),
        tag_oid,
        message.as_slice(),
        &tagger,
    )?);
    actions.push(Action::WriteRef {
        name: full_ref,
        expected_before: None,
        target: oid_line,
    });
    ensure_no_foreign_locks(&repo.meta_root()?, &actions)?;

    let target_view_id = commit::persist_commit_view(
        &store,
        &objects,
        &known_cas,
        &live_view,
        live_index.as_ref(),
        live_view.head.clone(),
        new_refs,
        &pending_objects,
    )?;

    let command = match target {
        Some(t) => format!("tag -a {name} {t}"),
        None => format!("tag -a {name}"),
    };
    let plan = MutationPlan {
        expected_head,
        before_view: live_view_id,
        target_view: target_view_id,
        command: BString::from(command),
        changes: MutationPlan::changes_for_actions(&actions),
        actions,
    };
    let operation_id = transaction::run_locked_with_hook(repo, &store, &lock, &plan, hook)?;
    Ok(TagOutcome {
        operation_id,
        after_view: target_view_id,
        target_oid,
        tag_oid,
    })
}

/// Delete tag `<name>` (whether loose or packed).
///
/// # Errors
///
/// Returns an error if the repository is not adopted, has a pending transaction, `<name>` is
/// invalid/missing/referenced by a symbolic ref, a foreign lock exists, or durable execution fails.
pub fn delete(repo: &LocalRepository, name: &str) -> Result<TagOutcome> {
    delete_with_hook(repo, name, |_| Ok(()))
}

#[doc(hidden)]
pub fn delete_with_hook(
    repo: &LocalRepository,
    name: &str,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<TagOutcome> {
    let full_ref = refs::validate_short_ref_name("tag", name, "refs/tags/")?;

    let store = RecoveryStore::open(repo.git_dir())?.with_format(repo.object_format());
    let lock = store.try_lock()?;
    if store.has_pending()? {
        return Err(Error::UnsupportedRepository(
            "a pending transaction exists; reconcile or inspect it with `recover` first".to_owned(),
        ));
    }

    repo.import_external_changes_locked(&store, &lock)?;
    let expected_head = store.head()?;
    let policy = store.policy()?;
    let (live_view_id, live_view) = repo.capture_live_view_readonly(policy)?;
    let live_index = decode_view_index_readonly(repo.git_dir(), &live_view)?;

    let callers = refs::find_loose_symrefs_targeting(&live_view, full_ref.as_slice());
    if let Some(caller) = callers.first() {
        return Err(Error::UnsupportedRepository(format!(
            "cannot delete tag {name:?} referenced by symbolic ref {}",
            escape_path_bytes(caller.as_slice())
        )));
    }
    if refs::view_head_target_ref(&live_view)?.as_ref() == Some(&full_ref) {
        return Err(Error::UnsupportedRepository(format!(
            "cannot delete tag {name:?} referenced by HEAD"
        )));
    }

    let deleted = refs::plan_ref_deletion(&live_view, full_ref.as_slice())?;
    let (new_refs, mut actions, tag_oid) = (deleted.refs, deleted.actions, deleted.resolved_oid);
    if let Some(log_action) = reflog::remove_action_for_ref(repo, full_ref.as_slice())? {
        actions.insert(0, log_action);
    }
    ensure_no_foreign_locks(&repo.meta_root()?, &actions)?;

    let objects = ObjectStore::open(repo.git_dir())?;
    let known_cas = known_cas_for_view(&live_view);
    let target_view_id = commit::persist_commit_view(
        &store,
        &objects,
        &known_cas,
        &live_view,
        live_index.as_ref(),
        live_view.head.clone(),
        new_refs,
        &BTreeMap::new(),
    )?;

    let plan = MutationPlan {
        expected_head,
        before_view: live_view_id,
        target_view: target_view_id,
        command: BString::from(format!("tag -d {name}")),
        changes: MutationPlan::changes_for_actions(&actions),
        actions,
    };
    let operation_id = transaction::run_locked_with_hook(repo, &store, &lock, &plan, hook)?;
    Ok(TagOutcome {
        operation_id,
        after_view: target_view_id,
        target_oid: tag_oid,
        tag_oid,
    })
}
