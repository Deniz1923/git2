//! Read-only inspection and diffing of saved recovery views.
//!
//! `git2 show --view` inspects view metadata or streams captured file bytes
//! directly from `.git/git2/cas/`, and `git2 diff --view` compares two views
//! (or a view against live worktree/index/refs) without acquiring the advisory
//! lock, materializing temporary worktrees, or modifying Git state.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use bstr::BString;

use crate::diff::{
    self, DiffAlgorithm, DiffFormat, DiffStatReport, RenderOptions, RewriteMode, Side, SideFile,
    SubmoduleMode, WordDiffMode,
};
use crate::object::{GitOid, ObjectFormat, ObjectKind, hash_object_in};
use crate::oplog::escape_message_bytes;
use crate::paths::CheckedRoot;
use crate::pathspec::{Pathspec, looks_like_pathspec, resolve_literal_args};
use crate::recovery::{
    ContentId, FileKind, FileRecord, MAX_CAS_BYTES, RecoveryStore, SHORT_PREFIX_HEX_LEN, View,
    validate_tag_name,
};
use crate::repository::LocalRepository;
use crate::store::ObjectStore;
use crate::transaction::{RecoveryRepository, escape_path_bytes};
use crate::{Error, Result};

/// Rendering options for `git2 diff --view`.
#[derive(Debug, Clone)]
pub struct ViewRenderOptions<'a> {
    /// Preferred `--stat` width.
    pub stat_width: usize,
    /// Primary output format.
    pub format: DiffFormat,
    /// Emit a unified patch when no other format suppresses it.
    pub patch: bool,
    /// Append `--summary` lines.
    pub summary: bool,
    /// Emit only `--shortstat`.
    pub shortstat: bool,
    /// Number of context lines.
    pub unified: usize,
    /// Rename/copy detection mode.
    pub renames: RewriteMode,
    /// Rename similarity threshold.
    pub rename_threshold: Option<f32>,
    /// Copy similarity threshold.
    pub copy_threshold: Option<f32>,
    /// Word-diff mode.
    pub word_diff: WordDiffMode,
    /// Optional custom word regex.
    pub word_diff_regex: Option<&'a str>,
    /// Line diff algorithm.
    pub algorithm: DiffAlgorithm,
    /// Terminal color palette, or `None` for uncolored output.
    pub palette: Option<&'a crate::color::Palette>,
}

impl Default for ViewRenderOptions<'_> {
    fn default() -> Self {
        Self {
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
            palette: None,
        }
    }
}

/// Options for one read-only view diff.
#[derive(Debug, Clone)]
pub struct ViewDiffOptions<'a> {
    /// The baseline recovery view (`--view <id|prefix>`).
    pub base_view: ContentId,
    /// Optional second recovery view; when `None`, compares against live state.
    pub target_view: Option<ContentId>,
    /// Emit Git's `--stat` summary instead of a unified patch.
    pub stat: bool,
    /// Optional CWD-relative Git pathspec filters.
    pub paths: &'a [OsString],
    /// Rich patch/format options.
    pub render: ViewRenderOptions<'a>,
}

impl ViewDiffOptions<'_> {
    fn render_options(&self) -> RenderOptions {
        RenderOptions {
            stat: self.stat,
            stat_width: self.render.stat_width,
            format: self.render.format,
            patch: self.render.patch,
            summary: self.render.summary,
            shortstat: self.render.shortstat,
            unified: self.render.unified,
            renames: self.render.renames,
            rename_threshold: self.render.rename_threshold,
            copy_threshold: self.render.copy_threshold,
            rename_limit: 1000,
            word_diff: self.render.word_diff,
            word_diff_regex: self.render.word_diff_regex.map(ToOwned::to_owned),
            algorithm: self.render.algorithm,
            submodule: SubmoduleMode::Short,
            worktree_new: false,
            palette: self.render.palette.cloned(),
            quote_path: true,
        }
    }
}

