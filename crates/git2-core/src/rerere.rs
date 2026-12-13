//! Native `git2 rerere` (Reuse Recorded Resolution) engine.
//!
//! Operates directly on Git's standard `<common_dir>/rr-cache/<conflict-id>/{preimage,postimage,thisimage}`
//! directory and `<git_dir>/MERGE_RR` tracking file using Git's exact normalized conflict-ID
//! hashing (SHA-1 or SHA-256 matching the repository's object format).
//!
//! `.git/rr-cache/` is intentionally outside recovery views and is never rewound or deleted by
//! `git2 undo`, `git2 restore --view`, or `--abort`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use bstr::{BString, ByteSlice};
use sha1::{Digest as _, Sha1};
use sha2::Sha256;

use crate::diff::{
    self, DiffAlgorithm, DiffFormat, RenderOptions, RewriteMode, Side, SideFile, SubmoduleMode,
    WordDiffMode,
};
use crate::merge_engine::{self, ConflictStyle, MergedIndexEntry};
use crate::object::{GitOid, ObjectFormat, ObjectKind, RawObject, hash_object_in};
use crate::pathspec::Pathspec;
use crate::repository::LocalRepository;
use crate::sequencer::{
    read_expanded_index, remove_git_file_if_exists, write_atomic, write_git_file,
    write_index_with_stats,
};
use crate::store::ObjectStore;
use crate::{Error, Result};

const MAX_RERERE_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_MERGE_RR_BYTES: u64 = 4 * 1024 * 1024;
const DEFAULT_RESOLVED_DAYS: u64 = 60;
const DEFAULT_UNRESOLVED_DAYS: u64 = 15;

/// Outcome of running `git2 rerere` (or automatic rerere hooks during merge/rebase/cherry-pick/revert).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RerereOutcome {
    /// Conflicted paths for which a new preimage was recorded in `rr-cache/`.
    pub recorded_preimages: Vec<BString>,
    /// Conflicted paths automatically resolved using a matching `postimage` in `rr-cache/`.
    pub auto_resolved: Vec<BString>,
    /// Paths whose resolved state was recorded as a new `postimage` in `rr-cache/`.
    pub recorded_postimages: Vec<BString>,
}

/// Summary of `git2 rerere gc`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RerereGcOutcome {
    /// Number of expired `rr-cache/<id>` directories removed.
    pub pruned_entries: usize,
    /// Number of surviving `rr-cache/<id>` directories kept.
    pub kept_entries: usize,
}

/// Return whether `rerere` is enabled for `repo`.
///
/// Matches Git's rule: enabled if `rerere.enabled` is explicitly `true`, or unset when
/// `<common_dir>/rr-cache` already exists.
#[must_use]
pub fn is_enabled(repo: &LocalRepository) -> bool {
    let config = repo.inner.config_snapshot();
    match config.boolean("rerere.enabled") {
        Some(flag) => flag,
        None => repo.common_dir().join("rr-cache").is_dir(),
    }
}

/// Return whether `rerere.autoUpdate` is enabled for `repo`.
#[must_use]
pub fn auto_update_enabled(repo: &LocalRepository) -> bool {
    repo.inner
        .config_snapshot()
        .boolean("rerere.autoUpdate")
        .unwrap_or(false)
}

/// Run the default `git2 rerere` action: record/auto-resolve conflicts and record postimages for
/// resolved `MERGE_RR` entries.
///
/// # Errors
///
/// Returns an error if `MERGE_RR`, index, or `rr-cache` files are unreadable or unsafe.
pub fn run(repo: &LocalRepository) -> Result<RerereOutcome> {
    if !is_enabled(repo) {
        return Ok(RerereOutcome::default());
    }
    let mut outcome = record_and_auto_resolve(repo)?;
    let post = record_postimages(repo)?;
    outcome.recorded_postimages = post;
    Ok(outcome)
}

