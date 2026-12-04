//! Read-only, byte-safe unified diff and `--stat` rendering for `git2 diff`.
//!
//! The module builds two path-keyed snapshots (a tree, the index, or the filtered worktree),
//! compares them without touching Git state, and emits Git-compatible text to a byte buffer.
//! No recovery store is opened and no external `git` process is used.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use bstr::BString;
use gix::diff::blob::unified_diff::{ConsumeHunk, ContextSize, DiffLineKind, HunkHeader};
use gix::diff::blob::{Algorithm, Diff, InternedInput, UnifiedDiff, sources};
use gix::index::entry::{Flags, Mode};

use crate::object::{Commit, GitOid, ObjectFormat, ObjectKind, Tree, TreeMode, hash_object_in};
use crate::paths::CheckedRoot;
use crate::pathspec::{Pathspec, looks_like_pathspec, resolve_literal_args};
use crate::recovery::{FileKind, MAX_CAS_BYTES};
use crate::refs;
use crate::repository::{LocalRepository, decode_index_in, validate_index};
use crate::reset::{resolve_ref_chain, trim_newline};
use crate::retention::MAX_OBJECT_BYTES;
use crate::stage::{RepoFilter, worktree_mode};
use crate::store::{BoundedReader, ObjectStore};
use crate::transaction::escape_path_bytes;
use crate::{Error, Result};

/// The empty tree object ID, used as the "before" side of an unborn HEAD or a root commit.
pub const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// Options for one read-only diff.
#[derive(Debug, Clone, Copy)]
pub struct DiffOptions<'a> {
    /// Compare HEAD (or the optional commit) to the index instead of the worktree.
    pub staged: bool,
    /// Emit Git's `--stat` summary instead of a unified diff.
    pub stat: bool,
    /// Zero, one, or two commit revisions (`HEAD`, branches, tags, object IDs, and `~N`).
    pub commits: &'a [String],
    /// CWD-relative Git pathspecs; an empty slice means every path.
    pub paths: &'a [OsString],
}

/// Machine-readable diffstat line for one changed path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffStatEntry {
    /// Byte-safe repository-relative path.
    pub path: BString,
    /// Lines added (0 for binary files).
    pub added: u32,
    /// Lines removed (0 for binary files).
    pub deleted: u32,
    /// Whether either side was treated as binary.
    pub binary: bool,
    /// Git mode before the change (`None` when newly added).
    pub old_mode: Option<u32>,
    /// Git mode after the change (`None` when deleted).
    pub new_mode: Option<u32>,
}

/// Machine-readable diffstat summary across all changed files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiffStatReport {
    /// Per-file diffstat entries in deterministic byte-sorted order.
    pub files: Vec<DiffStatEntry>,
    /// Total added lines across text files.
    pub total_added: u64,
    /// Total removed lines across text files.
    pub total_deleted: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SideFile {
    pub(crate) mode: u32,
    pub(crate) oid: GitOid,
    pub(crate) data: Vec<u8>,
}

pub(crate) type Side = BTreeMap<BString, SideFile>;

#[derive(Debug)]
pub(crate) struct PreparedPatch<'a> {
    path: &'a BString,
    old: Option<&'a SideFile>,
    new: Option<&'a SideFile>,
    hunks: Vec<u8>,
    added: u32,
    deleted: u32,
    binary: bool,
}