/// Structured file entry inside [`ViewMetadataReport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewFileEntry {
    pub path: BString,
    pub kind: FileKind,
    pub mode: u32,
    pub content: ContentId,
}

/// Structured metadata report for `git2 show --view <ref> --json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewMetadataReport {
    pub view_id: ContentId,
    pub object_format: ObjectFormat,
    pub head: BString,
    pub index: Option<ContentId>,
    pub refs: Vec<(BString, BString)>,
    pub files: Vec<ViewFileEntry>,
    pub retained_objects_count: usize,
    pub shallow_oids: Vec<GitOid>,
    pub tags: Vec<String>,
}

/// Structured file payload report for `git2 show --view <ref> <path> --json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewPathReport {
    pub view_id: ContentId,
    pub path: BString,
    pub kind: FileKind,
    pub mode: u32,
    pub content_id: ContentId,
    pub content: Vec<u8>,
}

/// Changed reference entry inside [`ViewDiffStatReport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewRefChange {
    pub name: BString,
    pub old: Option<BString>,
    pub new: Option<BString>,
}

/// Structured diffstat + metadata summary for `git2 diff --view ... --stat --json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewDiffStatReport {
    pub base_view: ContentId,
    pub target_view: Option<ContentId>,
    pub head_change: Option<(BString, BString)>,
    pub index_change: Option<(Option<ContentId>, Option<ContentId>)>,
    pub ref_changes: Vec<ViewRefChange>,
    pub diff_stat: DiffStatReport,
}

/// Resolve a checkpoint tag or full/abbreviated (8–64 hex) view identifier against `store`.
///
/// # Errors
///
/// Returns an error if the identifier is malformed, unknown, or matches multiple views.
pub fn resolve_view_id(store: &RecoveryStore, raw: &str) -> Result<ContentId> {
    store.resolve_view_ref(raw)
}

/// Inspect structured metadata for one recovery view without acquiring `.git/git2/lock`.
///
/// # Errors
///
/// Returns an error if `view_id` or stored checkpoint tags are absent or corrupt.
pub fn inspect_view_metadata(
    store: &RecoveryStore,
    view_id: ContentId,
) -> Result<ViewMetadataReport> {
    let view = store.read_view(view_id)?;
    let tags = store
        .list_tags()?
        .into_iter()
        .filter(|(_, id)| *id == view_id)
        .map(|(name, _)| name)
        .collect();
    let files = view
        .files
        .iter()
        .map(|file| ViewFileEntry {
            path: file.path.clone(),
            kind: file.kind,
            mode: file_kind_mode(file.kind),
            content: file.content,
        })
        .collect();
    Ok(ViewMetadataReport {
        view_id,
        object_format: view.object_format,
        head: view.head,
        index: view.index,
        refs: view.refs,
        files,
        retained_objects_count: view.retained_objects.len(),
        shallow_oids: view.shallow_oids,
        tags,
    })
}

/// Read one path's verified bytes and metadata from `view_id` for structured output.
///
/// # Errors
///
/// Returns an error if `raw_path` escapes the worktree, is absent or a directory, or if CAS
/// decompression/digest verification fails.
pub fn inspect_view_path(
    store: &RecoveryStore,
    workdir: &Path,
    cwd: &Path,
    view_id: ContentId,
    raw_path: &OsStr,
) -> Result<ViewPathReport> {
    let normalized = resolve_literal_args(workdir, cwd, &[raw_path.to_os_string()])?;
    let target = normalized
        .into_iter()
        .next()
        .ok_or_else(|| Error::UnsupportedRepository("missing path".to_owned()))?;
    if target.is_empty() {
        return Err(Error::UnsupportedRepository(format!(
            "path . is a directory in view {view_id}, not a file"
        )));
    }
    let view = store.read_view(view_id)?;
    if let Some(file) = view.files.iter().find(|entry| entry.path == target) {
        let content = store.read_content_bounded(file.content, MAX_CAS_BYTES)?;
        return Ok(ViewPathReport {
            view_id,
            path: file.path.clone(),
            kind: file.kind,
            mode: file_kind_mode(file.kind),
            content_id: file.content,
            content,
        });
    }
    if view
        .files
        .iter()
        .any(|entry| has_dir_prefix(entry.path.as_slice(), target.as_slice()))
    {
        return Err(Error::UnsupportedRepository(format!(
            "path {} is a directory in view {view_id}, not a file",
            escape_path_bytes(target.as_slice())
        )));
    }
    Err(Error::UnsupportedRepository(format!(
        "path {} does not exist in view {view_id}",
        escape_path_bytes(target.as_slice())
    )))
}

