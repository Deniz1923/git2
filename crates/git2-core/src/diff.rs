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
use gix::attrs::StateRef;
use gix::diff::blob::unified_diff::{ConsumeHunk, ContextSize, DiffLineKind, HunkHeader};
use gix::diff::blob::{Algorithm, Diff, InternedInput, UnifiedDiff, sources};
use gix::index::entry::{Flags, Mode};
use regex::bytes::Regex;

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

/// How rename and copy detection should run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RewriteMode {
    /// Detect renames using the configured or default similarity threshold.
    #[default]
    Renames,
    /// Disable rename and copy detection (`--no-renames`).
    Off,
    /// Detect renames and copies from modified or deleted sources (`-C`).
    Copies,
    /// Detect copies from every source, including unchanged files (`--find-copies-harder`).
    CopiesHarder,
}

/// Primary machine-readable output format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiffFormat {
    /// Unified patch (the default) or `--stat` when [`DiffOptions::stat`] is set.
    #[default]
    Patch,
    /// One path per changed file (`--name-only`).
    NameOnly,
    /// One status letter and path per changed file (`--name-status`).
    NameStatus,
    /// Added/deleted line counts per file (`--numstat`).
    Numstat,
    /// Raw `:oldmode newmode oldoid newoid status` records (`--raw`).
    Raw,
}

/// Word-level diff rendering mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WordDiffMode {
    /// Render ordinary line-based hunks.
    #[default]
    None,
    /// `--word-diff=plain`.
    Plain,
    /// `--word-diff=porcelain`.
    Porcelain,
}

/// Line diff algorithm selected on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiffAlgorithm {
    /// Git's default Myers algorithm with its usual heuristics.
    #[default]
    Myers,
    /// `--minimal`: Myers without early-abort heuristics.
    Minimal,
    /// `--histogram`.
    Histogram,
}

/// Options for one read-only diff.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy)]
pub struct DiffOptions<'a> {
    /// Compare HEAD (or the optional commit) to the index instead of the worktree.
    pub staged: bool,
    /// Emit Git's `--stat` summary instead of a unified diff.
    pub stat: bool,
    /// Preferred `--stat` width (Git's default is the terminal width, 80 when unspecified).
    pub stat_width: usize,
    /// Primary output format when not a patch or stat.
    pub format: DiffFormat,
    /// Emit a unified patch when no other format suppresses it.
    pub patch: bool,
    /// Append `--summary` create/delete/mode/rename lines.
    pub summary: bool,
    /// Emit only Git's one-line `--shortstat` summary.
    pub shortstat: bool,
    /// Number of context lines (`-U<n>`, default 3).
    pub unified: usize,
    /// Rename/copy detection mode.
    pub renames: RewriteMode,
    /// Rename similarity threshold in the range `0.0..=1.0`.
    pub rename_threshold: Option<f32>,
    /// Copy similarity threshold in the range `0.0..=1.0`.
    pub copy_threshold: Option<f32>,
    /// Word-diff rendering mode.
    pub word_diff: WordDiffMode,
    /// Optional `--word-diff-regex` pattern.
    pub word_diff_regex: Option<&'a str>,
    /// Line diff algorithm.
    pub algorithm: DiffAlgorithm,
    /// Zero, one, or two commit revisions (`HEAD`, branches, tags, object IDs, and `~N`).
    pub commits: &'a [String],
    /// CWD-relative Git pathspecs; an empty slice means every path.
    pub paths: &'a [OsString],
}

impl Default for DiffOptions<'_> {
    fn default() -> Self {
        Self {
            staged: false,
            stat: false,
            stat_width: 80,
            format: DiffFormat::Patch,
            patch: true,
            summary: false,
            shortstat: false,
            unified: 3,
            renames: RewriteMode::Renames,
            rename_threshold: None,
            copy_threshold: None,
            word_diff: WordDiffMode::None,
            word_diff_regex: None,
            algorithm: DiffAlgorithm::Myers,
            commits: &[],
            paths: &[],
        }
    }
}

#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone)]
pub(crate) struct RenderOptions {
    pub(crate) stat: bool,
    pub(crate) stat_width: usize,
    pub(crate) format: DiffFormat,
    pub(crate) patch: bool,
    pub(crate) summary: bool,
    pub(crate) shortstat: bool,
    pub(crate) unified: usize,
    pub(crate) renames: RewriteMode,
    pub(crate) rename_threshold: Option<f32>,
    pub(crate) copy_threshold: Option<f32>,
    pub(crate) word_diff: WordDiffMode,
    pub(crate) word_diff_regex: Option<String>,
    pub(crate) algorithm: DiffAlgorithm,
    pub(crate) worktree_new: bool,
}

impl RenderOptions {
    fn from_diff(options: &DiffOptions<'_>, worktree_new: bool) -> Self {
        Self {
            stat: options.stat,
            stat_width: options.stat_width,
            format: options.format,
            patch: options.patch,
            summary: options.summary,
            shortstat: options.shortstat,
            unified: options.unified,
            renames: options.renames,
            rename_threshold: options.rename_threshold,
            copy_threshold: options.copy_threshold,
            word_diff: options.word_diff,
            word_diff_regex: options.word_diff_regex.map(ToOwned::to_owned),
            algorithm: options.algorithm,
            worktree_new,
        }
    }

    pub(crate) fn patch_options(&self) -> PatchOptions {
        PatchOptions {
            renames: self.renames,
            rename_threshold: self.rename_threshold,
            copy_threshold: self.copy_threshold,
            unified: self.unified,
            algorithm: self.algorithm,
        }
    }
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
    /// `Some(true)` for `-diff`/`binary` attributes, `Some(false)` for `diff`.
    pub(crate) binary: Option<bool>,
}