/// Resolve `git2 diff` positionals the way Git disambiguates revisions from paths.
///
/// `args` holds arguments before `--`; `after_separator` holds those after it. When `separator`
/// is true, `args` are treated as revisions and `after_separator` as pathspecs, preserving
/// the explicit-separator behavior. Otherwise arguments are consumed left to right: an argument
/// that resolves as a revision and does not exist as a path is a revision; the first argument
/// that is not a revision starts the pathspec list and every later argument must exist as a path.
/// An argument that is both, or neither, is refused.
///
/// # Errors
///
/// Returns an error if Git metadata or the worktree cannot be read, an argument is both a valid
/// revision and an existing path, an argument is neither, or a pre-`--` revision is not UTF-8.
pub fn resolve_diff_args(
    repo: &LocalRepository,
    cwd: &Path,
    args: &[OsString],
    after_separator: &[OsString],
    separator: bool,
) -> Result<(Vec<String>, Vec<OsString>)> {
    if separator {
        let mut commits = Vec::with_capacity(args.len());
        for arg in args {
            let revision = arg.to_str().ok_or_else(|| {
                Error::UnsupportedRepository(format!(
                    "revision {} is not valid UTF-8",
                    escape_path_bytes(arg.as_bytes())
                ))
            })?;
            commits.push(revision.to_owned());
        }
        return Ok((commits, after_separator.to_vec()));
    }

    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let worktree = CheckedRoot::open(repo.workdir())?;
    let mut commits = Vec::new();
    let mut paths = Vec::new();

    for arg in args {
        let revision = arg.to_str().and_then(|rev| {
            refs::resolve_revision_oid_with_reader(repo, &mut reader, rev, true)
                .ok()
                .map(|_| rev.to_owned())
        });
        let path = existing_literal_path(repo.workdir(), cwd, &worktree, arg);
        let pathlike = path || looks_like_pathspec(arg);
        if !paths.is_empty() {
            if pathlike {
                paths.push(arg.clone());
            } else {
                return Err(unknown_argument(arg));
            }
            continue;
        }
        match (revision, pathlike) {
            (Some(rev), false) => commits.push(rev),
            (None, true) => paths.push(arg.clone()),
            (Some(_), true) => {
                return Err(Error::UnsupportedRepository(format!(
                    "ambiguous argument '{}': both revision and filename; use '--' to separate paths from revisions",
                    arg.to_string_lossy()
                )));
            }
            (None, false) => return Err(unknown_argument(arg)),
        }
    }
    Ok((commits, paths))
}

fn existing_literal_path(
    workdir: &Path,
    cwd: &Path,
    worktree: &CheckedRoot,
    arg: &OsString,
) -> bool {
    let Ok(normalized) = resolve_literal_args(workdir, cwd, std::slice::from_ref(arg)) else {
        return false;
    };
    let Some(path) = normalized.first() else {
        return false;
    };
    if path.is_empty() {
        return true;
    }
    matches!(worktree.entry_kind(path.as_slice()), Ok(Some(_)))
}

fn unknown_argument(arg: &OsStr) -> Error {
    Error::UnsupportedRepository(format!(
        "ambiguous argument '{}': unknown revision or path not in the working tree",
        arg.to_string_lossy()
    ))
}

/// Render the unified diff between two tree object IDs without a worktree or index.
///
/// This is used by `git2 show` for commit patches.
///
/// # Errors
///
/// Returns an error if either tree or any referenced blob is missing or corrupt. Submodule
/// gitlinks are rendered as `Subproject commit <oid>` lines without reading submodule objects.
pub fn diff_trees(repo: &LocalRepository, old_tree: GitOid, new_tree: GitOid) -> Result<Vec<u8>> {
    diff_trees_rendered(repo, old_tree, new_tree, false)
}

/// Render the diff between two tree object IDs as a unified patch or a compact stat.
///
/// This is what `git2 stash show` uses for `stash^1..stash`.
///
/// # Errors
///
/// Returns an error if either tree or any referenced blob is missing or corrupt, or if a
/// tree contains a submodule gitlink.
pub fn diff_trees_rendered(
    repo: &LocalRepository,
    old_tree: GitOid,
    new_tree: GitOid,
    stat: bool,
) -> Result<Vec<u8>> {
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let old = tree_entries(old_tree, &mut reader, &Pathspec::default())?;
    let new = tree_entries(new_tree, &mut reader, &Pathspec::default())?;
    let prepared = prepare_patches(&old, &new, &Pathspec::default())?;
    if stat {
        Ok(render_stat(&prepared))
    } else {
        Ok(render_unified(&prepared))
    }
}

/// Compute a diff and return its exact byte output.
///
/// # Errors
///
/// Returns an error if a revision is unknown or ambiguous, a required object or index is
/// missing or corrupt, a pathspec escapes the worktree or names internal Git metadata, an
/// index has unsupported semantics, or a worktree blob cannot be converted for comparison.
pub fn diff(repo: &LocalRepository, cwd: &Path, options: &DiffOptions<'_>) -> Result<Vec<u8>> {
    let (old, new) = diff_sides(repo, cwd, options)?;
    let prepared = prepare_patches(&old, &new, &Pathspec::default())?;
    if options.stat {
        Ok(render_stat(&prepared))
    } else {
        Ok(render_unified(&prepared))
    }
}

/// Compute a structured machine-readable diffstat report without touching Git state.
///
/// # Errors
///
/// Returns the same validation or object-reading errors as [`diff`].
pub fn diff_stat(
    repo: &LocalRepository,
    cwd: &Path,
    options: &DiffOptions<'_>,
) -> Result<DiffStatReport> {
    let (old, new) = diff_sides(repo, cwd, options)?;
    Ok(report_from_patches(&prepare_patches(
        &old,
        &new,
        &Pathspec::default(),
    )?))
}