/// Open a read-only `RecoveryStore` bound to the repository's object format when discoverable.
#[must_use]
pub fn bound_store(recovery: &RecoveryRepository) -> RecoveryStore {
    let store = recovery.store().clone();
    let format = match ObjectStore::open(recovery.git_dir()) {
        Ok(objects) => Some(objects.object_format()),
        Err(_) => recovery.object_format().ok(),
    };
    match format {
        Some(fmt) => store.with_format(fmt),
        None => store,
    }
}

/// Render human-readable metadata for one recovery view (`HEAD`, index, refs, files, retained objects).
///
/// # Errors
///
/// Returns an error if `view_id` is absent, corrupt, or fails format validation.
pub fn show_view_metadata(store: &RecoveryStore, view_id: ContentId) -> Result<Vec<u8>> {
    let view = store.read_view(view_id)?;
    let mut out = String::new();
    let _ = writeln!(out, "view {view_id}");
    let _ = writeln!(out, "format: {}", view.object_format);
    let _ = writeln!(
        out,
        "HEAD: {}",
        escape_single_line(
            view.head
                .as_slice()
                .strip_suffix(b"\n")
                .unwrap_or(view.head.as_slice())
        )
    );
    match view.index {
        Some(id) => {
            let _ = writeln!(out, "index: {id}");
        }
        None => {
            let _ = writeln!(out, "index: none");
        }
    }
    let _ = writeln!(out, "refs ({}):", view.refs.len());
    for (name, value) in &view.refs {
        let _ = writeln!(
            out,
            "  {} {}",
            escape_path_bytes(name.as_slice()),
            format_ref_value(value.as_slice())
        );
    }
    let _ = writeln!(out, "files ({}):", view.files.len());
    for file in &view.files {
        let hex = file.content.to_hex();
        let _ = writeln!(
            out,
            "  {:06o} {} {}",
            file_kind_mode(file.kind),
            &hex[..SHORT_PREFIX_HEX_LEN],
            escape_path_bytes(file.path.as_slice())
        );
    }
    let _ = writeln!(out, "retained objects: {}", view.retained_objects.len());
    if !view.shallow_oids.is_empty() {
        let _ = writeln!(out, "shallow grafts ({}):", view.shallow_oids.len());
        for oid in &view.shallow_oids {
            let _ = writeln!(out, "  {oid}");
        }
    }
    if !view.conflict_pseudo.is_empty() {
        let _ = writeln!(
            out,
            "conflict pseudo-files ({}):",
            view.conflict_pseudo.len()
        );
        for (path, content) in &view.conflict_pseudo {
            let hex = content.to_hex();
            let _ = writeln!(
                out,
                "  {} {}",
                &hex[..SHORT_PREFIX_HEX_LEN],
                escape_path_bytes(path.as_slice())
            );
        }
    }
    Ok(out.into_bytes())
}

