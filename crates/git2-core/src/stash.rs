//! Native, journaled `git2 stash` built on Git's stash object model.
//!
//! A stash is three commits: `I` snapshots the index, an optional `U` snapshots untracked
//! files, and `W` snapshots the worktree with parents `[HEAD, I(, U)]`. `refs/stash` and its
//! reflog are the user-visible stash list; both are captured verbatim in recovery views so
//! that `git2 undo` can restore a dropped entry byte for byte.
//!
//! Every mutation runs through the existing 4-phase pending journal and appends an undoable
//! operation (`git2:stash-push`, `git2:stash-apply`, `git2:stash-pop`, `git2:stash-drop`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use bstr::{BString, ByteSlice};
use gix::index::entry::{Flags, Mode};
use gix::objs::Write as _;

use crate::commit::{self, PendingObjectMap};
use crate::diff;
use crate::object::{
    Commit, GitOid, ObjectFormat, ObjectKind, RawObject, Signature, Tree, TreeMode, hash_object_in,
};
use crate::paths::CheckedRoot;
use crate::recovery::{ContentId, FileKind, FileRecord, MAX_CAS_BYTES, RecoveryStore, View};
use crate::reflog::{self, StashLogEntry};
use crate::repository::{LocalRepository, decode_index};
use crate::reset::{self, flatten_tree};
use crate::restore::{
    capture_newly_unignored_files, decode_view_index_readonly, ensure_no_foreign_locks,
    is_gitignore_path, plan_prepared, verify_target_view,
};
use crate::retention::{self, MAX_OBJECT_BYTES};
use crate::stage::RepoFilter;
use crate::store::{BoundedReader, ObjectStore, from_gix_kind};
use crate::transaction::{self, Failpoint};
use crate::{Error, Result};

const STASH_REF: &[u8] = b"refs/stash";
const STASH_LOG: &[u8] = b"logs/refs/stash";

/// Options for `git2 stash push`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StashOptions {
    /// Include non-ignored untracked files as a third stash parent.
    pub include_untracked: bool,
    /// Custom stash message (`-m`), producing `On <branch>: <msg>` instead of `WIP on ...`.
    pub message: Option<String>,
}

/// Result of a durable `git2 stash push`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushOutcome {
    /// Recovery operation ID of the journaled mutation.
    pub operation_id: ContentId,
    /// The worktree (`W`) stash commit.
    pub commit: GitOid,
    /// The exact message printed after a successful push.
    pub message: BString,
    /// True when the stash includes a third, untracked-files parent.
    pub has_untracked: bool,
}

/// Result of a durable apply, pop, or drop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StashOutcome {
    /// Recovery operation ID of the journaled mutation.
    pub operation_id: ContentId,
    /// The stash commit acted on.
    pub commit: GitOid,
    /// Human-readable success message (empty for a plain apply).
    pub message: BString,
}

/// One entry printed by `git2 stash list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StashEntry {
    /// Index counting from the newest entry.
    pub position: usize,
    /// The stash commit (`W`).
    pub commit: GitOid,
    /// The exact reflog message.
    pub message: BString,
}

// ---------------------------------------------------------------------------
// Read-only commands
// ---------------------------------------------------------------------------

/// Read and parse `.git/logs/refs/stash` without acquiring the recovery lock.
///
/// # Errors
///
/// Returns an error if the log exists but is malformed or unreadable.
pub fn list(repo: &LocalRepository) -> Result<Vec<StashEntry>> {
    let entries = read_stash_log(repo)?;
    let total = entries.len();
    Ok(entries
        .into_iter()
        .enumerate()
        .rev()
        .map(|(position, entry)| StashEntry {
            position: total - 1 - position,
            commit: entry.new,
            message: BString::from(entry.message().to_vec()),
        })
        .collect())
}

/// Render `git2 stash show` output for a stash entry.
///
/// The default is Git's `--stat` summary; `patch` selects the unified diff of
/// `stash^1..stash`.
///
/// # Errors
///
/// Returns an error if there is no such stash, its topology is unsupported, or an object is
/// missing or corrupt.
pub fn show(repo: &LocalRepository, stash: Option<&str>, patch: bool) -> Result<Vec<u8>> {
    let entries = read_stash_log(repo)?;
    let position = resolve_stash_spec(&entries, stash)?;
    let file_position = entries.len() - 1 - position;
    let info = load_stash_info(repo, entries[file_position].new)?;
    diff::diff_trees_rendered(repo, info.base_tree, info.w_tree, !patch)
}

fn read_stash_log(repo: &LocalRepository) -> Result<Vec<StashLogEntry>> {
    // `refs/stash` and its reflog are shared state: in a linked worktree they live in the
    // common dir, not in this worktree's private git dir.
    let bytes = repo.logical_metadata(STASH_LOG)?;
    match bytes {
        Some(bytes) => reflog::parse_stash_log_in(&bytes, repo.object_format()),
        None => Ok(Vec::new()),
    }
}

/// Resolve a stash argument to a display index (`0` = newest), matching Git's `stash@{N}`.
fn resolve_stash_spec(entries: &[StashLogEntry], spec: Option<&str>) -> Result<usize> {
    let parse = |text: &str| -> Result<usize> {
        let raw = text
            .strip_prefix("stash@{")
            .or_else(|| text.strip_prefix("refs/stash@{"))
            .and_then(|rest| rest.strip_suffix('}'))
            .unwrap_or(text);
        if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(Error::UnsupportedRepository(format!(
                "{spec:?} is not a stash reference"
            )));
        }
        raw.parse::<usize>()
            .map_err(|_| Error::UnsupportedRepository(format!("{spec:?} is not a stash reference")))
    };
    let position = match spec {
        None => 0,
        Some(text) => parse(text)?,
    };
    if position >= entries.len() {
        return Err(Error::UnsupportedRepository(format!(
            "stash@{{{position}}} is not a stash reference"
        )));
    }
    Ok(position)
}

struct StashInfo {
    w_oid: GitOid,
    w_tree: GitOid,
    i_tree: GitOid,
    base_tree: GitOid,
    u_tree: Option<GitOid>,
}

fn load_stash_info(repo: &LocalRepository, w_oid: GitOid) -> Result<StashInfo> {
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let object = reader.read(w_oid)?;
    if object.kind != ObjectKind::Commit {
        return Err(Error::UnsupportedRepository(format!(
            "stash {w_oid} is a {}, not a stash commit",
            object.kind
        )));
    }
    let commit = Commit::parse(&object.data)?;
    if commit.parents.len() != 2 && commit.parents.len() != 3 {
        return Err(Error::UnsupportedRepository(format!(
            "commit {w_oid} is not a stash-like commit"
        )));
    }
    let index_commit = read_commit(&mut reader, commit.parents[1])?;
    if index_commit.parents.len() != 1 || index_commit.parents[0] != commit.parents[0] {
        return Err(Error::UnsupportedRepository(format!(
            "commit {w_oid} is not a stash-like commit"
        )));
    }
    let u_tree = if commit.parents.len() == 3 {
        let untracked = read_commit(&mut reader, commit.parents[2])?;
        if !untracked.parents.is_empty() {
            return Err(Error::UnsupportedRepository(format!(
                "commit {w_oid} has an unsupported untracked parent"
            )));
        }
        Some(untracked.tree)
    } else {
        None
    };
    Ok(StashInfo {
        w_oid,
        w_tree: commit.tree,
        i_tree: index_commit.tree,
        base_tree: read_commit(&mut reader, commit.parents[0])?.tree,
        u_tree,
    })
}