fn diff_sides(
    repo: &LocalRepository,
    cwd: &Path,
    options: &DiffOptions<'_>,
) -> Result<(Side, Side)> {
    if options.commits.len() > 2 {
        return Err(Error::UnsupportedRepository(
            "git2 diff accepts at most two commits".to_owned(),
        ));
    }
    if options.staged && options.commits.len() > 1 {
        return Err(Error::UnsupportedRepository(
            "--staged accepts at most one commit".to_owned(),
        ));
    }

    let specs = Pathspec::parse(repo.workdir(), cwd, options.paths)?;
    let meta = repo.meta_root()?;
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    collect_sides(repo, options, &meta, &mut reader, &specs)
}

pub(crate) fn report_from_patches(patches: &[PreparedPatch<'_>]) -> DiffStatReport {
    let mut files = Vec::with_capacity(patches.len());
    let mut total_added = 0_u64;
    let mut total_deleted = 0_u64;
    for patch in patches {
        total_added += u64::from(patch.added);
        total_deleted += u64::from(patch.deleted);
        files.push(DiffStatEntry {
            path: patch.path.clone(),
            added: patch.added,
            deleted: patch.deleted,
            binary: patch.binary,
            old_mode: patch.old.map(|f| f.mode),
            new_mode: patch.new.map(|f| f.mode),
        });
    }
    DiffStatReport {
        files,
        total_added,
        total_deleted,
    }
}

fn collect_sides(
    repo: &LocalRepository,
    options: &DiffOptions<'_>,
    meta: &CheckedRoot,
    reader: &mut BoundedReader,
    specs: &Pathspec,
) -> Result<(Side, Side)> {
    if let [old_rev, new_rev] = options.commits {
        return Ok((
            tree_for_revision(repo, reader, old_rev, specs)?,
            tree_for_revision(repo, reader, new_rev, specs)?,
        ));
    }
    let index = read_index(meta, repo.object_format())?;
    let old = if let Some(rev) = options.commits.first() {
        tree_for_revision(repo, reader, rev, specs)?
    } else if options.staged {
        head_tree(meta, reader, specs)?
    } else {
        index_side(reader, &index, specs)?
    };
    let new = if options.staged {
        index_side(reader, &index, specs)?
    } else {
        worktree_side(repo, reader, &index, specs)?
    };
    Ok((old, new))
}

pub(crate) fn read_index(meta: &CheckedRoot, format: ObjectFormat) -> Result<gix::index::State> {
    let Some(bytes) = meta.read_file_raw(b"index", MAX_CAS_BYTES as u64)? else {
        return Ok(gix::index::State::new(format.to_gix()));
    };
    let index = decode_index_in(&bytes, format)?;
    validate_index(&index)?;
    Ok(index)
}

pub(crate) fn index_side(
    reader: &mut BoundedReader,
    index: &gix::index::State,
    specs: &Pathspec,
) -> Result<Side> {
    let mut out = Side::new();
    for entry in index.entries() {
        let path = entry.path(index);
        if specs.matches(path, false) {
            out.insert(path.to_owned(), indexed_file(reader, entry)?);
        }
    }
    Ok(out)
}

fn indexed_file(reader: &mut BoundedReader, entry: &gix::index::Entry) -> Result<SideFile> {
    let oid = GitOid::from_raw(entry.id.as_slice(), reader.format())?;
    if entry.mode == Mode::COMMIT {
        return Ok(gitlink_file(oid));
    }
    Ok(SideFile {
        mode: entry.mode.bits(),
        oid,
        data: reader.read(oid)?.data,
    })
}

/// The one-line pseudo-file Git shows for a pinned submodule commit.
fn gitlink_file(oid: GitOid) -> SideFile {
    let mut data = b"Subproject commit ".to_vec();
    data.extend_from_slice(oid.to_hex().as_bytes());
    data.push(b'\n');
    SideFile {
        mode: 0o160_000,
        oid,
        data,
    }
}

pub(crate) fn worktree_side(
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    index: &gix::index::State,
    specs: &Pathspec,
) -> Result<Side> {
    let worktree = CheckedRoot::open(repo.workdir())?;
    let mut filter = RepoFilter::new_clean(repo, index)?;
    let trust_filemode = repo.trust_filemode();
    let sparse = repo.inner.config_snapshot().boolean("core.sparseCheckout") == Some(true);
    let mut out = Side::new();
    for entry in index.entries() {
        let path = entry.path(index);
        if !specs.matches(path, false) {
            continue;
        }
        let skipped = entry.flags.contains(Flags::SKIP_WORKTREE);
        if entry.mode == Mode::COMMIT || (skipped && !sparse) {
            // The submodule is opaque and skipped entries can be compared using the index.
            out.insert(path.to_owned(), indexed_file(reader, entry)?);
            continue;
        }
        let Some(captured) = read_worktree_entry(&worktree, path)? else {
            if skipped {
                out.insert(path.to_owned(), indexed_file(reader, entry)?);
            }
            continue;
        };
        let mode = worktree_mode(captured.kind, Some(entry.mode), trust_filemode).bits();
        let data = if captured.kind == FileKind::Symlink {
            captured.bytes
        } else {
            filter.convert_to_git(path, &captured.bytes, index)?
        };
        out.insert(
            path.to_owned(),
            SideFile {
                mode,
                oid: hash_object_in(ObjectKind::Blob, &data, reader.format()),
                data,
            },
        );
    }
    Ok(out)
}

fn read_worktree_entry(
    worktree: &CheckedRoot,
    path: &[u8],
) -> Result<Option<crate::paths::CapturedEntry>> {
    match worktree.read_entry(path, MAX_OBJECT_BYTES as u64) {
        Err(Error::Io(error))
            if error.raw_os_error() == Some(rustix::io::Errno::NOTDIR.raw_os_error()) =>
        {
            Ok(None)
        }
        Err(Error::UnsupportedRepository(message))
            if message.contains("has a non-directory parent") =>
        {
            Ok(None)
        }
        other => other,
    }
}

pub(crate) fn head_tree(
    meta: &CheckedRoot,
    reader: &mut BoundedReader,
    specs: &Pathspec,
) -> Result<Side> {
    let raw = meta
        .read_file_raw(b"HEAD", MAX_CAS_BYTES as u64)?
        .ok_or_else(|| Error::UnsupportedRepository("Git HEAD is missing".to_owned()))?;
    let trimmed = trim_newline(&raw);
    let oid = if let Some(target) = trimmed.strip_prefix(b"ref: ") {
        let (_, resolved) = resolve_ref_chain(meta, target, reader.format())?;
        match resolved {
            Some(oid) => oid,
            None => return Ok(Side::new()),
        }
    } else {
        GitOid::from_hex(trimmed)?
    };
    let object = reader.read(oid)?;
    let tree = match object.kind {
        ObjectKind::Commit => Commit::parse(&object.data)?.tree,
        ObjectKind::Tree => oid,
        other => {
            return Err(Error::UnsupportedRepository(format!(
                "HEAD points to a {other}, expected commit or tree"
            )));
        }
    };
    tree_entries(tree, reader, specs)
}

pub(crate) fn tree_for_revision(
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    rev: &str,
    specs: &Pathspec,
) -> Result<Side> {
    let oid = refs::resolve_revision_oid_with_reader(repo, reader, rev, true)?;
    let object = reader.read(oid)?;
    let tree = match object.kind {
        ObjectKind::Commit => Commit::parse(&object.data)?.tree,
        ObjectKind::Tree => oid,
        other => {
            return Err(Error::UnsupportedRepository(format!(
                "revision {rev:?} is a {other}, expected commit or tree"
            )));
        }
    };
    tree_entries(tree, reader, specs)
}

fn tree_entries(root: GitOid, reader: &mut BoundedReader, specs: &Pathspec) -> Result<Side> {
    let mut out = Side::new();
    let mut queue = vec![(BString::default(), root, Vec::new())];
    while let Some((prefix, tree_oid, mut ancestors)) = queue.pop() {
        if ancestors.contains(&tree_oid) {
            return Err(Error::CorruptObject(format!(
                "cycle in tree graph at {tree_oid}"
            )));
        }
        ancestors.push(tree_oid);
        let raw = reader.read(tree_oid)?;
        if raw.kind != ObjectKind::Tree {
            return Err(Error::CorruptObject(format!(
                "object {tree_oid} is a {}, expected tree",
                raw.kind
            )));
        }
        for entry in Tree::parse_in(&raw.data, reader.format())?.entries {
            let mut path = prefix.clone();
            path.extend_from_slice(entry.name.as_slice());
            match entry.mode {
                TreeMode::Directory => {
                    if specs.could_match_dir(&path) {
                        path.push(b'/');
                        queue.push((path, entry.oid, ancestors.clone()));
                    }
                }
                _ if !specs.matches(&path, false) => {}
                TreeMode::Gitlink => {
                    // The pinned commit lives in the submodule's object store; render it without
                    // reading any object from this repository.
                    out.insert(path, gitlink_file(entry.oid));
                }
                TreeMode::File | TreeMode::Executable | TreeMode::Symlink => {
                    let blob = reader.read(entry.oid)?;
                    if blob.kind != ObjectKind::Blob {
                        return Err(Error::CorruptObject(format!(
                            "tree entry {path:?} points to a {}, expected blob",
                            blob.kind
                        )));
                    }
                    out.insert(
                        path,
                        SideFile {
                            mode: mode_bits(entry.mode),
                            oid: entry.oid,
                            data: blob.data,
                        },
                    );
                }
            }
        }
    }
    Ok(out)
}

const fn mode_bits(mode: TreeMode) -> u32 {
    match mode {
        TreeMode::File => 0o100_644,
        TreeMode::Executable => 0o100_755,
        TreeMode::Symlink => 0o120_000,
        TreeMode::Directory => 0,
        TreeMode::Gitlink => 0o160_000,
    }
}

pub(crate) fn prepare_patches<'a>(
    old: &'a Side,
    new: &'a Side,
    specs: &Pathspec,
) -> Result<Vec<PreparedPatch<'a>>> {
    let mut out = Vec::new();
    for path in old.keys().chain(new.keys()).collect::<BTreeSet<_>>() {
        if !specs.matches(path, false) {
            continue;
        }
        let old_file = old.get(path);
        let new_file = new.get(path);
        if let (Some(before), Some(after)) = (old_file, new_file)
            && before.oid == after.oid
            && before.mode == after.mode
        {
            continue;
        }
        let binary = is_binary(old_file.map(|file| file.data.as_slice()))
            || is_binary(new_file.map(|file| file.data.as_slice()));
        let (hunks, added, deleted) = if let (Some(before), Some(after)) = (old_file, new_file)
            && before.oid == after.oid
        {
            (Vec::new(), 0, 0)
        } else if binary {
            (Vec::new(), 0, 0)
        } else {
            render_hunks(
                old_file.map_or(&[][..], |file| file.data.as_slice()),
                new_file.map_or(&[][..], |file| file.data.as_slice()),
            )?
        };
        out.push(PreparedPatch {
            path,
            old: old_file,
            new: new_file,
            hunks,
            added,
            deleted,
            binary,
        });
    }
    Ok(out)
}