/// Stream the verified captured bytes of `raw_path` in `view_id` to `writer`.
///
/// # Errors
///
/// Returns an error if `raw_path` escapes the repository or targets `.git`, `view_id` is
/// missing or corrupt, the path is a directory or absent in `view_id`, or the CAS payload
/// fails decompression or SHA-256 verification.
pub fn show_view_path<W: Write>(
    store: &RecoveryStore,
    workdir: &Path,
    cwd: &Path,
    view_id: ContentId,
    raw_path: &OsStr,
    writer: W,
) -> Result<()> {
    let normalized = resolve_literal_args(workdir, cwd, &[raw_path.to_os_string()])?;
    let target = normalized
        .into_iter()
        .next()
        .ok_or_else(|| Error::UnsupportedRepository("missing path".to_owned()))?;
    if target.is_empty() {
        return Err(Error::UnsupportedRepository(format!(
            "path . is a directory in view {view_id}, not a file"
        )));
    }
    let view = store.read_view(view_id)?;
    if let Some(file) = view.files.iter().find(|entry| entry.path == target) {
        store.read_content_to_writer(file.content, writer, MAX_CAS_BYTES)?;
        return Ok(());
    }
    if view
        .files
        .iter()
        .any(|entry| has_dir_prefix(entry.path.as_slice(), target.as_slice()))
    {
        return Err(Error::UnsupportedRepository(format!(
            "path {} is a directory in view {view_id}, not a file",
            escape_path_bytes(target.as_slice())
        )));
    }
    Err(Error::UnsupportedRepository(format!(
        "path {} does not exist in view {view_id}",
        escape_path_bytes(target.as_slice())
    )))
}

/// Disambiguate `git2 diff --view <base> [<target>] [--] [<path>...]` arguments.
///
/// With `--`, `args` may contain at most one target view ID/prefix and `after_separator` holds
/// pathspecs. Without `--`, the first argument is checked both as a stored view ID/prefix
/// and as a literal path in the live worktree or in `base_view`.
///
/// # Errors
///
/// Returns an error if more than one target view is supplied before `--`, a prefix is
/// ambiguous across multiple views, an argument is both a valid view and an existing path,
/// or an argument is neither a stored view nor a known path.
pub fn resolve_view_diff_args(
    recovery: &RecoveryRepository,
    cwd: &Path,
    base_view: ContentId,
    args: &[OsString],
    after_separator: &[OsString],
    separator: bool,
) -> Result<(Option<ContentId>, Vec<OsString>)> {
    let store = bound_store(recovery);
    if separator {
        if args.len() > 1 {
            return Err(Error::UnsupportedRepository(
                "git2 diff --view accepts at most one target view before '--'".to_owned(),
            ));
        }
        let target = match args.first() {
            Some(arg) => {
                let raw = arg.to_str().ok_or_else(|| {
                    Error::UnsupportedRepository(format!(
                        "view identifier {} is not valid UTF-8",
                        escape_path_bytes(arg.as_bytes())
                    ))
                })?;
                Some(resolve_view_id(&store, raw)?)
            }
            None => None,
        };
        return Ok((target, after_separator.to_vec()));
    }

    if args.is_empty() {
        return Ok((None, Vec::new()));
    }
    let first = &args[0];
    let base = store.read_view(base_view)?;
    let view_match = match first.to_str() {
        Some(raw) if validate_tag_name(raw).is_ok() || raw.len() >= 8 => {
            match store.resolve_view_ref(raw) {
                Ok(id) => Some(id),
                Err(Error::UnsupportedRepository(msg)) if msg.starts_with("ambiguous ") => {
                    return Err(Error::UnsupportedRepository(msg));
                }
                Err(_) => None,
            }
        }
        _ => None,
    };
    let path_match = existing_in_workdir_or_view(recovery.workdir(), cwd, &base, first);

    match (view_match, path_match) {
        (Some(_), true) => Err(Error::UnsupportedRepository(format!(
            "ambiguous argument '{}': both recovery view and path; use '--' to separate paths from views",
            first.to_string_lossy()
        ))),
        (Some(target), false) => Ok((Some(target), args[1..].to_vec())),
        (None, true) => Ok((None, args.to_vec())),
        (None, false) => Err(Error::UnsupportedRepository(format!(
            "ambiguous argument '{}': unknown view or path not in working tree or view; use '--' to separate paths from views",
            first.to_string_lossy()
        ))),
    }
}