/// Inspect current unmerged paths (and conflict markers), record preimages in `rr-cache/`, and
/// auto-resolve any conflict that has a matching `postimage`.
///
/// # Errors
///
/// Returns an error if reading the index, worktree, or `rr-cache` fails.
pub fn record_and_auto_resolve(repo: &LocalRepository) -> Result<RerereOutcome> {
    if !is_enabled(repo) {
        return Ok(RerereOutcome::default());
    }
    let mut outcome = RerereOutcome::default();
    let index = read_expanded_index(repo)?;
    let mut conflict_paths: BTreeSet<BString> = BTreeSet::new();
    for entry in index.entries() {
        if entry.stage_raw() != 0 {
            conflict_paths.insert(BString::from(entry.path(&index).as_bytes()));
        }
    }
    if conflict_paths.is_empty() {
        return Ok(outcome);
    }

    let rr_dir = repo.common_dir().join("rr-cache");
    fs::create_dir_all(&rr_dir)?;
    let mut merge_rr = read_merge_rr(repo.git_dir(), repo.object_format())?;
    let auto_update = auto_update_enabled(repo);
    let mut auto_staged = Vec::new();

    for path in conflict_paths {
        let full = repo.workdir().join(OsStr::from_bytes(path.as_slice()));
        let Ok(meta) = full.symlink_metadata() else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_RERERE_FILE_BYTES {
            continue;
        }
        let raw = fs::read(&full)?;
        let Some((conflict_id, normalized)) = normalize_conflict_file(&raw, repo.object_format())
        else {
            continue;
        };
        let entry_dir = rr_dir.join(&conflict_id);
        fs::create_dir_all(&entry_dir)?;
        let pre_path = entry_dir.join("preimage");
        let post_path = entry_dir.join("postimage");
        let this_path = entry_dir.join("thisimage");

        if post_path.is_file() && pre_path.is_file() {
            let pre_bytes = read_bounded(&pre_path, MAX_RERERE_FILE_BYTES)?;
            let post_bytes = read_bounded(&post_path, MAX_RERERE_FILE_BYTES)?;
            let (merged, clean) = merge_engine::merge_blobs(
                &pre_bytes,
                &normalized,
                &post_bytes,
                ("preimage", "thisimage", "postimage"),
                ConflictStyle::Merge,
                None,
            );
            if clean {
                write_atomic(&full, &merged)?;
                // Update postimage mtime so `rerere gc` knows it was used recently.
                let _ = fs::OpenOptions::new().write(true).open(&post_path);
                outcome.auto_resolved.push(path.clone());
                if auto_update {
                    auto_staged.push((path.clone(), merged));
                }
                merge_rr.insert(path, conflict_id);
                continue;
            }
        }

        if !pre_path.exists() {
            write_atomic(&pre_path, &normalized)?;
        }
        write_atomic(&this_path, &raw)?;
        merge_rr.insert(path.clone(), conflict_id);
        outcome.recorded_preimages.push(path);
    }

    if !merge_rr.is_empty() {
        write_merge_rr(repo.git_dir(), &merge_rr)?;
    }
    if !auto_staged.is_empty() {
        stage_resolved_files(repo, &auto_staged)?;
    }
    Ok(outcome)
}