pub(crate) fn is_binary(data: Option<&[u8]>) -> bool {
    data.is_some_and(|bytes| bytes.iter().take(8000).any(|&byte| byte == 0))
}

/// One structured unified-diff hunk collected from the same algorithm used for rendering.
pub(crate) struct CollectedHunk {
    pub(crate) header: HunkHeader,
    pub(crate) lines: Vec<(DiffLineKind, Vec<u8>)>,
}

struct HunkCollector {
    hunks: Vec<CollectedHunk>,
}

impl ConsumeHunk for HunkCollector {
    type Out = Vec<CollectedHunk>;

    fn consume_hunk(
        &mut self,
        header: HunkHeader,
        lines: &[(DiffLineKind, &[u8])],
    ) -> io::Result<()> {
        self.hunks.push(CollectedHunk {
            header,
            lines: lines
                .iter()
                .map(|&(kind, content)| (kind, content.to_vec()))
                .collect(),
        });
        Ok(())
    }

    fn finish(self) -> Self::Out {
        self.hunks
    }
}

/// Collect unified-diff hunks with three lines of context.
///
/// This shares the exact diff algorithm and hunk boundaries used by [`diff`] so interactive
/// callers can apply the hunks they display.
pub(crate) fn collect_hunks(old: &[u8], new: &[u8]) -> Result<Vec<CollectedHunk>> {
    let input = InternedInput::new(sources::byte_lines(old), sources::byte_lines(new));
    let mut diff = Diff::compute(Algorithm::Myers, &input);
    diff.postprocess_lines(&input);
    UnifiedDiff::new(
        &diff,
        &input,
        HunkCollector { hunks: Vec::new() },
        ContextSize::symmetrical(3),
    )
    .consume()
    .map_err(Error::Io)
}