/// Compare two recovery views, or one recovery view against the live repository state.
///
/// Only files whose `(kind, content)` differ (and match `options.paths` when provided) are
/// decompressed from CAS or read from the worktree. When no path filter is given, differences
/// in `HEAD`, `index`, or `refs` are emitted in a deterministic metadata header before any
/// file patches or diffstat.
///
/// # Errors
///
/// Returns an error if any referenced view or CAS payload is missing or corrupt, a pathspec
/// escapes the worktree, or live repository discovery/capture fails.
pub fn diff_views(
    recovery: &RecoveryRepository,
    cwd: &Path,
    options: &ViewDiffOptions<'_>,
) -> Result<Vec<u8>> {
    let store = bound_store(recovery);
    let base = store.read_view(options.base_view)?;
    let specs = Pathspec::parse(recovery.workdir(), cwd, options.paths)?;

    let (target_view, live_workdir) = if let Some(target_id) = options.target_view {
        (store.read_view(target_id)?, None)
    } else {
        let repo = LocalRepository::discover(recovery.workdir())?;
        let policy = store.policy()?;
        let (_, live) = repo.capture_live_view_readonly(policy)?;
        (live, Some((repo, policy.max_file_bytes)))
    };

    let (old_side, new_side) = build_sides(
        &store,
        &base,
        &target_view,
        live_workdir
            .as_ref()
            .map(|(repo, max)| (repo.workdir(), *max)),
        &specs,
    )?;

    let mut out = Vec::new();
    if specs.is_empty() {
        append_metadata_diff(&base, &target_view, &mut out);
    }

    let render = options.render_options();
    let prepared = diff::prepare_patches(
        &old_side,
        &new_side,
        &Pathspec::default(),
        &render.patch_options(),
    )?;
    let rendered = diff::render_output(&prepared, &render)?;
    if !out.is_empty() && !rendered.is_empty() {
        out.push(b'\n');
    }
    out.extend_from_slice(&rendered);
    Ok(out)
}

/// Compute a structured view diffstat and metadata delta without acquiring `.git/git2/lock`.
///
/// # Errors
///
/// Returns the same view/worktree validation or CAS errors as [`diff_views`].
pub fn diff_views_stat(
    recovery: &RecoveryRepository,
    cwd: &Path,
    options: &ViewDiffOptions<'_>,
) -> Result<ViewDiffStatReport> {
    let store = bound_store(recovery);
    let base = store.read_view(options.base_view)?;
    let specs = Pathspec::parse(recovery.workdir(), cwd, options.paths)?;
    let (target_view, live_workdir) = if let Some(target_id) = options.target_view {
        (store.read_view(target_id)?, None)
    } else {
        let repo = LocalRepository::discover(recovery.workdir())?;
        let policy = store.policy()?;
        let (_, live) = repo.capture_live_view_readonly(policy)?;
        (live, Some((repo, policy.max_file_bytes)))
    };

    let (old_side, new_side) = build_sides(
        &store,
        &base,
        &target_view,
        live_workdir
            .as_ref()
            .map(|(repo, max)| (repo.workdir(), *max)),
        &specs,
    )?;
    let render = options.render_options();
    let prepared = diff::prepare_patches(
        &old_side,
        &new_side,
        &Pathspec::default(),
        &render.patch_options(),
    )?;
    let diff_stat = diff::report_from_patches(&prepared);
    let meta = if specs.is_empty() {
        collect_metadata_changes(&base, &target_view)
    } else {
        ViewMetadataChanges::default()
    };
    Ok(ViewDiffStatReport {
        base_view: options.base_view,
        target_view: options.target_view,
        head_change: meta.head_change,
        index_change: meta.index_change,
        ref_changes: meta.ref_changes,
        diff_stat,
    })
}

#[derive(Default)]
struct ViewMetadataChanges {
    head_change: Option<(BString, BString)>,
    index_change: Option<(Option<ContentId>, Option<ContentId>)>,
    ref_changes: Vec<ViewRefChange>,
}