/// Record `postimage` files in `rr-cache/` for every path tracked in `<git_dir>/MERGE_RR` whose
/// conflict markers have been resolved, then prune resolved entries from `MERGE_RR`.
///
/// # Errors
///
/// Returns an error if `MERGE_RR` or `rr-cache` cannot be read or written.
pub fn record_postimages(repo: &LocalRepository) -> Result<Vec<BString>> {
    if !is_enabled(repo) {
        return Ok(Vec::new());
    }
    let merge_rr = read_merge_rr(repo.git_dir(), repo.object_format())?;
    if merge_rr.is_empty() {
        return Ok(Vec::new());
    }

    let rr_dir = repo.common_dir().join("rr-cache");
    let mut recorded = Vec::new();
    let mut remaining = BTreeMap::new();

    for (path, conflict_id) in merge_rr {
        let entry_dir = rr_dir.join(&conflict_id);
        if !entry_dir.is_dir() {
            continue;
        }
        let full = repo.workdir().join(OsStr::from_bytes(path.as_slice()));
        let Ok(meta) = full.symlink_metadata() else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_RERERE_FILE_BYTES {
            remaining.insert(path, conflict_id);
            continue;
        }
        let current = fs::read(&full)?;
        if has_conflict_markers(&current) {
            remaining.insert(path, conflict_id);
            continue;
        }
        let post_path = entry_dir.join("postimage");
        if !post_path.exists() {
            write_atomic(&post_path, &current)?;
            recorded.push(path);
        }
        let _ = fs::remove_file(entry_dir.join("thisimage"));
    }

    if remaining.is_empty() {
        remove_git_file_if_exists(repo.git_dir(), "MERGE_RR")?;
    } else {
        write_merge_rr(repo.git_dir(), &remaining)?;
    }
    Ok(recorded)
}

/// `git2 rerere clear`: clear current `MERGE_RR` and remove unresolved (preimage-only) entries.
///
/// # Errors
///
/// Returns an error if `MERGE_RR` or `rr-cache` entries cannot be removed.
pub fn clear(repo: &LocalRepository) -> Result<()> {
    let merge_rr = read_merge_rr(repo.git_dir(), repo.object_format())?;
    let rr_dir = repo.common_dir().join("rr-cache");
    for conflict_id in merge_rr.values() {
        let entry_dir = rr_dir.join(conflict_id);
        if entry_dir.is_dir() && !entry_dir.join("postimage").exists() {
            let _ = fs::remove_dir_all(&entry_dir);
        } else {
            let _ = fs::remove_file(entry_dir.join("thisimage"));
        }
    }
    remove_git_file_if_exists(repo.git_dir(), "MERGE_RR")
}

/// `git2 rerere forget <pathspec>...`: drop recorded `postimage` resolutions for matched paths.
///
/// # Errors
///
/// Returns an error if pathspecs are invalid or `rr-cache` cannot be updated.
pub fn forget(repo: &LocalRepository, cwd: &Path, paths: &[OsString]) -> Result<Vec<BString>> {
    if paths.is_empty() {
        return Err(Error::UnsupportedRepository(
            "git2 rerere forget requires at least one pathspec".to_owned(),
        ));
    }
    let specs = Pathspec::parse(repo.workdir(), cwd, paths)?;
    let mut merge_rr = read_merge_rr(repo.git_dir(), repo.object_format())?;
    let rr_dir = repo.common_dir().join("rr-cache");
    let mut forgotten = Vec::new();

    let matched: Vec<(BString, String)> = merge_rr
        .iter()
        .filter(|(p, _)| specs.matches(p.as_slice(), false))
        .map(|(p, id)| (p.clone(), id.clone()))
        .collect();

    for (path, conflict_id) in matched {
        let entry_dir = rr_dir.join(&conflict_id);
        if entry_dir.join("postimage").exists() {
            let _ = fs::remove_file(entry_dir.join("postimage"));
        }
        forgotten.push(path.clone());
        merge_rr.remove(&path);
    }

    if merge_rr.is_empty() {
        remove_git_file_if_exists(repo.git_dir(), "MERGE_RR")?;
    } else {
        write_merge_rr(repo.git_dir(), &merge_rr)?;
    }
    Ok(forgotten)
}

/// `git2 rerere status`: list paths currently tracked in `MERGE_RR`.
///
/// # Errors
///
/// Returns an error if `MERGE_RR` is corrupt or unreadable.
pub fn status(repo: &LocalRepository) -> Result<Vec<BString>> {
    let merge_rr = read_merge_rr(repo.git_dir(), repo.object_format())?;
    Ok(merge_rr.into_keys().collect())
}

