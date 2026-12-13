//! Path-scoped `git2 restore` over the verified restore planner and pending journal.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use bstr::{BString, ByteSlice};
use gix::ignore::glob::pattern::Case;
use gix::index::entry::{Flags, Mode, Stat};

use crate::object::{Commit, GitOid, ObjectFormat, ObjectKind, Tag};
use crate::paths::CheckedRoot;
use crate::pathspec::Pathspec;
use crate::recovery::{ContentId, FileKind, FileRecord, MAX_CAS_BYTES, RecoveryStore, View};
use crate::refs;
use crate::repository::{LocalRepository, decode_index, known_cas_for_view, validate_index};
use crate::reset::{flatten_tree, persist_target_view, trim_newline};
use crate::restore::{
    self, IgnoreProfile, MAX_SYMLINK_TARGET_BYTES, decode_view_index_readonly,
    ensure_no_foreign_locks, file_map, gitlink_set, tracked_set,
};
use crate::retention::{self, MAX_OBJECT_BYTES};
use crate::stage::RepoFilter;
use crate::store::{BoundedReader, ObjectStore};
use crate::transaction::{self, Failpoint, MutationPlan, escape_path_bytes};
use crate::{Error, Result};

const MAX_REVISION_HOPS: usize = 32;
const MAX_COMMAND_BYTES: usize = 4096;

/// Which surfaces a path-scoped restore updates and where its blobs come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathRestoreOptions {
    /// Restore the index entries for the matched paths.
    pub staged: bool,
    /// Restore the worktree files for the matched paths.
    pub worktree: bool,
    /// Revision used as the source (`HEAD` or the index depending on the mode when absent).
    pub source: Option<String>,
    /// Match only paths present in the source tree instead of the union with the index.
    ///
    /// `git checkout <tree-ish> -- <pathspec>` uses this: it never touches index-only paths,
    /// unlike `git restore --source <tree-ish>`.
    pub source_only: bool,
}

/// Summary returned after a durable path-scoped restore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathRestoreOutcome {
    pub operation_id: ContentId,
    pub after_view: ContentId,
    pub matched_paths: usize,
}

#[derive(Clone, Copy)]
pub(crate) struct IndexInfo {
    pub(crate) stat: Stat,
    pub(crate) flags: Flags,
    pub(crate) mode: Mode,
    pub(crate) oid: GitOid,
}

struct PreparedPath {
    live_view_id: ContentId,
    live_view: View,
    view: View,
    index: Option<gix::index::State>,
    index_bytes: Option<Vec<u8>>,
    bytes: BTreeMap<ContentId, Vec<u8>>,
    cas_writes: Vec<Vec<u8>>,
    command: BString,
    matched_paths: usize,
}

impl PreparedPath {
    fn view_id(&self) -> Result<ContentId> {
        Ok(ContentId::for_bytes(&self.view.encode()?))
    }
}

/// Prepare and preview a literal path-scoped restore without writing any repository state.
///
/// # Errors
///
/// Returns an error if a pending transaction exists, the repository is not adopted, a path
/// escapes the worktree or matches nothing, an index entry is unmerged, the source revision or
/// tree is unsupported, an external filter applies, or the resulting view cannot be verified.
pub fn plan(
    repo: &LocalRepository,
    cwd: &Path,
    options: &PathRestoreOptions,
    paths: &[OsString],
) -> Result<MutationPlan> {
    ensure_adopted(repo)?;
    let store = RecoveryStore::open(repo.git_dir())?.with_format(repo.object_format());
    reject_pending(&store)?;
    let head = store.head()?;
    let prepared = prepare(repo, cwd, &store, options, paths)?;
    let target = prepared.view_id()?;
    restore::plan_prepared(
        repo,
        &store,
        target,
        &prepared.view,
        prepared.index.as_ref(),
        prepared.command,
        Some(&prepared.bytes),
        None,
    )?
    .require_source(head, prepared.live_view_id)
}

/// Apply a literal path-scoped restore through the pending transaction journal.
///
/// # Errors
///
/// Returns an error if planning refuses the transition, a foreign Git lock exists, live state
/// diverges, or durable execution fails.
pub fn apply(
    repo: &LocalRepository,
    cwd: &Path,
    options: &PathRestoreOptions,
    paths: &[OsString],
) -> Result<PathRestoreOutcome> {
    apply_with_hook(repo, cwd, options, paths, |_| Ok(()))
}