fn collect_metadata_changes(base: &View, target: &View) -> ViewMetadataChanges {
    let head_change = if base.head == target.head {
        None
    } else {
        Some((base.head.clone(), target.head.clone()))
    };
    let index_change = if base.index == target.index {
        None
    } else {
        Some((base.index, target.index))
    };
    let old_refs: BTreeMap<&[u8], &[u8]> = base
        .refs
        .iter()
        .map(|(k, v)| (k.as_slice(), v.as_slice()))
        .collect();
    let new_refs: BTreeMap<&[u8], &[u8]> = target
        .refs
        .iter()
        .map(|(k, v)| (k.as_slice(), v.as_slice()))
        .collect();
    let mut ref_names = BTreeSet::new();
    ref_names.extend(old_refs.keys().copied());
    ref_names.extend(new_refs.keys().copied());
    let mut ref_changes = Vec::new();
    for name in ref_names {
        let old = old_refs.get(name).copied().map(BString::from);
        let new = new_refs.get(name).copied().map(BString::from);
        if old != new {
            ref_changes.push(ViewRefChange {
                name: BString::from(name),
                old,
                new,
            });
        }
    }
    ViewMetadataChanges {
        head_change,
        index_change,
        ref_changes,
    }
}

fn build_sides(
    store: &RecoveryStore,
    base: &View,
    target: &View,
    live_workdir: Option<(&Path, u64)>,
    specs: &Pathspec,
) -> Result<(Side, Side)> {
    let format = base.object_format;
    let base_map: BTreeMap<&[u8], &FileRecord> = base
        .files
        .iter()
        .map(|entry| (entry.path.as_slice(), entry))
        .collect();
    let target_map: BTreeMap<&[u8], &FileRecord> = target
        .files
        .iter()
        .map(|entry| (entry.path.as_slice(), entry))
        .collect();
    let worktree = live_workdir
        .map(|(dir, _)| CheckedRoot::open(dir))
        .transpose()?;

    let mut all_paths = BTreeSet::new();
    all_paths.extend(base_map.keys().copied());
    all_paths.extend(target_map.keys().copied());

    let mut old_side = Side::new();
    let mut new_side = Side::new();
    for path in all_paths {
        if !specs.matches(path, false) {
            continue;
        }
        let old_entry = base_map.get(path).copied();
        let new_entry = target_map.get(path).copied();
        if let (Some(left), Some(right)) = (old_entry, new_entry)
            && left.kind == right.kind
            && left.content == right.content
        {
            continue;
        }
        if let Some(left) = old_entry {
            let data = store.read_content_bounded(left.content, MAX_CAS_BYTES)?;
            old_side.insert(
                left.path.clone(),
                SideFile {
                    mode: file_kind_mode(left.kind),
                    oid: hash_object_in(ObjectKind::Blob, &data, format),
                    data,
                    binary: None,
                    loaded: true,
                },
            );
        }
        if let Some(right) = new_entry {
            let data = if let (Some(root), Some((_, max_bytes))) = (&worktree, live_workdir) {
                load_live_entry(root, right, max_bytes)?
            } else {
                store.read_content_bounded(right.content, MAX_CAS_BYTES)?
            };
            new_side.insert(
                right.path.clone(),
                SideFile {
                    mode: file_kind_mode(right.kind),
                    oid: hash_object_in(ObjectKind::Blob, &data, format),
                    data,
                    binary: None,
                    loaded: true,
                },
            );
        }
    }
    Ok((old_side, new_side))
}

fn load_live_entry(root: &CheckedRoot, entry: &FileRecord, max_bytes: u64) -> Result<Vec<u8>> {
    let captured = root
        .read_entry(entry.path.as_slice(), max_bytes)?
        .ok_or_else(|| {
            Error::UnsupportedRepository(format!(
                "live path {} disappeared during view diff; retry",
                escape_path_bytes(entry.path.as_slice())
            ))
        })?;
    if captured.kind != entry.kind || ContentId::for_bytes(&captured.bytes) != entry.content {
        return Err(Error::UnsupportedRepository(format!(
            "live path {} changed during view diff; retry",
            escape_path_bytes(entry.path.as_slice())
        )));
    }
    Ok(captured.bytes)
}

