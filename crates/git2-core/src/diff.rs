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

use bstr::{BString, ByteSlice};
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
use crate::repository::{LocalRepository, decode_index_in};
use crate::reset::trim_newline;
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

/// How submodule gitlink changes are rendered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SubmoduleMode {
    /// Print `Subproject commit <oid>` pseudo-content (the default).
    #[default]
    Short,
    /// Print Git's `Submodule <path> ...` summary of commits.
    Log,
    /// Recurse into the submodule. Refused because nested diffs are outside this engine's scope.
    Diff,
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
    /// `--word-diff=color`.
    Color,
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
    /// Maximum rename candidate matrix size (`diff.renameLimit`), or the Git default.
    pub rename_limit: Option<usize>,
    /// Word-diff rendering mode.
    pub word_diff: WordDiffMode,
    /// Optional `--word-diff-regex` pattern.
    pub word_diff_regex: Option<&'a str>,
    /// Line diff algorithm.
    pub algorithm: DiffAlgorithm,
    /// Submodule change rendering mode (`--submodule` / `diff.submodule`).
    pub submodule: Option<SubmoduleMode>,
    /// Zero, one, or two commit revisions (`HEAD`, branches, tags, object IDs, and `~N`).
    pub commits: &'a [String],
    /// CWD-relative Git pathspecs; an empty slice means every path.
    pub paths: &'a [OsString],
    /// Terminal color palette, or `None` for uncolored output.
    pub palette: Option<&'a crate::color::Palette>,
    /// C-quote non-ASCII path bytes (`core.quotePath`, default true).
    pub quote_path: bool,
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
            rename_limit: None,
            word_diff: WordDiffMode::None,
            word_diff_regex: None,
            algorithm: DiffAlgorithm::Myers,
            submodule: None,
            commits: &[],
            paths: &[],
            palette: None,
            quote_path: true,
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
    pub(crate) rename_limit: usize,
    pub(crate) word_diff: WordDiffMode,
    pub(crate) word_diff_regex: Option<String>,
    pub(crate) algorithm: DiffAlgorithm,
    pub(crate) submodule: SubmoduleMode,
    pub(crate) worktree_new: bool,
    pub(crate) palette: Option<crate::color::Palette>,
    pub(crate) quote_path: bool,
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
            rename_limit: options.rename_limit.unwrap_or(1000),
            word_diff: options.word_diff,
            word_diff_regex: options.word_diff_regex.map(ToOwned::to_owned),
            algorithm: options.algorithm,
            submodule: options.submodule.unwrap_or_default(),
            worktree_new,
            palette: options.palette.cloned(),
            quote_path: options.quote_path,
        }
    }

    pub(crate) fn patch_options(&self) -> PatchOptions {
        PatchOptions {
            renames: self.renames,
            rename_threshold: self.rename_threshold,
            copy_threshold: self.copy_threshold,
            rename_limit: self.rename_limit,
            unified: self.unified,
            algorithm: self.algorithm,
            counts: self.format == DiffFormat::Patch
                || self.format == DiffFormat::Numstat
                || self.stat
                || self.shortstat,
        }
    }

    fn needs_data(&self) -> bool {
        !matches!(self.format, DiffFormat::NameOnly | DiffFormat::NameStatus)
            || self.renames != RewriteMode::Off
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
    /// False when the entry is identical on both sides and its blob was never read.
    pub(crate) loaded: bool,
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
    /// Git renders a type change as a deletion followed by an addition, while stat output still
    /// uses the plain content diff in `hunks`.
    type_change: Option<(Vec<LineHunk>, Vec<LineHunk>)>,
    /// Pre-rendered `--submodule=log` summary for a gitlink change.
    submodule_log: Option<Vec<u8>>,
    added: u32,
    deleted: u32,
    binary: bool,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct PatchOptions {
    renames: RewriteMode,
    rename_threshold: Option<f32>,
    copy_threshold: Option<f32>,
    rename_limit: usize,
    unified: usize,
    algorithm: DiffAlgorithm,
    counts: bool,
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
    resolve_revision_and_path_args(repo, cwd, args, after_separator, separator, true)
}

/// Resolve `git2 show` positionals the same way, accepting non-commit objects (trees and blobs).
///
/// # Errors
///
/// Returns the same errors as [`resolve_diff_args`].
pub fn resolve_show_args(
    repo: &LocalRepository,
    cwd: &Path,
    args: &[OsString],
    after_separator: &[OsString],
    separator: bool,
) -> Result<(Vec<String>, Vec<OsString>)> {
    resolve_revision_and_path_args(repo, cwd, args, after_separator, separator, false)
}

fn resolve_revision_and_path_args(
    repo: &LocalRepository,
    cwd: &Path,
    args: &[OsString],
    after_separator: &[OsString],
    separator: bool,
    peel_commit: bool,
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
            refs::resolve_revision_oid_with_reader(repo, &mut reader, rev, peel_commit)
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
    render_tree_diff_with_specs(repo, old_tree, new_tree, &options, &specs)
}

/// Render a tree-to-tree diff with an already parsed pathspec.
pub(crate) fn diff_trees_with_specs(
    repo: &LocalRepository,
    old_tree: GitOid,
    new_tree: GitOid,
    options: &DiffOptions<'_>,
    specs: &Pathspec,
) -> Result<Vec<u8>> {
    let options = resolved_diff_options(repo, options);
    render_tree_diff_with_specs(repo, old_tree, new_tree, &options, specs)
}

/// Resolve configuration-dependent diff options and build the attribute resolver once for a
/// history walk that renders many tree pairs.
pub(crate) fn prepare_tree_diff<'opt, 'repo>(
    repo: &'repo LocalRepository,
    options: &DiffOptions<'opt>,
) -> Result<(DiffOptions<'opt>, AttrResolver<'repo>)> {
    let resolved = resolved_diff_options(repo, options);
    let index = read_index(repo, &repo.meta_root()?)
        .unwrap_or_else(|_| gix::index::State::new(repo.object_format().to_gix()));
    Ok((resolved, AttrResolver::new(&repo.inner, &index)))
}

/// Render one tree pair with an already-open object reader, parsed pathspec, and attribute
/// resolver. `options` must already be resolved by [`prepare_tree_diff`].
pub(crate) fn diff_tree_pair_with_reader(
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    old_tree: GitOid,
    new_tree: GitOid,
    specs: &Pathspec,
    attributes: &mut AttrResolver<'_>,
    options: &DiffOptions<'_>,
) -> Result<Vec<u8>> {
    render_tree_diff_with_reader(repo, reader, old_tree, new_tree, specs, attributes, options)
}

fn load_rename_data(
    side: &mut Side,
    other: &Side,
    reader: &mut BoundedReader,
    attributes: &mut AttrResolver<'_>,
) -> Result<()> {
    let candidates: Vec<BString> = side
        .keys()
        .filter(|path| !other.contains_key(*path))
        .cloned()
        .collect();
    if candidates.is_empty() {
        return Ok(());
    }
    for path in candidates {
        let Some(file) = side.get_mut(&path) else {
            continue;
        };
        if file.loaded || file.mode & 0o170_000 == 0o160_000 {
            continue;
        }
        let blob = reader.read(file.oid)?;
        if blob.kind != ObjectKind::Blob {
            return Err(Error::CorruptObject(format!(
                "tree entry {path:?} points to a {}, expected blob",
                blob.kind
            )));
        }
        file.binary = attributes.binary(&path);
        file.data = blob.data;
        file.loaded = true;
    }
    Ok(())
}

fn resolved_diff_options<'a>(repo: &LocalRepository, options: &DiffOptions<'a>) -> DiffOptions<'a> {
    let mut resolved = *options;
    if resolved.renames == RewriteMode::Renames && resolved.rename_threshold.is_none() {
        resolved.renames = configured_rewrites(repo);
    }
    let config = repo.inner.config_snapshot();
    if resolved.rename_limit.is_none() {
        resolved.rename_limit = config
            .integer("diff.renameLimit")
            .and_then(|value| usize::try_from(value).ok());
    }
    if let Some(value) = config.boolean("core.quotePath") {
        resolved.quote_path = value;
    }
    if resolved.submodule.is_none() {
        resolved.submodule = Some(match config.string("diff.submodule").as_deref() {
            Some(value) if value.as_bytes() == b"log" => SubmoduleMode::Log,
            Some(value) if value.as_bytes() == b"diff" => SubmoduleMode::Diff,
            _ => SubmoduleMode::Short,
        });
    }
    resolved
}

fn ensure_supported_submodule(options: &DiffOptions<'_>) -> Result<()> {
    if options.submodule == Some(SubmoduleMode::Diff) {
        return Err(Error::UnsupportedRepository(
            "--submodule=diff is not supported by the native diff engine because it would recurse into nested repository contents; use `--submodule=short` or `--submodule=log`, or run `git diff --submodule=diff` directly".to_owned(),
        ));
    }
    Ok(())
}

fn render_tree_diff(
    repo: &LocalRepository,
    old_tree: GitOid,
    new_tree: GitOid,
    options: &DiffOptions<'_>,
) -> Result<Vec<u8>> {
    let options = resolved_diff_options(repo, options);
    render_tree_diff_with_specs(repo, old_tree, new_tree, &options, &Pathspec::default())
}

fn render_tree_diff_with_specs(
    repo: &LocalRepository,
    old_tree: GitOid,
    new_tree: GitOid,
    options: &DiffOptions<'_>,
    specs: &Pathspec,
) -> Result<Vec<u8>> {
    ensure_supported_submodule(options)?;
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let index = read_index(repo, &repo.meta_root()?)
        .unwrap_or_else(|_| gix::index::State::new(repo.object_format().to_gix()));
    let mut attributes = AttrResolver::new(&repo.inner, &index);
    render_tree_diff_with_reader(
        repo,
        &mut reader,
        old_tree,
        new_tree,
        specs,
        &mut attributes,
        options,
    )
}

/// Shared tree-pair renderer used by `diff`/`show` (fresh reader per call) and `log` (one reader
/// and one attribute resolver for the whole history walk).
fn render_tree_diff_with_reader(
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    old_tree: GitOid,
    new_tree: GitOid,
    specs: &Pathspec,
    attributes: &mut AttrResolver<'_>,
    options: &DiffOptions<'_>,
) -> Result<Vec<u8>> {
    ensure_supported_submodule(options)?;
    let rendering = RenderOptions::from_diff(options, false);
    let patch_options = rendering.patch_options();
    let names = matches!(
        rendering.format,
        DiffFormat::NameOnly | DiffFormat::NameStatus
    );
    let lazy_rename_data = names && patch_options.renames == RewriteMode::Renames;
    let (mut old, mut new) = tree_pair_entries(
        old_tree,
        new_tree,
        reader,
        specs,
        attributes,
        rendering.needs_data() && !lazy_rename_data,
        patch_options.renames == RewriteMode::CopiesHarder,
        !lazy_rename_data,
    )?;
    if lazy_rename_data {
        let old_only = old.keys().any(|path| !new.contains_key(path));
        let new_only = new.keys().any(|path| !old.contains_key(path));
        if old_only && new_only {
            load_rename_data(&mut old, &new, reader, attributes)?;
            load_rename_data(&mut new, &old, reader, attributes)?;
        }
    }
    let prepared = prepare_patches(&old, &new, specs, &patch_options)?;
    let prepared = if rendering.submodule == SubmoduleMode::Log {
        attach_submodule_logs(repo, prepared)?
    } else {
        prepared
    };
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
    ensure_supported_submodule(options)?;
    let specs = Pathspec::parse(repo.workdir(), cwd, options.paths)?;
    let meta = repo.meta_root()?;
    let index = read_index(repo, &meta)?;
    let stages = conflict_stages(&index, &specs, repo.object_format());
    if !stages.is_empty() && conflict_mode(options) {
        return diff_with_conflicts(repo, options, &specs, &index, stages);
    }
    let (old, new) = diff_sides(repo, cwd, options)?;
    // Only the worktree comparison prints all-zero new object IDs in `--raw`; two explicit
    // commits and the index side of `--staged` have real IDs.
    let worktree_new = !options.staged && options.commits.len() < 2;
    let render = RenderOptions::from_diff(options, worktree_new);
    let prepared = prepare_patches(&old, &new, &Pathspec::default(), &render.patch_options())?;
    let prepared = if render.submodule == SubmoduleMode::Log {
        attach_submodule_logs(repo, prepared)?
    } else {
        prepared
    };
    render_output(&prepared, &render)
}

fn diff_with_conflicts(
    repo: &LocalRepository,
    options: &DiffOptions<'_>,
    specs: &Pathspec,
    index: &gix::index::State,
    stages: BTreeMap<BString, [Option<StageEntry>; 3]>,
) -> Result<Vec<u8>> {
    let meta = repo.meta_root()?;
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let mut attributes = AttrResolver::new(&repo.inner, index);
    let rendering = RenderOptions::from_diff(options, !options.staged);
    let patch_options = rendering.patch_options();
    let (mut old, mut new) = collect_sides(repo, options, &meta, &mut reader, specs)?;
    for path in stages.keys() {
        if !index_has_stage_zero(index, path) {
            old.remove(path);
            new.remove(path);
        }
    }
    let prepared = prepare_patches(&old, &new, specs, &patch_options)?;
    let items = conflict_items(
        repo,
        index,
        stages,
        &mut reader,
        &mut attributes,
        options,
        &patch_options,
    )?;
    render_mixed_output(&prepared, &items, &rendering)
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
    ensure_supported_submodule(options)?;
    let specs = Pathspec::parse(repo.workdir(), cwd, options.paths)?;
    let meta = repo.meta_root()?;
    let index = read_index(repo, &meta)?;
    let stages = conflict_stages(&index, &specs, repo.object_format());
    if !stages.is_empty() && conflict_mode(options) {
        let objects = ObjectStore::open(repo.git_dir())?;
        let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
        let mut attributes = AttrResolver::new(&repo.inner, &index);
        let rendering = RenderOptions::from_diff(options, !options.staged);
        let patch_options = rendering.patch_options();
        let (mut old, mut new) = collect_sides(repo, options, &meta, &mut reader, &specs)?;
        for path in stages.keys() {
            if !index_has_stage_zero(&index, path) {
                old.remove(path);
                new.remove(path);
            }
        }
        let patches = prepare_patches(&old, &new, &specs, &patch_options)?;
        let items = conflict_items(
            repo,
            &index,
            stages,
            &mut reader,
            &mut attributes,
            options,
            &patch_options,
        )?;
        return Ok(conflict_stat_report(&patches, &items));
    }
    let (old, new) = diff_sides(repo, cwd, options)?;
    let render = RenderOptions::from_diff(options, false);
    Ok(report_from_patches(&prepare_patches(
        &old,
        &new,
        &Pathspec::default(),
        &render.patch_options(),
    )?))
}