#[doc(hidden)]
pub fn apply_with_hook(
    repo: &LocalRepository,
    cwd: &Path,
    options: &PathRestoreOptions,
    paths: &[OsString],
    mut hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<PathRestoreOutcome> {
    ensure_adopted(repo)?;
    let store = RecoveryStore::open(repo.git_dir())?.with_format(repo.object_format());
    let lock = store.try_lock()?;
    reject_pending(&store)?;
    repo.import_external_changes_locked(&store, &lock)?;
    let head = store.head()?;
    let prepared = prepare(repo, cwd, &store, options, paths)?;

    let objects = ObjectStore::open(repo.git_dir())?;
    let known_cas = known_cas_for_view(&prepared.live_view);
    let target = persist_target_view(
        &store,
        &objects,
        &known_cas,
        prepared.view.head.clone(),
        prepared.view.refs.clone(),
        prepared.index_bytes.as_deref(),
        prepared.view.files.clone(),
        prepared.cas_writes.clone(),
        prepared.view.ref_storage,
        &prepared.view.shallow_oids,
    )?;
    debug_assert_eq!(target, prepared.view_id()?);

    hook(Failpoint::BeforeRestorePlan)?;
    let plan = restore::plan_prepared(
        repo,
        &store,
        target,
        &prepared.view,
        prepared.index.as_ref(),
        prepared.command,
        Some(&prepared.bytes),
        None,
    )?
    .require_source(head, prepared.live_view_id)?;
    ensure_no_foreign_locks(&repo.meta_root()?, &plan.actions)?;
    let operation_id = transaction::run_locked_with_hook(repo, &store, &lock, &plan, hook)?;
    Ok(PathRestoreOutcome {
        operation_id,
        after_view: target,
        matched_paths: prepared.matched_paths,
    })
}

fn ensure_adopted(repo: &LocalRepository) -> Result<()> {
    if !RecoveryStore::exists(repo.git_dir())? {
        return Err(Error::UnsupportedRepository(
            "run `git2 adopt` before restoring paths".to_owned(),
        ));
    }
    Ok(())
}

fn reject_pending(store: &RecoveryStore) -> Result<()> {
    if store.has_pending()? {
        return Err(Error::UnsupportedRepository(
            "a pending transaction exists; reconcile or inspect it with `recover` first".to_owned(),
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn prepare(
    repo: &LocalRepository,
    cwd: &Path,
    store: &RecoveryStore,
    options: &PathRestoreOptions,
    paths: &[OsString],
) -> Result<PreparedPath> {
    if paths.is_empty() {
        return Err(Error::UnsupportedRepository(
            "nothing specified, nothing restored; provide pathspecs".to_owned(),
        ));
    }
    let policy = store.policy()?;
    let (live_view_id, live_view) = repo.capture_live_view_readonly(policy)?;
    let live_index = decode_view_index_readonly(repo.git_dir(), &live_view)?;
    let base_index = live_index
        .clone()
        .unwrap_or_else(|| gix::index::State::new(repo.object_format().to_gix()));
    let specs = Pathspec::parse(repo.workdir(), cwd, paths)?;

    let (staged, mut worktree) = (options.staged, options.worktree);
    if !staged && !worktree {
        worktree = true;
    }

    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let source_tree = match options.source.as_deref() {
        Some(rev) => resolve_source_tree(repo, &mut reader, rev)?,
        None if staged => head_tree(&mut reader, &live_view)?,
        None => index_tree(&base_index, repo.object_format())?,
    };

    let tracked = tracked_set(Some(&base_index));
    let live_map = file_map(&live_view);
    let mut matched = BTreeSet::new();
    for path in source_tree
        .files
        .keys()
        .chain(source_tree.gitlinks.keys())
        .chain(tracked.iter().filter(|_| !options.source_only))
    {
        if specs.matches(path.as_slice(), false) {
            matched.insert(path.clone());
        }
    }
    let index_gitlinks = gitlink_set(Some(&base_index));
    for path in &matched {
        if source_tree.gitlinks.contains_key(path) || index_gitlinks.contains(path) {
            return Err(Error::UnsupportedRepository(format!(
                "path-scoped restore of submodule {} is not supported; use `git2 restore --view` instead",
                escape_path_bytes(path.as_slice())
            )));
        }
    }
    if let Some(unmatched) = specs.unmatched().next() {
        return Err(Error::UnsupportedRepository(format!(
            "pathspec {} did not match any files",
            escape_path_bytes(unmatched.as_slice())
        )));
    }

    for path in &matched {
        if base_index
            .entry_by_path(path.as_bstr())
            .is_some_and(|entry| {
                entry
                    .flags
                    .contains(gix::index::entry::Flags::SKIP_WORKTREE)
            })
        {
            return Err(Error::UnsupportedRepository(format!(
                "path {} is marked skip-worktree; git2 restore does not support skip-worktree paths",
                escape_path_bytes(path.as_slice())
            )));
        }
    }

    for entry in base_index.entries() {
        let path = BString::from(entry.path(&base_index).as_bytes());
        if matched.contains(&path) {
            if entry.stage_raw() != 0 {
                return Err(Error::UnsupportedRepository(format!(
                    "unmerged entry for {} cannot be restored",
                    escape_path_bytes(path.as_slice())
                )));
            }
            if entry
                .flags
                .contains(gix::index::entry::Flags::INTENT_TO_ADD)
            {
                return Err(Error::UnsupportedRepository(format!(
                    "intent-to-add entry for {} cannot be restored",
                    escape_path_bytes(path.as_slice())
                )));
            }
        }
    }

    let mut new_index = extract_index_map_preserving_gitlinks(&base_index, repo.object_format())?;
    let mut written_paths = BTreeSet::new();
    for path in &matched {
        if let Some((kind, oid)) = source_tree.files.get(path) {
            written_paths.insert(path.clone());
            if staged {
                // Git keeps index flags (for example ASSUME_VALID) when replacing the entry.
                let flags = new_index
                    .get(path)
                    .map_or_else(Flags::empty, |info| info.flags);
                new_index.insert(path.clone(), new_index_info(*kind, *oid, flags));
            } else if let Some(info) = new_index.get_mut(path) {
                // Worktree-only restore keeps staged content and modes but, like Git, refreshes
                // stat data for files it rewrites so `git status` does not report false edits.
                info.stat = Stat::default();
            }
        } else if staged {
            new_index.remove(path);
        }
    }
    if staged {
        sanitize_index_df(&mut new_index, &written_paths);
    }

    let index_bytes = Some(index_bytes_from_map(repo, &new_index)?);
    let decoded_raw = index_bytes
        .as_ref()
        .map(|bytes| decode_index(bytes))
        .transpose()?;
    validate_index(decoded_raw.as_ref().unwrap_or(&base_index))?;
    let decoded_index = decoded_raw
        .as_ref()
        .map(|index| crate::repository::expand_index_from_git_dir(repo.git_dir(), index))
        .transpose()?;
    let new_index_id = index_bytes.as_deref().map(ContentId::for_bytes);
    let index_changed = live_view.index != new_index_id;

    let mut target_files: BTreeMap<BString, FileRecord> = live_view
        .files
        .iter()
        .map(|file| (file.path.clone(), file.clone()))
        .collect();
    let mut bytes = BTreeMap::new();
    let mut cas_writes = Vec::new();
    if worktree {
        let max_file = usize::try_from(policy.max_file_bytes)
            .unwrap_or(usize::MAX)
            .min(MAX_CAS_BYTES);
        let filter_index = decoded_index.as_ref().unwrap_or(&base_index);
        let mut smudge = RepoFilter::new_smudge(repo, filter_index)?;
        for path in &matched {
            if let Some((kind, oid)) = source_tree.files.get(path) {
                let obj = reader.read(*oid)?;
                if obj.kind != ObjectKind::Blob {
                    return Err(Error::CorruptObject(format!(
                        "tree entry {} points to {}, expected blob",
                        escape_path_bytes(path.as_slice()),
                        obj.kind
                    )));
                }
                let worktree_bytes = if *kind == FileKind::Symlink {
                    if obj.data.len() > MAX_SYMLINK_TARGET_BYTES {
                        return Err(Error::UnsupportedRepository(format!(
                            "target symlink {} exceeds maximum target length",
                            escape_path_bytes(path.as_slice())
                        )));
                    }
                    obj.data
                } else {
                    smudge.convert_to_worktree(path.as_slice(), &obj.data, max_file)?
                };
                if worktree_bytes.len() > max_file {
                    return Err(Error::UnsupportedRepository(format!(
                        "target file {} exceeds persisted size limit",
                        escape_path_bytes(path.as_slice())
                    )));
                }
                let state = transaction::EntryState {
                    kind: *kind,
                    content: ContentId::for_bytes(&worktree_bytes),
                    mode: None,
                };
                if live_map.get(path) != Some(&state) {
                    bytes.insert(state.content, worktree_bytes.clone());
                    cas_writes.push(worktree_bytes.clone());
                }
                target_files.insert(
                    path.clone(),
                    FileRecord {
                        path: path.clone(),
                        kind: *kind,
                        content: state.content,
                    },
                );
                written_paths.insert(path.clone());
            } else if tracked.contains(path) {
                target_files.remove(path);
            }
        }
        sanitize_target_files(&mut target_files, &written_paths, &tracked)?;
    }

    // A path removed from the index may become ignored on disk. Such files stay on disk
    // (they are no longer tracked) and the restore planner preserves them as a
    // reclassified entry, mirroring `git restore --staged`.
    if staged {
        let provisional = View {
            head: live_view.head.clone(),
            refs: live_view.refs.clone(),
            index: new_index_id,
            files: target_files.values().cloned().collect(),
            retained_objects: Vec::new(),
            object_format: repo.object_format(),
            ref_storage: live_view.ref_storage,
            shallow_oids: live_view.shallow_oids.clone(),
            conflict_pseudo: Vec::new(),
        };
        let excludes = repo.global_excludes_file()?;
        let case = if repo.ignore_case() {
            Case::Fold
        } else {
            Case::Sensitive
        };
        let profile = IgnoreProfile::for_target(
            repo.common_dir(),
            repo.workdir(),
            excludes,
            case,
            decoded_index.as_ref(),
            &provisional,
            store,
            policy,
            Some(&bytes),
        )?;
        for path in &matched {
            if !new_index.contains_key(path) && profile.is_ignored(path.as_slice(), false) {
                target_files.remove(path);
            }
        }
    }

    if matched
        .iter()
        .any(|path| restore::is_gitignore_path(path.as_slice()))
    {
        let worktree_root = CheckedRoot::open(repo.workdir())?;
        let target_index = decoded_index.as_ref().unwrap_or(&base_index);
        let payloads = restore::capture_newly_unignored_files(
            repo,
            store,
            &worktree_root,
            &live_view,
            Some(&base_index),
            &mut target_files,
            target_index,
            policy,
            Some(&bytes),
        )?;
        cas_writes.extend(payloads);
    }

    if index_changed {
        cas_writes.push(index_bytes.clone().expect("staged index bytes"));
    }

    let roots = retention::roots(
        live_view.head.as_slice(),
        &live_view.refs,
        decoded_raw.as_ref(),
        objects.object_format(),
    )?;
    let shallow_set: BTreeSet<GitOid> = live_view.shallow_oids.iter().copied().collect();
    let retained_objects = retention::compute_roots_readonly(&objects, roots, &shallow_set)?;
    crate::recovery::check_view_size_for_shallow(
        live_view.head.len(),
        &live_view.refs,
        new_index_id.is_some(),
        target_files.values().map(|file| file.path.len()),
        retained_objects.len(),
        repo.object_format(),
        repo.ref_storage(),
        live_view.shallow_oids.len(),
    )?;
    let view = View {
        head: live_view.head.clone(),
        refs: live_view.refs.clone(),
        index: new_index_id,
        files: target_files.into_values().collect(),
        retained_objects,
        object_format: repo.object_format(),
        ref_storage: repo.ref_storage(),
        shallow_oids: live_view.shallow_oids.clone(),
        conflict_pseudo: Vec::new(),
    };
    Ok(PreparedPath {
        live_view_id,
        live_view,
        view,
        index: decoded_index,
        index_bytes,
        bytes,
        cas_writes,
        command: path_restore_command(options, paths),
        matched_paths: matched.len(),
    })
}

fn dir_prefix(path: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(path.len() + 1);
    out.extend_from_slice(path);
    out.push(b'/');
    out
}

fn ancestors(path: &[u8]) -> Vec<BString> {
    let mut out = Vec::new();
    let mut cur = path;
    while let Some(slash) = cur.rfind_byte(b'/') {
        cur = &cur[..slash];
        if !cur.is_empty() {
            out.push(BString::from(cur));
        }
    }
    out
}

fn sanitize_index_df(map: &mut BTreeMap<BString, IndexInfo>, written: &BTreeSet<BString>) {
    for path in written {
        let prefix = dir_prefix(path.as_slice());
        let descendants: Vec<BString> = map
            .keys()
            .filter(|candidate| candidate.as_slice().starts_with(&prefix))
            .cloned()
            .collect();
        for descendant in descendants {
            map.remove(&descendant);
        }
        for ancestor in ancestors(path.as_slice()) {
            map.remove(&ancestor);
        }
    }
}

fn sanitize_target_files(
    files: &mut BTreeMap<BString, FileRecord>,
    written: &BTreeSet<BString>,
    tracked: &BTreeSet<BString>,
) -> Result<()> {
    for path in written {
        let prefix = dir_prefix(path.as_slice());
        let colliding: Vec<BString> = files
            .keys()
            .filter(|candidate| {
                candidate.as_slice().starts_with(&prefix)
                    || ancestors(path.as_slice())
                        .iter()
                        .any(|ancestor| ancestor.as_slice() == candidate.as_slice())
            })
            .cloned()
            .collect();
        for collision in colliding {
            if !tracked.contains(&collision) {
                return Err(Error::UnsupportedRepository(format!(
                    "untracked file {} blocks restore of {}",
                    escape_path_bytes(collision.as_slice()),
                    escape_path_bytes(path.as_slice())
                )));
            }
            files.remove(&collision);
        }
    }
    Ok(())
}

/// Extract every index entry, retaining opaque gitlink entries for callers that must preserve
/// unselected submodules while restoring other paths.
pub(crate) fn extract_index_map_preserving_gitlinks(
    index: &gix::index::State,
    format: ObjectFormat,
) -> Result<BTreeMap<BString, IndexInfo>> {
    let mut map = BTreeMap::new();
    for entry in index.entries() {
        let path = BString::from(entry.path(index).as_bytes());
        let mode = entry.mode;
        if !matches!(
            mode,
            Mode::FILE | Mode::FILE_EXECUTABLE | Mode::SYMLINK | Mode::COMMIT
        ) {
            return Err(Error::UnsupportedRepository(format!(
                "unsupported staged entry mode {mode:?} for {}",
                escape_path_bytes(path.as_slice())
            )));
        }
        let oid = GitOid::from_raw(entry.id.as_slice(), format)?;
        map.insert(
            path,
            IndexInfo {
                stat: entry.stat,
                flags: entry.flags,
                mode,
                oid,
            },
        );
    }
    Ok(map)
}

pub(crate) fn new_index_info(kind: FileKind, oid: GitOid, flags: Flags) -> IndexInfo {
    let mode = match kind {
        FileKind::Regular => Mode::FILE,
        FileKind::Executable => Mode::FILE_EXECUTABLE,
        FileKind::Symlink => Mode::SYMLINK,
    };
    IndexInfo {
        stat: Stat::default(),
        flags,
        mode,
        oid,
    }
}

pub(crate) fn index_bytes_from_map(
    repo: &LocalRepository,
    entries: &BTreeMap<BString, IndexInfo>,
) -> Result<Vec<u8>> {
    let mut state = gix::index::State::new(repo.object_format().to_gix());
    for (path, info) in entries {
        let oid = gix::ObjectId::from_bytes_or_panic(info.oid.as_slice());
        state.dangerously_push_entry(info.stat, oid, info.flags, info.mode, path.as_bstr());
    }
    crate::reset::serialize_index_for(repo, &mut state, None)
}

fn index_tree(index: &gix::index::State, format: ObjectFormat) -> Result<TreeContents> {
    let mut files = BTreeMap::new();
    let mut gitlinks = BTreeMap::new();
    for entry in index.entries() {
        let path = BString::from(entry.path(index).as_bytes());
        let oid = GitOid::from_raw(entry.id.as_slice(), format)?;
        match entry.mode {
            Mode::FILE => {
                files.insert(path, (FileKind::Regular, oid));
            }
            Mode::FILE_EXECUTABLE => {
                files.insert(path, (FileKind::Executable, oid));
            }
            Mode::SYMLINK => {
                files.insert(path, (FileKind::Symlink, oid));
            }
            Mode::COMMIT => {
                gitlinks.insert(path, oid);
            }
            other => {
                return Err(Error::UnsupportedRepository(format!(
                    "unsupported staged entry mode {other:?} for {}",
                    escape_path_bytes(path.as_slice())
                )));
            }
        }
    }
    Ok(TreeContents { files, gitlinks })
}

/// Flattened files and opaque gitlinks from a commit, tree, or index.
struct TreeContents {
    files: BTreeMap<BString, (FileKind, GitOid)>,
    gitlinks: BTreeMap<BString, GitOid>,
}

fn head_tree(reader: &mut BoundedReader, view: &View) -> Result<TreeContents> {
    let trimmed = trim_newline(view.head.as_slice());
    let commit = if let Some(target) = trimmed.strip_prefix(b"ref: ") {
        let (_, oid) = refs::resolve_view_ref(view, target)?;
        match oid {
            Some(oid) => refs::peel_to_commit(reader, oid)?,
            None => {
                return Ok(TreeContents {
                    files: BTreeMap::new(),
                    gitlinks: BTreeMap::new(),
                });
            }
        }
    } else {
        let oid = GitOid::from_hex(trimmed)?;
        refs::peel_to_commit(reader, oid)?
    };
    commit_tree(reader, commit)
}

fn commit_tree(reader: &mut BoundedReader, commit: GitOid) -> Result<TreeContents> {
    let obj = reader.read(commit)?;
    if obj.kind != ObjectKind::Commit {
        return Err(Error::CorruptObject(format!(
            "object {commit} is a {}, expected commit",
            obj.kind
        )));
    }
    let parsed = Commit::parse(&obj.data)?;
    let mut files = BTreeMap::new();
    let mut gitlinks = BTreeMap::new();
    flatten_tree(reader, parsed.tree, b"", &mut files, &mut gitlinks)?;
    Ok(TreeContents { files, gitlinks })
}

fn resolve_source_tree(
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    revision: &str,
) -> Result<TreeContents> {
    let oid = refs::resolve_revision_oid_with_reader(repo, reader, revision, false)?;
    let tree = peel_to_tree(reader, oid)?;
    let mut files = BTreeMap::new();
    let mut gitlinks = BTreeMap::new();
    flatten_tree(reader, tree, b"", &mut files, &mut gitlinks)?;
    Ok(TreeContents { files, gitlinks })
}

fn peel_to_tree(reader: &mut BoundedReader, mut oid: GitOid) -> Result<GitOid> {
    for _ in 0..MAX_REVISION_HOPS {
        let obj = reader.read(oid)?;
        match obj.kind {
            ObjectKind::Tree => return Ok(oid),
            ObjectKind::Commit => {
                let commit = Commit::parse(&obj.data)?;
                return Ok(commit.tree);
            }
            ObjectKind::Tag => {
                let tag = Tag::parse(&obj.data)?;
                oid = tag.object;
            }
            other @ ObjectKind::Blob => {
                return Err(Error::UnsupportedRepository(format!(
                    "source object {oid} is a {other}, expected commit, tag, or tree"
                )));
            }
        }
    }
    Err(Error::UnsupportedRepository(
        "source tag chain exceeds maximum indirection depth".to_owned(),
    ))
}

fn path_restore_command(options: &PathRestoreOptions, paths: &[OsString]) -> BString {
    let mut out = String::from("restore");
    if options.staged {
        out.push_str(" --staged");
    }
    if options.worktree {
        out.push_str(" --worktree");
    }
    if !options.staged && !options.worktree {
        out.push_str(" --worktree");
    }
    if let Some(rev) = &options.source {
        out.push_str(" -s ");
        out.push_str(&escape_path_bytes(rev.as_bytes()));
    }
    if !paths.is_empty() {
        out.push_str(" --");
    }
    for arg in paths {
        let escaped = escape_path_bytes(arg.as_bytes());
        if out.len() + 1 + escaped.len() > MAX_COMMAND_BYTES {
            out.push_str(" ...");
            break;
        }
        out.push(' ');
        out.push_str(&escaped);
    }
    BString::from(out)
}