fn append_metadata_diff(base: &View, target: &View, out: &mut Vec<u8>) {
    let mut text = String::new();
    if base.head != target.head {
        let old_head = escape_single_line(
            base.head
                .as_slice()
                .strip_suffix(b"\n")
                .unwrap_or(base.head.as_slice()),
        );
        let new_head = escape_single_line(
            target
                .head
                .as_slice()
                .strip_suffix(b"\n")
                .unwrap_or(target.head.as_slice()),
        );
        let _ = writeln!(text, "HEAD: {old_head} -> {new_head}");
    }
    if base.index != target.index {
        let _ = writeln!(
            text,
            "index: {} -> {}",
            format_opt_index(base.index),
            format_opt_index(target.index)
        );
    }
    let old_refs: BTreeMap<&[u8], &[u8]> = base
        .refs
        .iter()
        .map(|(k, v)| (k.as_slice(), v.as_slice()))
        .collect();
    let new_refs: BTreeMap<&[u8], &[u8]> = target
        .refs
        .iter()
        .map(|(k, v)| (k.as_slice(), v.as_slice()))
        .collect();
    let mut ref_names = BTreeSet::new();
    ref_names.extend(old_refs.keys().copied());
    ref_names.extend(new_refs.keys().copied());
    for name in ref_names {
        let old_val = old_refs.get(name).copied();
        let new_val = new_refs.get(name).copied();
        if old_val != new_val {
            let old_rendered = old_val.map_or_else(|| "(absent)".to_owned(), format_ref_value);
            let new_rendered = new_val.map_or_else(|| "(absent)".to_owned(), format_ref_value);
            let _ = writeln!(
                text,
                "ref {}: {old_rendered} -> {new_rendered}",
                escape_path_bytes(name)
            );
        }
    }
    out.extend_from_slice(text.as_bytes());
}

fn format_opt_index(index: Option<ContentId>) -> String {
    match index {
        Some(id) => id.to_hex()[..SHORT_PREFIX_HEX_LEN].to_owned(),
        None => "none".to_owned(),
    }
}

fn existing_in_workdir_or_view(workdir: &Path, cwd: &Path, view: &View, arg: &OsString) -> bool {
    if looks_like_pathspec(arg) {
        return true;
    }
    let Ok(normalized) = resolve_literal_args(workdir, cwd, std::slice::from_ref(arg)) else {
        return false;
    };
    let Some(rel) = normalized.first() else {
        return false;
    };
    if rel.is_empty() {
        return true;
    }
    if CheckedRoot::open(workdir)
        .and_then(|root| root.entry_kind(rel.as_slice()))
        .is_ok_and(|kind| kind.is_some())
    {
        return true;
    }
    view.files
        .iter()
        .any(|entry| entry.path == *rel || has_dir_prefix(entry.path.as_slice(), rel.as_slice()))
}

fn has_dir_prefix(path: &[u8], prefix: &[u8]) -> bool {
    path.starts_with(prefix) && path.get(prefix.len()).copied() == Some(b'/')
}

const fn file_kind_mode(kind: FileKind) -> u32 {
    match kind {
        FileKind::Regular => 0o100_644,
        FileKind::Executable => 0o100_755,
        FileKind::Symlink => 0o120_000,
    }
}

fn escape_single_line(bytes: &[u8]) -> String {
    escape_message_bytes(bytes)
}

fn format_ref_value(bytes: &[u8]) -> String {
    let trimmed = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    if trimmed.contains(&b'\n') {
        let lines = bytes
            .split(|&byte| byte == b'\n')
            .count()
            .saturating_sub(usize::from(bytes.ends_with(b"\n")));
        format!("({lines} lines, {} bytes)", bytes.len())
    } else {
        escape_single_line(trimmed)
    }
}
