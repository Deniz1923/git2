//! Native `git2 branch` listing, creation, deletion, and renaming built on the pending journal.

use std::collections::BTreeMap;

use bstr::BString;

use crate::commit;
use crate::object::GitOid;
use crate::paths::CheckedRoot;
use crate::recovery::{ContentId, RecoveryStore, View};
use crate::reflog;
use crate::refs;
use crate::repository::{LocalRepository, known_cas_for_view};
use crate::reset::{rebuild_refs, trim_newline};
use crate::restore::{decode_view_index_readonly, ensure_no_foreign_locks, split_refs};
use crate::retention::MAX_OBJECT_BYTES;
use crate::store::ObjectStore;
use crate::transaction::{self, Action, Failpoint, MutationPlan, escape_path_bytes};
use crate::{Error, Result};

/// One local or remote-tracking branch entry returned by [`list`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchEntry {
    pub name: BString,
    pub oid: GitOid,
    pub is_current: bool,
    /// True when another linked worktree has this branch checked out.
    pub checked_out_elsewhere: bool,
    /// True for `refs/remotes/` entries.
    pub is_remote: bool,
    pub subject: BString,
    /// Configured upstream and divergence for a local branch.
    pub upstream: Option<BranchUpstream>,
    /// Target of a symbolic remote ref such as `refs/remotes/origin/HEAD`.
    pub alias: Option<BString>,
}

/// Git's `[upstream: ahead N, behind M]` tracking state for a local branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchUpstream {
    /// Abbreviated upstream name (`origin/main`, or a local branch name for `.` remotes).
    pub name: BString,
    /// The upstream ref no longer exists.
    pub gone: bool,
    pub ahead: u32,
    pub behind: u32,
}

/// A detached `HEAD` that belongs to an in-progress rebase or bisect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InProgressHead {
    /// `rebase-merge/` or `rebase-apply/` is active; the named branch is being rebased.
    Rebase { branch: Option<BString> },
    /// `BISECT_LOG` is active; the named branch started the bisect.
    Bisect { branch: Option<BString> },
}

/// Summary of local branches and optional detached `HEAD` state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchList {
    pub detached_head: Option<(GitOid, BString)>,
    pub in_progress_head: Option<InProgressHead>,
    pub branches: Vec<BranchEntry>,
    /// Branches below `refs/remotes/`, with the prefix removed (`origin/main`).
    pub remote_branches: Vec<BranchEntry>,
}

/// Summary returned after a durable `git2 branch` mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchOutcome {
    pub operation_id: ContentId,
    pub after_view: ContentId,
    pub target_commit: GitOid,
    pub changed: bool,
}

/// List local and remote-tracking branches, marking the checked-out branch and tracking state.
///
/// # Errors
///
/// Returns an error if `HEAD` or ref files are missing/corrupt or commit objects cannot be read.
pub fn list(repo: &LocalRepository) -> Result<BranchList> {
    let view = repo.live_ref_view()?;
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;

    let trimmed_head = trim_newline(view.head.as_slice());
    let (current_branch, detached_head) =
        if let Some(target_ref) = trimmed_head.strip_prefix(b"ref: ") {
            let (leaf, _) = refs::resolve_view_ref(&view, target_ref)?;
            let branch = leaf
                .as_slice()
                .strip_prefix(b"refs/heads/")
                .map(BString::from);
            (branch, None)
        } else {
            let oid = GitOid::from_hex(trimmed_head)?;
            let subject = refs::commit_subject(&mut reader, oid)?;
            (None, Some((oid, subject)))
        };

    let raw_branches = refs::read_refs_with_prefix(repo, b"refs/heads/")?;
    let raw_remotes = refs::read_refs_with_prefix(repo, b"refs/remotes/")?;
    let remote_aliases = remote_aliases(&view);
    let other_worktree_heads = repo.layout().other_worktree_heads(repo.ref_storage())?;
    let mut branches = Vec::with_capacity(raw_branches.len());
    for (name, oid) in raw_branches {
        let is_current = current_branch.as_ref() == Some(&name);
        let mut full_name = BString::from("refs/heads/");
        full_name.extend_from_slice(name.as_slice());
        let checked_out_elsewhere = other_worktree_heads
            .iter()
            .any(|head| head.as_slice() == full_name.as_slice());
        let subject = refs::commit_subject(&mut reader, oid)?;
        let upstream = branch_upstream(repo, &raw_remotes, name.as_slice(), oid)?;
        branches.push(BranchEntry {
            name,
            oid,
            is_current,
            checked_out_elsewhere,
            is_remote: false,
            subject,
            upstream,
            alias: None,
        });
    }

    let mut remote_branches = Vec::with_capacity(raw_remotes.len());
    for (name, oid) in raw_remotes {
        let subject = refs::commit_subject(&mut reader, oid)?;
        remote_branches.push(BranchEntry {
            alias: remote_aliases.get(name.as_slice()).cloned(),
            name,
            oid,
            is_current: false,
            checked_out_elsewhere: false,
            is_remote: true,
            subject,
            upstream: None,
        });
    }

    let in_progress_head = if detached_head.is_some() {
        detect_in_progress_head(&repo.meta_root()?)?
    } else {
        None
    };
    Ok(BranchList {
        detached_head,
        in_progress_head,
        branches,
        remote_branches,
    })
}