/// `git2 rerere remaining`: list paths tracked in `MERGE_RR` that still contain conflict markers.
///
/// # Errors
///
/// Returns an error if `MERGE_RR` or worktree files cannot be read.
pub fn remaining(repo: &LocalRepository) -> Result<Vec<BString>> {
    let merge_rr = read_merge_rr(repo.git_dir(), repo.object_format())?;
    let mut out = Vec::new();
    for path in merge_rr.keys() {
        let full = repo.workdir().join(OsStr::from_bytes(path.as_slice()));
        if let Ok(bytes) = fs::read(&full)
            && has_conflict_markers(&bytes)
        {
            out.push(path.clone());
        }
    }
    Ok(out)
}

/// `git2 rerere diff`: render a unified diff between each tracked conflict's preimage/thisimage
/// and the current worktree file.
///
/// # Errors
///
/// Returns an error if `MERGE_RR` or `rr-cache` files cannot be read.
pub fn diff_resolutions(repo: &LocalRepository) -> Result<Vec<u8>> {
    let merge_rr = read_merge_rr(repo.git_dir(), repo.object_format())?;
    let rr_dir = repo.common_dir().join("rr-cache");
    let format = repo.object_format();
    let mut old_side = Side::new();
    let mut new_side = Side::new();

    for (path, conflict_id) in &merge_rr {
        let entry_dir = rr_dir.join(conflict_id);
        let pre_file = if entry_dir.join("thisimage").is_file() {
            entry_dir.join("thisimage")
        } else {
            entry_dir.join("preimage")
        };
        let Ok(old_bytes) = read_bounded(&pre_file, MAX_RERERE_FILE_BYTES) else {
            continue;
        };
        let full = repo.workdir().join(OsStr::from_bytes(path.as_slice()));
        let Ok(new_bytes) = read_bounded(&full, MAX_RERERE_FILE_BYTES) else {
            continue;
        };
        if old_bytes == new_bytes {
            continue;
        }
        old_side.insert(
            path.clone(),
            SideFile {
                mode: 0o100_644,
                oid: hash_object_in(ObjectKind::Blob, &old_bytes, format),
                data: old_bytes,
                binary: None,
                loaded: true,
            },
        );
        new_side.insert(
            path.clone(),
            SideFile {
                mode: 0o100_644,
                oid: hash_object_in(ObjectKind::Blob, &new_bytes, format),
                data: new_bytes,
                binary: None,
                loaded: true,
            },
        );
    }

    let render = RenderOptions {
        stat: false,
        stat_width: 80,
        format: DiffFormat::Patch,
        patch: true,
        summary: false,
        shortstat: false,
        unified: 3,
        renames: RewriteMode::Off,
        rename_threshold: None,
        copy_threshold: None,
        rename_limit: 0,
        word_diff: WordDiffMode::None,
        word_diff_regex: None,
        algorithm: DiffAlgorithm::Myers,
        submodule: SubmoduleMode::Short,
        worktree_new: false,
        palette: None,
        quote_path: true,
    };
    let prepared = diff::prepare_patches(
        &old_side,
        &new_side,
        &Pathspec::default(),
        &render.patch_options(),
    )?;
    diff::render_output(&prepared, &render)
}

/// `git2 rerere gc`: prune expired `rr-cache` entries older than `gc.rerereResolved` (default 60d)
/// or `gc.rerereUnresolved` (default 15d).
///
/// # Errors
///
/// Returns an error if `rr-cache` cannot be scanned or pruned.
pub fn gc(repo: &LocalRepository) -> Result<RerereGcOutcome> {
    let rr_dir = repo.common_dir().join("rr-cache");
    if !rr_dir.is_dir() {
        return Ok(RerereGcOutcome::default());
    }
    let config = repo.inner.config_snapshot();
    let resolved_days = config
        .integer("gc.rerereResolved")
        .and_then(|v| u64::try_from(v).ok())
        .unwrap_or(DEFAULT_RESOLVED_DAYS);
    let unresolved_days = config
        .integer("gc.rerereUnresolved")
        .and_then(|v| u64::try_from(v).ok())
        .unwrap_or(DEFAULT_UNRESOLVED_DAYS);

    let now = SystemTime::now();
    let resolved_ttl = Duration::from_secs(resolved_days.saturating_mul(86_400));
    let unresolved_ttl = Duration::from_secs(unresolved_days.saturating_mul(86_400));

    let mut outcome = RerereGcOutcome::default();
    for entry in fs::read_dir(&rr_dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let post = path.join("postimage");
        let pre = path.join("preimage");
        let (check_file, ttl) = if post.is_file() {
            (post, resolved_ttl)
        } else if pre.is_file() {
            (pre, unresolved_ttl)
        } else {
            let _ = fs::remove_dir_all(&path);
            outcome.pruned_entries += 1;
            continue;
        };
        let expired = fs::metadata(&check_file)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|mtime| now.duration_since(mtime).ok())
            .is_some_and(|age| age > ttl);
        if expired {
            fs::remove_dir_all(&path)?;
            outcome.pruned_entries += 1;
        } else {
            outcome.kept_entries += 1;
        }
    }
    Ok(outcome)
}