fn read_commit(reader: &mut BoundedReader, oid: GitOid) -> Result<Commit> {
    let object = reader.read(oid)?;
    if object.kind != ObjectKind::Commit {
        return Err(Error::CorruptObject(format!(
            "object {oid} is a {}, expected commit",
            object.kind
        )));
    }
    Commit::parse(&object.data)
}

// ---------------------------------------------------------------------------
// Push
// ---------------------------------------------------------------------------

/// Stash local changes, returning `None` when there is nothing to save.
///
/// # Errors
///
/// Returns an error if HEAD is unborn, a pending transaction exists, an identity cannot be
/// resolved, an index has unsupported entries, a stash reflog is malformed, or the journaled
/// transaction fails.
pub fn push(repo: &LocalRepository, options: &StashOptions) -> Result<Option<PushOutcome>> {
    push_with_hook(repo, options, |_| Ok(()))
}

#[doc(hidden)]
#[allow(clippy::too_many_lines)]
pub fn push_with_hook(
    repo: &LocalRepository,
    options: &StashOptions,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<Option<PushOutcome>> {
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
    let max_bytes = usize::try_from(policy.max_file_bytes)
        .unwrap_or(usize::MAX)
        .min(MAX_CAS_BYTES);

    let now = gix::date::Time::now_local_or_utc();
    let head_oid = reflog::head_oid(&live_view)?;
    if head_oid == reflog::zero_oid_in(live_view.object_format) {
        return Err(Error::UnsupportedRepository(
            "You do not have the initial commit yet".to_owned(),
        ));
    }
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let head_commit = read_commit(&mut reader, head_oid)?;
    let mut head_tree_map = BTreeMap::new();
    let mut head_gitlinks = BTreeMap::new();
    flatten_tree(
        &mut reader,
        head_commit.tree,
        b"",
        &mut head_tree_map,
        &mut head_gitlinks,
    )?;

    let (index_map, index_gitlinks, skip_worktree) = live_index
        .as_ref()
        .map(|index| split_index(index, repo.object_format()))
        .transpose()?
        .unwrap_or_default();

    let known_cas = crate::repository::known_cas_for_view(&live_view);
    let mut clean = RepoFilter::new_clean(
        repo,
        live_index.as_ref().unwrap_or_else(|| {
            // An unborn HEAD was refused above; a missing index still gets an empty filter input.
            static EMPTY: std::sync::OnceLock<gix::index::State> = std::sync::OnceLock::new();
            EMPTY.get_or_init(|| gix::index::State::new(ObjectFormat::Sha1.to_gix()))
        }),
    )?;

    let index_tree_oid = {
        let trees = commit::build_trees_from_index(live_index.as_ref(), repo.object_format())?;
        debug_assert!(!trees.is_empty());
        trees.last().expect("a root tree is always built").0
    };

    // Git's `stash_working_tree` writes the index tree into a temporary index and then
    // stages the worktree version of exactly the paths reported by `git diff-index HEAD`.
    // W therefore starts as the index tree (so a staged add whose worktree file is gone
    // keeps its staged blob) and only worktree modifications of paths Git can see are
    // overlaid. A HEAD-tracked path removed from the index (`D ` + `??`) is such a path:
    // Git stages the file that is still on disk into W even though it is now untracked.
    let mut worktree_map = index_map.clone();
    let mut new_blobs: BTreeMap<GitOid, Vec<u8>> = BTreeMap::new();
    if let Some(index) = &live_index {
        let mut effective_entry = |path: &BString| -> Result<Option<(FileKind, GitOid)>> {
            let Some(index_entry) = index_map.get(path) else {
                // `diff-index` only sees index-tracked paths; a worktree file that is
                // no longer in the index has no effective entry of its own.
                return Ok(None);
            };
            if skip_worktree.contains(path) {
                // Sparse entries stay absent on disk; their index blob is still W.
                return Ok(Some(*index_entry));
            }
            let Some(file) = live_view.files.iter().find(|file| file.path == *path) else {
                return Ok(None);
            };
            let raw = store.read_content_bounded(file.content, max_bytes)?;
            let (kind, bytes) = worktree_entry(file.kind, path, &raw, &mut clean, index)?;
            let oid = hash_object_in(ObjectKind::Blob, &bytes, repo.object_format());
            Ok(Some(if (kind, oid) == *index_entry {
                *index_entry
            } else {
                (kind, oid)
            }))
        };

        let candidates: BTreeSet<BString> = head_tree_map
            .keys()
            .chain(index_map.keys())
            .cloned()
            .collect();
        let mut changed = BTreeSet::new();
        for path in &candidates {
            if head_tree_map.get(path) != effective_entry(path)?.as_ref() {
                changed.insert(path.clone());
            }
        }
        for path in &changed {
            if skip_worktree.contains(path) {
                // Absent on disk by design: W keeps the index blob (already in the map).
                continue;
            }
            match live_view.files.iter().find(|file| file.path == *path) {
                Some(file) => {
                    let raw = store.read_content_bounded(file.content, max_bytes)?;
                    let (kind, bytes) = worktree_entry(file.kind, path, &raw, &mut clean, index)?;
                    let oid = hash_object_in(ObjectKind::Blob, &bytes, repo.object_format());
                    worktree_map.insert(path.clone(), (kind, oid));
                    if reader.read_physical(oid).is_err() {
                        new_blobs.insert(oid, bytes);
                    }
                }
                None => {
                    worktree_map.remove(path);
                }
            }
        }
    }

    let tracked_paths: BTreeSet<BString> = live_index
        .as_ref()
        .map(|index| {
            index
                .entries()
                .iter()
                .map(|entry| BString::from(entry.path(index).as_bytes()))
                .collect()
        })
        .unwrap_or_default();
    let untracked: Vec<(BString, FileKind, Vec<u8>)> = if options.include_untracked {
        live_view
            .files
            .iter()
            .filter(|file| !tracked_paths.contains(&file.path))
            .map(|file| {
                let bytes = store.read_content_bounded(file.content, max_bytes)?;
                Ok((file.path.clone(), file.kind, bytes))
            })
            .collect::<Result<Vec<_>>>()?
    } else {
        Vec::new()
    };

    // Git ignores gitlink-only changes when deciding whether there is anything to stash,
    // but once any regular file changes it records the index gitlinks in I/W as well.
    if trees_equal(&index_map, &head_tree_map)
        && trees_equal(&worktree_map, &head_tree_map)
        && untracked.is_empty()
    {
        return Ok(None);
    }

    let branch =
        match reset::trim_newline(live_view.head.as_slice()).strip_prefix(b"ref: refs/heads/") {
            Some(name) => BString::from(name.to_vec()),
            None => BString::from(b"(no branch)".to_vec()),
        };
    let short = &head_oid.to_hex()[..7];
    let subject = reflog::subject(head_commit.message.as_slice());
    let mut base = BString::from(Vec::new());
    base.extend_from_slice(&branch);
    base.extend_from_slice(b": ");
    base.extend_from_slice(short.as_bytes());
    base.push(b' ');
    base.extend_from_slice(&subject);
    let mut index_message = BString::from(b"index on ".to_vec());
    index_message.extend_from_slice(&base);
    index_message.push(b'\n');
    let index_commit = Commit {
        tree: index_tree_oid,
        parents: vec![head_oid],
        author: author_signature(repo, now)?,
        committer: committer_signature(repo, now)?,
        extra_headers: Vec::new(),
        message: index_message,
    };
    let index_oid = raw_commit_oid(&index_commit, repo.object_format());

    let mut generated: Vec<(GitOid, RawObject)> = Vec::new();
    generated.extend(commit::build_trees_from_index(
        live_index.as_ref(),
        repo.object_format(),
    )?);
    for (oid, bytes) in &new_blobs {
        generated.push((*oid, raw_blob(bytes)));
    }

    let mut untracked_commit = None;
    if options.include_untracked {
        let mut map = BTreeMap::new();
        for (path, kind, bytes) in &untracked {
            let oid = hash_object_in(ObjectKind::Blob, bytes, repo.object_format());
            map.insert(path.clone(), (*kind, oid));
            if reader.read_physical(oid).is_err() {
                new_blobs.insert(oid, bytes.clone());
                generated.push((oid, raw_blob(bytes)));
            }
        }
        let (u_tree_oid, u_trees) = tree_from_map(&map, &BTreeMap::new(), repo.object_format())?;
        generated.extend(u_trees);
        let mut message = BString::from(b"untracked files on ".to_vec());
        message.extend_from_slice(&base);
        message.push(b'\n');
        let commit = Commit {
            tree: u_tree_oid,
            parents: Vec::new(),
            author: author_signature(repo, now)?,
            committer: committer_signature(repo, now)?,
            extra_headers: Vec::new(),
            message,
        };
        let oid = raw_commit_oid(&commit, repo.object_format());
        generated.push((oid, raw_commit(&commit)));
        untracked_commit = Some((oid, u_tree_oid));
    }

    // The worktree tree records the index's gitlinks (Git never reads a submodule's
    // checked-out commit while creating a stash).
    let (w_tree_oid, w_trees) =
        tree_from_map(&worktree_map, &index_gitlinks, repo.object_format())?;
    generated.extend(w_trees);
    let mut w_message = BString::new(Vec::new());
    if let Some(message) = &options.message {
        let trimmed = message.trim_end();
        if trimmed.contains('\0') {
            return Err(Error::UnsupportedRepository(
                "stash message cannot contain NUL bytes".to_owned(),
            ));
        }
        w_message.extend_from_slice(b"On ");
        w_message.extend_from_slice(&branch);
        w_message.extend_from_slice(b": ");
        w_message.extend_from_slice(trimmed.as_bytes());
    } else {
        w_message.extend_from_slice(b"WIP on ");
        w_message.extend_from_slice(&base);
    }
    let mut parents = vec![head_oid, index_oid];
    if let Some((oid, _)) = untracked_commit {
        parents.push(oid);
    }
    let w_commit = Commit {
        tree: w_tree_oid,
        parents,
        author: author_signature(repo, now)?,
        committer: committer_signature(repo, now)?,
        extra_headers: Vec::new(),
        message: w_message.clone(),
    };
    let w_oid = raw_commit_oid(&w_commit, repo.object_format());
    generated.push((index_oid, raw_commit(&index_commit)));
    generated.push((w_oid, raw_commit(&w_commit)));

    let (pending_objects, _) =
        commit::persist_pending_objects(&store, &mut reader, &known_cas, generated)?;

    let committer = committer_signature(repo, now)?;
    let old_stash = reflog::lookup_stash_oid(&live_view)?;
    let line = reflog::format_line(
        old_stash.unwrap_or_else(|| reflog::zero_oid_in(live_view.object_format)),
        w_oid,
        &committer,
        &w_message,
    )?;
    let mut log_entries = reflog::parse_stash_log_in(
        live_view
            .refs
            .iter()
            .find(|(name, _)| name.as_slice() == STASH_LOG)
            .map(|(_, bytes)| bytes.as_slice())
            .unwrap_or_default(),
        live_view.object_format,
    )?;
    log_entries.push(StashLogEntry {
        old: old_stash.unwrap_or_else(|| reflog::zero_oid_in(live_view.object_format)),
        new: w_oid,
        raw: line,
    });

    let mut target_refs: Vec<(BString, BString)> = live_view
        .refs
        .iter()
        .filter(|(name, _)| name.as_slice() != STASH_REF && name.as_slice() != STASH_LOG)
        .cloned()
        .collect();
    target_refs.push((BString::from(STASH_REF.to_vec()), oid_line(w_oid)));
    target_refs.push((
        BString::from(STASH_LOG.to_vec()),
        reflog::serialize_stash_log(&log_entries),
    ));
    target_refs.sort_by(|left, right| left.0.cmp(&right.0));

    // After a push Git resets only the index to HEAD (including its gitlinks and sparse
    // flags); the submodule and skipped worktree paths stay exactly as they were.
    let target_index_bytes = reset::build_written_index_bytes(
        repo,
        &head_tree_map,
        &head_gitlinks,
        &skip_worktree,
        None,
    )?;
    let target_index_raw = decode_index(&target_index_bytes)?;
    let target_index =
        crate::repository::expand_index_from_git_dir(repo.git_dir(), &target_index_raw)?;
    // Paths whose W entry equals the HEAD entry are clean. Git's post-push reset
    // leaves their bytes alone, so keep the captured bytes verbatim instead of
    // re-smudging the HEAD blob (which would rewrite untouched CRLF/LF files
    // under core.autocrlf).
    let mut unchanged_paths = BTreeSet::new();
    for (path, entry) in &worktree_map {
        if head_tree_map.get(path) == Some(entry) {
            unchanged_paths.insert(path.clone());
        }
    }
    let target_files = reconcile_ignore_rules(
        repo,
        &store,
        &live_view,
        live_index.as_ref(),
        stashed_worktree_files(
            repo,
            &store,
            &live_view,
            &head_tree_map,
            &unchanged_paths,
            &untracked
                .iter()
                .map(|(path, _, _)| path.as_slice())
                .collect::<BTreeSet<_>>(),
            &live_index
                .as_ref()
                .map(|index| {
                    index
                        .entries()
                        .iter()
                        .map(|entry| BString::from(entry.path(index).as_bytes()))
                        .collect::<BTreeSet<_>>()
                })
                .unwrap_or_default(),
            &skip_worktree,
            &target_index,
            max_bytes,
        )?,
        &target_index,
        policy,
        &known_cas,
    )?;

    let target_view_id = build_target_view(
        &store,
        &objects,
        &known_cas,
        &pending_objects,
        live_view.head.clone(),
        target_refs,
        Some(&target_index_bytes),
        Some(&target_index_raw),
        target_files,
        live_view.ref_storage,
        &live_view.shallow_oids,
    )?;
    let target_view = store.read_view(target_view_id)?;
    verify_target_view(&store, &target_view, policy)?;
    let command = BString::from("stash push");
    let plan = plan_prepared(
        repo,
        &store,
        target_view_id,
        &target_view,
        Some(&target_index),
        command,
        None,
        None,
    )?
    .require_source(expected_head, live_view_id)?;
    ensure_no_foreign_locks(&repo.meta_root()?, &plan.actions)?;
    let operation_id = transaction::run_locked_with_hook(repo, &store, &lock, &plan, hook)?;
    Ok(Some(PushOutcome {
        operation_id,
        commit: w_oid,
        message: {
            let mut message = BString::from(b"Saved working directory and index state ".to_vec());
            message.extend_from_slice(&w_message);
            message
        },
        has_untracked: untracked_commit.is_some(),
    }))
}

fn trees_equal(
    map: &BTreeMap<BString, (FileKind, GitOid)>,
    head: &BTreeMap<BString, (FileKind, GitOid)>,
) -> bool {
    map == head
}

/// Clean a live worktree file the way Git does when staging it into W: symlink
/// targets are stored verbatim, other files pass through the repository's clean
/// filter (CRLF conversion, attributes), while the kind comes from the filesystem.
fn worktree_entry(
    file_kind: FileKind,
    path: &BString,
    raw: &[u8],
    clean: &mut RepoFilter<'_>,
    index: &gix::index::State,
) -> Result<(FileKind, Vec<u8>)> {
    if file_kind == FileKind::Symlink {
        return Ok((FileKind::Symlink, raw.to_vec()));
    }
    Ok((
        file_kind,
        clean.convert_to_git(path.as_slice(), raw, index)?,
    ))
}

/// File kind of a regular index entry. Gitlinks are handled separately.
fn file_kind_from_mode(mode: Mode) -> Result<FileKind> {
    match mode {
        Mode::FILE => Ok(FileKind::Regular),
        Mode::FILE_EXECUTABLE => Ok(FileKind::Executable),
        Mode::SYMLINK => Ok(FileKind::Symlink),
        _ => Err(Error::UnsupportedRepository(format!(
            "unsupported index entry mode {mode:?}"
        ))),
    }
}

fn index_oid(id: &gix::hash::ObjectId, format: ObjectFormat) -> Result<GitOid> {
    GitOid::from_raw(id.as_slice(), format)
}

/// Split an index into regular file entries, gitlinks, and skip-worktree paths.
#[allow(clippy::type_complexity)]
fn split_index(
    index: &gix::index::State,
    format: ObjectFormat,
) -> Result<(
    BTreeMap<BString, (FileKind, GitOid)>,
    BTreeMap<BString, GitOid>,
    BTreeSet<BString>,
)> {
    let mut files = BTreeMap::new();
    let mut gitlinks = BTreeMap::new();
    let mut skip_worktree = BTreeSet::new();
    for entry in index.entries() {
        let path = BString::from(entry.path(index).as_bytes());
        if entry.flags.contains(Flags::SKIP_WORKTREE) {
            skip_worktree.insert(path.clone());
        }
        if entry.mode == Mode::COMMIT {
            gitlinks.insert(path, index_oid(&entry.id, format)?);
        } else {
            files.insert(
                path,
                (
                    file_kind_from_mode(entry.mode)?,
                    index_oid(&entry.id, format)?,
                ),
            );
        }
    }
    Ok((files, gitlinks, skip_worktree))
}

fn tree_from_map(
    map: &BTreeMap<BString, (FileKind, GitOid)>,
    gitlinks: &BTreeMap<BString, GitOid>,
    format: ObjectFormat,
) -> Result<(GitOid, Vec<(GitOid, RawObject)>)> {
    let bytes = reset::build_index_bytes(map, gitlinks, &BTreeSet::new(), format)?;
    let index = decode_index(&bytes)?;
    let trees = commit::build_trees_from_index(Some(&index), format)?;
    let oid = trees.last().expect("a root tree is always built").0;
    Ok((oid, trees))
}

fn tree_oid_from_map(
    map: &BTreeMap<BString, (FileKind, GitOid)>,
    gitlinks: &BTreeMap<BString, GitOid>,
    format: ObjectFormat,
) -> Result<GitOid> {
    Ok(tree_from_map(map, gitlinks, format)?.0)
}

fn raw_blob(bytes: &[u8]) -> RawObject {
    RawObject {
        kind: ObjectKind::Blob,
        data: bytes.to_vec(),
    }
}

fn raw_commit(commit: &Commit) -> RawObject {
    RawObject {
        kind: ObjectKind::Commit,
        data: commit.serialize(),
    }
}

fn raw_commit_oid(commit: &Commit, format: ObjectFormat) -> GitOid {
    raw_commit(commit).id_in(format)
}

fn oid_line(oid: GitOid) -> BString {
    BString::from(format!("{oid}\n"))
}

fn author_signature(repo: &LocalRepository, now: gix::date::Time) -> Result<Signature> {
    commit::resolve_signature(
        repo,
        "author",
        "GIT_AUTHOR_NAME",
        "GIT_AUTHOR_EMAIL",
        "GIT_AUTHOR_DATE",
        now,
    )
}

fn committer_signature(repo: &LocalRepository, now: gix::date::Time) -> Result<Signature> {
    commit::resolve_signature(
        repo,
        "committer",
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
        "GIT_COMMITTER_DATE",
        now,
    )
}

#[allow(clippy::too_many_arguments)]
fn stashed_worktree_files(
    repo: &LocalRepository,
    store: &RecoveryStore,
    live_view: &View,
    target_map: &BTreeMap<BString, (FileKind, GitOid)>,
    unchanged_paths: &BTreeSet<BString>,
    removed_untracked: &BTreeSet<&[u8]>,
    live_tracked: &BTreeSet<BString>,
    skip_worktree: &BTreeSet<BString>,
    target_index: &gix::index::State,
    max_bytes: usize,
) -> Result<Vec<FileRecord>> {
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let mut smudge = RepoFilter::new_smudge(repo, target_index)?;
    let mut files = Vec::new();
    let mut seen = BTreeSet::new();
    for file in &live_view.files {
        if removed_untracked.contains(file.path.as_slice()) {
            continue;
        }
        if let Some((kind, oid)) = target_map.get(&file.path) {
            if unchanged_paths.contains(&file.path) {
                // Clean relative to HEAD: Git leaves these exact worktree bytes in place.
                files.push(file.clone());
            } else {
                let object = reader.read(*oid)?;
                let bytes =
                    smudge.convert_to_worktree(file.path.as_slice(), &object.data, max_bytes)?;
                let content = retention::persist_cas_with_known(store, &bytes, &BTreeSet::new())?;
                files.push(FileRecord {
                    path: file.path.clone(),
                    kind: *kind,
                    content,
                });
            }
            seen.insert(file.path.clone());
        }
        // Only live untracked paths that are not being stashed keep their exact bytes.
        // A path tracked in the pre-stash index but absent from HEAD is removed, like
        // `git reset --hard` after a push.
        else if !live_tracked.contains(&file.path) {
            files.push(file.clone());
            seen.insert(file.path.clone());
        }
    }
    for (path, (kind, oid)) in target_map {
        if seen.contains(path) || skip_worktree.contains(path) {
            // Skip-worktree entries are intentionally absent on disk; a stash must never
            // materialize them, even though they are present in the HEAD tree.
            continue;
        }
        let object = reader.read(*oid)?;
        let bytes = smudge.convert_to_worktree(path.as_slice(), &object.data, max_bytes)?;
        let content = retention::persist_cas_with_known(store, &bytes, &BTreeSet::new())?;
        files.push(FileRecord {
            path: path.clone(),
            kind: *kind,
            content,
        });
    }
    files.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(files)
}

#[allow(clippy::too_many_arguments)]
fn reconcile_ignore_rules(
    repo: &LocalRepository,
    store: &RecoveryStore,
    live_view: &View,
    live_index: Option<&gix::index::State>,
    target_files: Vec<FileRecord>,
    target_index: &gix::index::State,
    policy: crate::recovery::CapturePolicy,
    known_cas: &BTreeSet<ContentId>,
) -> Result<Vec<FileRecord>> {
    let mut target_map: BTreeMap<BString, FileRecord> = target_files
        .into_iter()
        .map(|file| (file.path.clone(), file))
        .collect();
    let live_map = crate::restore::file_map(live_view);
    let changed = live_view
        .files
        .iter()
        .filter(|file| is_gitignore_path(file.path.as_slice()))
        .any(|file| {
            target_map
                .get(&file.path)
                .is_none_or(|target| target.content != file.content)
        })
        || target_map
            .values()
            .filter(|file| is_gitignore_path(file.path.as_slice()))
            .any(|file| live_map.get(&file.path).map(|live| live.content) != Some(file.content));
    if !changed {
        return Ok(target_map.into_values().collect());
    }
    let worktree = CheckedRoot::open(repo.workdir())?;
    let payloads = capture_newly_unignored_files(
        repo,
        store,
        &worktree,
        live_view,
        live_index,
        &mut target_map,
        target_index,
        policy,
        None,
    )?;
    for payload in &payloads {
        retention::persist_cas_with_known(store, payload, known_cas)?;
    }
    Ok(target_map.into_values().collect())
}

#[allow(clippy::too_many_arguments)]
fn build_target_view(
    store: &RecoveryStore,
    objects: &ObjectStore,
    known_cas: &BTreeSet<ContentId>,
    pending_objects: &PendingObjectMap,
    head: BString,
    refs: Vec<(BString, BString)>,
    index_bytes: Option<&[u8]>,
    index: Option<&gix::index::State>,
    files: Vec<FileRecord>,
    ref_storage: crate::recovery::RefStorage,
    shallow_oids: &[GitOid],
) -> Result<ContentId> {
    let roots = retention::roots(head.as_slice(), &refs, index, objects.object_format())?;
    let shallow_set: BTreeSet<GitOid> = shallow_oids.iter().copied().collect();
    let retained = retention::retain_roots_with_objects(
        store,
        objects,
        roots,
        &shallow_set,
        pending_objects,
        known_cas,
    )?;
    let index_id = index_bytes
        .map(|bytes| retention::persist_cas_with_known(store, bytes, known_cas))
        .transpose()?;
    crate::recovery::check_view_size_for_shallow(
        head.len(),
        &refs,
        index_id.is_some(),
        files.iter().map(|file| file.path.len()),
        retained.len(),
        objects.object_format(),
        ref_storage,
        shallow_oids.len(),
    )?;
    let view = View {
        head,
        refs,
        index: index_id,
        files,
        retained_objects: retained,
        object_format: objects.object_format(),
        ref_storage,
        shallow_oids: shallow_oids.to_vec(),
        conflict_pseudo: Vec::new(),
    };
    store.put_view(&view)
}

// ---------------------------------------------------------------------------
// Apply / pop / drop
// ---------------------------------------------------------------------------

/// Apply a stash without dropping it, or apply and drop it in one transaction (`pop`).
///
/// # Errors
///
/// Returns an error if there is no such stash, a local modification would be overwritten,
/// the three-way merge conflicts, an untracked file collides with a restored entry, or the
/// journaled transaction fails. Nothing is mutated when a refusal happens.
pub fn apply(repo: &LocalRepository, stash: Option<&str>, pop: bool) -> Result<StashOutcome> {
    apply_with_hook(repo, stash, pop, false, |_| Ok(()))
}

#[doc(hidden)]
#[allow(clippy::too_many_lines)]
pub fn apply_with_hook(
    repo: &LocalRepository,
    stash: Option<&str>,
    pop: bool,
    restore_index: bool,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<StashOutcome> {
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
    let max_bytes = usize::try_from(policy.max_file_bytes)
        .unwrap_or(usize::MAX)
        .min(MAX_CAS_BYTES);
    let entries = reflog::parse_stash_log_in(
        live_view
            .refs
            .iter()
            .find(|(name, _)| name.as_slice() == STASH_LOG)
            .map(|(_, bytes)| bytes.as_slice())
            .unwrap_or_default(),
        live_view.object_format,
    )?;
    let position = resolve_stash_spec(&entries, stash)?;
    let file_position = entries.len() - 1 - position;
    let info = load_stash_info(repo, entries[file_position].new)?;

    let live_index = decode_view_index_readonly(repo.git_dir(), &live_view)?;
    let known_cas = crate::repository::known_cas_for_view(&live_view);
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let (current_map, current_gitlinks, skip_worktree) = live_index
        .as_ref()
        .map(|index| split_index(index, repo.object_format()))
        .transpose()?
        .unwrap_or_default();
    let current_tree_oid =
        tree_oid_from_map(&current_map, &current_gitlinks, repo.object_format())?;

    let merge_repo = repo.inner.clone().with_object_memory();
    // `git add` writes blobs but not the tree that the staged index denotes. The merge engine
    // reads its "ours" tree from the object database, so make the index trees visible in the
    // in-memory object store without writing them to `.git/objects`.
    for (_, raw) in commit::build_trees_from_index(live_index.as_ref(), repo.object_format())? {
        if raw.kind == ObjectKind::Tree {
            merge_repo
                .write_buf(gix::objs::Kind::Tree, &raw.data)
                .map_err(|error| Error::Gix(error.to_string()))?;
        }
    }
    let has_index =
        restore_index && info.i_tree != info.base_tree && current_tree_oid != info.i_tree;
    let recreated_index = if has_index {
        let recreated = restore_stashed_index(
            &mut reader,
            &info,
            &current_map,
            &current_gitlinks,
            repo.object_format(),
        )?;
        // Git only restores the stashed index diff when the live index it starts from is
        // exactly the working state it just refreshed. Any other staged change would be
        // overwritten by that reset, so refuse before touching the index.
        let head_tree_oid = repo
            .inner
            .head_tree_id()
            .ok()
            .map(|id| GitOid::from_raw(id.as_bytes(), repo.object_format()))
            .transpose()?;
        if head_tree_oid != Some(current_tree_oid) {
            let mut head_map = BTreeMap::new();
            let mut head_gitlinks = BTreeMap::new();
            if let Some(head_tree) = head_tree_oid {
                flatten_tree(
                    &mut reader,
                    head_tree,
                    b"",
                    &mut head_map,
                    &mut head_gitlinks,
                )?;
            }
            let paths: BTreeSet<&BString> = current_map
                .keys()
                .chain(current_gitlinks.keys())
                .chain(head_map.keys())
                .chain(head_gitlinks.keys())
                .collect();
            let staged: Vec<String> = paths
                .into_iter()
                .filter(|path| {
                    current_map.get(*path) != head_map.get(*path)
                        || current_gitlinks.get(*path) != head_gitlinks.get(*path)
                })
                .map(|path| {
                    format!(
                        "  {}",
                        crate::transaction::escape_path_bytes(path.as_slice())
                    )
                })
                .collect();
            return Err(Error::UnsupportedRepository(format!(
                "Your local changes to the following files would be overwritten by merge:\n{}\nIndex was not unstashed.",
                staged.join("\n")
            )));
        }
        Some(recreated)
    } else {
        None
    };

    let changed_paths: BTreeSet<BString> = {
        let mut base_map = BTreeMap::new();
        let mut base_gitlinks = BTreeMap::new();
        flatten_tree(
            &mut reader,
            info.base_tree,
            b"",
            &mut base_map,
            &mut base_gitlinks,
        )?;
        let mut w_map = BTreeMap::new();
        let mut w_gitlinks = BTreeMap::new();
        flatten_tree(&mut reader, info.w_tree, b"", &mut w_map, &mut w_gitlinks)?;
        base_map
            .keys()
            .chain(w_map.keys())
            .chain(base_gitlinks.keys())
            .chain(w_gitlinks.keys())
            .filter(|path| {
                base_map.get(*path) != w_map.get(*path)
                    || base_gitlinks.get(*path) != w_gitlinks.get(*path)
            })
            .cloned()
            .collect()
    };
    if !changed_paths.is_empty() {
        let mut filter =
            RepoFilter::new_clean(repo, live_index.as_ref().unwrap_or_else(|| empty_index()))?;
        let mut overwritten = Vec::new();
        for path in &changed_paths {
            let index_entry = current_map.get(path);
            let live_file = live_view.files.iter().find(|file| file.path == *path);
            let matches_index = match (index_entry, live_file) {
                (None, None) => true,
                (Some((kind, oid)), Some(file)) if *kind == file.kind => {
                    let bytes = store.read_content_bounded(file.content, max_bytes)?;
                    let converted = if file.kind == FileKind::Symlink {
                        bytes
                    } else {
                        filter.convert_to_git(
                            path.as_slice(),
                            &bytes,
                            live_index.as_ref().unwrap_or_else(|| empty_index()),
                        )?
                    };
                    hash_object_in(ObjectKind::Blob, &converted, repo.object_format()) == *oid
                }
                _ => false,
            };
            if !matches_index {
                overwritten.push(format!(
                    "\t{}",
                    crate::transaction::escape_path_bytes(path.as_slice())
                ));
            }
        }
        if !overwritten.is_empty() {
            return Err(Error::UnsupportedRepository(format!(
                "Your local changes to the following files would be overwritten by merge:\n{}\nPlease commit your changes or stash them before you merge.\nAborting",
                overwritten.join("\n")
            )));
        }
    }

    let options = merge_repo
        .tree_merge_options()
        .map_err(|error| Error::Gix(error.to_string()))?;
    let labels = gix::merge::blob::builtin_driver::text::Labels {
        ancestor: Some(b"Stash base".as_bstr()),
        current: Some(b"Updated upstream".as_bstr()),
        other: Some(b"Stashed changes".as_bstr()),
    };
    let outcome = merge_repo
        .merge_trees(
            gix_oid(info.base_tree),
            gix_oid(current_tree_oid),
            gix_oid(info.w_tree),
            labels,
            options,
        )
        .map_err(|error| Error::Gix(error.to_string()))?;
    if outcome.has_unresolved_conflicts(gix::merge::tree::TreatAsUnresolved::git()) {
        return Err(Error::UnsupportedRepository(
            "stash apply would conflict; resolve the changes manually before applying".to_owned(),
        ));
    }
    let mut editor = outcome.tree;
    let merged_tree = editor
        .write()
        .map_err(|error| Error::Gix(error.to_string()))?;
    let merged_tree_oid = GitOid::from_raw(
        merged_tree.as_bytes(),
        if merged_tree.as_bytes().len() == 32 {
            ObjectFormat::Sha256
        } else {
            ObjectFormat::Sha1
        },
    )?;

    let mut merged_map = BTreeMap::new();
    let mut merged_gitlinks = BTreeMap::new();
    flatten_gix_tree(
        &merge_repo,
        merged_tree_oid,
        b"",
        &mut merged_map,
        &mut merged_gitlinks,
    )?;
    let mut pending_objects = PendingObjectMap::new();
    collect_pending_objects(
        repo.git_dir(),
        &store,
        &merge_repo,
        merged_tree_oid,
        &mut pending_objects,
    )?;

    let (index_map, index_gitlinks) = if let Some((map, gitlinks)) = recreated_index {
        // `--index` restores the stashed index (or the current index with the staged stash
        // diff applied), independently of the three-way worktree merge.
        (map, gitlinks)
    } else {
        // Git's `unstage_changes_unless_new`: merge results for paths that already existed in
        // the index are unstaged, while newly added paths remain staged.
        let mut index_map = merged_map.clone();
        for (path, entry) in &current_map {
            index_map.insert(path.clone(), *entry);
        }
        // A gitlink already in the index is unstaged like any other existing path; a newly
        // added gitlink stays staged. Skip-worktree flags survive the apply verbatim.
        let mut index_gitlinks = current_gitlinks.clone();
        for (path, oid) in &merged_gitlinks {
            index_gitlinks.entry(path.clone()).or_insert(*oid);
        }
        (index_map, index_gitlinks)
    };
    let target_index_bytes =
        reset::build_written_index_bytes(repo, &index_map, &index_gitlinks, &skip_worktree, None)?;
    let target_index_raw = decode_index(&target_index_bytes)?;
    let target_index =
        crate::repository::expand_index_from_git_dir(repo.git_dir(), &target_index_raw)?;

    let mut pending_worktree_files: Vec<FileRecord> = Vec::new();
    let u_paths: BTreeSet<BString> = if let Some(u_tree) = info.u_tree {
        let mut u_map = BTreeMap::new();
        let mut u_gitlinks = BTreeMap::new();
        flatten_tree(&mut reader, u_tree, b"", &mut u_map, &mut u_gitlinks)?;
        for path in u_map.keys() {
            if live_view.files.iter().any(|file| file.path == *path) || index_map.contains_key(path)
            {
                return Err(Error::UnsupportedRepository(format!(
                    "untracked file {} would be overwritten by stash apply",
                    crate::transaction::escape_path_bytes(path.as_slice())
                )));
            }
        }
        for (path, (kind, oid)) in &u_map {
            let bytes = reader.read(*oid)?.data;
            let converted = if *kind == FileKind::Symlink {
                bytes
            } else {
                let mut smudge = RepoFilter::new_smudge(repo, &target_index)?;
                smudge.convert_to_worktree(path.as_slice(), &bytes, max_bytes)?
            };
            let content = retention::persist_cas_with_known(&store, &converted, &known_cas)?;
            pending_worktree_files.push(FileRecord {
                path: path.clone(),
                kind: *kind,
                content,
            });
        }
        u_map.keys().cloned().collect()
    } else {
        BTreeSet::new()
    };

    let mut target_files = Vec::new();
    let mut seen = BTreeSet::new();
    for file in &live_view.files {
        if u_paths.contains(&file.path) {
            continue;
        }
        if let Some((kind, oid)) = merged_map.get(&file.path) {
            if current_map.get(&file.path) == Some(&(*kind, *oid)) {
                target_files.push(file.clone());
            } else {
                target_files.push(write_from_blob(
                    &store,
                    repo,
                    &merge_repo,
                    *oid,
                    file.path.as_slice(),
                    *kind,
                    &target_index,
                    max_bytes,
                )?);
            }
            seen.insert(file.path.clone());
        } else if !current_map.contains_key(&file.path) {
            // A tracked path absent from the merged tree is deleted by the stash; a live
            // untracked path not touched by the stash keeps its exact captured bytes.
            target_files.push(file.clone());
            seen.insert(file.path.clone());
        }
    }
    for (path, (kind, oid)) in &merged_map {
        if seen.contains(path)
            || skip_worktree.contains(path)
            || current_map.get(path) == Some(&(*kind, *oid))
        {
            // Sparse entries stay absent from the worktree; their flags and blobs are
            // carried in the index instead.
            continue;
        }
        target_files.push(write_from_blob(
            &store,
            repo,
            &merge_repo,
            *oid,
            path.as_slice(),
            *kind,
            &target_index,
            max_bytes,
        )?);
    }
    target_files.extend(pending_worktree_files);
    target_files.sort_by(|left, right| left.path.cmp(&right.path));
    target_files.dedup_by(|left, right| left.path == right.path);
    target_files = reconcile_ignore_rules(
        repo,
        &store,
        &live_view,
        live_index.as_ref(),
        target_files,
        &target_index,
        policy,
        &known_cas,
    )?;

    let (mut target_refs, mut command) = if pop {
        let (refs, _) = drop_refs(&live_view, position)?;
        (refs, BString::from("stash pop"))
    } else {
        (live_view.refs.clone(), BString::from("stash apply"))
    };
    if restore_index {
        command.extend_from_slice(b" --index");
    }
    target_refs.sort_by(|left, right| left.0.cmp(&right.0));

    let target_view_id = build_target_view(
        &store,
        &objects,
        &known_cas,
        &pending_objects,
        live_view.head.clone(),
        target_refs,
        Some(&target_index_bytes),
        Some(&target_index_raw),
        target_files,
        live_view.ref_storage,
        &live_view.shallow_oids,
    )?;
    let target_view = store.read_view(target_view_id)?;
    verify_target_view(&store, &target_view, policy)?;
    let plan = plan_prepared(
        repo,
        &store,
        target_view_id,
        &target_view,
        Some(&target_index),
        command,
        None,
        None,
    )?
    .require_source(expected_head, live_view_id)?;
    ensure_no_foreign_locks(&repo.meta_root()?, &plan.actions)?;
    let operation_id = transaction::run_locked_with_hook(repo, &store, &lock, &plan, hook)?;
    let message = if pop {
        let mut message = BString::from(b"Dropped refs/stash@{".to_vec());
        message.extend_from_slice(position.to_string().as_bytes());
        message.extend_from_slice(b"} (");
        message.extend_from_slice(info.w_oid.to_hex().as_bytes());
        message.push(b')');
        message
    } else {
        BString::new(Vec::new())
    };
    Ok(StashOutcome {
        operation_id,
        commit: info.w_oid,
        message,
    })
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn restore_stashed_index(
    reader: &mut BoundedReader,
    info: &StashInfo,
    current_map: &BTreeMap<BString, (FileKind, GitOid)>,
    current_gitlinks: &BTreeMap<BString, GitOid>,
    format: ObjectFormat,
) -> Result<(
    BTreeMap<BString, (FileKind, GitOid)>,
    BTreeMap<BString, GitOid>,
)> {
    let mut base_map = BTreeMap::new();
    let mut base_gitlinks = BTreeMap::new();
    flatten_tree(
        reader,
        info.base_tree,
        b"",
        &mut base_map,
        &mut base_gitlinks,
    )?;
    let mut index_map = BTreeMap::new();
    let mut index_gitlinks = BTreeMap::new();
    flatten_tree(
        reader,
        info.i_tree,
        b"",
        &mut index_map,
        &mut index_gitlinks,
    )?;

    let conflict =
        || Error::UnsupportedRepository("Conflicts in index. Try without --index.".to_owned());
    let mut map = current_map.clone();
    let mut gitlinks = current_gitlinks.clone();

    let mut paths: BTreeSet<&BString> = base_map.keys().collect();
    paths.extend(index_map.keys());
    paths.extend(base_gitlinks.keys());
    paths.extend(index_gitlinks.keys());
    for path in paths {
        if base_gitlinks.get(path) != index_gitlinks.get(path) {
            // The path changes representation: a regular file and a gitlink cannot coexist in
            // the same index, so move the entry between the two maps.
            if current_gitlinks.get(path) != base_gitlinks.get(path)
                || map.get(path) != base_map.get(path)
            {
                return Err(conflict());
            }
            if let Some(oid) = index_gitlinks.get(path) {
                map.remove(path);
                gitlinks.insert(path.clone(), *oid);
            } else {
                gitlinks.remove(path);
                if let Some(entry) = index_map.get(path) {
                    map.insert(path.clone(), *entry);
                } else {
                    map.remove(path);
                }
            }
            continue;
        }
        let base = base_map.get(path);
        let target = index_map.get(path);
        if base == target {
            continue;
        }
        match (base, target) {
            (None, Some((kind, oid))) => {
                if map.contains_key(path) || gitlinks.contains_key(path) {
                    return Err(conflict());
                }
                map.insert(path.clone(), (*kind, *oid));
            }
            (Some((_, base_oid)), None) => {
                let current = map.get(path).ok_or_else(conflict)?;
                let base = reader.read(*base_oid)?.data;
                let current_bytes = reader.read(current.1)?.data;
                if is_binary(&base) || is_binary(&current_bytes) {
                    if base != current_bytes {
                        return Err(conflict());
                    }
                } else if crate::patch::apply_text_patch(&base, &[], &current_bytes)?.is_none() {
                    return Err(conflict());
                }
                map.remove(path);
            }
            (Some((_, base_oid)), Some((target_kind, target_oid))) => {
                let current = map.get(path).ok_or_else(conflict)?;
                let base = reader.read(*base_oid)?.data;
                let target = reader.read(*target_oid)?.data;
                let current_bytes = reader.read(current.1)?.data;
                let patched = if is_binary(&base) || is_binary(&target) || is_binary(&current_bytes)
                {
                    if base == current_bytes {
                        target
                    } else {
                        return Err(conflict());
                    }
                } else {
                    crate::patch::apply_text_patch(&base, &target, &current_bytes)?
                        .ok_or_else(conflict)?
                };
                let oid = hash_object_in(ObjectKind::Blob, &patched, format);
                map.insert(path.clone(), (*target_kind, oid));
            }
            (None, None) => {}
        }
    }
    Ok((map, gitlinks))
}

/// Git's `buffer_is_binary` only sniffs the first 8000 bytes for a NUL.
fn is_binary(bytes: &[u8]) -> bool {
    bytes[..bytes.len().min(8000)].contains(&0)
}

/// Drop a stash entry, rewriting the reflog and updating or deleting `refs/stash`.
///
/// # Errors
///
/// Returns an error if there is no such stash, the stash reflog is malformed, or the journaled
/// transaction fails.
pub fn drop(repo: &LocalRepository, stash: Option<&str>) -> Result<StashOutcome> {
    drop_with_hook(repo, stash, |_| Ok(()))
}

#[doc(hidden)]
pub fn drop_with_hook(
    repo: &LocalRepository,
    stash: Option<&str>,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<StashOutcome> {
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
    let entries = reflog::parse_stash_log_in(
        live_view
            .refs
            .iter()
            .find(|(name, _)| name.as_slice() == STASH_LOG)
            .map(|(_, bytes)| bytes.as_slice())
            .unwrap_or_default(),
        live_view.object_format,
    )?;
    let position = resolve_stash_spec(&entries, stash)?;
    let (removed, _) = reflog::drop_stash_entry(&entries, position)?;
    let (target_refs, _) = drop_refs(&live_view, position)?;
    let target_index = decode_view_index_readonly(repo.git_dir(), &live_view)?;
    let target_view_id = build_target_view(
        &store,
        &ObjectStore::open(repo.git_dir())?,
        &crate::repository::known_cas_for_view(&live_view),
        &PendingObjectMap::new(),
        live_view.head.clone(),
        target_refs,
        live_view
            .index
            .map(|id| store.read_content(id))
            .transpose()?
            .as_deref(),
        target_index.as_ref(),
        live_view.files.clone(),
        live_view.ref_storage,
        &live_view.shallow_oids,
    )?;
    let target_view = store.read_view(target_view_id)?;
    verify_target_view(&store, &target_view, policy)?;
    let plan = plan_prepared(
        repo,
        &store,
        target_view_id,
        &target_view,
        target_index.as_ref(),
        BString::from("stash drop"),
        None,
        None,
    )?
    .require_source(expected_head, live_view_id)?;
    ensure_no_foreign_locks(&repo.meta_root()?, &plan.actions)?;
    let operation_id = transaction::run_locked_with_hook(repo, &store, &lock, &plan, hook)?;
    let mut message = BString::from(b"Dropped stash@{".to_vec());
    message.extend_from_slice(position.to_string().as_bytes());
    message.extend_from_slice(b"} (");
    message.extend_from_slice(removed.new.to_hex().as_bytes());
    message.push(b')');
    Ok(StashOutcome {
        operation_id,
        commit: removed.new,
        message,
    })
}

fn drop_refs(live_view: &View, position: usize) -> Result<(Vec<(BString, BString)>, GitOid)> {
    let entries = reflog::parse_stash_log_in(
        live_view
            .refs
            .iter()
            .find(|(name, _)| name.as_slice() == STASH_LOG)
            .map(|(_, bytes)| bytes.as_slice())
            .unwrap_or_default(),
        live_view.object_format,
    )?;
    let (removed, updated) = reflog::drop_stash_entry(&entries, position)?;
    let mut refs: Vec<(BString, BString)> = live_view
        .refs
        .iter()
        .filter(|(name, _)| name.as_slice() != STASH_REF && name.as_slice() != STASH_LOG)
        .cloned()
        .collect();
    if let Some(last) = updated.last() {
        refs.push((BString::from(STASH_REF.to_vec()), oid_line(last.new)));
        refs.push((
            BString::from(STASH_LOG.to_vec()),
            reflog::serialize_stash_log(&updated),
        ));
    }
    refs.sort_by(|left, right| left.0.cmp(&right.0));
    Ok((refs, removed.new))
}

fn empty_index() -> &'static gix::index::State {
    static EMPTY: std::sync::OnceLock<gix::index::State> = std::sync::OnceLock::new();
    EMPTY.get_or_init(|| gix::index::State::new(ObjectFormat::Sha1.to_gix()))
}

fn gix_oid(oid: GitOid) -> gix::ObjectId {
    gix::ObjectId::from_bytes_or_panic(oid.as_slice())
}

fn flatten_gix_tree(
    repo: &gix::Repository,
    tree: GitOid,
    prefix: &[u8],
    out: &mut BTreeMap<BString, (FileKind, GitOid)>,
    gitlinks: &mut BTreeMap<BString, GitOid>,
) -> Result<()> {
    let object = repo
        .find_object(gix_oid(tree))
        .map_err(|error| Error::Gix(error.to_string()))?;
    if object.kind != gix::objs::Kind::Tree {
        return Err(Error::CorruptObject(format!(
            "object {tree} is a {}, expected tree",
            from_gix_kind(object.kind)
        )));
    }
    let parsed = Tree::parse_in(&object.data, tree.format())?;
    for entry in parsed.entries {
        let name = entry.name.as_slice();
        if name.is_empty()
            || name.contains(&b'/')
            || name.contains(&0)
            || name == b".git"
            || name == b"."
            || name == b".."
        {
            return Err(Error::UnsupportedRepository(
                "merged tree contains an unsafe path component".to_owned(),
            ));
        }
        let mut rel = prefix.to_vec();
        if !rel.is_empty() {
            rel.push(b'/');
        }
        rel.extend_from_slice(name);
        match entry.mode {
            TreeMode::Directory => flatten_gix_tree(repo, entry.oid, &rel, out, gitlinks)?,
            TreeMode::File => {
                out.insert(BString::from(rel), (FileKind::Regular, entry.oid));
            }
            TreeMode::Executable => {
                out.insert(BString::from(rel), (FileKind::Executable, entry.oid));
            }
            TreeMode::Symlink => {
                out.insert(BString::from(rel), (FileKind::Symlink, entry.oid));
            }
            TreeMode::Gitlink => {
                // The pinned commit belongs to the submodule's object store; only the
                // superproject's index entry is updated, never the submodule worktree.
                gitlinks.insert(BString::from(rel), entry.oid);
            }
        }
    }
    Ok(())
}

fn collect_pending_objects(
    git_dir: &Path,
    store: &RecoveryStore,
    repo: &gix::Repository,
    tree: GitOid,
    out: &mut PendingObjectMap,
) -> Result<()> {
    let mut pending = vec![tree];
    let mut seen = BTreeSet::new();
    while let Some(oid) = pending.pop() {
        if !seen.insert(oid) {
            continue;
        }
        if ObjectStore::open(git_dir)?
            .bounded_reader(MAX_OBJECT_BYTES)?
            .read_physical(oid)
            .is_ok()
        {
            continue;
        }
        let object = repo
            .find_object(gix_oid(oid))
            .map_err(|error| Error::Gix(error.to_string()))?;
        let kind = match object.kind {
            gix::objs::Kind::Tree => ObjectKind::Tree,
            gix::objs::Kind::Blob => ObjectKind::Blob,
            gix::objs::Kind::Commit => ObjectKind::Commit,
            gix::objs::Kind::Tag => ObjectKind::Tag,
        };
        if kind == ObjectKind::Tree {
            for entry in Tree::parse_in(&object.data, tree.format())?.entries {
                // A gitlink's commit lives in the submodule's object store and is never
                // rehydrated into the superproject's.
                if entry.mode != TreeMode::Gitlink {
                    pending.push(entry.oid);
                }
            }
        }
        let raw = RawObject {
            kind,
            data: object.data.clone(),
        };
        let content =
            retention::persist_cas_with_known(store, &raw.canonical_bytes(), &BTreeSet::new())?;
        out.insert(oid, (raw, content));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_from_blob(
    store: &RecoveryStore,
    local_repo: &LocalRepository,
    merge_repo: &gix::Repository,
    oid: GitOid,
    path: &[u8],
    kind: FileKind,
    target_index: &gix::index::State,
    max_bytes: usize,
) -> Result<FileRecord> {
    let object = merge_repo
        .find_object(gix_oid(oid))
        .map_err(|error| Error::Gix(error.to_string()))?;
    let converted = if kind == FileKind::Symlink {
        object.data.clone()
    } else {
        let mut smudge = RepoFilter::new_smudge(local_repo, target_index)?;
        smudge.convert_to_worktree(path, &object.data, max_bytes)?
    };
    let content = retention::persist_cas_with_known(store, &converted, &BTreeSet::new())?;
    Ok(FileRecord {
        path: BString::from(path.to_vec()),
        kind,
        content,
    })
}