/// Match a branch name against a `git branch --list` wildmatch pattern.
#[must_use]
pub fn name_matches(pattern: &[u8], name: &[u8]) -> bool {
    gix::glob::wildmatch(
        bstr::BStr::new(pattern),
        bstr::BStr::new(name),
        gix::glob::wildmatch::Mode::empty(),
    )
}

/// Map `refs/remotes/<remote>/HEAD`-style symrefs to their abbreviated targets.
fn remote_aliases(view: &View) -> BTreeMap<BString, BString> {
    let mut aliases = BTreeMap::new();
    for (name, value) in &view.refs {
        let Some(short) = name.as_slice().strip_prefix(b"refs/remotes/") else {
            continue;
        };
        let trimmed = trim_newline(value.as_slice());
        let Some(target) = trimmed.strip_prefix(b"ref: ") else {
            continue;
        };
        let Some(target) = target.strip_prefix(b"refs/remotes/") else {
            continue;
        };
        aliases.insert(BString::from(short), BString::from(target));
    }
    aliases
}

/// Resolve `branch.<name>.remote` / `.merge` into Git's tracking display and counts.
fn branch_upstream(
    repo: &LocalRepository,
    remote_refs: &BTreeMap<BString, GitOid>,
    local_name: &[u8],
    local_oid: GitOid,
) -> Result<Option<BranchUpstream>> {
    let Ok(local_name) = std::str::from_utf8(local_name) else {
        return Ok(None);
    };
    let config = repo.inner.config_snapshot();
    let Some(remote) = config.string(&format!("branch.{local_name}.remote")) else {
        return Ok(None);
    };
    let Some(merge) = config.string(&format!("branch.{local_name}.merge")) else {
        return Ok(None);
    };
    let Some(short) = merge.as_ref().strip_prefix(b"refs/heads/") else {
        return Ok(None);
    };
    let (display, upstream_oid) = if remote.as_ref() == b"." {
        (
            BString::from(short.to_vec()),
            repo.live_ref_view().ok().and_then(|view| {
                let mut full = BString::from(b"refs/heads/");
                full.extend_from_slice(short);
                refs::lookup_ref_in_view(&view, full.as_slice())
                    .ok()
                    .and_then(|lookup| lookup.resolved_oid)
            }),
        )
    } else {
        let mut display = remote.as_ref().to_vec();
        display.push(b'/');
        display.extend_from_slice(short);
        let display = BString::from(display);
        (
            display.clone(),
            remote_refs.get(display.as_slice()).copied(),
        )
    };
    let Some(upstream_oid) = upstream_oid else {
        return Ok(Some(BranchUpstream {
            name: display,
            gone: true,
            ahead: 0,
            behind: 0,
        }));
    };
    let local_tip = gix::ObjectId::from_bytes_or_panic(local_oid.as_slice());
    let upstream_tip = gix::ObjectId::from_bytes_or_panic(upstream_oid.as_slice());
    let ahead = repo
        .inner
        .rev_walk([local_tip])
        .with_hidden([upstream_tip])
        .all()
        .map_err(|error| Error::Gix(error.to_string()))?
        .count();
    let behind = repo
        .inner
        .rev_walk([upstream_tip])
        .with_hidden([local_tip])
        .all()
        .map_err(|error| Error::Gix(error.to_string()))?
        .count();
    Ok(Some(BranchUpstream {
        name: display,
        gone: false,
        ahead: u32::try_from(ahead).unwrap_or(u32::MAX),
        behind: u32::try_from(behind).unwrap_or(u32::MAX),
    }))
}