// =============================================================================
// Git-Compatible Normalized Conflict-ID Hashing
// =============================================================================

/// Normalize a conflicted file into `(conflict_id_hex, normalized_preimage_bytes)` using Git's
/// `rerere.c` algorithm:
/// - Strips conflict labels (`<<<<<<< ...` -> `<<<<<<<\n`, etc.) and `|||||||` base sections.
/// - Sorts each conflict hunk's two sides lexicographically (`one <= two`).
/// - Hashes `<side_a>\0<side_b>\0` across all hunks with SHA-1 or SHA-256 matching `format`.
///
/// Returns `None` if the file contains no complete conflict hunks.
#[must_use]
pub fn normalize_conflict_file(raw: &[u8], format: ObjectFormat) -> Option<(String, Vec<u8>)> {
    enum State {
        Context,
        Ours,
        Base,
        Theirs,
    }

    let mut state = State::Context;
    let mut normalized = Vec::with_capacity(raw.len());
    let mut ours_buf = Vec::new();
    let mut theirs_buf = Vec::new();
    let mut hash_input = Vec::new();
    let mut hunk_count = 0usize;

    for line in raw.split_inclusive(|&b| b == b'\n') {
        match state {
            State::Context => {
                if is_marker(line, b"<<<<<<<") {
                    ours_buf.clear();
                    theirs_buf.clear();
                    state = State::Ours;
                } else {
                    normalized.extend_from_slice(line);
                }
            }
            State::Ours => {
                if is_marker(line, b"|||||||") {
                    state = State::Base;
                } else if is_marker(line, b"=======") {
                    state = State::Theirs;
                } else {
                    ours_buf.extend_from_slice(line);
                }
            }
            State::Base => {
                if is_marker(line, b"=======") {
                    state = State::Theirs;
                }
            }
            State::Theirs => {
                if is_marker(line, b">>>>>>>") {
                    let (first, second) = if ours_buf <= theirs_buf {
                        (&ours_buf, &theirs_buf)
                    } else {
                        (&theirs_buf, &ours_buf)
                    };
                    normalized.extend_from_slice(b"<<<<<<<\n");
                    normalized.extend_from_slice(first);
                    normalized.extend_from_slice(b"=======\n");
                    normalized.extend_from_slice(second);
                    normalized.extend_from_slice(b">>>>>>>\n");

                    hash_input.extend_from_slice(first);
                    hash_input.push(0);
                    hash_input.extend_from_slice(second);
                    hash_input.push(0);
                    hunk_count += 1;
                    state = State::Context;
                } else {
                    theirs_buf.extend_from_slice(line);
                }
            }
        }
    }

    if hunk_count == 0 {
        return None;
    }

    let id_hex = match format {
        ObjectFormat::Sha1 => hex_lower(&Sha1::digest(&hash_input)),
        ObjectFormat::Sha256 => hex_lower(&Sha256::digest(&hash_input)),
    };
    Some((id_hex, normalized))
}