pub(crate) type Side = BTreeMap<BString, SideFile>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RewriteKind {
    Rename,
    Copy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RewriteInfo {
    pub(crate) kind: RewriteKind,
    pub(crate) similarity: u32,
}

#[derive(Debug, Clone)]
pub(crate) struct LineHunk {
    pub(crate) before_start: u32,
    before_len: u32,
    pub(crate) after_start: u32,
    after_len: u32,
    pub(crate) lines: Vec<(DiffLineKind, Vec<u8>)>,
    pub(crate) function: Option<Vec<u8>>,
}

#[derive(Debug)]
pub(crate) struct PreparedPatch<'a> {
    pub(crate) path: BString,
    pub(crate) old_path: BString,
    pub(crate) new_path: BString,
    pub(crate) rewrite: Option<RewriteInfo>,
    old: Option<&'a SideFile>,
    new: Option<&'a SideFile>,
    hunks: Vec<LineHunk>,
    added: u32,
    deleted: u32,
    binary: bool,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct PatchOptions {
    renames: RewriteMode,
    rename_threshold: Option<f32>,
    copy_threshold: Option<f32>,
    unified: usize,
    algorithm: DiffAlgorithm,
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

pub(crate) fn existing_path_arg(repo: &LocalRepository, cwd: &Path, arg: &OsString) -> bool {
    let Ok(worktree) = CheckedRoot::open(repo.workdir()) else {
        return false;
    };
    existing_literal_path(repo.workdir(), cwd, &worktree, arg)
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

/// Render a tree-to-tree diff with explicit rendering options.
///
/// # Errors
///
/// Returns an error if either tree or any referenced blob is missing or corrupt.
pub fn diff_trees_with(
    repo: &LocalRepository,
    old_tree: GitOid,
    new_tree: GitOid,
    options: &DiffOptions<'_>,
) -> Result<Vec<u8>> {
    render_tree_diff(repo, old_tree, new_tree, options)
}

/// Render a tree-to-tree diff with pathspecs and explicit rendering options.
///
/// `git2 log` uses this for each commit so rename detection, pathspec filtering, and rendering
/// match the ordinary diff pipeline.
///
/// # Errors
///
/// Returns an error if a pathspec is invalid or either tree or any referenced blob is missing or
/// corrupt.
pub fn diff_trees_with_paths(
    repo: &LocalRepository,
    cwd: &Path,
    old_tree: GitOid,
    new_tree: GitOid,
    options: &DiffOptions<'_>,
) -> Result<Vec<u8>> {
    let options = resolved_diff_options(repo, options);
    let specs = Pathspec::parse(repo.workdir(), cwd, options.paths)?;
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let index = read_index(&repo.meta_root()?, repo.object_format())
        .unwrap_or_else(|_| gix::index::State::new(repo.object_format().to_gix()));
    let mut attributes = AttrResolver::new(&repo.inner, &index);
    let old = tree_entries(old_tree, &mut reader, &specs, &mut attributes)?;
    let new = tree_entries(new_tree, &mut reader, &specs, &mut attributes)?;
    let rendering = RenderOptions::from_diff(&options, false);
    let prepared = prepare_patches(&old, &new, &specs, &rendering.patch_options())?;
    render_output(&prepared, &rendering)
}

fn resolved_diff_options<'a>(repo: &LocalRepository, options: &DiffOptions<'a>) -> DiffOptions<'a> {
    let mut resolved = *options;
    if resolved.renames == RewriteMode::Renames && resolved.rename_threshold.is_none() {
        resolved.renames = configured_rewrites(repo);
    }
    resolved
}

fn render_tree_diff(
    repo: &LocalRepository,
    old_tree: GitOid,
    new_tree: GitOid,
    options: &DiffOptions<'_>,
) -> Result<Vec<u8>> {
    let options = resolved_diff_options(repo, options);
    let options = &options;
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let index = read_index(&repo.meta_root()?, repo.object_format())
        .unwrap_or_else(|_| gix::index::State::new(repo.object_format().to_gix()));
    let mut attributes = AttrResolver::new(&repo.inner, &index);
    let old = tree_entries(old_tree, &mut reader, &Pathspec::default(), &mut attributes)?;
    let new = tree_entries(new_tree, &mut reader, &Pathspec::default(), &mut attributes)?;
    let rendering = RenderOptions::from_diff(options, false);
    let prepared = prepare_patches(&old, &new, &Pathspec::default(), &rendering.patch_options())?;
    render_output(&prepared, &rendering)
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
    let options = DiffOptions {
        stat,
        ..DiffOptions::default()
    };
    render_tree_diff(repo, old_tree, new_tree, &options)
}

/// Return the configured `diff.renames` policy, defaulting to rename detection like Git.
#[must_use]
pub fn configured_rewrites(repo: &LocalRepository) -> RewriteMode {
    let config = repo.inner.config_snapshot();
    let value = config.string("diff.renames");
    let bytes: Option<&[u8]> = value.as_deref().map(|value| &**value);
    match bytes {
        Some(b"false") => RewriteMode::Off,
        Some(b"copies") => RewriteMode::Copies,
        _ => RewriteMode::Renames,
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
    let resolved = resolved_diff_options(repo, options);
    let options = &resolved;
    let (old, new) = diff_sides(repo, cwd, options)?;
    let worktree_new = !options.staged;
    let render = RenderOptions::from_diff(options, worktree_new);
    let prepared = prepare_patches(&old, &new, &Pathspec::default(), &render.patch_options())?;
    render_output(&prepared, &render)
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
    let resolved = resolved_diff_options(repo, options);
    let options = &resolved;
    let (old, new) = diff_sides(repo, cwd, options)?;
    let render = RenderOptions::from_diff(options, false);
    Ok(report_from_patches(&prepare_patches(
        &old,
        &new,
        &Pathspec::default(),
        &render.patch_options(),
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

/// Render Git's dense combined diff (`--cc`) for a merge commit.
///
/// # Errors
///
/// Returns an error if a tree or referenced blob is missing or corrupt.
pub(crate) fn diff_trees_combined(
    repo: &LocalRepository,
    parent_trees: &[GitOid],
    result_tree: GitOid,
    options: &DiffOptions<'_>,
) -> Result<Vec<u8>> {
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let index = read_index(&repo.meta_root()?, repo.object_format())
        .unwrap_or_else(|_| gix::index::State::new(repo.object_format().to_gix()));
    let mut attributes = AttrResolver::new(&repo.inner, &index);
    let mut parents = Vec::with_capacity(parent_trees.len());
    for tree in parent_trees {
        parents.push(tree_entries(
            *tree,
            &mut reader,
            &Pathspec::default(),
            &mut attributes,
        )?);
    }
    let result = tree_entries(
        result_tree,
        &mut reader,
        &Pathspec::default(),
        &mut attributes,
    )?;

    let mut out = Vec::new();
    for (path, result_file) in &result {
        if parents.iter().any(|side| !side.contains_key(path)) {
            continue;
        }
        let changed_in_all = parents.iter().all(|side| {
            side.get(path)
                .is_some_and(|file| file.oid != result_file.oid || file.mode != result_file.mode)
        });
        if !changed_in_all {
            continue;
        }
        if parents.iter().any(|side| {
            side.get(path)
                .is_some_and(|file| side_is_binary(Some(file)))
        }) || side_is_binary(Some(result_file))
        {
            out.extend_from_slice(b"diff --cc ");
            out.extend_from_slice(&quote_c_style(path));
            out.extend_from_slice(b"\nBinary files differ\n");
            continue;
        }
        let old_files: Vec<&SideFile> = parents.iter().filter_map(|side| side.get(path)).collect();
        append_combined_patch(&mut out, path, &old_files, result_file, options);
    }
    Ok(out)
}

/// Render `--name-only` or `--name-status` for the combined (all-parents) view of a merge.
///
/// # Errors
///
/// Returns an error if a tree or referenced blob is missing or corrupt.
pub(crate) fn diff_trees_combined_names(
    repo: &LocalRepository,
    parent_trees: &[GitOid],
    result_tree: GitOid,
    status: bool,
) -> Result<Vec<u8>> {
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let index = read_index(&repo.meta_root()?, repo.object_format())
        .unwrap_or_else(|_| gix::index::State::new(repo.object_format().to_gix()));
    let mut attributes = AttrResolver::new(&repo.inner, &index);
    let mut parents = Vec::with_capacity(parent_trees.len());
    for tree in parent_trees {
        parents.push(tree_entries(
            *tree,
            &mut reader,
            &Pathspec::default(),
            &mut attributes,
        )?);
    }
    let result = tree_entries(
        result_tree,
        &mut reader,
        &Pathspec::default(),
        &mut attributes,
    )?;
    let mut out = Vec::new();
    for (path, result_file) in &result {
        if parents.iter().any(|side| !side.contains_key(path)) {
            continue;
        }
        if !parents.iter().all(|side| {
            side.get(path)
                .is_some_and(|file| file.oid != result_file.oid || file.mode != result_file.mode)
        }) {
            continue;
        }
        if status {
            for side in &parents {
                let Some(file) = side.get(path) else {
                    continue;
                };
                let letter = if file.mode & 0o170_000 == result_file.mode & 0o170_000 {
                    b'M'
                } else {
                    b'T'
                };
                out.push(letter);
            }
            out.push(b'\t');
        }
        out.extend_from_slice(&quote_c_style(path));
        out.push(b'\n');
    }
    Ok(out)
}

struct ParentAlignment {
    map: Vec<Option<usize>>,
    pos_before: Vec<usize>,
    removed: Vec<bool>,
    lines: Vec<Vec<u8>>,
}

fn split_lines(data: &[u8]) -> Vec<Vec<u8>> {
    data.split_inclusive(|&byte| byte == b'\n')
        .map(<[u8]>::to_vec)
        .collect()
}

/// Git's default function-context rule: the nearest earlier line starting with a letter, `_`, or
/// `$`, cut to 80 bytes and right-trimmed.
fn function_context(lines: &[Vec<u8>], before_line: usize) -> Option<Vec<u8>> {
    lines[..before_line.min(lines.len())]
        .iter()
        .rev()
        .find(|line| {
            line.first()
                .is_some_and(|&byte| byte.is_ascii_alphabetic() || byte == b'_' || byte == b'$')
        })
        .map(|line| line[..line.len().min(80)].trim_ascii_end().to_vec())
}

fn align_parent(old: &[u8], new: &[u8]) -> ParentAlignment {
    let old_lines = split_lines(old);
    let new_lines = split_lines(new);
    let input = InternedInput::new(sources::byte_lines(old), sources::byte_lines(new));
    let diff = Diff::compute(Algorithm::Myers, &input);
    let mut map = vec![None; new_lines.len()];
    let mut pos_before = vec![0; new_lines.len() + 1];
    let mut removed = vec![false; old_lines.len()];
    let mut old_pos = 0;
    let mut new_pos = 0;
    for hunk in diff.hunks() {
        let before_start = hunk.before.start as usize;
        let before_end = hunk.before.end as usize;
        let after_end = hunk.after.end as usize;
        while old_pos < before_start && new_pos < new_lines.len() {
            map[new_pos] = Some(old_pos);
            pos_before[new_pos] = old_pos;
            old_pos += 1;
            new_pos += 1;
        }
        for item in removed.iter_mut().take(before_end).skip(before_start) {
            *item = true;
        }
        while new_pos < after_end {
            pos_before[new_pos] = old_pos;
            new_pos += 1;
        }
        old_pos = before_end;
    }
    while new_pos < new_lines.len() {
        map[new_pos] = Some(old_pos);
        pos_before[new_pos] = old_pos;
        old_pos += 1;
        new_pos += 1;
    }
    pos_before[new_lines.len()] = old_lines.len();
    ParentAlignment {
        map,
        pos_before,
        removed,
        lines: old_lines,
    }
}

#[allow(clippy::too_many_lines)]
fn append_combined_patch(
    out: &mut Vec<u8>,
    path: &BString,
    parents: &[&SideFile],
    result: &SideFile,
    options: &DiffOptions<'_>,
) {
    let parents_lines: Vec<Vec<Vec<u8>>> =
        parents.iter().map(|file| split_lines(&file.data)).collect();
    let result_lines = split_lines(&result.data);
    let alignments: Vec<ParentAlignment> = parents
        .iter()
        .map(|file| align_parent(&file.data, &result.data))
        .collect();
    let mut changed = vec![false; result_lines.len()];
    for (index, item) in changed.iter_mut().enumerate() {
        *item = alignments.iter().any(|align| align.map[index].is_none());
    }
    if !changed.contains(&true) {
        return;
    }
    let context = options.unified;
    let mut regions = Vec::new();
    let mut index = 0;
    while index < changed.len() {
        if !changed[index] {
            index += 1;
            continue;
        }
        let start = index.saturating_sub(context);
        let mut end = index + 1;
        while end < changed.len() && changed[end] {
            end += 1;
        }
        end = (end + context).min(changed.len());
        index = end;
        if let Some(last) = regions.last_mut() {
            let (_, last_end): &mut (usize, usize) = last;
            if start <= *last_end {
                *last_end = end;
                continue;
            }
        }
        regions.push((start, end));
    }

    let mut head = Vec::new();
    head.extend_from_slice(b"diff --cc ");
    head.extend_from_slice(&quote_c_style(path));
    head.push(b'\n');
    head.extend_from_slice(b"index ");
    for (position, file) in parents.iter().enumerate() {
        if position != 0 {
            head.push(b',');
        }
        head.extend_from_slice(&file.oid.to_hex().as_bytes()[..7]);
    }
    head.extend_from_slice(b"..");
    head.extend_from_slice(&result.oid.to_hex().as_bytes()[..7]);
    head.push(b'\n');
    head.extend_from_slice(b"--- a/");
    head.extend_from_slice(&quote_c_style(path));
    head.push(b'\n');
    head.extend_from_slice(b"+++ b/");
    head.extend_from_slice(&quote_c_style(path));
    head.push(b'\n');
    out.extend_from_slice(&head);

    for (start, end) in regions {
        out.extend_from_slice(b"@@@");
        for (parent_index, align) in alignments.iter().enumerate() {
            let pstart = align.pos_before[start];
            let pend = if end < align.pos_before.len() {
                align.pos_before[end]
            } else {
                align.lines.len()
            };
            out.push(b' ');
            out.push(b'-');
            out.extend_from_slice(
                hunk_range(
                    u32::try_from(pstart + 1).unwrap_or(u32::MAX),
                    u32::try_from(pend.saturating_sub(pstart)).unwrap_or(u32::MAX),
                )
                .as_bytes(),
            );
            let _ = parent_index;
        }
        out.push(b' ');
        out.push(b'+');
        out.extend_from_slice(
            hunk_range(
                u32::try_from(start + 1).unwrap_or(u32::MAX),
                u32::try_from(end - start).unwrap_or(u32::MAX),
            )
            .as_bytes(),
        );
        out.extend_from_slice(b" @@@\n");

        let mut cursors = vec![0_usize; parents.len()];
        for (result_index, result_line) in result_lines.iter().enumerate().take(end).skip(start) {
            let thresholds: Vec<usize> = alignments
                .iter()
                .map(|align| {
                    if align.map[result_index].is_some() {
                        align.pos_before[result_index]
                    } else {
                        align.pos_before[(result_index + 1).min(align.pos_before.len() - 1)]
                    }
                })
                .collect();
            for (parent_index, align) in alignments.iter().enumerate() {
                while cursors[parent_index] < thresholds[parent_index] {
                    let line_index = cursors[parent_index];
                    cursors[parent_index] += 1;
                    if !align.removed[line_index] {
                        continue;
                    }
                    for (column, _) in parents.iter().enumerate() {
                        out.push(if column == parent_index { b'-' } else { b' ' });
                    }
                    out.extend_from_slice(
                        parents_lines[parent_index]
                            .get(line_index)
                            .map_or(&[][..], Vec::as_slice),
                    );
                    if parents_lines[parent_index]
                        .get(line_index)
                        .is_some_and(|line| !line.ends_with(b"\n"))
                    {
                        out.push(b'\n');
                    }
                }
            }
            let mut prefix = Vec::with_capacity(parents.len());
            for align in &alignments {
                prefix.push(if align.map[result_index].is_some() {
                    b' '
                } else {
                    b'+'
                });
            }
            out.extend_from_slice(&prefix);
            out.extend_from_slice(result_line);
            if !result_line.ends_with(b"\n") {
                out.push(b'\n');
            }
        }
        for (parent_index, align) in alignments.iter().enumerate() {
            let pend = if end < align.pos_before.len() {
                align.pos_before[end]
            } else {
                align.lines.len()
            };
            while cursors[parent_index] < pend {
                let line_index = cursors[parent_index];
                cursors[parent_index] += 1;
                if !align.removed[line_index] {
                    continue;
                }
                for (column, _) in parents.iter().enumerate() {
                    out.push(if column == parent_index { b'-' } else { b' ' });
                }
                out.extend_from_slice(
                    parents_lines[parent_index]
                        .get(line_index)
                        .map_or(&[][..], Vec::as_slice),
                );
                if parents_lines[parent_index]
                    .get(line_index)
                    .is_some_and(|line| !line.ends_with(b"\n"))
                {
                    out.push(b'\n');
                }
            }
        }
    }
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

pub(crate) struct AttrResolver<'repo> {
    repo: &'repo gix::Repository,
    stack: Option<gix::worktree::Stack>,
}

impl<'repo> AttrResolver<'repo> {
    pub(crate) fn new(repo: &'repo gix::Repository, index: &gix::index::State) -> Self {
        let stack = repo
            .attributes_only(
                index,
                gix::worktree::stack::state::attributes::Source::WorktreeThenIdMapping,
            )
            .ok()
            .map(gix::AttributeStack::detach);
        Self { repo, stack }
    }

    fn binary(&mut self, path: &[u8]) -> Option<bool> {
        let stack = self.stack.as_mut()?;
        let mut check = stack.selected_attribute_matches(["diff", "binary"]);
        let platform = stack
            .at_path(
                Path::new(OsStr::from_bytes(path)),
                Some(Mode::FILE),
                &self.repo.objects,
            )
            .ok()?;
        platform.matching_attributes(&mut check);
        let mut binary = None;
        for matched in check.iter_selected() {
            match matched.assignment.name.as_str() {
                "diff" => match matched.assignment.state {
                    StateRef::Unset => binary = Some(true),
                    StateRef::Set => binary = Some(false),
                    StateRef::Value(_) | StateRef::Unspecified => {}
                },
                "binary" => {
                    if matches!(matched.assignment.state, StateRef::Set) {
                        binary = Some(true);
                    }
                }
                _ => {}
            }
        }
        binary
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
        let index = read_index(meta, repo.object_format())?;
        let mut attributes = AttrResolver::new(&repo.inner, &index);
        return Ok((
            tree_for_revision(repo, reader, old_rev, specs, &mut attributes)?,
            tree_for_revision(repo, reader, new_rev, specs, &mut attributes)?,
        ));
    }
    let index = read_index(meta, repo.object_format())?;
    let mut attributes = AttrResolver::new(&repo.inner, &index);
    let old = if let Some(rev) = options.commits.first() {
        tree_for_revision(repo, reader, rev, specs, &mut attributes)?
    } else if options.staged {
        head_tree(meta, reader, specs, &mut attributes)?
    } else {
        index_side(reader, &index, specs, &mut attributes)?
    };
    let new = if options.staged {
        index_side(reader, &index, specs, &mut attributes)?
    } else {
        worktree_side(repo, reader, &index, specs, &mut attributes)?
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
    attributes: &mut AttrResolver<'_>,
) -> Result<Side> {
    let mut out = Side::new();
    for entry in index.entries() {
        let path = entry.path(index);
        if specs.matches(path, false) {
            out.insert(
                path.to_owned(),
                indexed_file(reader, path, entry, attributes)?,
            );
        }
    }
    Ok(out)
}

fn indexed_file(
    reader: &mut BoundedReader,
    path: &[u8],
    entry: &gix::index::Entry,
    attributes: &mut AttrResolver<'_>,
) -> Result<SideFile> {
    let oid = GitOid::from_raw(entry.id.as_slice(), reader.format())?;
    if entry.mode == Mode::COMMIT {
        return Ok(gitlink_file(oid));
    }
    Ok(SideFile {
        mode: entry.mode.bits(),
        oid,
        data: reader.read(oid)?.data,
        binary: attributes.binary(path),
    })
}

fn indexed_file_at(
    reader: &mut BoundedReader,
    entry: &gix::index::Entry,
    index: &gix::index::State,
    attributes: &mut AttrResolver<'_>,
) -> Result<SideFile> {
    indexed_file(reader, entry.path(index), entry, attributes)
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
        binary: Some(false),
    }
}

pub(crate) fn worktree_side(
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    index: &gix::index::State,
    specs: &Pathspec,
    attributes: &mut AttrResolver<'_>,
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
            out.insert(
                path.to_owned(),
                indexed_file_at(reader, entry, index, attributes)?,
            );
            continue;
        }
        let Some(captured) = read_worktree_entry(&worktree, path)? else {
            if skipped {
                out.insert(
                    path.to_owned(),
                    indexed_file_at(reader, entry, index, attributes)?,
                );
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
                binary: attributes.binary(path),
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
    attributes: &mut AttrResolver<'_>,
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
    tree_entries(tree, reader, specs, attributes)
}

pub(crate) fn tree_for_revision(
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    rev: &str,
    specs: &Pathspec,
    attributes: &mut AttrResolver<'_>,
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
    tree_entries(tree, reader, specs, attributes)
}

fn tree_entries(
    root: GitOid,
    reader: &mut BoundedReader,
    specs: &Pathspec,
    attributes: &mut AttrResolver<'_>,
) -> Result<Side> {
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
                    let binary = attributes.binary(&path);
                    out.insert(
                        path,
                        SideFile {
                            mode: mode_bits(entry.mode),
                            oid: entry.oid,
                            data: blob.data,
                            binary,
                        },
                    );
                }
            }
        }
    }
    Ok(out)
}

/// Cheap tree walk for TREESAME checks: paths with their mode bits and object IDs.
pub(crate) fn tree_path_ids(
    root: GitOid,
    reader: &mut BoundedReader,
    specs: &Pathspec,
) -> Result<BTreeMap<BString, (u32, GitOid)>> {
    let mut out = BTreeMap::new();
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
                _ => {
                    out.insert(path, (mode_bits(entry.mode), entry.oid));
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
    options: &PatchOptions,
) -> Result<Vec<PreparedPatch<'a>>> {
    let rewrites = detect_rewrites(old, new, options);
    let mut consumed_old = BTreeSet::new();
    let mut consumed_new = BTreeSet::new();
    let mut out = Vec::new();

    for (old_path, new_path, kind, similarity) in &rewrites {
        if *kind == RewriteKind::Rename {
            consumed_old.insert(old_path.clone());
        }
        consumed_new.insert(new_path.clone());
        if !specs.matches(old_path, false) && !specs.matches(new_path, false) {
            continue;
        }
        let old_file = old.get(old_path);
        let new_file = new.get(new_path);
        out.push(build_patch(
            old_path,
            new_path,
            old_file,
            new_file,
            Some(RewriteInfo {
                kind: *kind,
                similarity: *similarity,
            }),
            options,
        )?);
    }

    let paths: BTreeSet<&BString> = old.keys().chain(new.keys()).collect();
    for path in paths {
        if consumed_old.contains(path) || consumed_new.contains(path) {
            continue;
        }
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
        out.push(build_patch(path, path, old_file, new_file, None, options)?);
    }
    out.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(out)
}

fn build_patch<'a>(
    old_path: &BString,
    new_path: &BString,
    old_file: Option<&'a SideFile>,
    new_file: Option<&'a SideFile>,
    rewrite: Option<RewriteInfo>,
    options: &PatchOptions,
) -> Result<PreparedPatch<'a>> {
    let binary = side_is_binary(old_file) || side_is_binary(new_file);
    let content_changed = match (old_file, new_file) {
        (Some(before), Some(after)) => before.oid != after.oid,
        _ => true,
    };
    let (hunks, added, deleted) = if !content_changed || binary {
        (Vec::new(), 0, 0)
    } else {
        let before = old_file.map_or(&[][..], |file| file.data.as_slice());
        let after = new_file.map_or(&[][..], |file| file.data.as_slice());
        compute_line_hunks(before, after, options)?
    };
    Ok(PreparedPatch {
        path: new_path.clone(),
        old_path: old_path.clone(),
        new_path: new_path.clone(),
        rewrite,
        old: old_file,
        new: new_file,
        hunks,
        added,
        deleted,
        binary,
    })
}

pub(crate) fn side_is_binary(file: Option<&SideFile>) -> bool {
    file.is_some_and(|file| {
        file.binary
            .unwrap_or_else(|| file.data.iter().take(8000).any(|&byte| byte == 0))
    })
}

/// Collect hunks with three lines of context, using the algorithm and boundaries [`diff`] renders.
pub(crate) fn collect_hunks(old: &[u8], new: &[u8]) -> Result<Vec<LineHunk>> {
    let options = PatchOptions {
        renames: RewriteMode::Off,
        rename_threshold: None,
        copy_threshold: None,
        unified: 3,
        algorithm: DiffAlgorithm::Myers,
    };
    Ok(compute_line_hunks(old, new, &options)?.0)
}

fn compute_line_hunks(
    old: &[u8],
    new: &[u8],
    options: &PatchOptions,
) -> Result<(Vec<LineHunk>, u32, u32)> {
    let input = InternedInput::new(sources::byte_lines(old), sources::byte_lines(new));
    let algorithm = match options.algorithm {
        DiffAlgorithm::Myers => Algorithm::Myers,
        DiffAlgorithm::Minimal => Algorithm::MyersMinimal,
        DiffAlgorithm::Histogram => Algorithm::Histogram,
    };
    let mut diff = Diff::compute(algorithm, &input);
    if options.algorithm == DiffAlgorithm::Myers {
        diff.postprocess_lines(&input);
    }
    let added = diff.count_additions();
    let deleted = diff.count_removals();
    let mut collector = HunkCollector {
        hunks: Vec::new(),
        old_lines: split_lines(old),
    };
    UnifiedDiff::new(
        &diff,
        &input,
        &mut collector,
        ContextSize::symmetrical(options.unified.try_into().unwrap_or(u32::MAX)),
    )
    .consume()
    .map_err(Error::Io)?;
    Ok((collector.hunks, added, deleted))
}

struct HunkCollector {
    hunks: Vec<LineHunk>,
    old_lines: Vec<Vec<u8>>,
}

impl ConsumeHunk for &mut HunkCollector {
    type Out = ();

    fn consume_hunk(
        &mut self,
        header: HunkHeader,
        lines: &[(DiffLineKind, &[u8])],
    ) -> io::Result<()> {
        let function = function_context(
            &self.old_lines,
            header.before_hunk_start.saturating_sub(1) as usize,
        );
        self.hunks.push(LineHunk {
            before_start: header.before_hunk_start,
            before_len: header.before_hunk_len,
            after_start: header.after_hunk_start,
            after_len: header.after_hunk_len,
            lines: lines
                .iter()
                .map(|(kind, content)| (*kind, content.to_vec()))
                .collect(),
            function,
        });
        Ok(())
    }

    fn finish(self) -> Self::Out {}
}

#[allow(clippy::too_many_lines)]
fn detect_rewrites(
    old: &Side,
    new: &Side,
    options: &PatchOptions,
) -> Vec<(BString, BString, RewriteKind, u32)> {
    if options.renames == RewriteMode::Off {
        return Vec::new();
    }
    let copy_mode = matches!(
        options.renames,
        RewriteMode::Copies | RewriteMode::CopiesHarder
    );
    let rename_threshold = percent_threshold(options.rename_threshold, 50);
    let copy_threshold = percent_threshold(options.copy_threshold, rename_threshold);

    let mut sources: Vec<BString> = Vec::new();
    for path in old.keys() {
        let Some(old_file) = old.get(path) else {
            continue;
        };
        let eligible = match options.renames {
            RewriteMode::Renames => !new.contains_key(path),
            RewriteMode::Copies => {
                !new.contains_key(path)
                    || new
                        .get(path)
                        .is_some_and(|file| file.oid != old_file.oid || file.mode != old_file.mode)
            }
            RewriteMode::CopiesHarder => true,
            RewriteMode::Off => false,
        };
        if eligible && !old_file.data.is_empty() {
            sources.push(path.clone());
        }
    }
    let destinations: Vec<BString> = new
        .keys()
        .filter(|path| !old.contains_key(*path))
        .filter(|path| new.get(*path).is_some_and(|file| !file.data.is_empty()))
        .cloned()
        .collect();
    if sources.is_empty() || destinations.is_empty() {
        return Vec::new();
    }

    let mut used = vec![false; sources.len()];
    let mut matched_dest = vec![None; destinations.len()];
    for (dest_index, dest) in destinations.iter().enumerate() {
        let Some(new_file) = new.get(dest) else {
            continue;
        };
        let mut best: Option<(usize, bool)> = None;
        for (source_index, source) in sources.iter().enumerate() {
            if used[source_index] && !copy_mode {
                continue;
            }
            let Some(old_file) = old.get(source) else {
                continue;
            };
            if old_file.oid != new_file.oid || !modes_compatible(old_file.mode, new_file.mode) {
                continue;
            }
            let same_basename = basename(source) == basename(dest);
            let score = (source_index, same_basename);
            let better = match best {
                None => true,
                Some((best_index, best_basename)) => {
                    (same_basename && !best_basename)
                        || (same_basename == best_basename && source_index < best_index)
                }
            };
            if better {
                best = Some(score);
            }
        }
        if let Some((source_index, _)) = best {
            matched_dest[dest_index] = Some((source_index, 100));
            if !copy_mode {
                used[source_index] = true;
            }
        }
    }

    if rename_threshold < 100 {
        for (dest_index, dest) in destinations.iter().enumerate() {
            if matched_dest[dest_index].is_some() {
                continue;
            }
            let Some(new_file) = new.get(dest) else {
                continue;
            };
            let mut best: Option<(usize, u32, bool)> = None;
            for (source_index, source) in sources.iter().enumerate() {
                if used[source_index] && !copy_mode {
                    continue;
                }
                let Some(old_file) = old.get(source) else {
                    continue;
                };
                if !modes_compatible(old_file.mode, new_file.mode) {
                    continue;
                }
                let Some(score) = similarity_percent(old_file, new_file) else {
                    continue;
                };
                let threshold = if copy_mode {
                    copy_threshold
                } else {
                    rename_threshold
                };
                if score < threshold {
                    continue;
                }
                let same_basename = basename(source) == basename(dest);
                let better = match best {
                    None => true,
                    Some((best_index, best_score, best_basename)) => {
                        score > best_score
                            || (score == best_score && same_basename && !best_basename)
                            || (score == best_score
                                && same_basename == best_basename
                                && source_index < best_index)
                    }
                };
                if better {
                    best = Some((source_index, score, same_basename));
                }
            }
            if let Some((source_index, score, _)) = best {
                matched_dest[dest_index] = Some((source_index, score));
                if !copy_mode {
                    used[source_index] = true;
                }
            }
        }
    }

    let mut rewrites = Vec::new();
    for (dest_index, matched) in matched_dest.into_iter().enumerate() {
        if let Some((source_index, similarity)) = matched {
            let kind = if new.contains_key(sources[source_index].as_slice()) {
                RewriteKind::Copy
            } else {
                RewriteKind::Rename
            };
            rewrites.push((
                sources[source_index].clone(),
                destinations[dest_index].clone(),
                kind,
                similarity,
            ));
        }
    }
    rewrites
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn percent_threshold(value: Option<f32>, default: u32) -> u32 {
    value.map_or(default, |threshold| {
        (threshold.clamp(0.0, 1.0) * 100.0).round() as u32
    })
}

fn basename(path: &[u8]) -> &[u8] {
    match path.iter().rposition(|&byte| byte == b'/') {
        Some(index) => &path[index + 1..],
        None => path,
    }
}

fn modes_compatible(left: u32, right: u32) -> bool {
    let left_regular = left & 0o170_000 == 0o100_000;
    let right_regular = right & 0o170_000 == 0o100_000;
    (left_regular && right_regular) || left == right
}

fn similarity_percent(old: &SideFile, new: &SideFile) -> Option<u32> {
    if side_is_binary(Some(old)) || side_is_binary(Some(new)) {
        return None;
    }
    let text = true;
    let source = spanhash(&old.data, text);
    let destination = spanhash(&new.data, text);
    let mut copied = 0_u64;
    for (hash, source_count) in &source {
        if let Some(destination_count) = destination.get(hash) {
            copied += u64::from((*source_count).min(*destination_count));
        }
    }
    let max_size = old.data.len().max(new.data.len()) as u64;
    if max_size == 0 {
        return Some(100);
    }
    Some(
        u32::try_from(copied * 100 / max_size)
            .unwrap_or(100)
            .min(100),
    )
}

fn spanhash(data: &[u8], is_text: bool) -> BTreeMap<u32, u32> {
    const HASHBASE: u32 = 107_927;
    let mut counts = BTreeMap::new();
    let mut accum1 = 0_u32;
    let mut accum2 = 0_u32;
    let mut length = 0_u32;
    let mut index = 0_usize;
    while index < data.len() {
        let byte = data[index];
        index += 1;
        if is_text && byte == b'\r' && data.get(index) == Some(&b'\n') {
            continue;
        }
        let old_accum1 = accum1;
        accum1 = (accum1 << 7) ^ (accum2 >> 25);
        accum2 = (accum2 << 7) ^ (old_accum1 >> 25);
        accum1 = accum1.wrapping_add(u32::from(byte));
        length += 1;
        if length < 64 && byte != b'\n' {
            continue;
        }
        let hash = (accum1.wrapping_add(accum2.wrapping_mul(0x61))) % HASHBASE;
        *counts.entry(hash).or_insert(0) += length;
        length = 0;
        accum1 = 0;
        accum2 = 0;
    }
    if length > 0 {
        let hash = (accum1.wrapping_add(accum2.wrapping_mul(0x61))) % HASHBASE;
        *counts.entry(hash).or_insert(0) += length;
    }
    counts
}

fn hunk_range(start: u32, len: u32) -> String {
    match len {
        0 => format!("{},0", start.saturating_sub(1)),
        1 => start.to_string(),
        _ => format!("{start},{len}"),
    }
}

pub(crate) fn render_output(
    patches: &[PreparedPatch<'_>],
    options: &RenderOptions,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    match options.format {
        DiffFormat::NameOnly => append_name_only(&mut out, patches),
        DiffFormat::NameStatus => append_name_status(&mut out, patches),
        DiffFormat::Numstat => append_numstat(&mut out, patches),
        DiffFormat::Raw => append_raw(&mut out, patches, options),
        DiffFormat::Patch => {}
    }
    if options.format != DiffFormat::Patch {
        let names_win = matches!(
            options.format,
            DiffFormat::NameOnly | DiffFormat::NameStatus
        );
        if options.stat && !names_win {
            out.extend_from_slice(&render_stat(patches, options.stat_width));
        }
        if options.shortstat && !names_win {
            append_shortstat(&mut out, patches);
        }
        if options.summary && !names_win {
            append_summary(&mut out, patches);
        }
        return Ok(out);
    }
    if options.stat {
        out.extend_from_slice(&render_stat(patches, options.stat_width));
    }
    if options.shortstat {
        append_shortstat(&mut out, patches);
    }
    if options.summary {
        append_summary(&mut out, patches);
    }
    let render_patch = options.patch && !options.stat && !options.shortstat && !options.summary;
    if render_patch {
        if !out.is_empty() {
            out.push(b'\n');
        }
        if options.word_diff == WordDiffMode::None {
            out.extend_from_slice(&render_unified(patches, options));
        } else {
            out.extend_from_slice(&render_word_patch(patches, options)?);
        }
    }
    Ok(out)
}

pub(crate) fn render_unified(patches: &[PreparedPatch<'_>], _options: &RenderOptions) -> Vec<u8> {
    let mut out = Vec::new();
    for patch in patches {
        if !append_patch_header(&mut out, patch) {
            continue;
        }
        let content_changed = match (patch.old, patch.new) {
            (Some(old), Some(new)) => old.oid != new.oid,
            _ => true,
        };
        if patch.binary && content_changed {
            let old_label = if patch.old.is_some() {
                quoted_two(b"a/", &patch.old_path)
            } else {
                b"/dev/null".to_vec()
            };
            let new_label = if patch.new.is_some() {
                quoted_two(b"b/", &patch.new_path)
            } else {
                b"/dev/null".to_vec()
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
        append_file_labels(&mut out, patch);
        append_line_hunks(&mut out, &patch.hunks);
    }
    out
}

fn append_patch_header(out: &mut Vec<u8>, patch: &PreparedPatch<'_>) -> bool {
    out.extend_from_slice(b"diff --git ");
    extend_quoted_two(out, b"a/", &patch.old_path);
    out.push(b' ');
    extend_quoted_two(out, b"b/", &patch.new_path);
    out.push(b'\n');

    if let Some(rewrite) = patch.rewrite {
        out.extend_from_slice(format!("similarity index {}%\n", rewrite.similarity).as_bytes());
        match rewrite.kind {
            RewriteKind::Rename => {
                out.extend_from_slice(b"rename from ");
                out.extend_from_slice(&quote_c_style(&patch.old_path));
                out.extend_from_slice(b"\nrename to ");
                out.extend_from_slice(&quote_c_style(&patch.new_path));
                out.push(b'\n');
            }
            RewriteKind::Copy => {
                out.extend_from_slice(b"copy from ");
                out.extend_from_slice(&quote_c_style(&patch.old_path));
                out.extend_from_slice(b"\ncopy to ");
                out.extend_from_slice(&quote_c_style(&patch.new_path));
                out.push(b'\n');
            }
        }
    }

    match (patch.old, patch.new) {
        (None, Some(new)) => {
            out.extend_from_slice(b"new file mode ");
            extend_mode(out, new.mode);
            out.push(b'\n');
            extend_index_line(out, None, Some(new), None);
        }
        (Some(old), None) => {
            out.extend_from_slice(b"deleted file mode ");
            extend_mode(out, old.mode);
            out.push(b'\n');
            extend_index_line(out, Some(old), None, None);
        }
        (Some(old), Some(new)) => {
            if old.mode != new.mode {
                out.extend_from_slice(b"old mode ");
                extend_mode(out, old.mode);
                out.extend_from_slice(b"\nnew mode ");
                extend_mode(out, new.mode);
                out.push(b'\n');
            }
            let suffix = (old.mode == new.mode).then_some(new.mode);
            if old.oid != new.oid {
                extend_index_line(out, Some(old), Some(new), suffix);
            }
        }
        (None, None) => return false,
    }
    true
}

fn append_file_labels(out: &mut Vec<u8>, patch: &PreparedPatch<'_>) {
    let old_label = if patch.old.is_some() {
        quoted_file_label(b"a/", &patch.old_path)
    } else {
        b"/dev/null".to_vec()
    };
    let new_label = if patch.new.is_some() {
        quoted_file_label(b"b/", &patch.new_path)
    } else {
        b"/dev/null".to_vec()
    };
    out.extend_from_slice(b"--- ");
    out.extend_from_slice(&old_label);
    out.push(b'\n');
    out.extend_from_slice(b"+++ ");
    out.extend_from_slice(&new_label);
    out.push(b'\n');
}

fn append_line_hunks(out: &mut Vec<u8>, hunks: &[LineHunk]) {
    for hunk in hunks {
        out.extend_from_slice(b"@@ -");
        out.extend_from_slice(hunk_range(hunk.before_start, hunk.before_len).as_bytes());
        out.extend_from_slice(b" +");
        out.extend_from_slice(hunk_range(hunk.after_start, hunk.after_len).as_bytes());
        out.extend_from_slice(b" @@");
        if let Some(function) = &hunk.function {
            out.push(b' ');
            out.extend_from_slice(function);
        }
        out.push(b'\n');
        for (kind, content) in &hunk.lines {
            out.push(match kind {
                DiffLineKind::Context => b' ',
                DiffLineKind::Add => b'+',
                DiffLineKind::Remove => b'-',
            });
            out.extend_from_slice(content);
            append_missing_newline(out, content);
        }
    }
}

fn append_missing_newline(out: &mut Vec<u8>, content: &[u8]) {
    if !content.ends_with(b"\n") {
        out.push(b'\n');
        out.extend_from_slice(b"\\ No newline at end of file\n");
    }
}

fn append_name_only(out: &mut Vec<u8>, patches: &[PreparedPatch<'_>]) {
    for patch in patches {
        out.extend_from_slice(&quote_c_style(&patch.path));
        out.push(b'\n');
    }
}

fn status_of(patch: &PreparedPatch<'_>) -> (u8, Option<u32>) {
    if let Some(rewrite) = patch.rewrite {
        return match rewrite.kind {
            RewriteKind::Rename => (b'R', Some(rewrite.similarity)),
            RewriteKind::Copy => (b'C', Some(rewrite.similarity)),
        };
    }
    match (patch.old, patch.new) {
        (None, Some(_)) => (b'A', None),
        (Some(_), None) => (b'D', None),
        (Some(old), Some(new)) if old.mode & 0o170_000 != new.mode & 0o170_000 => (b'T', None),
        _ => (b'M', None),
    }
}

fn status_code(patch: &PreparedPatch<'_>) -> Vec<u8> {
    let (letter, score) = status_of(patch);
    let mut code = vec![letter];
    if let Some(score) = score {
        code.extend_from_slice(format!("{score:03}").as_bytes());
    }
    code
}

fn append_name_status(out: &mut Vec<u8>, patches: &[PreparedPatch<'_>]) {
    for patch in patches {
        out.extend_from_slice(&status_code(patch));
        out.push(b'\t');
        if patch.rewrite.is_some() {
            out.extend_from_slice(&quote_c_style(&patch.old_path));
            out.push(b'\t');
            out.extend_from_slice(&quote_c_style(&patch.new_path));
        } else {
            out.extend_from_slice(&quote_c_style(&patch.path));
        }
        out.push(b'\n');
    }
}

fn numstat_label(patch: &PreparedPatch<'_>) -> Vec<u8> {
    if patch.rewrite.is_some() {
        let mut label = quote_c_style(&patch.old_path);
        label.extend_from_slice(b" => ");
        label.extend_from_slice(&quote_c_style(&patch.new_path));
        label
    } else {
        quote_c_style(&patch.path)
    }
}

fn append_numstat(out: &mut Vec<u8>, patches: &[PreparedPatch<'_>]) {
    for patch in patches {
        if patch.binary {
            out.extend_from_slice(b"-\t-\t");
        } else {
            out.extend_from_slice(format!("{}\t{}\t", patch.added, patch.deleted).as_bytes());
        }
        out.extend_from_slice(&numstat_label(patch));
        out.push(b'\n');
    }
}

fn append_raw(out: &mut Vec<u8>, patches: &[PreparedPatch<'_>], options: &RenderOptions) {
    for patch in patches {
        out.push(b':');
        extend_mode_or_zero(out, patch.old.map(|file| file.mode));
        out.push(b' ');
        extend_mode_or_zero(out, patch.new.map(|file| file.mode));
        out.push(b' ');
        let old_hex = patch
            .old
            .map_or_else(|| "0".repeat(7), |file| file.oid.to_hex()[..7].to_owned());
        out.extend_from_slice(old_hex.as_bytes());
        out.push(b' ');
        let new_hex = if options.worktree_new {
            "0".repeat(7)
        } else {
            patch
                .new
                .map_or_else(|| "0".repeat(7), |file| file.oid.to_hex()[..7].to_owned())
        };
        out.extend_from_slice(new_hex.as_bytes());
        out.push(b' ');
        out.extend_from_slice(&status_code(patch));
        out.push(b'\t');
        if patch.rewrite.is_some() {
            out.extend_from_slice(&quote_c_style(&patch.old_path));
            out.push(b'\t');
            out.extend_from_slice(&quote_c_style(&patch.new_path));
        } else {
            out.extend_from_slice(&quote_c_style(&patch.path));
        }
        out.push(b'\n');
    }
}

fn extend_mode_or_zero(out: &mut Vec<u8>, mode: Option<u32>) {
    match mode {
        Some(mode) => extend_mode(out, mode),
        None => out.extend_from_slice(b"000000"),
    }
}

fn append_summary(out: &mut Vec<u8>, patches: &[PreparedPatch<'_>]) {
    for patch in patches {
        if let Some(rewrite) = patch.rewrite {
            out.push(b' ');
            out.extend_from_slice(match rewrite.kind {
                RewriteKind::Rename => b"rename ",
                RewriteKind::Copy => b"copy ",
            });
            out.extend_from_slice(&quote_c_style(&patch.old_path));
            out.extend_from_slice(b" => ");
            out.extend_from_slice(&quote_c_style(&patch.new_path));
            out.extend_from_slice(format!(" ({}%)\n", rewrite.similarity).as_bytes());
        } else {
            match (patch.old, patch.new) {
                (None, Some(new)) => {
                    out.extend_from_slice(b" create mode ");
                    extend_mode(out, new.mode);
                    out.push(b' ');
                    out.extend_from_slice(&quote_c_style(&patch.path));
                    out.push(b'\n');
                }
                (Some(old), None) => {
                    out.extend_from_slice(b" delete mode ");
                    extend_mode(out, old.mode);
                    out.push(b' ');
                    out.extend_from_slice(&quote_c_style(&patch.path));
                    out.push(b'\n');
                }
                (Some(old), Some(new)) if old.mode != new.mode => {
                    out.extend_from_slice(b" mode change ");
                    extend_mode(out, old.mode);
                    out.extend_from_slice(b" => ");
                    extend_mode(out, new.mode);
                    out.push(b' ');
                    out.extend_from_slice(&quote_c_style(&patch.path));
                    out.push(b'\n');
                }
                _ => {}
            }
        }
    }
}

fn append_shortstat(out: &mut Vec<u8>, patches: &[PreparedPatch<'_>]) {
    let mut added = 0_u64;
    let mut deleted = 0_u64;
    for patch in patches {
        if !patch.binary {
            added += u64::from(patch.added);
            deleted += u64::from(patch.deleted);
        }
    }
    let plural = if patches.len() == 1 { "" } else { "s" };
    out.extend_from_slice(format!(" {} file{plural} changed", patches.len()).as_bytes());
    if added != 0 || deleted == 0 {
        let plural = if added == 1 { "" } else { "s" };
        out.extend_from_slice(format!(", {added} insertion{plural}(+)").as_bytes());
    }
    if deleted != 0 || added == 0 {
        let plural = if deleted == 1 { "" } else { "s" };
        out.extend_from_slice(format!(", {deleted} deletion{plural}(-)").as_bytes());
    }
    out.push(b'\n');
}

fn render_word_patch(patches: &[PreparedPatch<'_>], options: &RenderOptions) -> Result<Vec<u8>> {
    let regex = match options.word_diff_regex.as_deref() {
        Some(pattern) => Some(Regex::new(pattern).map_err(|error| {
            Error::UnsupportedRepository(format!("invalid --word-diff-regex {pattern:?}: {error}"))
        })?),
        None => None,
    };
    let mut out = Vec::new();
    for patch in patches {
        if !append_patch_header(&mut out, patch) {
            continue;
        }
        let content_changed = match (patch.old, patch.new) {
            (Some(old), Some(new)) => old.oid != new.oid,
            _ => true,
        };
        if patch.binary && content_changed {
            let old_label = if patch.old.is_some() {
                quoted_two(b"a/", &patch.old_path)
            } else {
                b"/dev/null".to_vec()
            };
            let new_label = if patch.new.is_some() {
                quoted_two(b"b/", &patch.new_path)
            } else {
                b"/dev/null".to_vec()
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
        append_file_labels(&mut out, patch);
        for hunk in &patch.hunks {
            out.extend_from_slice(b"@@ -");
            out.extend_from_slice(hunk_range(hunk.before_start, hunk.before_len).as_bytes());
            out.extend_from_slice(b" +");
            out.extend_from_slice(hunk_range(hunk.after_start, hunk.after_len).as_bytes());
            out.extend_from_slice(b" @@");
            if let Some(function) = &hunk.function {
                out.push(b' ');
                out.extend_from_slice(function);
            }
            out.push(b'\n');
            let mut old_text = Vec::new();
            let mut new_text = Vec::new();
            for (kind, content) in &hunk.lines {
                match kind {
                    DiffLineKind::Context => {
                        old_text.extend_from_slice(content);
                        new_text.extend_from_slice(content);
                    }
                    DiffLineKind::Remove => old_text.extend_from_slice(content),
                    DiffLineKind::Add => new_text.extend_from_slice(content),
                }
            }
            let segments = word_diff_segments(&old_text, &new_text, regex.as_ref());
            match options.word_diff {
                WordDiffMode::Plain => render_word_plain(&mut out, &segments),
                WordDiffMode::Porcelain => render_word_porcelain(&mut out, &segments),
                WordDiffMode::None => {}
            }
            if !out.ends_with(b"\n") {
                out.push(b'\n');
            }
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WordSegKind {
    Context,
    Remove,
    Add,
}

struct WordSeg {
    kind: WordSegKind,
    text: Vec<u8>,
}

struct WordSource<'a> {
    words: &'a [&'a [u8]],
}

impl<'a> gix::diff::blob::TokenSource for WordSource<'a> {
    type Token = &'a [u8];
    type Tokenizer = std::iter::Copied<std::slice::Iter<'a, &'a [u8]>>;

    fn tokenize(&self) -> Self::Tokenizer {
        self.words.iter().copied()
    }

    fn estimate_tokens(&self) -> u32 {
        u32::try_from(self.words.len()).unwrap_or(u32::MAX)
    }
}

fn word_ranges<'a>(data: &'a [u8], regex: Option<&Regex>) -> Vec<(usize, usize, &'a [u8])> {
    let mut ranges = Vec::new();
    if let Some(regex) = regex {
        for matched in regex.find_iter(data) {
            if matched.start() != matched.end() {
                ranges.push((
                    matched.start(),
                    matched.end(),
                    &data[matched.start()..matched.end()],
                ));
            }
        }
    } else {
        let mut index = 0;
        while index < data.len() {
            if data[index].is_ascii_whitespace() {
                index += 1;
                continue;
            }
            let start = index;
            while index < data.len() && !data[index].is_ascii_whitespace() {
                index += 1;
            }
            ranges.push((start, index, &data[start..index]));
        }
    }
    ranges
}

fn word_diff_segments(old: &[u8], new: &[u8], regex: Option<&Regex>) -> Vec<WordSeg> {
    let old_ranges = word_ranges(old, regex);
    let new_ranges = word_ranges(new, regex);
    let old_words: Vec<&[u8]> = old_ranges.iter().map(|(_, _, word)| *word).collect();
    let new_words: Vec<&[u8]> = new_ranges.iter().map(|(_, _, word)| *word).collect();
    let input = InternedInput::new(
        WordSource { words: &old_words },
        WordSource { words: &new_words },
    );
    let diff = Diff::compute(Algorithm::Myers, &input);

    let mut segments = Vec::new();
    let mut old_pos = 0;
    let mut new_pos = 0;
    let mut old_index = 0;
    let mut new_index = 0;
    for hunk in diff.hunks() {
        let before_start = hunk.before.start as usize;
        let before_end = hunk.before.end as usize;
        let after_start = hunk.after.start as usize;
        let after_end = hunk.after.end as usize;

        while old_index < before_start && new_index < new_ranges.len() {
            let new_end = new_ranges[new_index].1;
            segments.push(WordSeg {
                kind: WordSegKind::Context,
                text: new[new_pos..new_end].to_vec(),
            });
            new_pos = new_end;
            old_pos = old_ranges[old_index].1;
            old_index += 1;
            new_index += 1;
        }
        if before_start < before_end {
            let start = old_ranges[before_start].0;
            if start > old_pos {
                segments.push(WordSeg {
                    kind: WordSegKind::Context,
                    text: old[old_pos..start].to_vec(),
                });
            }
            let end = old_ranges[before_end - 1].1;
            segments.push(WordSeg {
                kind: WordSegKind::Remove,
                text: old[start..end].to_vec(),
            });
            old_pos = end;
            old_index = before_end;
        }
        if after_start < after_end {
            let start = if before_start < before_end {
                new_ranges[after_start].0
            } else {
                new_pos
            };
            if new_ranges[after_start].0 > start {
                segments.push(WordSeg {
                    kind: WordSegKind::Context,
                    text: new[start..new_ranges[after_start].0].to_vec(),
                });
            }
            let end = new_ranges[after_end - 1].1;
            segments.push(WordSeg {
                kind: WordSegKind::Add,
                text: new[new_ranges[after_start].0..end].to_vec(),
            });
            new_pos = end;
            new_index = after_end;
        }
    }
    while old_index < old_ranges.len() && new_index < new_ranges.len() {
        let new_end = new_ranges[new_index].1;
        segments.push(WordSeg {
            kind: WordSegKind::Context,
            text: new[new_pos..new_end].to_vec(),
        });
        new_pos = new_end;
        old_pos = old_ranges[old_index].1;
        old_index += 1;
        new_index += 1;
    }
    if new_pos < new.len() {
        segments.push(WordSeg {
            kind: WordSegKind::Context,
            text: new[new_pos..].to_vec(),
        });
    } else if old_pos < old.len() && old_index < old_ranges.len() {
        segments.push(WordSeg {
            kind: WordSegKind::Remove,
            text: old[old_pos..].to_vec(),
        });
    }
    segments
}

fn render_word_plain(out: &mut Vec<u8>, segments: &[WordSeg]) {
    for segment in segments {
        match segment.kind {
            WordSegKind::Context => out.extend_from_slice(&segment.text),
            WordSegKind::Remove => append_marked(out, &segment.text, b"[-", b"-]"),
            WordSegKind::Add => append_marked(out, &segment.text, b"{+", b"+}"),
        }
    }
}

fn append_marked(out: &mut Vec<u8>, text: &[u8], start_marker: &[u8], end_marker: &[u8]) {
    let mut start = 0;
    for (index, &byte) in text.iter().enumerate() {
        if byte != b'\n' {
            continue;
        }
        if index > start {
            out.extend_from_slice(start_marker);
            out.extend_from_slice(&text[start..index]);
            out.extend_from_slice(end_marker);
        }
        out.push(b'\n');
        start = index + 1;
    }
    if start < text.len() {
        out.extend_from_slice(start_marker);
        out.extend_from_slice(&text[start..]);
        out.extend_from_slice(end_marker);
    }
}

fn render_word_porcelain(out: &mut Vec<u8>, segments: &[WordSeg]) {
    let mut line: Vec<(WordSegKind, Vec<u8>)> = Vec::new();
    for segment in segments {
        let mut start = 0;
        for (index, &byte) in segment.text.iter().enumerate() {
            if byte != b'\n' {
                continue;
            }
            if index > start {
                push_word_group(&mut line, segment.kind, &segment.text[start..index]);
            }
            flush_word_line(out, &line);
            line.clear();
            out.extend_from_slice(b"~\n");
            start = index + 1;
        }
        if start < segment.text.len() {
            push_word_group(&mut line, segment.kind, &segment.text[start..]);
        }
    }
    if !line.is_empty() {
        flush_word_line(out, &line);
        out.extend_from_slice(b"~\n");
    }
}

fn push_word_group(line: &mut Vec<(WordSegKind, Vec<u8>)>, kind: WordSegKind, text: &[u8]) {
    if let Some((last_kind, last_text)) = line.last_mut()
        && *last_kind == kind
    {
        last_text.extend_from_slice(text);
        return;
    }
    line.push((kind, text.to_vec()));
}

fn flush_word_line(out: &mut Vec<u8>, line: &[(WordSegKind, Vec<u8>)]) {
    for (kind, text) in line {
        out.push(match kind {
            WordSegKind::Context => b' ',
            WordSegKind::Remove => b'-',
            WordSegKind::Add => b'+',
        });
        out.extend_from_slice(text);
        out.push(b'\n');
    }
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

fn stat_label(patch: &PreparedPatch<'_>) -> Vec<u8> {
    if patch.rewrite.is_some() {
        let mut label = quote_c_style(&patch.old_path);
        label.extend_from_slice(b" => ");
        label.extend_from_slice(&quote_c_style(&patch.new_path));
        label
    } else {
        quote_c_style(patch.path.as_slice())
    }
}

fn stat_layout(patches: &[PreparedPatch<'_>], width: usize) -> StatLayout {
    let mut max_change = 0_usize;
    let mut bin_width = 8_usize;
    let mut number_width = 0_usize;
    let mut names = Vec::with_capacity(patches.len());
    for patch in patches {
        names.push(stat_label(patch));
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
    if total > width {
        let three_eighths = width * 3 / 8;
        if graph_width > three_eighths.saturating_sub(number_width + 6) {
            graph_width = three_eighths.saturating_sub(number_width + 6).max(6);
        }
        let remaining = width.saturating_sub(number_width + 6 + graph_width);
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

pub(crate) fn render_stat(patches: &[PreparedPatch<'_>], width: usize) -> Vec<u8> {
    if patches.is_empty() {
        return Vec::new();
    }
    let layout = stat_layout(patches, width);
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