/// Report Git's `(no branch, rebasing ...)` / `(no branch, bisect started on ...)` state.
fn detect_in_progress_head(meta: &CheckedRoot) -> Result<Option<InProgressHead>> {
    for dir in [b"rebase-merge".as_slice(), b"rebase-apply".as_slice()] {
        if meta.entry_kind(dir)?.is_some() {
            let mut head_name = dir.to_vec();
            head_name.extend_from_slice(b"/head-name");
            return Ok(Some(InProgressHead::Rebase {
                branch: read_in_progress_branch(meta, &head_name)?,
            }));
        }
    }
    if meta.entry_kind(b"BISECT_LOG")?.is_some() {
        return Ok(Some(InProgressHead::Bisect {
            branch: read_in_progress_branch(meta, b"BISECT_START")?,
        }));
    }
    Ok(None)
}

fn read_in_progress_branch(meta: &CheckedRoot, name: &[u8]) -> Result<Option<BString>> {
    let Some(bytes) = meta.read_file_raw(name, crate::recovery::MAX_FIELD_BYTES as u64)? else {
        return Ok(None);
    };
    let trimmed = trim_newline(&bytes);
    if trimmed.is_empty() || trimmed == b"detached HEAD" {
        return Ok(None);
    }
    let branch = trimmed.strip_prefix(b"refs/heads/").unwrap_or(trimmed);
    // Git abbreviates a bisect start recorded as a raw object name.
    if matches!(branch.len(), 40 | 64) && branch.iter().all(u8::is_ascii_hexdigit) {
        return Ok(Some(BString::from(&branch[..7])));
    }
    Ok(Some(BString::from(branch)))
}

/// Create a new local branch `<name>` at `start_point` (or `HEAD`) without switching to it.
///
/// # Errors
///
/// Returns an error if the repository is not adopted, has a pending transaction, `<name>` is
/// invalid/already exists/conflicts with an existing ref, `start_point` cannot resolve to a
/// commit, a foreign Git lock exists, or durable execution fails.
pub fn create(
    repo: &LocalRepository,
    name: &str,
    start_point: Option<&str>,
) -> Result<BranchOutcome> {
    create_with_hook(repo, name, start_point, |_| Ok(()))
}