fn render_hunks(old: &[u8], new: &[u8]) -> Result<(Vec<u8>, u32, u32)> {
    let input = InternedInput::new(sources::byte_lines(old), sources::byte_lines(new));
    let mut diff = Diff::compute(Algorithm::Myers, &input);
    diff.postprocess_lines(&input);
    let added = diff.count_additions();
    let deleted = diff.count_removals();
    let mut out = Vec::new();
    UnifiedDiff::new(
        &diff,
        &input,
        HunkWriter { out: &mut out },
        ContextSize::symmetrical(3),
    )
    .consume()
    .map_err(Error::Io)?;
    Ok((out, added, deleted))
}

struct HunkWriter<'a> {
    out: &'a mut Vec<u8>,
}
impl ConsumeHunk for HunkWriter<'_> {
    type Out = ();

    fn consume_hunk(
        &mut self,
        header: HunkHeader,
        lines: &[(DiffLineKind, &[u8])],
    ) -> io::Result<()> {
        self.out.extend_from_slice(b"@@ -");
        self.out.extend_from_slice(
            hunk_range(header.before_hunk_start, header.before_hunk_len).as_bytes(),
        );
        self.out.extend_from_slice(b" +");
        self.out.extend_from_slice(
            hunk_range(header.after_hunk_start, header.after_hunk_len).as_bytes(),
        );
        self.out.extend_from_slice(b" @@\n");
        for &(kind, content) in lines {
            self.out.push(match kind {
                DiffLineKind::Context => b' ',
                DiffLineKind::Add => b'+',
                DiffLineKind::Remove => b'-',
            });
            self.out.extend_from_slice(content);
            if !content.ends_with(b"\n") {
                self.out.push(b'\n');
                self.out
                    .extend_from_slice(b"\\ No newline at end of file\n");
            }
        }
        Ok(())
    }

    fn finish(self) -> Self::Out {}
}

