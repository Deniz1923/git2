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

use crate::diff::{self, Side, SideFile};
use crate::object::{ObjectKind, hash_object_in};
use crate::oplog::escape_message_bytes;
use crate::paths::CheckedRoot;
use crate::recovery::{
    ContentId, FileKind, FileRecord, IdPrefix, MAX_CAS_BYTES, RecordKind, RecoveryStore,
    SHORT_PREFIX_HEX_LEN, View,
};
use crate::repository::LocalRepository;
use crate::stage::resolve_literal_args;
use crate::store::ObjectStore;
use crate::transaction::{RecoveryRepository, escape_path_bytes};
use crate::{Error, Result};

/// Options for one read-only view diff.
#[derive(Debug, Clone, Copy)]
pub struct ViewDiffOptions<'a> {
    /// The baseline recovery view (`--view <id|prefix>`).
    pub base_view: ContentId,
    /// Optional second recovery view; when `None`, compares against live state.
    pub target_view: Option<ContentId>,
    /// Emit Git's `--stat` summary instead of a unified patch.
    pub stat: bool,
    /// Optional literal CWD-relative file or directory path filters.
    pub paths: &'a [OsString],
}

/// Resolve a full or abbreviated (8–64 hex) view identifier against `store`.
///
/// # Errors
///
/// Returns an error if the prefix is malformed, unknown, or matches multiple views.
pub fn resolve_view_id(store: &RecoveryStore, raw: &str) -> Result<ContentId> {
    let prefix = IdPrefix::parse(raw.as_bytes())?;
    store.resolve_prefix(RecordKind::View, &prefix)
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
/// literal paths. Without `--`, the first argument is checked both as a stored view ID/prefix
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
    let view_match = match first.to_str().map(|s| IdPrefix::parse(s.as_bytes())) {
        Some(Ok(prefix)) => match store.resolve_prefix(RecordKind::View, &prefix) {
            Ok(id) => Some(id),
            Err(Error::UnsupportedRepository(msg)) if msg.starts_with("ambiguous ") => {
                return Err(Error::UnsupportedRepository(msg));
            }
            Err(_) => None,
        },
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
    let specs = if options.paths.is_empty() {
        Vec::new()
    } else {
        resolve_literal_args(recovery.workdir(), cwd, options.paths)?
    };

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

    let prepared = diff::prepare_patches(&old_side, &new_side, &[])?;
    let rendered = if options.stat {
        diff::render_stat(&prepared)
    } else {
        diff::render_unified(&prepared)
    };
    if !out.is_empty() && !rendered.is_empty() {
        out.push(b'\n');
    }
    out.extend_from_slice(&rendered);
    Ok(out)
}

fn build_sides(
    store: &RecoveryStore,
    base: &View,
    target: &View,
    live_workdir: Option<(&Path, u64)>,
    specs: &[BString],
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
        if !specs.is_empty()
            && !specs
                .iter()
                .any(|spec| path_matches_spec(spec.as_slice(), path))
        {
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

fn path_matches_spec(spec: &[u8], path: &[u8]) -> bool {
    spec.is_empty() || path == spec || has_dir_prefix(path, spec)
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