fn conflict_stat_report(patches: &[PreparedPatch<'_>], items: &[ConflictItem]) -> DiffStatReport {
    let mut files: Vec<DiffStatEntry> = patches
        .iter()
        .map(|patch| DiffStatEntry {
            path: patch.path.clone(),
            added: patch.added,
            deleted: patch.deleted,
            binary: patch.binary,
            old_mode: patch.old.map(|file| file.mode),
            new_mode: patch.new.map(|file| file.mode),
        })
        .collect();
    for item in items {
        if let Some(secondary) = &item.secondary {
            files.push(DiffStatEntry {
                path: item.path.clone(),
                added: secondary.added,
                deleted: secondary.deleted,
                binary: secondary.binary,
                old_mode: item.ours.as_ref().map(|file| file.mode),
                new_mode: item.result.as_ref().map(|file| file.mode),
            });
        }
    }
    files.sort_by(|left, right| left.path.cmp(&right.path));
    let total_added = files.iter().map(|file| u64::from(file.added)).sum();
    let total_deleted = files.iter().map(|file| u64::from(file.deleted)).sum();
    DiffStatReport {
        files,
        total_added,
        total_deleted,
    }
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

/// One side of an unresolved index path.
#[derive(Debug, Clone, Copy)]
struct StageEntry {
    mode: u32,
    oid: GitOid,
}

/// Secondary `stage 2 -> worktree` change Git prints beside a combined conflict entry.
#[derive(Debug, Clone, Copy)]
struct SecondaryDiff {
    added: u32,
    deleted: u32,
    binary: bool,
    letter: u8,
}

/// One unmerged index path and the data needed to render it.
#[derive(Debug)]
struct ConflictItem {
    path: BString,
    ours: Option<SideFile>,
    theirs: Option<SideFile>,
    result: Option<SideFile>,
    /// True when both stage 2 and stage 3 exist and the worktree comparison is requested.
    combined: bool,
    secondary: Option<SecondaryDiff>,
}

/// Return true when Git would treat this diff as an index/worktree conflict comparison.
fn conflict_mode(options: &DiffOptions<'_>) -> bool {
    if options.commits.len() > 1 {
        return false;
    }
    options.staged || options.commits.is_empty()
}

fn conflict_stages(
    index: &gix::index::State,
    specs: &Pathspec,
    format: ObjectFormat,
) -> BTreeMap<BString, [Option<StageEntry>; 3]> {
    let mut out = BTreeMap::new();
    for entry in index.entries() {
        let stage = entry.stage_raw();
        if stage == 0 || !specs.matches(entry.path(index), false) {
            continue;
        }
        let slot = (stage.saturating_sub(1) as usize).min(2);
        let path = BString::from(entry.path(index).to_vec());
        out.entry(path).or_insert([None, None, None])[slot] = Some(StageEntry {
            mode: entry.mode.bits(),
            oid: GitOid::from_raw(entry.id.as_slice(), format).unwrap_or_else(|_| format.zero()),
        });
    }
    out
}

fn index_has_stage_zero(index: &gix::index::State, path: &[u8]) -> bool {
    index
        .entries()
        .iter()
        .any(|entry| entry.stage_raw() == 0 && entry.path(index) == path)
}

fn conflict_items(
    repo: &LocalRepository,
    index: &gix::index::State,
    conflicts: BTreeMap<BString, [Option<StageEntry>; 3]>,
    reader: &mut BoundedReader,
    attributes: &mut AttrResolver<'_>,
    options: &DiffOptions<'_>,
    patch_options: &PatchOptions,
) -> Result<Vec<ConflictItem>> {
    let worktree = CheckedRoot::open(repo.workdir())?;
    let mut filter = RepoFilter::new_clean(repo, index)?;
    let trust_filemode = repo.trust_filemode();
    let mut items = Vec::with_capacity(conflicts.len());
    for (path, stages) in conflicts {
        let ours = stages[1]
            .map(|entry| side_file_from_stage(reader, &path, entry, attributes))
            .transpose()?;
        let theirs = stages[2]
            .map(|entry| side_file_from_stage(reader, &path, entry, attributes))
            .transpose()?;
        let combined = !options.staged && ours.is_some() && theirs.is_some();
        let result = if options.staged {
            None
        } else {
            worktree_result(
                &worktree,
                &mut filter,
                index,
                &path,
                ours.as_ref(),
                trust_filemode,
                attributes,
                reader.format(),
            )?
        };
        let secondary = if options.staged {
            None
        } else {
            secondary_diff(ours.as_ref(), result.as_ref(), patch_options)?
        };
        items.push(ConflictItem {
            path,
            ours,
            theirs,
            result,
            combined,
            secondary,
        });
    }
    Ok(items)
}

fn side_file_from_stage(
    reader: &mut BoundedReader,
    path: &[u8],
    stage: StageEntry,
    attributes: &mut AttrResolver<'_>,
) -> Result<SideFile> {
    if stage.mode == Mode::COMMIT.bits() {
        return Ok(gitlink_file(stage.oid));
    }
    Ok(SideFile {
        mode: stage.mode,
        oid: stage.oid,
        data: reader.read(stage.oid)?.data,
        binary: attributes.binary(path),
        loaded: true,
    })
}

#[allow(clippy::too_many_arguments)]
fn worktree_result(
    worktree: &CheckedRoot,
    filter: &mut RepoFilter<'_>,
    index: &gix::index::State,
    path: &[u8],
    stage2: Option<&SideFile>,
    trust_filemode: bool,
    attributes: &mut AttrResolver<'_>,
    format: ObjectFormat,
) -> Result<Option<SideFile>> {
    let captured = match read_worktree_entry(worktree, path) {
        Ok(Some(captured)) => captured,
        Ok(None) => return Ok(None),
        // A conflict can leave a directory where Git expects a file. Git treats the
        // worktree side as absent (or as an empty gitlink for a submodule conflict) instead
        // of refusing to render the whole diff.
        Err(Error::UnsupportedRepository(message))
            if message.contains("special files and directories cannot be captured") =>
        {
            if stage2.is_some_and(|file| file.mode == Mode::COMMIT.bits()) {
                return Ok(Some(gitlink_file(format.zero())));
            }
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let mode = worktree_mode(
        captured.kind,
        stage2.map(|file| Mode::from_bits_truncate(file.mode)),
        trust_filemode,
    )
    .bits();
    let data = if captured.kind == FileKind::Symlink {
        captured.bytes
    } else {
        filter.convert_to_git(path, &captured.bytes, index)?
    };
    Ok(Some(SideFile {
        mode,
        oid: hash_object_in(ObjectKind::Blob, &data, format),
        binary: attributes.binary(path),
        data,
        loaded: true,
    }))
}

fn secondary_diff(
    stage2: Option<&SideFile>,
    result: Option<&SideFile>,
    patch_options: &PatchOptions,
) -> Result<Option<SecondaryDiff>> {
    let Some(old) = stage2 else {
        return Ok(None);
    };
    let unchanged = result.is_some_and(|new| old.oid == new.oid && old.mode == new.mode);
    if unchanged {
        return Ok(None);
    }
    let binary = side_is_binary(Some(old)) || side_is_binary(result);
    let letter = match result {
        None => b'D',
        Some(new) if old.mode & 0o170_000 != new.mode & 0o170_000 => b'T',
        Some(_) => b'M',
    };
    let (added, deleted) = if binary {
        (0, 0)
    } else {
        let before = old.data.as_slice();
        let after = result.map_or(&[][..], |file| file.data.as_slice());
        let (_, added, deleted) = compute_line_hunks(before, after, patch_options)?;
        (added, deleted)
    };
    Ok(Some(SecondaryDiff {
        added,
        deleted,
        binary,
        letter,
    }))
}

struct MixedLine {
    path: BString,
    order: u8,
    bytes: Vec<u8>,
}

fn sort_mixed(mut lines: Vec<MixedLine>) -> Vec<u8> {
    lines.sort_by(|left, right| {
        left.path
            .cmp(&right.path)
            .then_with(|| left.order.cmp(&right.order))
    });
    let mut out = Vec::new();
    for line in lines {
        out.extend_from_slice(&line.bytes);
    }
    out
}

fn render_mixed_output(
    patches: &[PreparedPatch<'_>],
    items: &[ConflictItem],
    options: &RenderOptions,
) -> Result<Vec<u8>> {
    match options.format {
        DiffFormat::NameOnly => Ok(sort_mixed(name_only_lines(
            patches,
            items,
            options.quote_path,
        ))),
        DiffFormat::NameStatus => Ok(sort_mixed(name_status_lines(
            patches,
            items,
            options.quote_path,
        ))),
        DiffFormat::Numstat => Ok(sort_mixed(numstat_lines(
            patches,
            items,
            options.quote_path,
        ))),
        DiffFormat::Raw => Ok(sort_mixed(raw_lines(patches, items, options))),
        DiffFormat::Patch => render_mixed_patch(patches, items, options),
    }
}

fn name_only_lines(
    patches: &[PreparedPatch<'_>],
    items: &[ConflictItem],
    quote_path: bool,
) -> Vec<MixedLine> {
    let mut lines = Vec::new();
    for patch in patches {
        let mut bytes = Vec::new();
        append_name_only(&mut bytes, std::slice::from_ref(patch), quote_path);
        lines.push(MixedLine {
            path: patch.path.clone(),
            order: 0,
            bytes,
        });
    }
    for item in items {
        let mut bytes = quote_c_style_with(quote_path, &item.path);
        bytes.push(b'\n');
        lines.push(MixedLine {
            path: item.path.clone(),
            order: 0,
            bytes: bytes.clone(),
        });
        if item.secondary.is_some() {
            lines.push(MixedLine {
                path: item.path.clone(),
                order: 1,
                bytes,
            });
        }
    }
    lines
}

fn name_status_lines(
    patches: &[PreparedPatch<'_>],
    items: &[ConflictItem],
    quote_path: bool,
) -> Vec<MixedLine> {
    let mut lines = Vec::new();
    for patch in patches {
        let mut bytes = Vec::new();
        append_name_status(&mut bytes, std::slice::from_ref(patch), quote_path);
        lines.push(MixedLine {
            path: patch.path.clone(),
            order: 0,
            bytes,
        });
    }
    for item in items {
        let mut bytes = vec![b'U', b'\t'];
        bytes.extend_from_slice(&quote_c_style_with(quote_path, &item.path));
        bytes.push(b'\n');
        lines.push(MixedLine {
            path: item.path.clone(),
            order: 0,
            bytes,
        });
        if let Some(secondary) = &item.secondary {
            let mut bytes = vec![secondary.letter, b'\t'];
            bytes.extend_from_slice(&quote_c_style_with(quote_path, &item.path));
            bytes.push(b'\n');
            lines.push(MixedLine {
                path: item.path.clone(),
                order: 1,
                bytes,
            });
        }
    }
    lines
}

fn numstat_lines(
    patches: &[PreparedPatch<'_>],
    items: &[ConflictItem],
    quote_path: bool,
) -> Vec<MixedLine> {
    let mut lines = Vec::new();
    for patch in patches {
        let mut bytes = Vec::new();
        append_numstat(&mut bytes, std::slice::from_ref(patch), quote_path);
        lines.push(MixedLine {
            path: patch.path.clone(),
            order: 0,
            bytes,
        });
    }
    for item in items {
        let mut bytes = b"0\t0\t".to_vec();
        bytes.extend_from_slice(&quote_c_style_with(quote_path, &item.path));
        bytes.push(b'\n');
        lines.push(MixedLine {
            path: item.path.clone(),
            order: 0,
            bytes,
        });
        if let Some(secondary) = &item.secondary {
            let mut bytes = if secondary.binary {
                b"-\t-\t".to_vec()
            } else {
                format!("{}\t{}\t", secondary.added, secondary.deleted).into_bytes()
            };
            bytes.extend_from_slice(&quote_c_style_with(quote_path, &item.path));
            bytes.push(b'\n');
            lines.push(MixedLine {
                path: item.path.clone(),
                order: 1,
                bytes,
            });
        }
    }
    lines
}

fn raw_lines(
    patches: &[PreparedPatch<'_>],
    items: &[ConflictItem],
    options: &RenderOptions,
) -> Vec<MixedLine> {
    let mut lines = Vec::new();
    for patch in patches {
        let mut bytes = Vec::new();
        append_raw(&mut bytes, std::slice::from_ref(patch), options);
        lines.push(MixedLine {
            path: patch.path.clone(),
            order: 0,
            bytes,
        });
    }
    for item in items {
        let mut bytes = Vec::new();
        if options.worktree_new {
            bytes.extend_from_slice(b":000000 ");
            match &item.result {
                Some(result) => extend_mode(&mut bytes, result.mode),
                None => bytes.extend_from_slice(b"000000"),
            }
            bytes.extend_from_slice(b" 0000000 0000000 U\t");
        } else {
            bytes.push(b':');
            match &item.ours {
                Some(stage) => extend_mode(&mut bytes, stage.mode),
                None => bytes.extend_from_slice(b"000000"),
            }
            bytes.extend_from_slice(b" 000000 ");
            match &item.ours {
                Some(stage) => {
                    bytes.extend_from_slice(&stage.oid.to_hex().as_bytes()[..7]);
                }
                None => bytes.extend_from_slice(b"0000000"),
            }
            bytes.extend_from_slice(b" 0000000 U\t");
        }
        bytes.extend_from_slice(&quote_c_style_with(options.quote_path, &item.path));
        bytes.push(b'\n');
        lines.push(MixedLine {
            path: item.path.clone(),
            order: 0,
            bytes,
        });
        if let Some(secondary) = &item.secondary {
            let mut bytes = Vec::new();
            bytes.push(b':');
            match &item.ours {
                Some(stage) => extend_mode(&mut bytes, stage.mode),
                None => bytes.extend_from_slice(b"000000"),
            }
            bytes.push(b' ');
            match &item.result {
                Some(result) => extend_mode(&mut bytes, result.mode),
                None => bytes.extend_from_slice(b"000000"),
            }
            bytes.push(b' ');
            match &item.ours {
                Some(stage) => {
                    bytes.extend_from_slice(&stage.oid.to_hex().as_bytes()[..7]);
                }
                None => bytes.extend_from_slice(b"0000000"),
            }
            bytes.extend_from_slice(b" 0000000 ");
            bytes.push(secondary.letter);
            bytes.push(b'\t');
            bytes.extend_from_slice(&quote_c_style_with(options.quote_path, &item.path));
            bytes.push(b'\n');
            lines.push(MixedLine {
                path: item.path.clone(),
                order: 1,
                bytes,
            });
        }
    }
    lines
}

fn stat_lines<'a>(
    patches: &'a [PreparedPatch<'a>],
    items: &[ConflictItem],
    quote_path: bool,
) -> Vec<(Vec<u8>, StatLine<'a>)> {
    let mut indexed: Vec<(BString, u8, Vec<u8>, StatLine<'_>)> = Vec::new();
    for patch in patches {
        indexed.push((
            patch.path.clone(),
            0,
            stat_label(patch, quote_path),
            StatLine::Patch(patch),
        ));
    }
    for item in items {
        let name = quote_c_style_with(quote_path, &item.path);
        indexed.push((item.path.clone(), 0, name.clone(), StatLine::Unmerged));
        if let Some(secondary) = &item.secondary {
            indexed.push((
                item.path.clone(),
                1,
                name.clone(),
                StatLine::Count {
                    added: secondary.added,
                    deleted: secondary.deleted,
                },
            ));
        }
    }
    indexed.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    indexed
        .into_iter()
        .map(|(_, _, name, line)| (name, line))
        .collect()
}

fn render_mixed_patch(
    patches: &[PreparedPatch<'_>],
    items: &[ConflictItem],
    options: &RenderOptions,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    if options.stat {
        out.extend_from_slice(&render_stat_lines(
            &stat_lines(patches, items, options.quote_path),
            options.stat_width,
            options.palette.as_ref(),
        ));
    }
    if options.shortstat {
        append_mixed_shortstat(&mut out, patches, items);
    }
    if options.summary {
        append_summary(&mut out, patches, options.quote_path);
    }
    let render_patch = options.patch && !options.stat && !options.shortstat && !options.summary;
    if !render_patch {
        return Ok(out);
    }
    let mut combined = Vec::new();
    let mut chunks = Vec::new();
    for patch in patches {
        let bytes = if options.word_diff == WordDiffMode::None {
            render_unified(std::slice::from_ref(patch), options)
        } else {
            render_word_patch(std::slice::from_ref(patch), options)?
        };
        chunks.push(MixedLine {
            path: patch.path.clone(),
            order: 0,
            bytes,
        });
    }
    for item in items {
        let mut bytes = Vec::new();
        if item.combined {
            let parents = [
                item.ours.as_ref().expect("combined conflict has stage 2"),
                item.theirs.as_ref().expect("combined conflict has stage 3"),
            ];
            append_combined_patch(
                &mut bytes,
                &item.path,
                &parents,
                item.result.as_ref(),
                options.unified,
                true,
                true,
                options.palette.as_ref(),
                options.quote_path,
            );
            combined.push(MixedLine {
                path: item.path.clone(),
                order: 0,
                bytes,
            });
        } else {
            bytes.extend_from_slice(b"* Unmerged path ");
            bytes.extend_from_slice(&item.path);
            bytes.push(b'\n');
            if item.secondary.is_some() {
                let patch = build_patch(
                    &item.path,
                    &item.path,
                    item.ours.as_ref(),
                    item.result.as_ref(),
                    None,
                    &options.patch_options(),
                )?;
                bytes.extend_from_slice(&render_unified(std::slice::from_ref(&patch), options));
            }
            chunks.push(MixedLine {
                path: item.path.clone(),
                order: 0,
                bytes,
            });
        }
    }
    // Git renders every combined conflict entry first, then interleaves ordinary patches with
    // the plain `* Unmerged path` lines in path order.
    out.extend_from_slice(&sort_mixed(combined));
    out.extend_from_slice(&sort_mixed(chunks));
    Ok(out)
}

fn append_mixed_shortstat(
    out: &mut Vec<u8>,
    patches: &[PreparedPatch<'_>],
    items: &[ConflictItem],
) {
    let mut added = 0_u64;
    let mut deleted = 0_u64;
    let mut files = 0_usize;
    for patch in patches {
        if !patch.binary {
            added += u64::from(patch.added);
            deleted += u64::from(patch.deleted);
        }
        files += 1;
    }
    for item in items {
        if let Some(secondary) = &item.secondary {
            files += 1;
            if !secondary.binary {
                added += u64::from(secondary.added);
                deleted += u64::from(secondary.deleted);
            }
        }
    }
    let plural = if files == 1 { "" } else { "s" };
    out.extend_from_slice(format!(" {files} file{plural} changed").as_bytes());
    if files == 0 {
        out.push(b'\n');
        return;
    }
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

/// Render Git's dense combined diff (`--cc`) for a merge commit.
///
/// # Errors
///
/// Returns an error if a tree or referenced blob is missing or corrupt.
pub(crate) fn diff_trees_combined_with_specs(
    repo: &LocalRepository,
    parent_trees: &[GitOid],
    result_tree: GitOid,
    options: &DiffOptions<'_>,
    specs: &Pathspec,
) -> Result<Vec<u8>> {
    let resolved = resolved_diff_options(repo, options);
    let options = &resolved;
    ensure_supported_submodule(options)?;
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let index = read_index(repo, &repo.meta_root()?)
        .unwrap_or_else(|_| gix::index::State::new(repo.object_format().to_gix()));
    let mut attributes = AttrResolver::new(&repo.inner, &index);
    let mut parents = Vec::with_capacity(parent_trees.len());
    for tree in parent_trees {
        parents.push(tree_entries(*tree, &mut reader, specs, &mut attributes)?);
    }
    let result = tree_entries(result_tree, &mut reader, specs, &mut attributes)?;

    let mut out = Vec::new();
    for (path, result_file) in &result {
        let changed_in_all = parents.iter().all(|side| {
            side.get(path)
                .is_none_or(|file| file.oid != result_file.oid || file.mode != result_file.mode)
        });
        if !changed_in_all {
            continue;
        }
        let missing = SideFile {
            mode: 0,
            oid: result_file.oid.format().zero(),
            data: Vec::new(),
            binary: None,
            loaded: true,
        };
        let old_files: Vec<SideFile> = parents
            .iter()
            .map(|side| side.get(path).cloned().unwrap_or_else(|| missing.clone()))
            .collect();
        if old_files.iter().any(|file| side_is_binary(Some(file)))
            || side_is_binary(Some(result_file))
        {
            out.extend_from_slice(b"diff --cc ");
            out.extend_from_slice(&quote_c_style_with(options.quote_path, path));
            out.push(b'\n');
            out.extend_from_slice(b"index ");
            for (position, file) in old_files.iter().enumerate() {
                if position != 0 {
                    out.push(b',');
                }
                out.extend_from_slice(&file.oid.to_hex().as_bytes()[..7]);
            }
            out.extend_from_slice(b"..");
            out.extend_from_slice(&result_file.oid.to_hex().as_bytes()[..7]);
            out.push(b'\n');
            if old_files.iter().any(|file| file.mode != result_file.mode) {
                if old_files.iter().all(|file| file.mode == 0) {
                    out.extend_from_slice(b"new file mode ");
                    out.extend_from_slice(format!("{:06o}", result_file.mode).as_bytes());
                } else {
                    out.extend_from_slice(b"mode ");
                    for (position, file) in old_files.iter().enumerate() {
                        if position != 0 {
                            out.push(b',');
                        }
                        out.extend_from_slice(format!("{:06o}", file.mode).as_bytes());
                    }
                    if result_file.mode != 0 {
                        out.extend_from_slice(b"..");
                        out.extend_from_slice(format!("{:06o}", result_file.mode).as_bytes());
                    }
                }
                out.push(b'\n');
            }
            out.extend_from_slice(b"Binary files differ\n");
            continue;
        }
        let old_refs: Vec<&SideFile> = old_files.iter().collect();
        append_combined_patch(
            &mut out,
            path,
            &old_refs,
            Some(result_file),
            options.unified,
            false,
            false,
            None,
            options.quote_path,
        );
    }
    Ok(out)
}

/// Render `--name-only` or `--name-status` for the combined (all-parents) view of a merge.
///
/// # Errors
///
/// Returns an error if a tree or referenced blob is missing or corrupt.
pub(crate) fn diff_trees_combined_names_with_specs(
    repo: &LocalRepository,
    parent_trees: &[GitOid],
    result_tree: GitOid,
    status: bool,
    options: &DiffOptions<'_>,
    specs: &Pathspec,
) -> Result<Vec<u8>> {
    let resolved = resolved_diff_options(repo, options);
    let options = &resolved;
    ensure_supported_submodule(options)?;
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let index = read_index(repo, &repo.meta_root()?)
        .unwrap_or_else(|_| gix::index::State::new(repo.object_format().to_gix()));
    let mut attributes = AttrResolver::new(&repo.inner, &index);
    let mut parents = Vec::with_capacity(parent_trees.len());
    for tree in parent_trees {
        parents.push(tree_entries(*tree, &mut reader, specs, &mut attributes)?);
    }
    let result = tree_entries(result_tree, &mut reader, specs, &mut attributes)?;
    let mut out = Vec::new();
    for (path, result_file) in &result {
        if !parents.iter().all(|side| {
            side.get(path)
                .is_none_or(|file| file.oid != result_file.oid || file.mode != result_file.mode)
        }) {
            continue;
        }
        if status {
            for side in &parents {
                let letter = match side.get(path) {
                    None => b'A',
                    Some(file) if file.mode & 0o170_000 != result_file.mode & 0o170_000 => b'T',
                    Some(_) => b'M',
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

#[derive(Clone)]
struct LostLine {
    text: Vec<u8>,
    parent_map: u64,
}

struct CombinedState {
    lines: Vec<Vec<u8>>,
    flags: Vec<u64>,
    lost: Vec<Vec<LostLine>>,
    p_lno: Vec<Vec<usize>>,
    line_count: usize,
}

fn split_lines(data: &[u8]) -> Vec<Vec<u8>> {
    data.split_inclusive(|&byte| byte == b'\n')
        .map(<[u8]>::to_vec)
        .collect()
}

fn split_combined_lines(data: &[u8]) -> Vec<Vec<u8>> {
    let mut lines: Vec<Vec<u8>> = data
        .split(|&byte| byte == b'\n')
        .map(<[u8]>::to_vec)
        .collect();
    if data.ends_with(b"\n") || data.is_empty() {
        lines.pop();
    }
    lines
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

fn coalesce_lost(base: &mut Vec<LostLine>, new: Vec<LostLine>) {
    if new.is_empty() {
        return;
    }
    if base.is_empty() {
        *base = new;
        return;
    }
    let n = base.len();
    let m = new.len();
    let mut lcs = vec![vec![0_u32; m + 1]; n + 1];
    for i in 1..=n {
        for j in 1..=m {
            lcs[i][j] = if base[i - 1].text == new[j - 1].text {
                lcs[i - 1][j - 1] + 1
            } else {
                lcs[i - 1][j].max(lcs[i][j - 1])
            };
        }
    }
    let mut merged = Vec::with_capacity(n + m);
    let (mut i, mut j) = (n, m);
    while i > 0 || j > 0 {
        if i > 0 && j > 0 && base[i - 1].text == new[j - 1].text {
            let mut line = base[i - 1].clone();
            line.parent_map |= new[j - 1].parent_map;
            merged.push(line);
            i -= 1;
            j -= 1;
        } else if j > 0 && (i == 0 || lcs[i][j - 1] >= lcs[i - 1][j]) {
            merged.push(new[j - 1].clone());
            j -= 1;
        } else {
            merged.push(base[i - 1].clone());
            i -= 1;
        }
    }
    merged.reverse();
    *base = merged;
}

fn mark_parent(
    state: &mut CombinedState,
    parent_data: &[u8],
    result_data: &[u8],
    parent_index: usize,
) {
    let parent_lines = split_combined_lines(parent_data);
    let input = InternedInput::new(
        sources::byte_lines(parent_data),
        sources::byte_lines(result_data),
    );
    let mut diff = Diff::compute(Algorithm::Myers, &input);
    diff.postprocess_lines(&input);
    let mut raw_lost = vec![Vec::new(); state.lines.len()];
    for hunk in diff.hunks() {
        let before_start = hunk.before.start as usize;
        let before_end = hunk.before.end as usize;
        let after_start = hunk.after.start as usize;
        let after_end = hunk.after.end as usize;
        let bit = 1_u64 << parent_index;
        // Git hangs a parent-only deletion on the result line it precedes. For a deletion at the
        // end of the result that is the sentinel slot at `count`, not `count + 1`: the hunk scan
        // and line-number pass only visit slots up to `count`.
        let slot = after_start;
        if slot < raw_lost.len() {
            for line in parent_lines
                .get(before_start..before_end)
                .unwrap_or_default()
            {
                raw_lost[slot].push(LostLine {
                    text: line.clone(),
                    parent_map: bit,
                });
            }
        }
        for index in after_start..after_end {
            if let Some(flag) = state.flags.get_mut(index) {
                *flag |= bit;
            }
        }
    }
    for (slot, new) in raw_lost.into_iter().enumerate() {
        coalesce_lost(&mut state.lost[slot], new);
    }

    let mask = 1_u64 << parent_index;
    let mut parent_line = 1_usize;
    for slot in 0..=state.line_count {
        state.p_lno[parent_index][slot] = parent_line;
        for line in &state.lost[slot] {
            if line.parent_map & mask != 0 {
                parent_line += 1;
            }
        }
        if slot < state.line_count && state.flags[slot] & mask == 0 {
            parent_line += 1;
        }
    }
    state.p_lno[parent_index][state.line_count + 1] = parent_line;
}

fn adjust_hunk_tail(flags: &[u64], all_mask: u64, hunk_begin: usize, mut index: usize) -> usize {
    if hunk_begin < index && flags[index - 1] & all_mask == 0 {
        index -= 1;
    }
    index
}

fn find_next(
    flags: &[u64],
    mark: u64,
    mut index: usize,
    count: usize,
    uninteresting: bool,
) -> usize {
    while index <= count {
        let marked = flags[index] & mark != 0;
        if marked != uninteresting {
            return index;
        }
        index += 1;
    }
    index
}

fn give_combined_context(
    flags: &mut [u64],
    count: usize,
    num_parent: usize,
    context: usize,
) -> bool {
    let all_mask = (1_u64 << num_parent) - 1;
    let mark = 1_u64 << num_parent;
    let no_pre_delete = 2_u64 << num_parent;
    let mut i = find_next(flags, mark, 0, count, false);
    if count < i {
        return false;
    }
    'context: while i <= count {
        let mut j = i.saturating_sub(context);
        while j < i {
            if flags[j] & mark == 0 {
                flags[j] |= no_pre_delete;
            }
            flags[j] |= mark;
            j += 1;
        }
        loop {
            let mut j = find_next(flags, mark, i, count, true);
            if count < j {
                // Git's `break` leaves the context loop entirely; only the inner `goto again`
                // repeats the lookahead scan.
                break 'context;
            }
            let k = find_next(flags, mark, j, count, false);
            j = adjust_hunk_tail(flags, all_mask, i, j);
            if k < j + context {
                while j < k {
                    flags[j] |= mark;
                    j += 1;
                }
                i = k;
                continue;
            }
            i = k;
            let k = if j + context < count + 1 {
                j + context
            } else {
                count + 1
            };
            while j < k {
                flags[j] |= mark;
                j += 1;
            }
            break;
        }
    }
    true
}

fn make_combined_hunks(state: &mut CombinedState, num_parent: usize, context: usize) -> bool {
    let all_mask = (1_u64 << num_parent) - 1;
    let mark = 1_u64 << num_parent;
    let count = state.line_count;
    for index in 0..=count {
        if state.flags[index] & all_mask != 0 || !state.lost[index].is_empty() {
            state.flags[index] |= mark;
        } else {
            state.flags[index] &= !mark;
        }
    }

    let mut i = 0;
    while i <= count {
        while i <= count && state.flags[i] & mark == 0 {
            i += 1;
        }
        if count < i {
            break;
        }
        let hunk_begin = i;
        let mut j = i + 1;
        while j <= count {
            if state.flags[j] & mark == 0 {
                let mut lookahead = adjust_hunk_tail(&state.flags, all_mask, hunk_begin, j);
                lookahead = if lookahead + context < count + 1 {
                    lookahead + context
                } else {
                    count + 1
                };
                let mut contin = false;
                while lookahead > 0 {
                    lookahead -= 1;
                    if lookahead >= j && state.flags[lookahead] & mark != 0 {
                        contin = true;
                        break;
                    }
                }
                if !contin {
                    break;
                }
                j = lookahead;
            }
            j += 1;
        }
        let hunk_end = j;

        let mut same_diff = 0_u64;
        let mut has_interesting = false;
        let mut index = i;
        while index < hunk_end && !has_interesting {
            let mut this_diff = state.flags[index] & all_mask;
            if this_diff != 0 {
                if same_diff == 0 {
                    same_diff = this_diff;
                } else if same_diff != this_diff {
                    has_interesting = true;
                    break;
                }
            }
            for line in &state.lost[index] {
                this_diff = line.parent_map;
                if same_diff == 0 {
                    same_diff = this_diff;
                } else if same_diff != this_diff {
                    has_interesting = true;
                    break;
                }
            }
            index += 1;
        }
        if !has_interesting && same_diff != all_mask {
            for index in hunk_begin..hunk_end {
                state.flags[index] &= !mark;
            }
        }
        i = hunk_end;
    }
    give_combined_context(&mut state.flags, count, num_parent, context)
}

fn hunk_comment_line(line: &[u8]) -> bool {
    line.first()
        .is_some_and(|&byte| byte.is_ascii_alphabetic() || byte == b'_' || byte == b'$')
}

fn append_combined_bits(out: &mut Vec<u8>, bits: u64, num_parent: usize, marker: u8) {
    let mut mask = 1_u64;
    for _ in 0..num_parent {
        out.push(if bits & mask != 0 { marker } else { b' ' });
        mask <<= 1;
    }
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
fn append_combined_patch(
    out: &mut Vec<u8>,
    path: &BString,
    parents: &[&SideFile],
    result: Option<&SideFile>,
    unified: usize,
    force_header: bool,
    zero_result_oid: bool,
    palette: Option<&crate::color::Palette>,
    quote_path: bool,
) {
    let empty = SideFile {
        mode: 0,
        oid: parents.first().map_or_else(
            || ObjectFormat::Sha1.zero(),
            |file| file.oid.format().zero(),
        ),
        data: Vec::new(),
        binary: None,
        loaded: true,
    };
    let result = result.unwrap_or(&empty);
    let result_lines = split_combined_lines(&result.data);
    let count = result_lines.len();
    let num_parent = parents.len();
    let mut state = CombinedState {
        lines: {
            let mut lines = result_lines;
            lines.resize(count + 2, Vec::new());
            lines
        },
        flags: vec![0; count + 2],
        lost: vec![Vec::new(); count + 2],
        p_lno: vec![vec![0; count + 2]; num_parent],
        line_count: count,
    };
    for (index, parent) in parents.iter().enumerate() {
        mark_parent(&mut state, &parent.data, &result.data, index);
    }
    let mode_differs = parents.iter().any(|parent| parent.mode != result.mode);
    let has_hunks = make_combined_hunks(&mut state, num_parent, unified);
    if !has_hunks && !mode_differs && !force_header {
        return;
    }

    let mut head = Vec::new();
    head.extend_from_slice(b"diff --cc ");
    head.extend_from_slice(&quote_c_style_with(quote_path, path));
    head.push(b'\n');
    head.extend_from_slice(b"index ");
    for (position, file) in parents.iter().enumerate() {
        if position != 0 {
            head.push(b',');
        }
        head.extend_from_slice(&file.oid.to_hex().as_bytes()[..7]);
    }
    head.extend_from_slice(b"..");
    if zero_result_oid {
        head.extend_from_slice(b"0000000");
    } else {
        head.extend_from_slice(&result.oid.to_hex().as_bytes()[..7]);
    }
    head.push(b'\n');
    if mode_differs {
        let added = parents.iter().all(|parent| parent.mode == 0);
        if result.mode == 0 {
            head.extend_from_slice(b"deleted file mode ");
            for (position, parent) in parents.iter().enumerate() {
                if position != 0 {
                    head.push(b',');
                }
                head.extend_from_slice(format!("{:06o}", parent.mode).as_bytes());
            }
        } else if added {
            head.extend_from_slice(b"new file mode ");
            head.extend_from_slice(format!("{:06o}", result.mode).as_bytes());
        } else {
            head.extend_from_slice(b"mode ");
            for (position, parent) in parents.iter().enumerate() {
                if position != 0 {
                    head.push(b',');
                }
                head.extend_from_slice(format!("{:06o}", parent.mode).as_bytes());
            }
            if result.mode != 0 {
                head.extend_from_slice(b"..");
                head.extend_from_slice(format!("{:06o}", result.mode).as_bytes());
            }
        }
        head.push(b'\n');
    }
    let binary =
        parents.iter().any(|parent| side_is_binary(Some(parent))) || side_is_binary(Some(result));
    if !binary {
        if parents.iter().all(|parent| parent.mode == 0) {
            head.extend_from_slice(b"--- /dev/null\n");
        } else {
            head.extend_from_slice(b"--- ");
            head.extend_from_slice(&quoted_file_label_with(quote_path, b"a/", path));
            head.push(b'\n');
        }
        if result.mode == 0 {
            head.extend_from_slice(b"+++ /dev/null\n");
        } else {
            head.extend_from_slice(b"+++ ");
            head.extend_from_slice(&quoted_file_label_with(quote_path, b"b/", path));
            head.push(b'\n');
        }
    }
    match palette {
        Some(palette) => {
            for line in head.split(|&byte| byte == b'\n') {
                if !line.is_empty() {
                    push_meta_line(out, Some(palette), line);
                }
            }
        }
        None => out.extend_from_slice(&head),
    }
    if binary {
        out.extend_from_slice(b"Binary files differ\n");
        return;
    }

    if count == 0 && !state.lost[1].is_empty() {
        let mut header = Vec::new();
        header.extend(std::iter::repeat_n(b'@', num_parent + 1));
        for parent in parents {
            header.push(b' ');
            header.push(b'-');
            header.extend_from_slice(
                format!("1,{}", split_combined_lines(&parent.data).len()).as_bytes(),
            );
        }
        header.extend_from_slice(b" +1,0 ");
        header.extend(std::iter::repeat_n(b'@', num_parent + 1));
        if let Some(palette) = palette {
            crate::color::Palette::paint(out, &palette.diff_frag, &header);
        } else {
            out.extend_from_slice(&header);
        }
        out.push(b'\n');
        for line in &state.lost[1] {
            let mut bytes = Vec::new();
            append_combined_bits(&mut bytes, line.parent_map, num_parent, b'-');
            bytes.extend_from_slice(&line.text);
            if let Some(palette) = palette {
                crate::color::Palette::paint(out, &palette.diff_old, &bytes);
            } else {
                out.extend_from_slice(&bytes);
            }
            out.push(b'\n');
        }
        return;
    }

    let mark = 1_u64 << num_parent;
    let no_pre_delete = 2_u64 << num_parent;
    let mut lno = 0;
    while lno <= count {
        let mut hunk_comment: Option<Vec<u8>> = None;
        while lno <= count && state.flags[lno] & mark == 0 {
            if hunk_comment_line(&state.lines[lno]) {
                hunk_comment = Some(state.lines[lno].clone());
            }
            lno += 1;
        }
        if count < lno {
            break;
        }
        let mut hunk_end = lno + 1;
        while hunk_end <= count && state.flags[hunk_end] & mark != 0 {
            hunk_end += 1;
        }
        let mut rlines = hunk_end - lno;
        if count < hunk_end {
            rlines -= 1;
        }

        let mut header = Vec::new();
        header.extend(std::iter::repeat_n(b'@', num_parent + 1));
        for parent in 0..num_parent {
            let start = state.p_lno[parent][lno];
            let end = state.p_lno[parent][hunk_end];
            header.push(b' ');
            header.push(b'-');
            header.extend_from_slice(format!("{start},{}", end - start).as_bytes());
        }
        header.push(b' ');
        header.push(b'+');
        header.extend_from_slice(format!("{},{}", lno + 1, rlines).as_bytes());
        header.push(b' ');
        header.extend(std::iter::repeat_n(b'@', num_parent + 1));
        let function = hunk_comment.and_then(|comment| {
            let mut comment_end = 0;
            for (index, &byte) in comment.iter().take(40).enumerate() {
                if byte == b'\n' || byte == 0 {
                    break;
                }
                if !byte.is_ascii_whitespace() {
                    comment_end = index;
                }
            }
            (comment_end != 0).then(|| comment[..comment_end].to_vec())
        });
        if let Some(palette) = palette {
            crate::color::Palette::paint(out, &palette.diff_frag, &header);
            if let Some(function) = &function {
                crate::color::Palette::paint(out, &palette.diff_context, b" ");
                crate::color::Palette::paint(out, &palette.diff_func, function);
            }
            out.push(b'\n');
        } else {
            out.extend_from_slice(&header);
            if let Some(function) = &function {
                out.push(b' ');
                out.extend_from_slice(function);
            }
            out.push(b'\n');
        }

        while lno < hunk_end {
            let slot = lno;
            lno += 1;
            if state.flags[slot] & no_pre_delete == 0 {
                for line in &state.lost[slot] {
                    let mut bytes = Vec::new();
                    append_combined_bits(&mut bytes, line.parent_map, num_parent, b'-');
                    bytes.extend_from_slice(&line.text);
                    if let Some(palette) = palette {
                        crate::color::Palette::paint(out, &palette.diff_old, &bytes);
                    } else {
                        out.extend_from_slice(&bytes);
                    }
                    out.push(b'\n');
                }
            }
            if count < lno {
                break;
            }
            let bits = state.flags[slot] & ((1_u64 << num_parent) - 1);
            let mut bytes = Vec::new();
            append_combined_bits(&mut bytes, bits, num_parent, b'+');
            bytes.extend_from_slice(&state.lines[slot]);
            if let Some(palette) = palette {
                let color = if bits == 0 {
                    &palette.diff_context
                } else {
                    &palette.diff_new
                };
                crate::color::Palette::paint(out, color, &bytes);
            } else {
                out.extend_from_slice(&bytes);
            }
            out.push(b'\n');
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

    pub(crate) fn binary(&mut self, path: &[u8]) -> Option<bool> {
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
        let index = read_index(repo, meta)?;
        let mut attributes = AttrResolver::new(&repo.inner, &index);
        let old_tree = tree_oid_for_revision(repo, reader, old_rev)?;
        let new_tree = tree_oid_for_revision(repo, reader, new_rev)?;
        let rendering = RenderOptions::from_diff(options, false);
        let patch_options = rendering.patch_options();
        let names = matches!(
            rendering.format,
            DiffFormat::NameOnly | DiffFormat::NameStatus
        );
        return tree_pair_entries(
            old_tree,
            new_tree,
            reader,
            specs,
            &mut attributes,
            rendering.needs_data(),
            patch_options.renames == RewriteMode::CopiesHarder,
            !(names && patch_options.renames == RewriteMode::Renames),
        );
    }
    let index = read_index(repo, meta)?;
    let mut attributes = AttrResolver::new(&repo.inner, &index);
    let ids_only = options.renames == RewriteMode::Off
        && matches!(
            options.format,
            DiffFormat::NameOnly | DiffFormat::NameStatus
        )
        && !options.stat
        && !options.shortstat
        && !options.summary;
    let old = if let Some(rev) = options.commits.first() {
        if ids_only {
            tree_for_revision_ids(repo, reader, rev, specs, &mut attributes)?
        } else {
            tree_for_revision(repo, reader, rev, specs, &mut attributes)?
        }
    } else if options.staged {
        if ids_only {
            head_tree_ids(repo, reader, specs, &mut attributes)?
        } else {
            head_tree(repo, reader, specs, &mut attributes)?
        }
    } else if ids_only {
        index_side_ids(reader, &index, specs, &mut attributes)?
    } else {
        index_side(reader, &index, specs, &mut attributes)?
    };
    let new = if options.staged {
        if ids_only {
            index_side_ids(reader, &index, specs, &mut attributes)?
        } else {
            index_side(reader, &index, specs, &mut attributes)?
        }
    } else if ids_only {
        worktree_side_ids(repo, reader, &index, specs, &mut attributes)?
    } else {
        worktree_side(repo, reader, &index, specs, &mut attributes)?
    };
    Ok((old, new))
}

pub(crate) fn read_index(repo: &LocalRepository, meta: &CheckedRoot) -> Result<gix::index::State> {
    let Some(bytes) = meta.read_file_raw(b"index", MAX_CAS_BYTES as u64)? else {
        return Ok(gix::index::State::new(repo.object_format().to_gix()));
    };
    let index = decode_index_in(&bytes, repo.object_format())?;
    // Read-only diff paths accept conflict stages; the conflict-aware renderer models them
    // separately instead of pretending one stage is the whole index entry.
    crate::repository::validate_index_with(&index, true)?;
    crate::repository::expand_index_from_git_dir(repo.git_dir(), &index)
}

pub(crate) fn index_side(
    reader: &mut BoundedReader,
    index: &gix::index::State,
    specs: &Pathspec,
    attributes: &mut AttrResolver<'_>,
) -> Result<Side> {
    index_side_inner(reader, index, specs, attributes, true)
}

pub(crate) fn index_side_ids(
    reader: &mut BoundedReader,
    index: &gix::index::State,
    specs: &Pathspec,
    attributes: &mut AttrResolver<'_>,
) -> Result<Side> {
    index_side_inner(reader, index, specs, attributes, false)
}

fn index_side_inner(
    reader: &mut BoundedReader,
    index: &gix::index::State,
    specs: &Pathspec,
    attributes: &mut AttrResolver<'_>,
    load: bool,
) -> Result<Side> {
    let mut out = Side::new();
    for entry in index.entries() {
        // Git omits intent-to-add entries from the index side of a diff: the worktree diff
        // shows them as new files and the staged diff shows nothing. Unmerged stages are
        // modelled separately; an ordinary stage-0 entry beside them stays visible.
        if entry.flags.contains(Flags::INTENT_TO_ADD) || entry.stage_raw() != 0 {
            continue;
        }
        let path = entry.path(index);
        if specs.matches(path, false) {
            if !load && entry.mode != Mode::COMMIT {
                let oid = GitOid::from_raw(entry.id.as_slice(), reader.format())?;
                out.insert(
                    path.to_owned(),
                    SideFile {
                        mode: entry.mode.bits(),
                        oid,
                        data: Vec::new(),
                        binary: None,
                        loaded: false,
                    },
                );
            } else {
                out.insert(
                    path.to_owned(),
                    indexed_file(reader, path, entry, attributes)?,
                );
            }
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
        loaded: true,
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
        loaded: true,
    }
}

/// Resolve the worktree side of one gitlink the way Git's default `diff` does.
///
/// The submodule's checked-out commit replaces the pinned index commit, and `-dirty` marks
/// tracked content that differs from that commit. Untracked and ignored content does not count,
/// matching `git diff` without an explicit `--ignore-submodules=none`.
fn submodule_worktree_file(
    repo: &LocalRepository,
    worktree: &CheckedRoot,
    path: &[u8],
    entry: &gix::index::Entry,
    reader: &mut BoundedReader,
    index: &gix::index::State,
    attributes: &mut AttrResolver<'_>,
) -> Result<SideFile> {
    // A gitlink replaced by a symlink or file is compared using the index; never follow it.
    if !matches!(
        worktree.entry_kind(path)?,
        Some(crate::paths::PathEntryKind::Directory)
    ) {
        return indexed_file_at(reader, entry, index, attributes);
    }
    let Some(head) = crate::status::submodule_head_oid(repo.workdir(), path)? else {
        return indexed_file_at(reader, entry, index, attributes);
    };
    let index_oid = GitOid::from_raw(entry.id.as_slice(), reader.format())?;
    let dirty = submodule_is_dirty(repo.workdir(), path);
    if head == index_oid && !dirty {
        return indexed_file_at(reader, entry, index, attributes);
    }
    let mut data = b"Subproject commit ".to_vec();
    data.extend_from_slice(head.to_hex().as_bytes());
    if dirty {
        data.extend_from_slice(b"-dirty");
    }
    data.push(b'\n');
    Ok(SideFile {
        mode: 0o160_000,
        oid: head,
        data,
        binary: Some(false),
        loaded: true,
    })
}

/// True when tracked content in the submodule differs from its checked-out commit.
fn submodule_is_dirty(workdir: &Path, path: &[u8]) -> bool {
    let submodule = workdir.join(OsStr::from_bytes(path));
    let Ok(repo) = LocalRepository::discover_read_only(&submodule) else {
        return false;
    };
    let Ok(status) = repo.status() else {
        return false;
    };
    status.entries.iter().any(|entry| {
        entry.staged.is_some()
            || entry.conflict.is_some()
            || entry
                .worktree
                .is_some_and(|code| code != crate::status::StatusCode::Untracked)
    })
}

pub(crate) fn worktree_side(
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    index: &gix::index::State,
    specs: &Pathspec,
    attributes: &mut AttrResolver<'_>,
) -> Result<Side> {
    worktree_side_inner(repo, reader, index, specs, attributes, true)
}

pub(crate) fn worktree_side_ids(
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    index: &gix::index::State,
    specs: &Pathspec,
    attributes: &mut AttrResolver<'_>,
) -> Result<Side> {
    worktree_side_inner(repo, reader, index, specs, attributes, false)
}

fn worktree_side_inner(
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    index: &gix::index::State,
    specs: &Pathspec,
    attributes: &mut AttrResolver<'_>,
    load: bool,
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
        if entry.mode == Mode::COMMIT {
            out.insert(
                path.to_owned(),
                submodule_worktree_file(repo, &worktree, path, entry, reader, index, attributes)?,
            );
            continue;
        }
        if skipped && !sparse {
            // Skipped entries can be compared using the index.
            out.insert(
                path.to_owned(),
                indexed_file_at(reader, entry, index, attributes)?,
            );
            continue;
        }
        let captured = match read_worktree_entry(&worktree, path) {
            Ok(Some(captured)) => captured,
            Ok(None) => {
                if skipped {
                    out.insert(
                        path.to_owned(),
                        indexed_file_at(reader, entry, index, attributes)?,
                    );
                }
                continue;
            }
            // Git compares a tracked file replaced by a directory as deleted rather than
            // refusing the whole diff.
            Err(Error::UnsupportedRepository(message))
                if message.contains("special files and directories cannot be captured") =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        let mode = worktree_mode(captured.kind, Some(entry.mode), trust_filemode).bits();
        let data = if captured.kind == FileKind::Symlink {
            captured.bytes
        } else {
            filter.convert_to_git(path, &captured.bytes, index)?
        };
        let binary = if load { attributes.binary(path) } else { None };
        out.insert(
            path.to_owned(),
            SideFile {
                mode,
                oid: hash_object_in(ObjectKind::Blob, &data, reader.format()),
                data: if load { data } else { Vec::new() },
                binary,
                loaded: load,
            },
        );
    }
    Ok(out)
}

/// Compare one index path against its worktree bytes, returning the worktree mode and blob ID.
///
/// Absent entries and directories/special files that cannot hold a file blob return `Ok(None)`.
pub(crate) fn worktree_entry_identity(
    repo: &LocalRepository,
    path: &[u8],
    index: &gix::index::State,
    index_mode: u32,
    format: ObjectFormat,
) -> Result<Option<(u32, GitOid)>> {
    let worktree = CheckedRoot::open(repo.workdir())?;
    let captured = match read_worktree_entry(&worktree, path) {
        Ok(Some(captured)) => captured,
        Ok(None) => return Ok(None),
        Err(Error::UnsupportedRepository(message))
            if message.contains("special files and directories cannot be captured") =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let mut filter = RepoFilter::new_clean(repo, index)?;
    let mode = worktree_mode(
        captured.kind,
        Some(Mode::from_bits_truncate(index_mode)),
        repo.trust_filemode(),
    )
    .bits();
    let data = if captured.kind == FileKind::Symlink {
        captured.bytes
    } else {
        filter.convert_to_git(path, &captured.bytes, index)?
    };
    Ok(Some((
        mode,
        hash_object_in(ObjectKind::Blob, &data, format),
    )))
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
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    specs: &Pathspec,
    attributes: &mut AttrResolver<'_>,
) -> Result<Side> {
    head_tree_inner(repo, reader, specs, attributes, true)
}

pub(crate) fn head_tree_ids(
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    specs: &Pathspec,
    attributes: &mut AttrResolver<'_>,
) -> Result<Side> {
    head_tree_inner(repo, reader, specs, attributes, false)
}

fn head_tree_inner(
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    specs: &Pathspec,
    attributes: &mut AttrResolver<'_>,
    load: bool,
) -> Result<Side> {
    let view = repo.live_ref_view()?;
    let trimmed = trim_newline(view.head.as_slice());
    let oid = if let Some(target) = trimmed.strip_prefix(b"ref: ") {
        let (_, resolved) = refs::resolve_view_ref(&view, target)?;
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
    if load {
        tree_entries(tree, reader, specs, attributes)
    } else {
        let mut side = Side::new();
        collect_single_tree(
            tree,
            &BString::default(),
            reader,
            specs,
            attributes,
            false,
            &mut side,
            &mut Vec::new(),
        )?;
        Ok(side)
    }
}

pub(crate) fn tree_for_revision(
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    rev: &str,
    specs: &Pathspec,
    attributes: &mut AttrResolver<'_>,
) -> Result<Side> {
    tree_for_revision_inner(repo, reader, rev, specs, attributes, true)
}

pub(crate) fn tree_for_revision_ids(
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    rev: &str,
    specs: &Pathspec,
    attributes: &mut AttrResolver<'_>,
) -> Result<Side> {
    tree_for_revision_inner(repo, reader, rev, specs, attributes, false)
}

fn tree_for_revision_inner(
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    rev: &str,
    specs: &Pathspec,
    attributes: &mut AttrResolver<'_>,
    load: bool,
) -> Result<Side> {
    let tree = tree_oid_for_revision(repo, reader, rev)?;
    if load {
        tree_entries(tree, reader, specs, attributes)
    } else {
        let mut side = Side::new();
        collect_single_tree(
            tree,
            &BString::default(),
            reader,
            specs,
            attributes,
            false,
            &mut side,
            &mut Vec::new(),
        )?;
        Ok(side)
    }
}

pub(crate) fn tree_oid_for_revision(
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    rev: &str,
) -> Result<GitOid> {
    let oid = refs::resolve_revision_oid_with_reader(repo, reader, rev, true)?;
    let object = reader.read(oid)?;
    match object.kind {
        ObjectKind::Commit => Ok(Commit::parse(&object.data)?.tree),
        ObjectKind::Tree => Ok(oid),
        other => Err(Error::UnsupportedRepository(format!(
            "revision {rev:?} is a {other}, expected commit or tree"
        ))),
    }
}

/// Build both sides of a tree diff while avoiding blobs for identical subtrees and entries.
///
/// `need_data` is false for `--name-only`/`--name-status` without renames; `load_unchanged`
/// keeps old-side content for `--find-copies-harder`. `load_paired` is false for name output
/// with plain rename detection, where only one-sided paths can be rename sources or targets.
#[allow(clippy::too_many_arguments)]
fn tree_pair_entries(
    old_tree: GitOid,
    new_tree: GitOid,
    reader: &mut BoundedReader,
    specs: &Pathspec,
    attributes: &mut AttrResolver<'_>,
    need_data: bool,
    load_unchanged: bool,
    load_paired: bool,
) -> Result<(Side, Side)> {
    let mut old = Side::new();
    let mut new = Side::new();
    let mut old_ancestors = Vec::new();
    let mut new_ancestors = Vec::new();
    collect_tree_pair(
        Some(old_tree),
        Some(new_tree),
        &BString::default(),
        reader,
        specs,
        attributes,
        need_data,
        load_unchanged,
        load_paired,
        &mut old,
        &mut new,
        &mut old_ancestors,
        &mut new_ancestors,
    )?;
    Ok((old, new))
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn collect_tree_pair(
    old: Option<GitOid>,
    new: Option<GitOid>,
    prefix: &BString,
    reader: &mut BoundedReader,
    specs: &Pathspec,
    attributes: &mut AttrResolver<'_>,
    need_data: bool,
    load_unchanged: bool,
    load_paired: bool,
    old_side: &mut Side,
    new_side: &mut Side,
    old_ancestors: &mut Vec<GitOid>,
    new_ancestors: &mut Vec<GitOid>,
) -> Result<()> {
    match (old, new) {
        (Some(old_oid), Some(new_oid)) if old_oid == new_oid => {
            if load_unchanged {
                collect_identical_tree(
                    old_oid,
                    prefix,
                    reader,
                    specs,
                    attributes,
                    load_unchanged,
                    old_side,
                    new_side,
                    old_ancestors,
                )
            } else {
                Ok(())
            }
        }
        (Some(old_oid), Some(new_oid)) => {
            let old_raw = read_tree_object(old_oid, reader, old_ancestors)?;
            let new_raw = read_tree_object(new_oid, reader, new_ancestors)?;
            let format = reader.format();
            let mut old_iter = TreeIter::new(&old_raw.data, format);
            let mut new_iter = TreeIter::new(&new_raw.data, format);
            let mut old_entry = old_iter.next_entry()?;
            let mut new_entry = new_iter.next_entry()?;
            loop {
                let ordering = match (&old_entry, &new_entry) {
                    (Some(left), Some(right)) => tree_entry_order(left, right),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => break,
                };
                match ordering {
                    std::cmp::Ordering::Equal => {
                        let left = old_entry.expect("equal entries exist");
                        let right = new_entry.expect("equal entries exist");
                        if left.mode == TreeMode::Directory
                            && right.mode == TreeMode::Directory
                            && left.oid == right.oid
                            && !load_unchanged
                        {
                            old_entry = old_iter.next_entry()?;
                            new_entry = new_iter.next_entry()?;
                            continue;
                        }
                        collect_entry_pair(
                            &left,
                            &right,
                            prefix,
                            reader,
                            specs,
                            attributes,
                            need_data,
                            load_unchanged,
                            load_paired,
                            old_side,
                            new_side,
                            old_ancestors,
                            new_ancestors,
                        )?;
                        old_entry = old_iter.next_entry()?;
                        new_entry = new_iter.next_entry()?;
                    }
                    std::cmp::Ordering::Less => {
                        let entry = old_entry.expect("old entry exists");
                        let mut path = prefix.clone();
                        path.extend_from_slice(entry.name);
                        collect_entry_single(
                            &entry,
                            &path,
                            reader,
                            specs,
                            attributes,
                            need_data,
                            old_side,
                            old_ancestors,
                            true,
                        )?;
                        old_entry = old_iter.next_entry()?;
                    }
                    std::cmp::Ordering::Greater => {
                        let entry = new_entry.expect("new entry exists");
                        let mut path = prefix.clone();
                        path.extend_from_slice(entry.name);
                        collect_entry_single(
                            &entry,
                            &path,
                            reader,
                            specs,
                            attributes,
                            need_data,
                            new_side,
                            new_ancestors,
                            true,
                        )?;
                        new_entry = new_iter.next_entry()?;
                    }
                }
            }
            Ok(())
        }
        (Some(old_oid), None) => collect_single_tree(
            old_oid,
            prefix,
            reader,
            specs,
            attributes,
            need_data,
            old_side,
            old_ancestors,
        ),
        (None, Some(new_oid)) => collect_single_tree(
            new_oid,
            prefix,
            reader,
            specs,
            attributes,
            need_data,
            new_side,
            new_ancestors,
        ),
        (None, None) => Ok(()),
    }
}

/// A tree entry borrowed from its raw tree object, avoiding a name allocation per entry.
struct TreeEntryRef<'a> {
    mode: TreeMode,
    name: &'a [u8],
    oid: GitOid,
}

struct TreeIter<'a> {
    data: &'a [u8],
    format: ObjectFormat,
}

impl<'a> TreeIter<'a> {
    fn new(data: &'a [u8], format: ObjectFormat) -> Self {
        Self { data, format }
    }

    fn next_entry(&mut self) -> Result<Option<TreeEntryRef<'a>>> {
        if self.data.is_empty() {
            return Ok(None);
        }
        let space = self
            .data
            .find_byte(b' ')
            .ok_or_else(|| Error::CorruptObject("tree entry has no mode".to_owned()))?;
        let mode = TreeMode::from_bytes(&self.data[..space])?;
        self.data = &self.data[space + 1..];
        let nul = self
            .data
            .find_byte(0)
            .ok_or_else(|| Error::CorruptObject("tree entry has no NUL".to_owned()))?;
        let name = &self.data[..nul];
        self.data = &self.data[nul + 1..];
        let raw_len = self.format.raw_len();
        if self.data.len() < raw_len {
            return Err(Error::CorruptObject(
                "tree entry has a short object id".to_owned(),
            ));
        }
        let oid = GitOid::from_raw(&self.data[..raw_len], self.format)?;
        self.data = &self.data[raw_len..];
        Ok(Some(TreeEntryRef { mode, name, oid }))
    }
}

/// Compare tree entries in Git's canonical tree order (directories sort as `name/`).
fn tree_entry_order(left: &TreeEntryRef<'_>, right: &TreeEntryRef<'_>) -> std::cmp::Ordering {
    let common = left.name.len().min(right.name.len());
    let prefix = left.name[..common].cmp(&right.name[..common]);
    if prefix != std::cmp::Ordering::Equal {
        return prefix;
    }
    let left_next = left
        .name
        .get(common)
        .copied()
        .or_else(|| (left.mode == TreeMode::Directory).then_some(b'/'));
    let right_next = right
        .name
        .get(common)
        .copied()
        .or_else(|| (right.mode == TreeMode::Directory).then_some(b'/'));
    left_next.cmp(&right_next)
}

fn read_tree_object(
    oid: GitOid,
    reader: &mut BoundedReader,
    ancestors: &mut Vec<GitOid>,
) -> Result<std::sync::Arc<crate::object::RawObject>> {
    if ancestors.contains(&oid) {
        return Err(Error::CorruptObject(format!(
            "cycle in tree graph at {oid}"
        )));
    }
    ancestors.push(oid);
    let raw = reader.read_shared(oid)?;
    if raw.kind != ObjectKind::Tree {
        return Err(Error::CorruptObject(format!(
            "object {oid} is a {}, expected tree",
            raw.kind
        )));
    }
    ancestors.pop();
    Ok(raw)
}

#[allow(clippy::too_many_arguments)]
fn collect_entry_pair(
    old: &TreeEntryRef<'_>,
    new: &TreeEntryRef<'_>,
    prefix: &BString,
    reader: &mut BoundedReader,
    specs: &Pathspec,
    attributes: &mut AttrResolver<'_>,
    need_data: bool,
    load_unchanged: bool,
    load_paired: bool,
    old_side: &mut Side,
    new_side: &mut Side,
    old_ancestors: &mut Vec<GitOid>,
    new_ancestors: &mut Vec<GitOid>,
) -> Result<()> {
    let old_is_dir = old.mode == TreeMode::Directory;
    let new_is_dir = new.mode == TreeMode::Directory;
    match (old_is_dir, new_is_dir) {
        (true, true) => {
            let mut directory = prefix.clone();
            directory.extend_from_slice(old.name);
            if !specs.could_match_dir(&directory) {
                return Ok(());
            }
            directory.push(b'/');
            collect_tree_pair(
                Some(old.oid),
                Some(new.oid),
                &directory,
                reader,
                specs,
                attributes,
                need_data,
                load_unchanged,
                load_paired,
                old_side,
                new_side,
                old_ancestors,
                new_ancestors,
            )
        }
        (true, false) => {
            let mut path = prefix.clone();
            path.extend_from_slice(old.name);
            if specs.could_match_dir(&path) {
                path.push(b'/');
                collect_single_tree(
                    old.oid,
                    &path,
                    reader,
                    specs,
                    attributes,
                    need_data,
                    old_side,
                    old_ancestors,
                )?;
                path.pop();
            }
            if specs.matches(&path, false) {
                push_tree_file(new_side, &path, new, reader, attributes, need_data)?;
            }
            Ok(())
        }
        (false, true) => {
            let mut path = prefix.clone();
            path.extend_from_slice(new.name);
            if specs.matches(&path, false) {
                push_tree_file(old_side, &path, old, reader, attributes, need_data)?;
            }
            if specs.could_match_dir(&path) {
                path.push(b'/');
                collect_single_tree(
                    new.oid,
                    &path,
                    reader,
                    specs,
                    attributes,
                    need_data,
                    new_side,
                    new_ancestors,
                )?;
            }
            Ok(())
        }
        (false, false) => {
            if old.oid == new.oid && old.mode == new.mode && !load_unchanged {
                return Ok(());
            }
            let mut path = prefix.clone();
            path.extend_from_slice(old.name);
            if !specs.matches(&path, false) {
                return Ok(());
            }
            if old.oid == new.oid && old.mode == new.mode {
                push_tree_file(old_side, &path, old, reader, attributes, true)?;
                push_placeholder(new_side, &path, new);
                Ok(())
            } else if load_paired {
                push_tree_file(old_side, &path, old, reader, attributes, need_data)?;
                push_tree_file(new_side, &path, new, reader, attributes, need_data)
            } else {
                push_placeholder(old_side, &path, old);
                push_placeholder(new_side, &path, new);
                Ok(())
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_entry_single(
    entry: &TreeEntryRef<'_>,
    path: &BString,
    reader: &mut BoundedReader,
    specs: &Pathspec,
    attributes: &mut AttrResolver<'_>,
    need_data: bool,
    side: &mut Side,
    ancestors: &mut Vec<GitOid>,
    load: bool,
) -> Result<()> {
    if entry.mode == TreeMode::Directory {
        let mut directory = path.clone();
        if !specs.could_match_dir(&directory) {
            return Ok(());
        }
        directory.push(b'/');
        collect_single_tree(
            entry.oid, &directory, reader, specs, attributes, need_data, side, ancestors,
        )
    } else if specs.matches(path, false) {
        push_tree_file(side, path, entry, reader, attributes, load && need_data)
    } else {
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_single_tree(
    root: GitOid,
    prefix: &BString,
    reader: &mut BoundedReader,
    specs: &Pathspec,
    attributes: &mut AttrResolver<'_>,
    need_data: bool,
    side: &mut Side,
    ancestors: &mut Vec<GitOid>,
) -> Result<()> {
    let raw = read_tree_object(root, reader, ancestors)?;
    let mut entries = TreeIter::new(&raw.data, reader.format());
    while let Some(entry) = entries.next_entry()? {
        let mut path = prefix.clone();
        path.extend_from_slice(entry.name);
        if entry.mode == TreeMode::Directory {
            if !specs.could_match_dir(&path) {
                continue;
            }
            path.push(b'/');
            collect_single_tree(
                entry.oid, &path, reader, specs, attributes, need_data, side, ancestors,
            )?;
        } else if specs.matches(&path, false) {
            push_tree_file(side, &path, &entry, reader, attributes, need_data)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn collect_identical_tree(
    root: GitOid,
    prefix: &BString,
    reader: &mut BoundedReader,
    specs: &Pathspec,
    attributes: &mut AttrResolver<'_>,
    load_old: bool,
    old_side: &mut Side,
    new_side: &mut Side,
    ancestors: &mut Vec<GitOid>,
) -> Result<()> {
    let raw = read_tree_object(root, reader, ancestors)?;
    let mut entries = TreeIter::new(&raw.data, reader.format());
    while let Some(entry) = entries.next_entry()? {
        let mut path = prefix.clone();
        path.extend_from_slice(entry.name);
        if entry.mode == TreeMode::Directory {
            if !specs.could_match_dir(&path) {
                continue;
            }
            path.push(b'/');
            collect_identical_tree(
                entry.oid, &path, reader, specs, attributes, load_old, old_side, new_side,
                ancestors,
            )?;
        } else if specs.matches(&path, false) {
            if load_old {
                push_tree_file(old_side, &path, &entry, reader, attributes, true)?;
            } else {
                push_placeholder(old_side, &path, &entry);
            }
            push_placeholder(new_side, &path, &entry);
        }
    }
    Ok(())
}

fn push_placeholder(side: &mut Side, path: &BString, entry: &TreeEntryRef<'_>) {
    if entry.mode == TreeMode::Gitlink {
        side.insert(path.clone(), gitlink_file(entry.oid));
        return;
    }
    side.insert(
        path.clone(),
        SideFile {
            mode: mode_bits(entry.mode),
            oid: entry.oid,
            data: Vec::new(),
            binary: None,
            loaded: false,
        },
    );
}

fn push_tree_file(
    side: &mut Side,
    path: &BString,
    entry: &TreeEntryRef<'_>,
    reader: &mut BoundedReader,
    attributes: &mut AttrResolver<'_>,
    load: bool,
) -> Result<()> {
    if entry.mode == TreeMode::Gitlink {
        side.insert(path.clone(), gitlink_file(entry.oid));
        return Ok(());
    }
    if !load {
        push_placeholder(side, path, entry);
        return Ok(());
    }
    let blob = reader.read(entry.oid)?;
    if blob.kind != ObjectKind::Blob {
        return Err(Error::CorruptObject(format!(
            "tree entry {path:?} points to a {}, expected blob",
            blob.kind
        )));
    }
    side.insert(
        path.clone(),
        SideFile {
            mode: mode_bits(entry.mode),
            oid: entry.oid,
            data: blob.data,
            binary: attributes.binary(path),
            loaded: true,
        },
    );
    Ok(())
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
                            loaded: true,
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
            // `--find-copies-harder` loads unchanged old blobs but leaves the new side as an
            // unloaded placeholder. Equal IDs are enough then; only compare data when both
            // sides were actually read (a dirty gitlink keeps the same ID but a different body).
            && (!before.loaded || !after.loaded || before.data == after.data)
        {
            continue;
        }
        out.push(build_patch(path, path, old_file, new_file, None, options)?);
    }
    out.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(out)
}

/// Pre-render `--submodule=log` summaries for patches that touch a gitlink.
fn attach_submodule_logs<'a>(
    repo: &LocalRepository,
    mut patches: Vec<PreparedPatch<'a>>,
) -> Result<Vec<PreparedPatch<'a>>> {
    for patch in &mut patches {
        if is_gitlink(patch.old) || is_gitlink(patch.new) {
            let log = submodule_log(repo, patch)?;
            patch.submodule_log = log;
        }
    }
    Ok(patches)
}

fn is_gitlink(file: Option<&SideFile>) -> bool {
    file.is_some_and(|file| file.mode & 0o170_000 == 0o160_000)
}

fn short7(oid: GitOid) -> String {
    oid.to_hex()[..7].to_owned()
}

fn submodule_log(repo: &LocalRepository, patch: &PreparedPatch<'_>) -> Result<Option<Vec<u8>>> {
    let old = patch.old.filter(|file| file.mode & 0o170_000 == 0o160_000);
    let new = patch.new.filter(|file| file.mode & 0o170_000 == 0o160_000);
    if old.is_none() && new.is_none() {
        return Ok(None);
    }
    let dirty = new.is_some_and(|file| file.data.ends_with(b"-dirty\n"));
    let old_oid = old.map(|file| file.oid);
    let new_oid = new.map(|file| file.oid);
    let gitlink_path = patch.path.as_slice();
    if old_oid == new_oid {
        if dirty {
            let mut out = b"Submodule ".to_vec();
            out.extend_from_slice(gitlink_path);
            out.extend_from_slice(b" contains modified content\n");
            return Ok(Some(out));
        }
        return Ok(None);
    }
    let mut out = Vec::new();
    if old_oid.is_none() {
        out.extend_from_slice(b"Submodule ");
        out.extend_from_slice(gitlink_path);
        out.extend_from_slice(b" 0000000...");
        out.extend_from_slice(short7(new_oid.expect("new gitlink exists")).as_bytes());
        out.extend_from_slice(b" (new submodule)\n");
        return Ok(Some(out));
    }
    if new_oid.is_none() {
        out.extend_from_slice(b"Submodule ");
        out.extend_from_slice(gitlink_path);
        out.push(b' ');
        out.extend_from_slice(short7(old_oid.expect("old gitlink exists")).as_bytes());
        out.extend_from_slice(b"...0000000 (submodule deleted)\n");
        return Ok(Some(out));
    }
    let old_oid = old_oid.expect("old gitlink exists");
    let new_oid = new_oid.expect("new gitlink exists");
    if dirty {
        out.extend_from_slice(b"Submodule ");
        out.extend_from_slice(gitlink_path);
        out.extend_from_slice(b" contains modified content\n");
    }
    let Some(git_dir) =
        crate::submodule::module_git_dir(repo.workdir(), repo.common_dir(), gitlink_path)
    else {
        append_submodule_missing(&mut out, gitlink_path, old_oid, new_oid);
        return Ok(Some(out));
    };
    let objects = ObjectStore::open(&git_dir)?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    if reader.read(old_oid).is_err() || reader.read(new_oid).is_err() {
        append_submodule_missing(&mut out, gitlink_path, old_oid, new_oid);
        return Ok(Some(out));
    }
    let old_tip = gix::ObjectId::from_bytes_or_panic(old_oid.as_slice());
    let new_tip = gix::ObjectId::from_bytes_or_panic(new_oid.as_slice());
    let revision = gix::open(&git_dir).map_err(|error| Error::Gix(error.to_string()))?;
    let base = revision
        .merge_base(old_tip, new_tip)
        .ok()
        .map(|id| GitOid::from_raw(id.detach().as_slice(), objects.object_format()))
        .transpose()?;
    let old_is_ancestor = base == Some(old_oid);
    let new_is_ancestor = base == Some(new_oid);
    if old_is_ancestor {
        append_submodule_range(&mut out, gitlink_path, old_oid, new_oid, false, false);
        append_submodule_commits(&mut out, &revision, new_tip, old_tip, &mut reader, b'>')?;
    } else if new_is_ancestor {
        append_submodule_range(&mut out, gitlink_path, old_oid, new_oid, false, true);
        append_submodule_commits(&mut out, &revision, old_tip, new_tip, &mut reader, b'<')?;
    } else {
        append_submodule_range(&mut out, gitlink_path, old_oid, new_oid, true, false);
        append_submodule_diverged(&mut out, &revision, old_tip, new_tip, base, &mut reader)?;
    }
    Ok(Some(out))
}

fn append_submodule_missing(out: &mut Vec<u8>, path: &[u8], old: GitOid, new: GitOid) {
    out.extend_from_slice(b"Submodule ");
    out.extend_from_slice(path);
    out.push(b' ');
    out.extend_from_slice(short7(old).as_bytes());
    out.extend_from_slice(b"...");
    out.extend_from_slice(short7(new).as_bytes());
    out.extend_from_slice(b" (commits not present)\n");
}

fn append_submodule_range(
    out: &mut Vec<u8>,
    path: &[u8],
    old: GitOid,
    new: GitOid,
    diverged: bool,
    rewind: bool,
) {
    out.extend_from_slice(b"Submodule ");
    out.extend_from_slice(path);
    out.push(b' ');
    out.extend_from_slice(short7(old).as_bytes());
    out.extend_from_slice(if diverged { &b"..."[..] } else { &b".."[..] });
    out.extend_from_slice(short7(new).as_bytes());
    if rewind {
        out.extend_from_slice(b" (rewind)");
    }
    out.extend_from_slice(b":\n");
}

fn append_submodule_diverged(
    out: &mut Vec<u8>,
    repo: &gix::Repository,
    old: gix::ObjectId,
    new: gix::ObjectId,
    base: Option<GitOid>,
    reader: &mut BoundedReader,
) -> Result<()> {
    let base_id = base.map(|oid| gix::ObjectId::from_bytes_or_panic(oid.as_slice()));
    let hidden: Vec<gix::ObjectId> = base_id.into_iter().collect();
    let old_commits: BTreeSet<gix::ObjectId> = repo
        .rev_walk([old])
        .with_hidden(hidden.clone())
        .all()
        .map_err(|error| Error::Gix(error.to_string()))?
        .map(|info| {
            info.map(|info| info.id)
                .map_err(|error| Error::Gix(error.to_string()))
        })
        .collect::<Result<_>>()?;
    let walk = repo
        .rev_walk([old, new])
        .with_hidden(hidden)
        .all()
        .map_err(|error| Error::Gix(error.to_string()))?;
    for info in walk {
        let info = info.map_err(|error| Error::Gix(error.to_string()))?;
        let marker = if old_commits.contains(&info.id) {
            b'<'
        } else {
            b'>'
        };
        append_submodule_commit_line(out, info.id, reader, marker)?;
    }
    Ok(())
}

fn append_submodule_commits(
    out: &mut Vec<u8>,
    repo: &gix::Repository,
    from: gix::ObjectId,
    hidden: gix::ObjectId,
    reader: &mut BoundedReader,
    marker: u8,
) -> Result<()> {
    let walk = repo
        .rev_walk([from])
        .with_hidden([hidden])
        .all()
        .map_err(|error| Error::Gix(error.to_string()))?;
    for info in walk {
        let info = info.map_err(|error| Error::Gix(error.to_string()))?;
        append_submodule_commit_line(out, info.id, reader, marker)?;
    }
    Ok(())
}

fn append_submodule_commit_line(
    out: &mut Vec<u8>,
    id: gix::ObjectId,
    reader: &mut BoundedReader,
    marker: u8,
) -> Result<()> {
    let oid = GitOid::from_raw(id.as_slice(), reader.format())?;
    let raw = reader.read(oid)?;
    if raw.kind != ObjectKind::Commit {
        return Err(Error::CorruptObject(format!(
            "submodule object {oid} is a {}, expected commit",
            raw.kind
        )));
    }
    let message = Commit::parse(&raw.data)?;
    let subject = message
        .message
        .split(|byte| *byte == b'\n')
        .next()
        .unwrap_or_default();
    out.extend_from_slice(b"  ");
    out.push(marker);
    out.push(b' ');
    out.extend_from_slice(subject);
    out.push(b'\n');
    Ok(())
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
    let gitlink = old_file.is_some_and(|file| file.mode & 0o170_000 == 0o160_000)
        || new_file.is_some_and(|file| file.mode & 0o170_000 == 0o160_000);
    let content_changed = match (old_file, new_file) {
        (Some(before), Some(after)) => {
            if gitlink {
                before.data != after.data
            } else {
                before.oid != after.oid
            }
        }
        _ => true,
    };
    let (hunks, added, deleted) = if !content_changed || binary || !options.counts {
        (Vec::new(), 0, 0)
    } else {
        let before = old_file.map_or(&[][..], |file| file.data.as_slice());
        let after = new_file.map_or(&[][..], |file| file.data.as_slice());
        compute_line_hunks(before, after, options)?
    };
    // Git counts a changed gitlink as one insertion and one deletion, and a `-dirty`-only
    // change as no line changes at all, regardless of the pseudo-content lines.
    let (added, deleted) = if gitlink && old_file.is_some() && new_file.is_some() {
        if content_changed { (1, 1) } else { (0, 0) }
    } else {
        (added, deleted)
    };
    let type_change = match (old_file, new_file) {
        (Some(before), Some(after))
            if options.counts && before.mode & 0o170_000 != after.mode & 0o170_000 =>
        {
            let deleted = if side_is_binary(Some(before)) {
                Vec::new()
            } else {
                compute_line_hunks(&before.data, &[], options)?.0
            };
            let added = if side_is_binary(Some(after)) {
                Vec::new()
            } else {
                compute_line_hunks(&[], &after.data, options)?.0
            };
            Some((deleted, added))
        }
        _ => None,
    };
    Ok(PreparedPatch {
        path: new_path.clone(),
        old_path: old_path.clone(),
        new_path: new_path.clone(),
        rewrite,
        old: old_file,
        new: new_file,
        hunks,
        type_change,
        submodule_log: None,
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
        rename_limit: 1000,
        unified: 3,
        algorithm: DiffAlgorithm::Myers,
        counts: true,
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

    let source_hashes: Vec<BTreeMap<u32, u32>> = sources
        .iter()
        .map(|path| {
            let file = old.get(path).expect("rename source exists");
            spanhash(&file.data, !side_is_binary(Some(file)))
        })
        .collect();
    let destination_hashes: Vec<BTreeMap<u32, u32>> = destinations
        .iter()
        .map(|path| {
            let file = new.get(path).expect("rename destination exists");
            spanhash(&file.data, !side_is_binary(Some(file)))
        })
        .collect();

    let mut used_src = vec![false; sources.len()];
    let mut matched_dest: Vec<Option<(usize, u32)>> = vec![None; destinations.len()];

    // Exact renames first. Git walks its hash table from the end, and on equal
    // `(unused, basename)` scores it keeps the first candidate it sees.
    for (dest_index, dest) in destinations.iter().enumerate() {
        let Some(new_file) = new.get(dest) else {
            continue;
        };
        let mut best: Option<(usize, i32)> = None;
        for source_index in (0..sources.len()).rev() {
            if used_src[source_index] && !copy_mode {
                continue;
            }
            let Some(old_file) = old.get(&sources[source_index]) else {
                continue;
            };
            if old_file.oid != new_file.oid || !modes_compatible(old_file.mode, new_file.mode) {
                continue;
            }
            let score = i32::from(!used_src[source_index])
                + i32::from(basename(&sources[source_index]) == basename(dest));
            if best.is_none_or(|(_, best_score)| score > best_score) {
                best = Some((source_index, score));
            }
            if score == 2 {
                break;
            }
        }
        if let Some((source_index, _)) = best {
            matched_dest[dest_index] = Some((source_index, 100));
            if !copy_mode {
                used_src[source_index] = true;
            }
        }
    }

    let mut rewrites = Vec::new();
    if !copy_mode && rename_threshold < 100 {
        // diffcore-rename's basename-guided pass: pair unique basenames that
        // are at least halfway between the minimum score and an exact match.
        let min_basename_score = rename_threshold + (100 - rename_threshold) / 2;
        let mut source_basenames: BTreeMap<Vec<u8>, Option<usize>> = BTreeMap::new();
        for (index, path) in sources.iter().enumerate() {
            if used_src[index] {
                continue;
            }
            source_basenames
                .entry(basename(path).to_vec())
                .and_modify(|slot| *slot = None)
                .or_insert(Some(index));
        }
        let mut dest_basenames: BTreeMap<Vec<u8>, Option<usize>> = BTreeMap::new();
        for (index, path) in destinations.iter().enumerate() {
            if matched_dest[index].is_some() {
                continue;
            }
            dest_basenames
                .entry(basename(path).to_vec())
                .and_modify(|slot| *slot = None)
                .or_insert(Some(index));
        }
        for source_index in 0..sources.len() {
            if used_src[source_index] {
                continue;
            }
            let base = basename(&sources[source_index]).to_vec();
            let Some(Some(src_index)) = source_basenames.get(&base) else {
                continue;
            };
            if *src_index != source_index {
                continue;
            }
            let Some(Some(dest_index)) = dest_basenames.get(&base) else {
                continue;
            };
            if matched_dest[*dest_index].is_some() {
                continue;
            }
            let Some(old_file) = old.get(&sources[source_index]) else {
                continue;
            };
            let Some(new_file) = new.get(&destinations[*dest_index]) else {
                continue;
            };
            let score = similarity_from_hashes(
                old_file,
                new_file,
                &source_hashes[source_index],
                &destination_hashes[*dest_index],
            );
            if score < min_basename_score {
                continue;
            }
            matched_dest[*dest_index] = Some((source_index, score));
            used_src[source_index] = true;
        }
    }

    // Inexact matching keeps up to four candidates per destination and then
    // greedily assigns pairs from the globally best score down.
    let remaining_destinations: Vec<usize> = (0..destinations.len())
        .filter(|index| matched_dest[*index].is_none())
        .collect();
    let remaining_sources: Vec<usize> = (0..sources.len())
        .filter(|index| copy_mode || !used_src[*index])
        .collect();
    let limit = options.rename_limit;
    let limited = limit > 0
        && remaining_destinations
            .len()
            .saturating_mul(remaining_sources.len())
            > limit.saturating_mul(limit);
    if !limited && !remaining_destinations.is_empty() && !remaining_sources.is_empty() {
        let threshold = if copy_mode {
            copy_threshold
        } else {
            rename_threshold
        };
        let mut candidates: Vec<Candidate> = Vec::new();
        for &dest_index in &remaining_destinations {
            let Some(new_file) = new.get(&destinations[dest_index]) else {
                continue;
            };
            let mut best: Vec<Candidate> = Vec::with_capacity(4);
            for &source_index in &remaining_sources {
                let Some(old_file) = old.get(&sources[source_index]) else {
                    continue;
                };
                if !modes_compatible(old_file.mode, new_file.mode) {
                    continue;
                }
                if rename_size_rejected(old_file.data.len(), new_file.data.len(), threshold) {
                    continue;
                }
                let score = similarity_from_hashes(
                    old_file,
                    new_file,
                    &source_hashes[source_index],
                    &destination_hashes[dest_index],
                );
                if score < threshold {
                    continue;
                }
                let candidate = Candidate {
                    source: source_index,
                    destination: dest_index,
                    score,
                    name_score: basename(&sources[source_index])
                        == basename(&destinations[dest_index]),
                };
                if best.len() < 4 {
                    best.push(candidate);
                } else if let Some((worst_index, worst)) = best
                    .iter()
                    .enumerate()
                    .min_by(|(_, left), (_, right)| compare_candidate(left, right))
                    && compare_candidate(&candidate, worst) == std::cmp::Ordering::Greater
                {
                    best[worst_index] = candidate;
                }
            }
            candidates.extend(best);
        }
        candidates.sort_by(|left, right| compare_candidate(right, left));
        for candidate in candidates {
            if matched_dest[candidate.destination].is_some() {
                continue;
            }
            if !copy_mode && used_src[candidate.source] {
                continue;
            }
            matched_dest[candidate.destination] = Some((candidate.source, candidate.score));
            if !copy_mode {
                used_src[candidate.source] = true;
            }
        }
    }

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

struct Candidate {
    source: usize,
    destination: usize,
    score: u32,
    name_score: bool,
}

fn compare_candidate(left: &Candidate, right: &Candidate) -> std::cmp::Ordering {
    left.score
        .cmp(&right.score)
        .then_with(|| left.name_score.cmp(&right.name_score))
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

fn rename_size_rejected(old_len: usize, new_len: usize, threshold: u32) -> bool {
    let max_size = old_len.max(new_len) as u64;
    let delta = old_len.abs_diff(new_len) as u64;
    max_size * u64::from(100 - threshold) < delta * 100
}

fn similarity_from_hashes(
    old: &SideFile,
    new: &SideFile,
    source: &BTreeMap<u32, u32>,
    destination: &BTreeMap<u32, u32>,
) -> u32 {
    let mut copied = 0_u64;
    for (hash, source_count) in source {
        if let Some(destination_count) = destination.get(hash) {
            copied += u64::from((*source_count).min(*destination_count));
        }
    }
    let max_size = old.data.len().max(new.data.len()) as u64;
    if max_size == 0 {
        return 100;
    }
    u32::try_from(copied * 100 / max_size)
        .unwrap_or(100)
        .min(100)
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
        DiffFormat::NameOnly => append_name_only(&mut out, patches, options.quote_path),
        DiffFormat::NameStatus => append_name_status(&mut out, patches, options.quote_path),
        DiffFormat::Numstat => append_numstat(&mut out, patches, options.quote_path),
        DiffFormat::Raw => append_raw(&mut out, patches, options),
        DiffFormat::Patch => {}
    }
    if options.format != DiffFormat::Patch {
        let names_win = matches!(
            options.format,
            DiffFormat::NameOnly | DiffFormat::NameStatus
        );
        if options.stat && !names_win {
            out.extend_from_slice(&render_stat(
                patches,
                options.stat_width,
                options.palette.as_ref(),
                options.quote_path,
            ));
        }
        if options.shortstat && !names_win {
            append_shortstat(&mut out, patches);
        }
        if options.summary && !names_win {
            append_summary(&mut out, patches, options.quote_path);
        }
        return Ok(out);
    }
    if options.stat {
        out.extend_from_slice(&render_stat(
            patches,
            options.stat_width,
            options.palette.as_ref(),
            options.quote_path,
        ));
    }
    if options.shortstat {
        append_shortstat(&mut out, patches);
    }
    if options.summary {
        append_summary(&mut out, patches, options.quote_path);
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

pub(crate) fn render_unified(patches: &[PreparedPatch<'_>], options: &RenderOptions) -> Vec<u8> {
    let palette = options.palette.as_ref();
    let mut out = Vec::new();
    for patch in patches {
        if let Some(log) = &patch.submodule_log {
            out.extend_from_slice(log);
            continue;
        }
        if let Some((deleted, added)) = &patch.type_change {
            if append_patch_header_sides(
                &mut out,
                &patch.old_path,
                &patch.new_path,
                patch.old,
                None,
                None,
                palette,
                options.quote_path,
            ) {
                if side_is_binary(patch.old) {
                    append_binary_files_line(
                        &mut out,
                        &patch.old_path,
                        &patch.new_path,
                        true,
                        false,
                        options.quote_path,
                    );
                } else {
                    append_file_labels_sides(
                        &mut out,
                        &patch.old_path,
                        &patch.new_path,
                        true,
                        false,
                        palette,
                        options.quote_path,
                    );
                    append_line_hunks(&mut out, deleted, palette);
                }
            }
            append_patch_header_sides(
                &mut out,
                &patch.old_path,
                &patch.new_path,
                None,
                patch.new,
                None,
                palette,
                options.quote_path,
            );
            if side_is_binary(patch.new) {
                append_binary_files_line(
                    &mut out,
                    &patch.old_path,
                    &patch.new_path,
                    false,
                    true,
                    options.quote_path,
                );
            } else {
                append_file_labels_sides(
                    &mut out,
                    &patch.old_path,
                    &patch.new_path,
                    false,
                    true,
                    palette,
                    options.quote_path,
                );
                append_line_hunks(&mut out, added, palette);
            }
            continue;
        }
        if !append_patch_header(&mut out, patch, palette, options.quote_path) {
            continue;
        }
        let content_changed = match (patch.old, patch.new) {
            (Some(old), Some(new)) => old.oid != new.oid,
            _ => true,
        };
        if patch.binary && content_changed {
            append_binary_files_line(
                &mut out,
                &patch.old_path,
                &patch.new_path,
                patch.old.is_some(),
                patch.new.is_some(),
                options.quote_path,
            );
            continue;
        }
        if patch.hunks.is_empty() {
            continue;
        }
        append_file_labels(&mut out, patch, palette, options.quote_path);
        append_line_hunks(&mut out, &patch.hunks, palette);
    }
    out
}

fn push_meta_line(out: &mut Vec<u8>, palette: Option<&crate::color::Palette>, line: &[u8]) {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    if let Some(palette) = palette {
        crate::color::Palette::paint(out, &palette.diff_meta, line);
    } else {
        out.extend_from_slice(line);
    }
    out.push(b'\n');
}

fn append_patch_header(
    out: &mut Vec<u8>,
    patch: &PreparedPatch<'_>,
    palette: Option<&crate::color::Palette>,
    quote_path: bool,
) -> bool {
    append_patch_header_sides(
        out,
        &patch.old_path,
        &patch.new_path,
        patch.old,
        patch.new,
        patch.rewrite,
        palette,
        quote_path,
    )
}

#[allow(clippy::too_many_arguments)]
fn append_patch_header_sides(
    out: &mut Vec<u8>,
    old_path: &BString,
    new_path: &BString,
    old_file: Option<&SideFile>,
    new_file: Option<&SideFile>,
    rewrite: Option<RewriteInfo>,
    palette: Option<&crate::color::Palette>,
    quote_path: bool,
) -> bool {
    let mut line = Vec::new();
    line.extend_from_slice(b"diff --git ");
    extend_quoted_two(&mut line, quote_path, b"a/", old_path);
    line.push(b' ');
    extend_quoted_two(&mut line, quote_path, b"b/", new_path);
    push_meta_line(out, palette, &line);

    if let Some(rewrite) = rewrite {
        push_meta_line(
            out,
            palette,
            format!("similarity index {}%", rewrite.similarity).as_bytes(),
        );
        line.clear();
        match rewrite.kind {
            RewriteKind::Rename => {
                line.extend_from_slice(b"rename from ");
                line.extend_from_slice(&quote_c_style_with(quote_path, old_path));
                push_meta_line(out, palette, &line);
                line.clear();
                line.extend_from_slice(b"rename to ");
                line.extend_from_slice(&quote_c_style_with(quote_path, new_path));
                push_meta_line(out, palette, &line);
            }
            RewriteKind::Copy => {
                line.extend_from_slice(b"copy from ");
                line.extend_from_slice(&quote_c_style_with(quote_path, old_path));
                push_meta_line(out, palette, &line);
                line.clear();
                line.extend_from_slice(b"copy to ");
                line.extend_from_slice(&quote_c_style_with(quote_path, new_path));
                push_meta_line(out, palette, &line);
            }
        }
    }

    match (old_file, new_file) {
        (None, Some(new)) => {
            line.clear();
            line.extend_from_slice(b"new file mode ");
            extend_mode(&mut line, new.mode);
            push_meta_line(out, palette, &line);
            line.clear();
            extend_index_line(&mut line, None, Some(new), None);
            push_meta_line(out, palette, &line);
        }
        (Some(old), None) => {
            line.clear();
            line.extend_from_slice(b"deleted file mode ");
            extend_mode(&mut line, old.mode);
            push_meta_line(out, palette, &line);
            line.clear();
            extend_index_line(&mut line, Some(old), None, None);
            push_meta_line(out, palette, &line);
        }
        (Some(old), Some(new)) => {
            if old.mode != new.mode {
                line.clear();
                line.extend_from_slice(b"old mode ");
                extend_mode(&mut line, old.mode);
                push_meta_line(out, palette, &line);
                line.clear();
                line.extend_from_slice(b"new mode ");
                extend_mode(&mut line, new.mode);
                push_meta_line(out, palette, &line);
            }
            let suffix = (old.mode == new.mode).then_some(new.mode);
            if old.oid != new.oid {
                line.clear();
                extend_index_line(&mut line, Some(old), Some(new), suffix);
                push_meta_line(out, palette, &line);
            }
        }
        (None, None) => return false,
    }
    true
}

fn append_file_labels(
    out: &mut Vec<u8>,
    patch: &PreparedPatch<'_>,
    palette: Option<&crate::color::Palette>,
    quote_path: bool,
) {
    append_file_labels_sides(
        out,
        &patch.old_path,
        &patch.new_path,
        patch.old.is_some(),
        patch.new.is_some(),
        palette,
        quote_path,
    );
}

fn append_file_labels_sides(
    out: &mut Vec<u8>,
    old_path: &BString,
    new_path: &BString,
    old_present: bool,
    new_present: bool,
    palette: Option<&crate::color::Palette>,
    quote_path: bool,
) {
    let old_label = if old_present {
        quoted_file_label_with(quote_path, b"a/", old_path)
    } else {
        b"/dev/null".to_vec()
    };
    let new_label = if new_present {
        quoted_file_label_with(quote_path, b"b/", new_path)
    } else {
        b"/dev/null".to_vec()
    };
    let mut line = Vec::new();
    line.extend_from_slice(b"--- ");
    line.extend_from_slice(&old_label);
    push_meta_line(out, palette, &line);
    line.clear();
    line.extend_from_slice(b"+++ ");
    line.extend_from_slice(&new_label);
    push_meta_line(out, palette, &line);
}

fn append_binary_files_line(
    out: &mut Vec<u8>,
    old_path: &BString,
    new_path: &BString,
    old_present: bool,
    new_present: bool,
    quote_path: bool,
) {
    let old_label = if old_present {
        quoted_two_with(quote_path, b"a/", old_path)
    } else {
        b"/dev/null".to_vec()
    };
    let new_label = if new_present {
        quoted_two_with(quote_path, b"b/", new_path)
    } else {
        b"/dev/null".to_vec()
    };
    out.extend_from_slice(b"Binary files ");
    out.extend_from_slice(&old_label);
    out.extend_from_slice(b" and ");
    out.extend_from_slice(&new_label);
    out.extend_from_slice(b" differ\n");
}

fn append_hunk_header(out: &mut Vec<u8>, hunk: &LineHunk, palette: Option<&crate::color::Palette>) {
    let mut line = Vec::new();
    line.extend_from_slice(b"@@ -");
    line.extend_from_slice(hunk_range(hunk.before_start, hunk.before_len).as_bytes());
    line.extend_from_slice(b" +");
    line.extend_from_slice(hunk_range(hunk.after_start, hunk.after_len).as_bytes());
    line.extend_from_slice(b" @@");
    if let Some(palette) = palette {
        crate::color::Palette::paint(out, &palette.diff_frag, &line);
        if let Some(function) = &hunk.function {
            // Git colors the separating blank with the context slot, so even an empty context
            // color leaves a reset before the function text.
            crate::color::Palette::paint(out, &palette.diff_context, b" ");
            crate::color::Palette::paint(out, &palette.diff_func, function);
        }
        out.push(b'\n');
    } else {
        if let Some(function) = &hunk.function {
            line.push(b' ');
            line.extend_from_slice(function);
        }
        out.extend_from_slice(&line);
        out.push(b'\n');
    }
}

fn append_line_hunks(
    out: &mut Vec<u8>,
    hunks: &[LineHunk],
    palette: Option<&crate::color::Palette>,
) {
    for hunk in hunks {
        append_hunk_header(out, hunk, palette);
        for (kind, content) in &hunk.lines {
            let had_newline = content.ends_with(b"\n");
            let text = content.strip_suffix(b"\n").unwrap_or(content);
            match (palette, kind) {
                (Some(palette), DiffLineKind::Add) => {
                    crate::color::Palette::paint(out, &palette.diff_new, b"+");
                    append_added_content(out, text, palette);
                    out.push(b'\n');
                }
                (Some(palette), DiffLineKind::Remove) => {
                    let mut line = vec![b'-'];
                    line.extend_from_slice(text);
                    crate::color::Palette::paint(out, &palette.diff_old, &line);
                    out.push(b'\n');
                }
                (Some(palette), DiffLineKind::Context) => {
                    let mut line = vec![b' '];
                    line.extend_from_slice(text);
                    crate::color::Palette::paint(out, &palette.diff_context, &line);
                    out.push(b'\n');
                }
                (None, _) => {
                    out.push(match kind {
                        DiffLineKind::Context => b' ',
                        DiffLineKind::Add => b'+',
                        DiffLineKind::Remove => b'-',
                    });
                    out.extend_from_slice(content);
                    append_missing_newline(out, content);
                    continue;
                }
            }
            if !had_newline {
                let palette = palette.expect("colored branch is selected");
                crate::color::Palette::paint(
                    out,
                    &palette.diff_context,
                    b"\\ No newline at end of file",
                );
                out.push(b'\n');
            }
        }
    }
}

fn append_added_content(out: &mut Vec<u8>, content: &[u8], palette: &crate::color::Palette) {
    // Git leaves the indentation through the last leading tab uncolored; leading
    // spaces alone stay in the colored middle segment.
    let mut written = 0;
    for (index, byte) in content.iter().enumerate() {
        match byte {
            b' ' => {}
            b'\t' => written = index + 1,
            _ => break,
        }
    }
    if written > 0 {
        out.extend_from_slice(&content[..written]);
    }
    let rest = &content[written..];
    let mut end = rest.len();
    while end > 0 && matches!(rest[end - 1], b' ' | b'\t') {
        end -= 1;
    }
    for (color, text) in [
        (&palette.diff_new, &rest[..end]),
        (&palette.diff_whitespace, &rest[end..]),
    ] {
        if !text.is_empty() {
            crate::color::Palette::paint(out, color, text);
        }
    }
}

fn append_missing_newline(out: &mut Vec<u8>, content: &[u8]) {
    if !content.ends_with(b"\n") {
        out.push(b'\n');
        out.extend_from_slice(b"\\ No newline at end of file\n");
    }
}

fn append_name_only(out: &mut Vec<u8>, patches: &[PreparedPatch<'_>], quote_path: bool) {
    for patch in patches {
        out.extend_from_slice(&quote_c_style_with(quote_path, &patch.path));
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

fn append_name_status(out: &mut Vec<u8>, patches: &[PreparedPatch<'_>], quote_path: bool) {
    for patch in patches {
        out.extend_from_slice(&status_code(patch));
        out.push(b'\t');
        if patch.rewrite.is_some() {
            out.extend_from_slice(&quote_c_style_with(quote_path, &patch.old_path));
            out.push(b'\t');
            out.extend_from_slice(&quote_c_style_with(quote_path, &patch.new_path));
        } else {
            out.extend_from_slice(&quote_c_style_with(quote_path, &patch.path));
        }
        out.push(b'\n');
    }
}

fn numstat_label(patch: &PreparedPatch<'_>, quote_path: bool) -> Vec<u8> {
    if patch.rewrite.is_some() {
        rename_label(&patch.old_path, &patch.new_path, quote_path)
    } else {
        quote_c_style_with(quote_path, &patch.path)
    }
}

fn append_numstat(out: &mut Vec<u8>, patches: &[PreparedPatch<'_>], quote_path: bool) {
    for patch in patches {
        if patch.binary {
            out.extend_from_slice(b"-\t-\t");
        } else {
            out.extend_from_slice(format!("{}\t{}\t", patch.added, patch.deleted).as_bytes());
        }
        out.extend_from_slice(&numstat_label(patch, quote_path));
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
            out.extend_from_slice(&quote_c_style_with(options.quote_path, &patch.old_path));
            out.push(b'\t');
            out.extend_from_slice(&quote_c_style_with(options.quote_path, &patch.new_path));
        } else {
            out.extend_from_slice(&quote_c_style_with(options.quote_path, &patch.path));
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

fn append_summary(out: &mut Vec<u8>, patches: &[PreparedPatch<'_>], quote_path: bool) {
    for patch in patches {
        if let Some(rewrite) = patch.rewrite {
            out.push(b' ');
            out.extend_from_slice(match rewrite.kind {
                RewriteKind::Rename => b"rename ",
                RewriteKind::Copy => b"copy ",
            });
            out.extend_from_slice(&quote_c_style_with(quote_path, &patch.old_path));
            out.extend_from_slice(b" => ");
            out.extend_from_slice(&quote_c_style_with(quote_path, &patch.new_path));
            out.extend_from_slice(format!(" ({}%)\n", rewrite.similarity).as_bytes());
        } else {
            match (patch.old, patch.new) {
                (None, Some(new)) => {
                    out.extend_from_slice(b" create mode ");
                    extend_mode(out, new.mode);
                    out.push(b' ');
                    out.extend_from_slice(&quote_c_style_with(quote_path, &patch.path));
                    out.push(b'\n');
                }
                (Some(old), None) => {
                    out.extend_from_slice(b" delete mode ");
                    extend_mode(out, old.mode);
                    out.push(b' ');
                    out.extend_from_slice(&quote_c_style_with(quote_path, &patch.path));
                    out.push(b'\n');
                }
                (Some(old), Some(new)) if old.mode != new.mode => {
                    out.extend_from_slice(b" mode change ");
                    extend_mode(out, old.mode);
                    out.extend_from_slice(b" => ");
                    extend_mode(out, new.mode);
                    out.push(b' ');
                    out.extend_from_slice(&quote_c_style_with(quote_path, &patch.path));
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

#[allow(clippy::too_many_lines)]
fn render_word_patch(patches: &[PreparedPatch<'_>], options: &RenderOptions) -> Result<Vec<u8>> {
    let regex = match options.word_diff_regex.as_deref() {
        Some(pattern) => Some(Regex::new(pattern).map_err(|error| {
            Error::UnsupportedRepository(format!("invalid --word-diff-regex {pattern:?}: {error}"))
        })?),
        None => None,
    };
    let palette = options.palette.as_ref();
    let mut out = Vec::new();
    for patch in patches {
        if let Some(log) = &patch.submodule_log {
            out.extend_from_slice(log);
            continue;
        }
        if let Some((deleted, added)) = &patch.type_change {
            if append_patch_header_sides(
                &mut out,
                &patch.old_path,
                &patch.new_path,
                patch.old,
                None,
                None,
                palette,
                options.quote_path,
            ) {
                if side_is_binary(patch.old) {
                    append_binary_files_line(
                        &mut out,
                        &patch.old_path,
                        &patch.new_path,
                        true,
                        false,
                        options.quote_path,
                    );
                } else {
                    append_file_labels_sides(
                        &mut out,
                        &patch.old_path,
                        &patch.new_path,
                        true,
                        false,
                        palette,
                        options.quote_path,
                    );
                    append_word_hunks(&mut out, deleted, regex.as_ref(), options);
                }
            }
            append_patch_header_sides(
                &mut out,
                &patch.old_path,
                &patch.new_path,
                None,
                patch.new,
                None,
                palette,
                options.quote_path,
            );
            if side_is_binary(patch.new) {
                append_binary_files_line(
                    &mut out,
                    &patch.old_path,
                    &patch.new_path,
                    false,
                    true,
                    options.quote_path,
                );
            } else {
                append_file_labels_sides(
                    &mut out,
                    &patch.old_path,
                    &patch.new_path,
                    false,
                    true,
                    palette,
                    options.quote_path,
                );
                append_word_hunks(&mut out, added, regex.as_ref(), options);
            }
            continue;
        }
        if !append_patch_header(&mut out, patch, palette, options.quote_path) {
            continue;
        }
        let content_changed = match (patch.old, patch.new) {
            (Some(old), Some(new)) => old.oid != new.oid,
            _ => true,
        };
        if patch.binary && content_changed {
            append_binary_files_line(
                &mut out,
                &patch.old_path,
                &patch.new_path,
                patch.old.is_some(),
                patch.new.is_some(),
                options.quote_path,
            );
            continue;
        }
        if patch.hunks.is_empty() {
            continue;
        }
        append_file_labels(&mut out, patch, palette, options.quote_path);
        append_word_hunks(&mut out, &patch.hunks, regex.as_ref(), options);
    }
    Ok(out)
}

fn append_word_hunks(
    out: &mut Vec<u8>,
    hunks: &[LineHunk],
    regex: Option<&Regex>,
    options: &RenderOptions,
) {
    let palette = options.palette.as_ref();
    for hunk in hunks {
        append_hunk_header(out, hunk, palette);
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
        let segments = word_diff_segments(&old_text, &new_text, regex);
        match options.word_diff {
            WordDiffMode::Plain => render_word_plain(out, &segments),
            WordDiffMode::Porcelain => render_word_porcelain(out, &segments),
            WordDiffMode::Color => render_word_color(out, &segments, palette),
            WordDiffMode::None => {}
        }
        if !out.ends_with(b"\n") {
            out.push(b'\n');
        }
    }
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

fn render_word_color(
    out: &mut Vec<u8>,
    segments: &[WordSeg],
    palette: Option<&crate::color::Palette>,
) {
    let mut line_colored = false;
    for segment in segments {
        match (segment.kind, palette) {
            (WordSegKind::Context | WordSegKind::Remove | WordSegKind::Add, None) => {
                out.extend_from_slice(&segment.text);
            }
            (WordSegKind::Context, Some(_)) => {
                append_context_text(out, &segment.text, &mut line_colored);
            }
            (WordSegKind::Remove, Some(palette)) => {
                append_marked(out, &segment.text, &palette.diff_old, crate::color::RESET);
                line_colored = !segment.text.ends_with(b"\n");
            }
            (WordSegKind::Add, Some(palette)) => {
                append_marked(out, &segment.text, &palette.diff_new, crate::color::RESET);
                line_colored = !segment.text.ends_with(b"\n");
            }
        }
    }
}

fn append_context_text(out: &mut Vec<u8>, text: &[u8], line_colored: &mut bool) {
    let mut line_has_content = !out.is_empty() && !out.ends_with(b"\n");
    for &byte in text {
        if byte == b'\n' {
            if !*line_colored && line_has_content && !out.ends_with(crate::color::RESET) {
                out.extend_from_slice(crate::color::RESET);
            }
            *line_colored = false;
            line_has_content = false;
        } else {
            line_has_content = true;
        }
        out.push(byte);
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
    quoted_two_with(true, prefix, path)
}

fn quoted_two_with(quote_path: bool, prefix: &[u8], path: &[u8]) -> Vec<u8> {
    let mut combined = Vec::with_capacity(prefix.len() + path.len());
    combined.extend_from_slice(prefix);
    combined.extend_from_slice(path);
    quote_c_style_with(quote_path, &combined)
}

fn extend_quoted_two(out: &mut Vec<u8>, quote_path: bool, prefix: &[u8], path: &[u8]) {
    out.extend_from_slice(&quoted_two_with(quote_path, prefix, path));
}

pub(crate) fn quoted_file_label(prefix: &[u8], path: &[u8]) -> Vec<u8> {
    quoted_file_label_with(true, prefix, path)
}

fn quoted_file_label_with(quote_path: bool, prefix: &[u8], path: &[u8]) -> Vec<u8> {
    let mut out = quoted_two_with(quote_path, prefix, path);
    if out.contains(&b' ') {
        out.push(b'\t');
    }
    out
}

fn needs_quote_with(quote_path: bool, bytes: &[u8]) -> bool {
    bytes.iter().any(|&byte| {
        byte < 0x20 || byte == 0x7f || byte == b'"' || byte == b'\\' || (quote_path && byte >= 0x80)
    })
}

fn quote_c_style(bytes: &[u8]) -> Vec<u8> {
    quote_c_style_with(true, bytes)
}

fn quote_c_style_with(quote_path: bool, bytes: &[u8]) -> Vec<u8> {
    if !needs_quote_with(quote_path, bytes) {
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
            0x80..=0xff if !quote_path => out.push(byte),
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

fn stat_label(patch: &PreparedPatch<'_>, quote_path: bool) -> Vec<u8> {
    if patch.rewrite.is_some() {
        rename_label(&patch.old_path, &patch.new_path, quote_path)
    } else {
        quote_c_style_with(quote_path, patch.path.as_slice())
    }
}

/// Git's `pprint_rename`: share the common directory prefix and file suffix.
#[allow(clippy::cast_possible_wrap, clippy::cast_sign_loss)]
fn rename_label(old: &[u8], new: &[u8], quote_path: bool) -> Vec<u8> {
    if needs_quote_with(quote_path, old) || needs_quote_with(quote_path, new) {
        let mut out = quote_c_style_with(quote_path, old);
        out.extend_from_slice(b" => ");
        out.extend_from_slice(&quote_c_style_with(quote_path, new));
        return out;
    }
    let len_a = old.len();
    let len_b = new.len();
    let mut prefix = 0_usize;
    let mut index = 0_usize;
    while index < len_a && index < len_b && old[index] == new[index] {
        if old[index] == b'/' {
            prefix = index + 1;
        }
        index += 1;
    }
    let adjust = usize::from(prefix > 0);
    let mut old_index = len_a as isize;
    let mut new_index = len_b as isize;
    let mut suffix = 0_usize;
    loop {
        let limit = prefix as isize - adjust as isize;
        if limit > old_index || limit > new_index {
            break;
        }
        let old_byte = if old_index >= 0 && (old_index as usize) < len_a {
            old[old_index as usize]
        } else {
            0
        };
        let new_byte = if new_index >= 0 && (new_index as usize) < len_b {
            new[new_index as usize]
        } else {
            0
        };
        if old_byte != new_byte {
            break;
        }
        if old_byte == b'/' {
            suffix = len_a - old_index as usize;
        }
        old_index -= 1;
        new_index -= 1;
    }
    let a_mid = len_a.saturating_sub(prefix + suffix);
    let b_mid = len_b.saturating_sub(prefix + suffix);
    let mut out = Vec::new();
    if prefix + suffix > 0 {
        out.extend_from_slice(&old[..prefix]);
        out.push(b'{');
    }
    out.extend_from_slice(&old[prefix..prefix + a_mid]);
    out.extend_from_slice(b" => ");
    out.extend_from_slice(&new[prefix..prefix + b_mid]);
    if prefix + suffix > 0 {
        out.push(b'}');
        out.extend_from_slice(&old[len_a - suffix..]);
    }
    out
}

/// One rendered `--stat` line: a normal patch, an unmerged marker, or a conflict's secondary
/// `stage 2 -> worktree` change.
#[derive(Debug)]
pub(crate) enum StatLine<'a> {
    Patch(&'a PreparedPatch<'a>),
    Unmerged,
    Count { added: u32, deleted: u32 },
}

#[allow(clippy::cast_possible_wrap)]
fn stat_layout(lines: &[(Vec<u8>, StatLine<'_>)], width: usize) -> StatLayout {
    let mut max_change = 0_usize;
    let mut bin_width = 0_usize;
    let mut number_width = 0_usize;
    let mut names = Vec::with_capacity(lines.len());
    for (name, line) in lines {
        names.push(name.clone());
        match line {
            StatLine::Patch(patch) if patch.binary => {
                let deleted = patch.old.map_or(0, |file| file.data.len());
                let added = patch.new.map_or(0, |file| file.data.len());
                bin_width = bin_width.max(14 + decimal_width(deleted) + decimal_width(added));
                number_width = number_width.max(3);
            }
            StatLine::Patch(patch) => {
                max_change = max_change.max(patch.added as usize + patch.deleted as usize);
            }
            StatLine::Count { added, deleted } => {
                max_change = max_change.max(*added as usize + *deleted as usize);
            }
            StatLine::Unmerged => {}
        }
    }
    number_width = number_width.max(decimal_width(max_change));

    let mut graph_width = if max_change + 4 > bin_width {
        max_change
    } else {
        bin_width - 4
    };
    let width = if width == 0 { 80 } else { width };
    let width = width.max(16 + 6 + number_width);
    let mut name_width = names.iter().map(Vec::len).max().unwrap_or(0);
    let total = name_width
        .saturating_add(number_width)
        .saturating_add(6)
        .saturating_add(graph_width);
    if total > width {
        let three_eighths = width * 3 / 8;
        let cap = three_eighths as isize - (number_width as isize + 6);
        if (graph_width as isize) > cap {
            graph_width = usize::try_from(cap.max(6)).unwrap_or(6);
        }
        let remaining = width.saturating_sub(number_width + 6 + graph_width);
        if name_width > remaining {
            name_width = remaining;
        } else {
            graph_width = width - number_width - 6 - name_width;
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
    line: &StatLine<'_>,
    name: &[u8],
    widths: &StatWidths,
    palette: Option<&crate::color::Palette>,
) -> Option<(usize, usize)> {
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

    let (added, deleted, binary, old_size, new_size) = match line {
        StatLine::Unmerged => {
            out.extend_from_slice(b"Unmerged\n");
            return None;
        }
        StatLine::Patch(patch) => (
            patch.added as usize,
            patch.deleted as usize,
            patch.binary,
            patch.old.map_or(0, |file| file.data.len()),
            patch.new.map_or(0, |file| file.data.len()),
        ),
        StatLine::Count { added, deleted } => (*added as usize, *deleted as usize, false, 0, 0),
    };

    if binary {
        out.extend(std::iter::repeat_n(b' ', widths.number.saturating_sub(3)));
        out.extend_from_slice(b"Bin");
        out.extend_from_slice(format!(" {old_size} -> {new_size} bytes\n").as_bytes());
        return Some((0, 0));
    }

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
    if let Some(palette) = palette {
        if plus != 0 {
            crate::color::Palette::paint(out, &palette.diff_new, &vec![b'+'; plus]);
        }
        if minus != 0 {
            crate::color::Palette::paint(out, &palette.diff_old, &vec![b'-'; minus]);
        }
    } else {
        out.extend(std::iter::repeat_n(b'+', plus));
        out.extend(std::iter::repeat_n(b'-', minus));
    }
    out.push(b'\n');
    Some((added, deleted))
}

pub(crate) fn render_stat(
    patches: &[PreparedPatch<'_>],
    width: usize,
    palette: Option<&crate::color::Palette>,
    quote_path: bool,
) -> Vec<u8> {
    let lines: Vec<(Vec<u8>, StatLine<'_>)> = patches
        .iter()
        .map(|patch| (stat_label(patch, quote_path), StatLine::Patch(patch)))
        .collect();
    render_stat_lines(&lines, width, palette)
}

pub(crate) fn render_stat_lines(
    lines: &[(Vec<u8>, StatLine<'_>)],
    width: usize,
    palette: Option<&crate::color::Palette>,
) -> Vec<u8> {
    if lines.is_empty() {
        return Vec::new();
    }
    let layout = stat_layout(lines, width);
    let mut out = Vec::new();
    let mut total_added = 0_usize;
    let mut total_deleted = 0_usize;
    let mut files = 0_usize;
    for ((_, line), name) in lines.iter().zip(layout.names.iter()) {
        if let Some((added, deleted)) =
            append_stat_line(&mut out, line, name, &layout.widths, palette)
        {
            total_added += added;
            total_deleted += deleted;
            files += 1;
        }
    }

    let plural = if files == 1 { "" } else { "s" };
    out.extend_from_slice(format!(" {files} file{plural} changed").as_bytes());
    if files == 0 {
        out.push(b'\n');
        return out;
    }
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