fn is_marker(line: &[u8], marker: &[u8]) -> bool {
    let trimmed = line.strip_suffix(b"\n").unwrap_or(line);
    let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
    trimmed == marker || (trimmed.starts_with(marker) && trimmed.get(marker.len()) == Some(&b' '))
}

fn has_conflict_markers(bytes: &[u8]) -> bool {
    bytes
        .split_inclusive(|&b| b == b'\n')
        .any(|line| is_marker(line, b"<<<<<<<") || is_marker(line, b">>>>>>>"))
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

// =============================================================================
// MERGE_RR Persistence & Auto-Staging Helpers
// =============================================================================

fn read_merge_rr(git_dir: &Path, format: ObjectFormat) -> Result<BTreeMap<BString, String>> {
    let path = git_dir.join("MERGE_RR");
    if !path.is_file() {
        return Ok(BTreeMap::new());
    }
    let bytes = read_bounded(&path, MAX_MERGE_RR_BYTES)?;
    let expected_hex_len = format.raw_len() * 2;
    let mut map = BTreeMap::new();
    for record in bytes.split(|&b| b == 0) {
        if record.is_empty() {
            continue;
        }
        let Some(tab) = record.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let id_bytes = &record[..tab];
        let path_bytes = &record[tab + 1..];
        if id_bytes.len() != expected_hex_len
            || !id_bytes.iter().all(u8::is_ascii_hexdigit)
            || path_bytes.is_empty()
        {
            continue;
        }
        if let Ok(id_str) = std::str::from_utf8(id_bytes) {
            map.insert(BString::from(path_bytes), id_str.to_ascii_lowercase());
        }
    }
    Ok(map)
}

fn write_merge_rr(git_dir: &Path, map: &BTreeMap<BString, String>) -> Result<()> {
    let mut out = Vec::new();
    for (path, id) in map {
        out.extend_from_slice(id.as_bytes());
        out.push(b'\t');
        out.extend_from_slice(path.as_slice());
        out.push(0);
    }
    write_git_file(git_dir, "MERGE_RR", &out)
}

fn stage_resolved_files(repo: &LocalRepository, resolved: &[(BString, Vec<u8>)]) -> Result<()> {
    let index = read_expanded_index(repo)?;
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut by_path: BTreeMap<BString, Vec<MergedIndexEntry>> = BTreeMap::new();
    let mut skip_worktree = BTreeSet::new();
    for entry in index.entries() {
        let p = BString::from(entry.path(&index).as_bytes());
        if entry
            .flags
            .contains(gix::index::entry::Flags::SKIP_WORKTREE)
        {
            skip_worktree.insert(p.clone());
        }
        let oid = GitOid::from_raw(entry.id.as_slice(), repo.object_format())?;
        by_path
            .entry(p.clone())
            .or_default()
            .push(MergedIndexEntry {
                path: p,
                mode: entry.mode.bits(),
                oid,
                stage: u8::try_from(entry.stage_raw()).unwrap_or(0),
            });
    }
    for (path, bytes) in resolved {
        let mode = by_path
            .get(path)
            .and_then(|v| v.iter().find(|e| e.stage == 2).or_else(|| v.first()))
            .map_or(0o100_644, |e| e.mode);
        let oid = objects.write(&RawObject {
            kind: ObjectKind::Blob,
            data: bytes.clone(),
        })?;
        by_path.insert(
            path.clone(),
            vec![MergedIndexEntry {
                path: path.clone(),
                mode,
                oid,
                stage: 0,
            }],
        );
    }
    let flattened: Vec<MergedIndexEntry> = by_path.into_values().flatten().collect();
    write_index_with_stats(repo, &flattened, &skip_worktree)
}

fn read_bounded(path: &PathBuf, limit: u64) -> Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Err(Error::CorruptRecovery(format!(
            "refusing non-regular rerere file {}",
            path.display()
        )));
    }
    if meta.len() > limit {
        return Err(Error::CorruptRecovery(format!(
            "rerere file {} exceeds size limit",
            path.display()
        )));
    }
    Ok(fs::read(path)?)
}