#[doc(hidden)]
pub fn create_with_hook(
    repo: &LocalRepository,
    name: &str,
    start_point: Option<&str>,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<BranchOutcome> {
    let full_ref = refs::validate_short_ref_name("branch", name, "refs/heads/")?;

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
            "branch {name:?} already exists"
        )));
    }
    let existing_names = refs::collect_view_ref_names(&live_view)?;
    refs::check_ref_df_conflict(&existing_names, full_ref.as_slice(), None)?;

    let rev = start_point.unwrap_or("HEAD");
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let target_commit = refs::resolve_revision_oid_with_reader(repo, &mut reader, rev, true)?;

    let oid_line = BString::from(format!("{target_commit}\n"));
    let (packed, mut loose) = split_refs(&live_view.refs);
    loose.insert(full_ref.clone(), oid_line.clone());
    let new_refs = rebuild_refs(packed, loose);

    let start_label = match start_point {
        Some(point) => BString::from(point.as_bytes()),
        None => refs::view_head_target_ref(&live_view)?
            .and_then(|head_ref| {
                head_ref
                    .as_slice()
                    .strip_prefix(b"refs/heads/")
                    .map(BString::from)
            })
            .unwrap_or_else(|| BString::from("HEAD")),
    };
    let mut reflog_message = BString::from(b"branch: Created from ".to_vec());
    reflog_message.extend_from_slice(start_label.as_slice());

    let mut actions = reflog::append_action_for_ref(
        repo,
        full_ref.as_slice(),
        reflog::zero_oid_in(repo.object_format()),
        target_commit,
        reflog_message.as_slice(),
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

    let command = match start_point {
        Some(start) => format!("branch {name} {start}"),
        None => format!("branch {name}"),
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
    Ok(BranchOutcome {
        operation_id,
        after_view: target_view_id,
        target_commit,
        changed: true,
    })
}

/// Delete local branch `<name>` (`force = false` requires it to be merged into `HEAD`).
///
/// # Errors
///
/// Returns an error if the repository is not adopted, has a pending transaction, `<name>` is
/// checked out, referenced by a symbolic ref, missing, not merged (when `force = false`),
/// blocked by a foreign lock, or fails durable execution.
pub fn delete(repo: &LocalRepository, name: &str, force: bool) -> Result<BranchOutcome> {
    delete_with_hook(repo, name, force, |_| Ok(()))
}

#[doc(hidden)]
pub fn delete_with_hook(
    repo: &LocalRepository,
    name: &str,
    force: bool,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<BranchOutcome> {
    let full_ref = refs::validate_short_ref_name("branch", name, "refs/heads/")?;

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

    if refs::view_head_target_ref(&live_view)?.as_ref() == Some(&full_ref) {
        return Err(Error::UnsupportedRepository(format!(
            "cannot delete branch {name:?} currently checked out at HEAD"
        )));
    }
    let callers = refs::find_loose_symrefs_targeting(&live_view, full_ref.as_slice());
    if let Some(caller) = callers.first() {
        return Err(Error::UnsupportedRepository(format!(
            "cannot delete branch {name:?} referenced by symbolic ref {}",
            escape_path_bytes(caller.as_slice())
        )));
    }

    let deleted = refs::plan_ref_deletion(&live_view, full_ref.as_slice())?;
    let (new_refs, mut actions, branch_oid) = (deleted.refs, deleted.actions, deleted.resolved_oid);
    let objects = ObjectStore::open(repo.git_dir())?;
    if !force {
        let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
        let head_oid = refs::resolve_revision_oid_with_reader(repo, &mut reader, "HEAD", true)?;
        let branch_commit = refs::peel_to_commit(&mut reader, branch_oid)?;
        let shallow = repo.shallow_set()?;
        if !refs::is_ancestor(&mut reader, branch_commit, head_oid, &shallow)? {
            return Err(Error::UnsupportedRepository(format!(
                "branch {name:?} is not fully merged into HEAD; run `git2 branch -D {name}` to force delete"
            )));
        }
    }

    if let Some(log_action) = reflog::remove_action_for_ref(repo, full_ref.as_slice())? {
        actions.insert(0, log_action);
    }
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

    let flag = if force { "-D" } else { "-d" };
    let plan = MutationPlan {
        expected_head,
        before_view: live_view_id,
        target_view: target_view_id,
        command: BString::from(format!("branch {flag} {name}")),
        changes: MutationPlan::changes_for_actions(&actions),
        actions,
    };
    let operation_id = transaction::run_locked_with_hook(repo, &store, &lock, &plan, hook)?;
    Ok(BranchOutcome {
        operation_id,
        after_view: target_view_id,
        target_commit: branch_oid,
        changed: true,
    })
}

/// Rename `old_name` (or the current branch if `None`) to `new_name`.
///
/// # Errors
///
/// Returns an error if the repository is not adopted, has a pending transaction, `HEAD` is
/// detached when `old_name` is `None`, the source branch does not exist, `new_name` is
/// invalid/already exists/conflicts, another symbolic ref targets the old branch, a foreign Git
/// lock exists, or durable execution fails.
pub fn rename(
    repo: &LocalRepository,
    old_name: Option<&str>,
    new_name: &str,
) -> Result<BranchOutcome> {
    rename_with_hook(repo, old_name, new_name, |_| Ok(()))
}

#[doc(hidden)]
#[allow(clippy::too_many_lines)]
pub fn rename_with_hook(
    repo: &LocalRepository,
    old_name: Option<&str>,
    new_name: &str,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<BranchOutcome> {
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

    let old_short = resolve_rename_source_name(&live_view, old_name)?;
    let old_full = refs::validate_short_ref_name("branch", &old_short, "refs/heads/")?;
    let new_full = refs::validate_short_ref_name("branch", new_name, "refs/heads/")?;

    let deleted = refs::plan_ref_deletion(&live_view, old_full.as_slice())?;
    let (new_refs, mut actions, old_oid) = (deleted.refs, deleted.actions, deleted.resolved_oid);
    if old_full == new_full {
        return Ok(BranchOutcome {
            operation_id: expected_head,
            after_view: live_view_id,
            target_commit: old_oid,
            changed: false,
        });
    }

    let lookup_new = refs::lookup_ref_in_view(&live_view, new_full.as_slice())?;
    if lookup_new.resolved_oid.is_some() || lookup_new.loose_bytes.is_some() {
        return Err(Error::UnsupportedRepository(format!(
            "branch {new_name:?} already exists"
        )));
    }
    let existing_names = refs::collect_view_ref_names(&live_view)?;
    refs::check_ref_df_conflict(
        &existing_names,
        new_full.as_slice(),
        Some(old_full.as_slice()),
    )?;

    let callers = refs::find_loose_symrefs_targeting(&live_view, old_full.as_slice());
    if let Some(caller) = callers.first() {
        return Err(Error::UnsupportedRepository(format!(
            "cannot rename branch {old_short:?} referenced by symbolic ref {}",
            escape_path_bytes(caller.as_slice())
        )));
    }

    let (packed, mut loose) = split_refs(&new_refs);
    let oid_line = BString::from(format!("{old_oid}\n"));
    loose.insert(new_full.clone(), oid_line.clone());
    let final_refs = rebuild_refs(packed, loose);
    actions.extend(reflog::rename_actions(
        repo,
        old_full.as_slice(),
        new_full.as_slice(),
        old_oid,
        &reflog::committer(repo)?,
    )?);
    actions.push(Action::WriteRef {
        name: new_full.clone(),
        expected_before: None,
        target: oid_line,
    });

    let new_head =
        if refs::direct_head_symref(live_view.head.as_slice()).as_ref() == Some(&old_full) {
            let target = BString::from(format!(
                "ref: {}\n",
                String::from_utf8_lossy(new_full.as_slice())
            ));
            actions.push(Action::WriteHead {
                expected_before: live_view.head.clone(),
                target: target.clone(),
            });
            target
        } else {
            live_view.head.clone()
        };

    ensure_no_foreign_locks(&repo.meta_root()?, &actions)?;
    let objects = ObjectStore::open(repo.git_dir())?;
    let known_cas = known_cas_for_view(&live_view);
    let target_view_id = commit::persist_commit_view(
        &store,
        &objects,
        &known_cas,
        &live_view,
        live_index.as_ref(),
        new_head,
        final_refs,
        &BTreeMap::new(),
    )?;

    let plan = MutationPlan {
        expected_head,
        before_view: live_view_id,
        target_view: target_view_id,
        command: BString::from(format!("branch -m {old_short} {new_name}")),
        changes: MutationPlan::changes_for_actions(&actions),
        actions,
    };
    let operation_id = transaction::run_locked_with_hook(repo, &store, &lock, &plan, hook)?;
    Ok(BranchOutcome {
        operation_id,
        after_view: target_view_id,
        target_commit: old_oid,
        changed: true,
    })
}

fn resolve_rename_source_name(live_view: &View, old_name: Option<&str>) -> Result<String> {
    if let Some(old) = old_name {
        return Ok(old.to_owned());
    }
    let Some(head_ref) = refs::direct_head_symref(live_view.head.as_slice()) else {
        return Err(Error::UnsupportedRepository(
            "cannot rename current branch while HEAD is detached".to_owned(),
        ));
    };
    let Some(short) = head_ref.as_slice().strip_prefix(b"refs/heads/") else {
        return Err(Error::UnsupportedRepository(format!(
            "HEAD points outside refs/heads/ ({})",
            escape_path_bytes(head_ref.as_slice())
        )));
    };
    Ok(String::from_utf8_lossy(short).into_owned())
}