fn hunk_range(start: u32, len: u32) -> String {
    match len {
        0 => format!("{},0", start.saturating_sub(1)),
        1 => start.to_string(),
        _ => format!("{start},{len}"),
    }
}

pub(crate) fn render_unified(patches: &[PreparedPatch<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    for patch in patches {
        out.extend_from_slice(b"diff --git ");
        extend_quoted_two(&mut out, b"a/", patch.path);
        out.push(b' ');
        extend_quoted_two(&mut out, b"b/", patch.path);
        out.push(b'\n');

        match (patch.old, patch.new) {
            (None, Some(new)) => {
                out.extend_from_slice(b"new file mode ");
                extend_mode(&mut out, new.mode);
                out.push(b'\n');
                extend_index_line(&mut out, None, Some(new), None);
            }
            (Some(old), None) => {
                out.extend_from_slice(b"deleted file mode ");
                extend_mode(&mut out, old.mode);
                out.push(b'\n');
                extend_index_line(&mut out, Some(old), None, None);
            }
            (Some(old), Some(new)) => {
                if old.mode != new.mode {
                    out.extend_from_slice(b"old mode ");
                    extend_mode(&mut out, old.mode);
                    out.extend_from_slice(b"\nnew mode ");
                    extend_mode(&mut out, new.mode);
                    out.push(b'\n');
                }
                let suffix = (old.mode == new.mode).then_some(new.mode);
                if old.oid != new.oid {
                    extend_index_line(&mut out, Some(old), Some(new), suffix);
                }
            }
            (None, None) => {}
        }

        let content_changed = match (patch.old, patch.new) {
            (Some(old), Some(new)) => old.oid != new.oid,
            _ => true,
        };
        if patch.binary && content_changed {
            let old_label = match patch.old {
                Some(_) => quoted_two(b"a/", patch.path),
                None => b"/dev/null".to_vec(),
            };
            let new_label = match patch.new {
                Some(_) => quoted_two(b"b/", patch.path),
                None => b"/dev/null".to_vec(),
            };
            out.extend_from_slice(b"Binary files ");
            out.extend_from_slice(&old_label);
            out.extend_from_slice(b" and ");
            out.extend_from_slice(&new_label);
            out.extend_from_slice(b" differ\n");
            continue;
        }
        if patch.hunks.is_empty() {
            continue;
        }
        let old_label = match patch.old {
            Some(_) => quoted_file_label(b"a/", patch.path),
            None => b"/dev/null".to_vec(),
        };
        let new_label = match patch.new {
            Some(_) => quoted_file_label(b"b/", patch.path),
            None => b"/dev/null".to_vec(),
        };
        out.extend_from_slice(b"--- ");
        out.extend_from_slice(&old_label);
        out.push(b'\n');
        out.extend_from_slice(b"+++ ");
        out.extend_from_slice(&new_label);
        out.push(b'\n');
        out.extend_from_slice(&patch.hunks);
    }
    out
}

fn extend_index_line(
    out: &mut Vec<u8>,
    old: Option<&SideFile>,
    new: Option<&SideFile>,
    suffix: Option<u32>,
) {
    let old_hex = old.map_or_else(
        || {
            "0".repeat(
                old.or(new)
                    .map_or(crate::object::ObjectFormat::Sha1, |f| f.oid.format())
                    .hex_len(),
            )
        },
        |file| file.oid.to_hex(),
    );
    let new_hex = new.map_or_else(
        || {
            "0".repeat(
                old.or(new)
                    .map_or(crate::object::ObjectFormat::Sha1, |f| f.oid.format())
                    .hex_len(),
            )
        },
        |file| file.oid.to_hex(),
    );
    out.extend_from_slice(b"index ");
    out.extend_from_slice(&old_hex.as_bytes()[..7]);
    out.extend_from_slice(b"..");
    out.extend_from_slice(&new_hex.as_bytes()[..7]);
    if let Some(mode) = suffix {
        out.push(b' ');
        extend_mode(out, mode);
    }
    out.push(b'\n');
}

fn extend_mode(out: &mut Vec<u8>, mode: u32) {
    out.extend_from_slice(format!("{mode:o}").as_bytes());
}

pub(crate) fn quoted_two(prefix: &[u8], path: &[u8]) -> Vec<u8> {
    let mut combined = Vec::with_capacity(prefix.len() + path.len());
    combined.extend_from_slice(prefix);
    combined.extend_from_slice(path);
    quote_c_style(&combined)
}

fn extend_quoted_two(out: &mut Vec<u8>, prefix: &[u8], path: &[u8]) {
    out.extend_from_slice(&quoted_two(prefix, path));
}

pub(crate) fn quoted_file_label(prefix: &[u8], path: &[u8]) -> Vec<u8> {
    let mut out = quoted_two(prefix, path);
    if out.contains(&b' ') {
        out.push(b'\t');
    }
    out
}

fn needs_quote(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .any(|&byte| !(0x20..0x7f).contains(&byte) || byte == b'"' || byte == b'\\')
}

fn quote_c_style(bytes: &[u8]) -> Vec<u8> {
    if !needs_quote(bytes) {
        return bytes.to_vec();
    }
    let mut out = Vec::with_capacity(bytes.len() + 2);
    out.push(b'"');
    for &byte in bytes {
        match byte {
            0x07 => out.extend_from_slice(b"\\a"),
            0x08 => out.extend_from_slice(b"\\b"),
            b'\t' => out.extend_from_slice(b"\\t"),
            b'\n' => out.extend_from_slice(b"\\n"),
            0x0b => out.extend_from_slice(b"\\v"),
            0x0c => out.extend_from_slice(b"\\f"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            0x20..=0x7e => out.push(byte),
            _ => out.extend_from_slice(format!("\\{byte:03o}").as_bytes()),
        }
    }
    out.push(b'"');
    out
}

fn decimal_width(value: usize) -> usize {
    value.checked_ilog10().unwrap_or(0) as usize + 1
}

fn scale_linear(value: usize, width: usize, max_change: usize) -> usize {
    if value == 0 {
        return 0;
    }
    1 + value * (width - 1) / max_change
}

const STAT_WIDTH: usize = 80;

struct StatWidths {
    name: usize,
    number: usize,
    graph: usize,
    max_change: usize,
}

struct StatLayout {
    widths: StatWidths,
    names: Vec<Vec<u8>>,
}

fn stat_layout(patches: &[PreparedPatch<'_>]) -> StatLayout {
    let mut max_change = 0_usize;
    let mut bin_width = 8_usize;
    let mut number_width = 0_usize;
    let mut names = Vec::with_capacity(patches.len());
    for patch in patches {
        names.push(quote_c_style(patch.path.as_slice()));
        if patch.binary {
            let deleted = patch.old.map_or(0, |file| file.data.len());
            let added = patch.new.map_or(0, |file| file.data.len());
            bin_width = bin_width.max(14 + decimal_width(deleted) + decimal_width(added));
            number_width = number_width.max(3);
        } else {
            max_change = max_change.max(patch.added as usize + patch.deleted as usize);
        }
    }
    number_width = number_width.max(decimal_width(max_change));

    let mut graph_width = if max_change + 4 > bin_width {
        max_change
    } else {
        bin_width - 4
    };
    let mut name_width = names.iter().map(Vec::len).max().unwrap_or(0);
    let total = name_width
        .saturating_add(number_width)
        .saturating_add(6)
        .saturating_add(graph_width);
    if total > STAT_WIDTH {
        let three_eighths = STAT_WIDTH * 3 / 8;
        if graph_width > three_eighths.saturating_sub(number_width + 6) {
            graph_width = three_eighths.saturating_sub(number_width + 6).max(6);
        }
        let remaining = STAT_WIDTH.saturating_sub(number_width + 6 + graph_width);
        if name_width > remaining {
            name_width = remaining;
        } else {
            graph_width = remaining.saturating_sub(name_width);
        }
    }
    StatLayout {
        widths: StatWidths {
            name: name_width,
            number: number_width,
            graph: graph_width,
            max_change,
        },
        names,
    }
}

fn append_stat_line(
    out: &mut Vec<u8>,
    patch: &PreparedPatch<'_>,
    name: &[u8],
    widths: &StatWidths,
) -> (usize, usize) {
    let (shown_name, prefix, available) = if name.len() > widths.name {
        let keep = widths.name.saturating_sub(3);
        let tail = &name[name.len() - keep..];
        let start = tail.iter().position(|&byte| byte == b'/').unwrap_or(0);
        (&tail[start..], "...", keep)
    } else {
        (name, "", widths.name)
    };
    out.push(b' ');
    out.extend_from_slice(prefix.as_bytes());
    out.extend_from_slice(shown_name);
    out.extend(std::iter::repeat_n(
        b' ',
        available.saturating_sub(shown_name.len()),
    ));
    out.extend_from_slice(b" | ");

    if patch.binary {
        out.extend(std::iter::repeat_n(b' ', widths.number.saturating_sub(3)));
        out.extend_from_slice(b"Bin");
        let deleted = patch.old.map_or(0, |file| file.data.len());
        let added = patch.new.map_or(0, |file| file.data.len());
        out.extend_from_slice(format!(" {deleted} -> {added} bytes\n").as_bytes());
        return (0, 0);
    }

    let added = patch.added as usize;
    let deleted = patch.deleted as usize;
    let change = added + deleted;
    out.extend_from_slice(format!("{change:>width$}", width = widths.number).as_bytes());
    if change != 0 {
        out.push(b' ');
    }
    let (mut plus, mut minus) = (added, deleted);
    if widths.graph <= widths.max_change && widths.max_change != 0 {
        let total = scale_linear(change, widths.graph, widths.max_change);
        let total = if total < 2 && added != 0 && deleted != 0 {
            2
        } else {
            total
        };
        if added < deleted {
            plus = scale_linear(added, widths.graph, widths.max_change);
            minus = total - plus;
        } else {
            minus = scale_linear(deleted, widths.graph, widths.max_change);
            plus = total - minus;
        }
    }
    out.extend(std::iter::repeat_n(b'+', plus));
    out.extend(std::iter::repeat_n(b'-', minus));
    out.push(b'\n');
    (added, deleted)
}

pub(crate) fn render_stat(patches: &[PreparedPatch<'_>]) -> Vec<u8> {
    if patches.is_empty() {
        return Vec::new();
    }
    let layout = stat_layout(patches);
    let mut out = Vec::new();
    let mut total_added = 0_usize;
    let mut total_deleted = 0_usize;
    for (patch, name) in patches.iter().zip(layout.names.iter()) {
        let (added, deleted) = append_stat_line(&mut out, patch, name, &layout.widths);
        total_added += added;
        total_deleted += deleted;
    }

    let plural = if patches.len() == 1 { "" } else { "s" };
    out.extend_from_slice(format!(" {} file{plural} changed", patches.len()).as_bytes());
    if total_added != 0 || total_deleted == 0 {
        let plural = if total_added == 1 { "" } else { "s" };
        out.extend_from_slice(format!(", {total_added} insertion{plural}(+)").as_bytes());
    }
    if total_deleted != 0 || total_added == 0 {
        let plural = if total_deleted == 1 { "" } else { "s" };
        out.extend_from_slice(format!(", {total_deleted} deletion{plural}(-)").as_bytes());
    }
    out.push(b'\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_paths_like_git_with_default_quote_path() {
        assert_eq!(quote_c_style(b"plain.txt"), b"plain.txt");
        assert_eq!(
            quote_c_style(b"raw_\xff tab\tname"),
            b"\"raw_\\377 tab\\tname\""
        );
        assert_eq!(quoted_two(b"a/", b"raw_\xff"), b"\"a/raw_\\377\"");
    }

    #[test]
    fn hunk_ranges_follow_git_conventions() {
        assert_eq!(hunk_range(1, 0), "0,0");
        assert_eq!(hunk_range(1, 1), "1");
        assert_eq!(hunk_range(4, 3), "4,3");
    }
}
