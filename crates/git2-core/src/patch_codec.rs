//! Native Git unified/binary patch parser, applier, mbox/mailinfo parser, and formatter.
//!
//! Used by `git2 apply`, `git2 format-patch`, `git2 am`, and `fuzz_patch_apply_and_mbox`
//! with zero `git` subprocess execution.

use std::collections::BTreeSet;
use std::io::Read as _;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use bstr::{BStr, BString, ByteSlice};
use flate2::read::ZlibDecoder;
use gix::merge::blob::Resolution;
use gix::merge::blob::builtin_driver::text::{Conflict, ConflictStyle, Labels, Merge};
use regex::bytes::Regex;

use crate::diff::{self, DiffOptions};
use crate::object::{Commit, GitOid, ObjectFormat, ObjectKind, Signature};
use crate::repository::LocalRepository;
use crate::retention::MAX_OBJECT_BYTES;
use crate::store::{BoundedReader, ObjectStore};
use crate::{Error, Result};

/// Safety cap for decoded base85 or delta buffers from untrusted/fuzzed patch inputs.
const MAX_PATCH_BYTES: usize = MAX_OBJECT_BYTES;

/// One line inside a unified diff hunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HunkLine {
    Context(Vec<u8>),
    Remove(Vec<u8>),
    Add(Vec<u8>),
}

/// One parsed unified diff hunk (`@@ -old_start,old_count +new_start,new_count @@`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PatchHunk {
    pub(crate) old_start: usize,
    pub(crate) old_count: usize,
    pub(crate) new_start: usize,
    pub(crate) new_count: usize,
    pub(crate) old_missing_nl: bool,
    pub(crate) new_missing_nl: bool,
    pub(crate) lines: Vec<HunkLine>,
}

/// Decoded payload from a `GIT binary patch` stanza.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BinaryHunk {
    Literal(Vec<u8>),
    Delta(Vec<u8>),
}

/// Patch content for one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PatchBody {
    Text {
        hunks: Vec<PatchHunk>,
    },
    Binary {
        forward: BinaryHunk,
        reverse: Option<BinaryHunk>,
    },
    Empty,
}

/// Structural classification of a single file patch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileChangeKind {
    Modified,
    Created,
    Deleted,
    Renamed,
    Copied,
    ModeOnly,
}

/// Parsed single-file patch entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FilePatch {
    pub(crate) old_path: Option<BString>,
    pub(crate) new_path: Option<BString>,
    pub(crate) old_mode: Option<u32>,
    pub(crate) new_mode: Option<u32>,
    pub(crate) old_index_hex: Option<String>,
    pub(crate) new_index_hex: Option<String>,
    pub(crate) kind: FileChangeKind,
    pub(crate) body: PatchBody,
}

/// Whitespace checking behavior for `git2 apply`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum WhitespaceMode {
    Nowarn,
    #[default]
    Warn,
    Fix,
    Error,
    ErrorAll,
}

/// Parsed `apply` options.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct ApplyOptions {
    pub(crate) strip: usize,
    pub(crate) reverse: bool,
    pub(crate) update_index: bool,
    pub(crate) cached: bool,
    pub(crate) check_only: bool,
    pub(crate) stat: bool,
    pub(crate) numstat: bool,
    pub(crate) summary: bool,
    pub(crate) three_way: bool,
    pub(crate) inaccurate_eof: bool,
    pub(crate) allow_empty: bool,
    pub(crate) directory: Option<Vec<u8>>,
    pub(crate) include: Vec<String>,
    pub(crate) exclude: Vec<String>,
    pub(crate) whitespace: WhitespaceMode,
}

impl Default for ApplyOptions {
    fn default() -> Self {
        Self {
            strip: 1,
            reverse: false,
            update_index: false,
            cached: false,
            check_only: false,
            stat: false,
            numstat: false,
            summary: false,
            three_way: false,
            inaccurate_eof: false,
            allow_empty: false,
            directory: None,
            include: Vec::new(),
            exclude: Vec::new(),
            whitespace: WhitespaceMode::Warn,
        }
    }
}

/// Per-file diffstat/summary metrics produced during `apply` planning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileStat {
    pub(crate) path: BString,
    pub(crate) old_path: Option<BString>,
    pub(crate) insertions: usize,
    pub(crate) deletions: usize,
    pub(crate) is_binary: bool,
    pub(crate) kind: FileChangeKind,
    pub(crate) old_mode: Option<u32>,
    pub(crate) new_mode: Option<u32>,
}

/// Planned mutation for a single repository-relative path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlannedFileOp {
    pub(crate) rel_path: BString,
    /// `Some((bytes, mode))` to write/replace; `None` to remove.
    pub(crate) write: Option<(Vec<u8>, u32)>,
    pub(crate) rename_from: Option<BString>,
}

/// Unmerged 3-way conflict state produced by `apply --3way`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConflictEntry {
    pub(crate) rel_path: BString,
    pub(crate) base_bytes: Option<(Vec<u8>, u32)>,
    pub(crate) ours_bytes: Option<(Vec<u8>, u32)>,
    pub(crate) theirs_bytes: Option<(Vec<u8>, u32)>,
    pub(crate) merged_worktree: Vec<u8>,
    pub(crate) merged_mode: u32,
}

/// Outcome of planning a patch series against repository/index state.
#[derive(Debug, Clone)]
pub(crate) struct ApplyPlan {
    pub(crate) ops: Vec<PlannedFileOp>,
    pub(crate) conflicts: Vec<ConflictEntry>,
    pub(crate) stats: Vec<FileStat>,
    pub(crate) warnings: Vec<String>,
}

/// Split raw bytes into raw lines without stripping trailing `\r` unless requested.
fn split_lines_raw(bytes: &[u8]) -> Vec<&[u8]> {
    if bytes.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut start = 0;
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            out.push(&bytes[start..idx]);
            start = idx + 1;
        }
    }
    if start < bytes.len() {
        out.push(&bytes[start..]);
    }
    out
}

/// Parse Git C-quoted or raw path bytes and normalize `-p<strip>` + `--directory`.
fn parse_patch_path(raw: &[u8], strip: usize, directory: Option<&[u8]>) -> Result<Option<BString>> {
    let trimmed = trim_trailing_cr(raw);
    if trimmed == b"/dev/null" {
        return Ok(None);
    }
    let unquoted = if trimmed.starts_with(b"\"") && trimmed.ends_with(b"\"") && trimmed.len() >= 2 {
        unescape_c_path(&trimmed[1..trimmed.len() - 1])
    } else {
        // Strip optional trailing timestamp after `\t` in standard `--- path\tdate` headers.
        let before_tab = trimmed
            .iter()
            .position(|&b| b == b'\t')
            .map_or(trimmed, |pos| &trimmed[..pos]);
        before_tab.to_vec()
    };

    let stripped = strip_path_components(&unquoted, strip);
    let combined = match directory {
        Some(dir) if !dir.is_empty() => {
            let clean_dir = dir.strip_suffix(b"/").unwrap_or(dir);
            let mut out = Vec::with_capacity(clean_dir.len() + 1 + stripped.len());
            out.extend_from_slice(clean_dir);
            out.push(b'/');
            out.extend_from_slice(stripped);
            out
        }
        _ => stripped.to_vec(),
    };
    validate_patch_rel_path(&combined)?;
    Ok(Some(BString::from(combined)))
}

fn validate_patch_rel_path(path: &[u8]) -> Result<()> {
    if path.is_empty() || path.starts_with(b"/") || path.contains(&0) {
        return Err(Error::UnsupportedRepository(format!(
            "invalid patch path {:?}",
            BString::from(path)
        )));
    }
    for part in path.split(|&b| b == b'/') {
        if part.is_empty() || part == b"." || part == b".." || part.eq_ignore_ascii_case(b".git") {
            return Err(Error::UnsupportedRepository(format!(
                "patch path {:?} escapes or targets reserved `.git` metadata",
                BString::from(path)
            )));
        }
    }
    Ok(())
}

fn strip_path_components(path: &[u8], strip: usize) -> &[u8] {
    if strip == 0 {
        return path;
    }
    let mut rem = path;
    for _ in 0..strip {
        let Some(pos) = rem.iter().position(|&b| b == b'/') else {
            return rem;
        };
        rem = &rem[pos + 1..];
    }
    rem
}

fn unescape_c_path(inner: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(inner.len());
    let mut i = 0;
    while i < inner.len() {
        if inner[i] != b'\\' {
            out.push(inner[i]);
            i += 1;
            continue;
        }
        i += 1;
        if i >= inner.len() {
            out.push(b'\\');
            break;
        }
        match inner[i] {
            b'a' => out.push(0x07),
            b'b' => out.push(0x08),
            b'f' => out.push(0x0c),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'v' => out.push(0x0b),
            b'\\' => out.push(b'\\'),
            b'"' => out.push(b'"'),
            d if (b'0'..=b'7').contains(&d) => {
                let mut val = u16::from(d - b'0');
                for _ in 0..2 {
                    if i + 1 < inner.len() && (b'0'..=b'7').contains(&inner[i + 1]) {
                        i += 1;
                        val = val * 8 + u16::from(inner[i] - b'0');
                    } else {
                        break;
                    }
                }
                out.push(u8::try_from(val & 0xff).unwrap_or(0));
            }
            other => out.push(other),
        }
        i += 1;
    }
    out
}

fn trim_trailing_cr(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\r").unwrap_or(line)
}

fn parse_diff_git_paths(rest: &[u8]) -> Option<(&[u8], &[u8])> {
    let rest = trim_trailing_cr(rest);
    if rest.starts_with(b"\"") {
        // Quoted first path: find closing quote then space.
        let mut i = 1;
        while i < rest.len() {
            if rest[i] == b'\\' {
                i += 2;
                continue;
            }
            if rest[i] == b'"' {
                let first = &rest[..=i];
                let after = rest[i + 1..].strip_prefix(b" ")?;
                return Some((first, after));
            }
            i += 1;
        }
        return None;
    }
    // Common `a/<path> b/<path>` when equal after `a/`/`b/` prefixes or split on ` b/`.
    if rest.len() >= 5 && rest.starts_with(b"a/") {
        let len = rest.len();
        if len % 2 == 1 {
            let mid = len / 2;
            if rest[mid] == b' '
                && rest[mid + 1..].starts_with(b"b/")
                && rest[2..mid] == rest[mid + 3..]
            {
                return Some((&rest[..mid], &rest[mid + 1..]));
            }
        }
    }
    let pos = rest.find(b" b/")?;
    Some((&rest[..pos], &rest[pos + 1..]))
}

/// Parse one patch or series of file patches from `bytes`.
#[allow(clippy::too_many_lines)]
pub(crate) fn parse_patch_set(
    bytes: &[u8],
    strip: usize,
    directory: Option<&[u8]>,
    reverse: bool,
) -> Result<Vec<FilePatch>> {
    if bytes.len() > MAX_PATCH_BYTES {
        return Err(Error::UnsupportedRepository(
            "patch exceeds maximum supported object size".to_owned(),
        ));
    }
    let lines = split_lines_raw(bytes);
    let mut patches = Vec::new();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = trim_trailing_cr(line);

        if let Some(rest) = trimmed.strip_prefix(b"diff --git ") {
            let mut patch = FilePatch {
                old_path: None,
                new_path: None,
                old_mode: None,
                new_mode: None,
                old_index_hex: None,
                new_index_hex: None,
                kind: FileChangeKind::Modified,
                body: PatchBody::Empty,
            };
            if let Some((a_raw, b_raw)) = parse_diff_git_paths(rest) {
                patch.old_path = parse_patch_path(a_raw, strip, directory)?;
                patch.new_path = parse_patch_path(b_raw, strip, directory)?;
            }
            i += 1;

            // Parse extended headers until `--- `, `GIT binary patch`, or next `diff --git`.
            while i < lines.len() {
                let hline = trim_trailing_cr(lines[i]);
                if hline.starts_with(b"diff --git ")
                    || hline.starts_with(b"--- ")
                    || hline == b"GIT binary patch"
                {
                    break;
                }
                if let Some(m) = parse_header_mode(hline, b"old mode ") {
                    patch.old_mode = Some(m);
                } else if let Some(m) = parse_header_mode(hline, b"new mode ") {
                    patch.new_mode = Some(m);
                    patch.kind = FileChangeKind::ModeOnly;
                } else if let Some(m) = parse_header_mode(hline, b"new file mode ") {
                    patch.new_mode = Some(m);
                    patch.old_path = None;
                    patch.kind = FileChangeKind::Created;
                } else if let Some(m) = parse_header_mode(hline, b"deleted file mode ") {
                    patch.old_mode = Some(m);
                    patch.new_path = None;
                    patch.kind = FileChangeKind::Deleted;
                } else if let Some(p) = hline.strip_prefix(b"rename from ") {
                    patch.old_path = parse_patch_path(p, 0, directory)?;
                    patch.kind = FileChangeKind::Renamed;
                } else if let Some(p) = hline.strip_prefix(b"rename to ") {
                    patch.new_path = parse_patch_path(p, 0, directory)?;
                    patch.kind = FileChangeKind::Renamed;
                } else if let Some(p) = hline.strip_prefix(b"copy from ") {
                    patch.old_path = parse_patch_path(p, 0, directory)?;
                    patch.kind = FileChangeKind::Copied;
                } else if let Some(p) = hline.strip_prefix(b"copy to ") {
                    patch.new_path = parse_patch_path(p, 0, directory)?;
                    patch.kind = FileChangeKind::Copied;
                } else if let Some(idx_rest) = hline.strip_prefix(b"index ") {
                    parse_index_header(idx_rest, &mut patch);
                }
                i += 1;
            }

            // Optional `---`/`+++` lines + hunks, or `GIT binary patch`.
            if i < lines.len() && trim_trailing_cr(lines[i]) == b"GIT binary patch" {
                i += 1;
                patch.body = parse_binary_body(&lines, &mut i)?;
            } else {
                if i + 1 < lines.len()
                    && trim_trailing_cr(lines[i]).starts_with(b"--- ")
                    && trim_trailing_cr(lines[i + 1]).starts_with(b"+++ ")
                {
                    let old_hdr = trim_trailing_cr(lines[i])
                        .strip_prefix(b"--- ")
                        .unwrap_or_default();
                    let new_hdr = trim_trailing_cr(lines[i + 1])
                        .strip_prefix(b"+++ ")
                        .unwrap_or_default();
                    if old_hdr == b"/dev/null" {
                        patch.old_path = None;
                        patch.kind = FileChangeKind::Created;
                    } else if patch.old_path.is_none() {
                        patch.old_path = parse_patch_path(old_hdr, strip, directory)?;
                    }
                    if new_hdr == b"/dev/null" {
                        patch.new_path = None;
                        patch.kind = FileChangeKind::Deleted;
                    } else if patch.new_path.is_none() {
                        patch.new_path = parse_patch_path(new_hdr, strip, directory)?;
                    }
                    i += 2;
                }
                let hunks = parse_hunks(&lines, &mut i)?;
                if !hunks.is_empty() {
                    patch.body = PatchBody::Text { hunks };
                    if patch.kind == FileChangeKind::ModeOnly {
                        patch.kind = FileChangeKind::Modified;
                    }
                }
            }

            if reverse {
                reverse_patch(&mut patch);
            }
            patches.push(patch);
            continue;
        }

        // Plain unified diff without `diff --git` header (`--- <old>\n+++ <new>\n@@ ...`).
        if trimmed.starts_with(b"--- ")
            && i + 1 < lines.len()
            && trim_trailing_cr(lines[i + 1]).starts_with(b"+++ ")
        {
            let old_hdr = trimmed.strip_prefix(b"--- ").unwrap_or_default();
            let new_hdr = trim_trailing_cr(lines[i + 1])
                .strip_prefix(b"+++ ")
                .unwrap_or_default();
            let old_path = parse_patch_path(old_hdr, strip, directory)?;
            let new_path = parse_patch_path(new_hdr, strip, directory)?;
            let kind = match (old_path.is_some(), new_path.is_some()) {
                (false, true) => FileChangeKind::Created,
                (true, false) => FileChangeKind::Deleted,
                _ => FileChangeKind::Modified,
            };
            i += 2;
            let hunks = parse_hunks(&lines, &mut i)?;
            let mut patch = FilePatch {
                old_path,
                new_path,
                old_mode: None,
                new_mode: None,
                old_index_hex: None,
                new_index_hex: None,
                kind,
                body: if hunks.is_empty() {
                    PatchBody::Empty
                } else {
                    PatchBody::Text { hunks }
                },
            };
            if reverse {
                reverse_patch(&mut patch);
            }
            patches.push(patch);
            continue;
        }

        i += 1;
    }

    Ok(patches)
}

fn parse_header_mode(line: &[u8], prefix: &[u8]) -> Option<u32> {
    let rest = line.strip_prefix(prefix)?;
    let s = std::str::from_utf8(rest).ok()?.trim();
    u32::from_str_radix(s, 8).ok()
}

fn parse_index_header(rest: &[u8], patch: &mut FilePatch) {
    let s = String::from_utf8_lossy(rest);
    let mut parts = s.split_whitespace();
    let Some(range) = parts.next() else {
        return;
    };
    if let Some((old_h, new_h)) = range.split_once("..") {
        if !old_h.is_empty() && !old_h.chars().all(|c| c == '0') {
            patch.old_index_hex = Some(old_h.to_owned());
        }
        if !new_h.is_empty() && !new_h.chars().all(|c| c == '0') {
            patch.new_index_hex = Some(new_h.to_owned());
        }
    }
    if let Some(mode_str) = parts.next()
        && let Ok(m) = u32::from_str_radix(mode_str, 8)
    {
        if patch.old_mode.is_none() {
            patch.old_mode = Some(m);
        }
        if patch.new_mode.is_none() {
            patch.new_mode = Some(m);
        }
    }
}

fn reverse_patch(patch: &mut FilePatch) {
    std::mem::swap(&mut patch.old_path, &mut patch.new_path);
    std::mem::swap(&mut patch.old_mode, &mut patch.new_mode);
    std::mem::swap(&mut patch.old_index_hex, &mut patch.new_index_hex);
    patch.kind = match patch.kind {
        FileChangeKind::Created => FileChangeKind::Deleted,
        FileChangeKind::Deleted => FileChangeKind::Created,
        other => other,
    };
    match &mut patch.body {
        PatchBody::Text { hunks } => {
            for h in hunks {
                std::mem::swap(&mut h.old_start, &mut h.new_start);
                std::mem::swap(&mut h.old_count, &mut h.new_count);
                std::mem::swap(&mut h.old_missing_nl, &mut h.new_missing_nl);
                for line in &mut h.lines {
                    match line {
                        HunkLine::Add(b) => *line = HunkLine::Remove(std::mem::take(b)),
                        HunkLine::Remove(b) => *line = HunkLine::Add(std::mem::take(b)),
                        HunkLine::Context(_) => {}
                    }
                }
            }
        }
        PatchBody::Binary { forward, reverse } => {
            if let Some(rev) = reverse.take() {
                let fwd = std::mem::replace(forward, rev);
                *reverse = Some(fwd);
            }
        }
        PatchBody::Empty => {}
    }
}

fn parse_hunks(lines: &[&[u8]], idx: &mut usize) -> Result<Vec<PatchHunk>> {
    let mut hunks = Vec::new();
    while *idx < lines.len() {
        let trimmed = trim_trailing_cr(lines[*idx]);
        if !trimmed.starts_with(b"@@ ") {
            break;
        }
        let (old_start, old_count, new_start, new_count) = parse_hunk_header(trimmed)?;
        *idx += 1;

        let mut hunk = PatchHunk {
            old_start,
            old_count,
            new_start,
            new_count,
            old_missing_nl: false,
            new_missing_nl: false,
            lines: Vec::new(),
        };

        let mut seen_old = 0_usize;
        let mut seen_new = 0_usize;
        let mut last_kind: Option<u8> = None;

        while *idx < lines.len() && (seen_old < old_count || seen_new < new_count) {
            let l = lines[*idx];
            if l == b"\\ No newline at end of file" || l == b"\\ No newline at end of file\r" {
                match last_kind {
                    Some(b'-') => hunk.old_missing_nl = true,
                    Some(b'+') => hunk.new_missing_nl = true,
                    Some(b' ') => {
                        hunk.old_missing_nl = true;
                        hunk.new_missing_nl = true;
                    }
                    _ => {}
                }
                *idx += 1;
                continue;
            }
            if let Some(rest) = l.strip_prefix(b" ") {
                hunk.lines.push(HunkLine::Context(rest.to_vec()));
                seen_old += 1;
                seen_new += 1;
                last_kind = Some(b' ');
            } else if let Some(rest) = l.strip_prefix(b"-") {
                hunk.lines.push(HunkLine::Remove(rest.to_vec()));
                seen_old += 1;
                last_kind = Some(b'-');
            } else if let Some(rest) = l.strip_prefix(b"+") {
                hunk.lines.push(HunkLine::Add(rest.to_vec()));
                seen_new += 1;
                last_kind = Some(b'+');
            } else if l.is_empty() && seen_old < old_count && seen_new < new_count {
                // Some mail clients strip the single space on empty context lines.
                hunk.lines.push(HunkLine::Context(Vec::new()));
                seen_old += 1;
                seen_new += 1;
                last_kind = Some(b' ');
            } else {
                break;
            }
            *idx += 1;
        }

        // Consume trailing `\ No newline at end of file` right after the final `+`/` ` line.
        while *idx < lines.len() {
            let l = trim_trailing_cr(lines[*idx]);
            if l == b"\\ No newline at end of file" {
                match last_kind {
                    Some(b'-') => hunk.old_missing_nl = true,
                    Some(b'+') => hunk.new_missing_nl = true,
                    Some(b' ') => {
                        hunk.old_missing_nl = true;
                        hunk.new_missing_nl = true;
                    }
                    _ => {}
                }
                *idx += 1;
            } else {
                break;
            }
        }
        hunks.push(hunk);
    }
    Ok(hunks)
}

fn parse_hunk_header(line: &[u8]) -> Result<(usize, usize, usize, usize)> {
    let rest = line
        .strip_prefix(b"@@ ")
        .ok_or_else(|| Error::CorruptObject("malformed hunk header".to_owned()))?;
    let end = rest
        .find(b" @@")
        .ok_or_else(|| Error::CorruptObject("missing closing `@@` in hunk header".to_owned()))?;
    let span = std::str::from_utf8(&rest[..end])
        .map_err(|_| Error::CorruptObject("non-UTF-8 hunk coordinates".to_owned()))?;
    let mut parts = span.split_whitespace();
    let old_part = parts
        .next()
        .and_then(|s| s.strip_prefix('-'))
        .ok_or_else(|| Error::CorruptObject("missing old hunk range".to_owned()))?;
    let new_part = parts
        .next()
        .and_then(|s| s.strip_prefix('+'))
        .ok_or_else(|| Error::CorruptObject("missing new hunk range".to_owned()))?;

    let (old_start, old_count) = parse_range_pair(old_part)?;
    let (new_start, new_count) = parse_range_pair(new_part)?;
    Ok((old_start, old_count, new_start, new_count))
}

fn parse_range_pair(part: &str) -> Result<(usize, usize)> {
    if let Some((a, b)) = part.split_once(',') {
        let start = a
            .parse::<usize>()
            .map_err(|_| Error::CorruptObject("invalid hunk start line".to_owned()))?;
        let count = b
            .parse::<usize>()
            .map_err(|_| Error::CorruptObject("invalid hunk line count".to_owned()))?;
        Ok((start, count))
    } else {
        let start = part
            .parse::<usize>()
            .map_err(|_| Error::CorruptObject("invalid hunk start line".to_owned()))?;
        Ok((start, 1))
    }
}

fn parse_binary_body(lines: &[&[u8]], idx: &mut usize) -> Result<PatchBody> {
    let mut forward = None;
    let mut reverse = None;
    while *idx < lines.len() {
        let trimmed = trim_trailing_cr(lines[*idx]);
        if trimmed.is_empty() {
            *idx += 1;
            continue;
        }
        if trimmed.starts_with(b"diff --git ") || trimmed == b"-- " {
            break;
        }
        let is_literal = trimmed.starts_with(b"literal ");
        let is_delta = trimmed.starts_with(b"delta ");
        if !is_literal && !is_delta {
            break;
        }
        let size_str = trimmed
            .split(|&b| b == b' ')
            .nth(1)
            .and_then(|s| std::str::from_utf8(s).ok())
            .unwrap_or("0");
        let expected_size = size_str
            .parse::<usize>()
            .map_err(|_| Error::CorruptObject("invalid binary patch size".to_owned()))?;
        if expected_size > MAX_PATCH_BYTES {
            return Err(Error::UnsupportedRepository(
                "binary patch exceeds maximum object limit".to_owned(),
            ));
        }
        *idx += 1;
        let mut compressed = Vec::new();
        while *idx < lines.len() {
            let bline = trim_trailing_cr(lines[*idx]);
            *idx += 1;
            if bline.is_empty() {
                break;
            }
            let chunk = decode_git_base85_line(bline)?;
            compressed.extend_from_slice(&chunk);
            if compressed.len() > MAX_PATCH_BYTES {
                return Err(Error::CorruptObject("binary patch overflow".to_owned()));
            }
        }
        let mut decoded = Vec::with_capacity(expected_size.min(64 * 1024));
        let mut z = ZlibDecoder::new(compressed.as_slice()).take(expected_size as u64 + 1);
        z.read_to_end(&mut decoded).map_err(|e| {
            Error::CorruptObject(format!("corrupt zlib stream in binary patch: {e}"))
        })?;
        if decoded.len() != expected_size {
            return Err(Error::CorruptObject(
                "binary patch inflated size mismatch".to_owned(),
            ));
        }
        let hunk = if is_literal {
            BinaryHunk::Literal(decoded)
        } else {
            BinaryHunk::Delta(decoded)
        };
        if forward.is_none() {
            forward = Some(hunk);
        } else if reverse.is_none() {
            reverse = Some(hunk);
        }
    }
    let Some(fwd) = forward else {
        return Err(Error::CorruptObject(
            "empty GIT binary patch block".to_owned(),
        ));
    };
    Ok(PatchBody::Binary {
        forward: fwd,
        reverse,
    })
}

const B85_DECODE: [i8; 256] = {
    let alphabet =
        b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";
    let mut tbl = [-1_i8; 256];
    let mut idx = 0;
    while idx < alphabet.len() {
        #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
        {
            tbl[alphabet[idx] as usize] = idx as i8;
        }
        idx += 1;
    }
    tbl
};

/// Decode one line of Git's base85 binary patch encoding.
pub(crate) fn decode_git_base85_line(line: &[u8]) -> Result<Vec<u8>> {
    if line.is_empty() {
        return Ok(Vec::new());
    }
    let len_byte = line[0];
    let raw_len = match len_byte {
        b'A'..=b'Z' => usize::from(len_byte - b'A' + 1),
        b'a'..=b'z' => usize::from(len_byte - b'a' + 27),
        _ => {
            return Err(Error::CorruptObject(
                "invalid base85 length prefix".to_owned(),
            ));
        }
    };
    let rest = &line[1..];
    if rest.len() != raw_len.div_ceil(4) * 5 {
        return Err(Error::CorruptObject(
            "truncated or misaligned base85 line".to_owned(),
        ));
    }
    let mut out = Vec::with_capacity(raw_len);
    for group in rest.as_chunks::<5>().0 {
        let mut acc: u64 = 0;
        for &ch in group {
            let v = B85_DECODE[ch as usize];
            if v < 0 {
                return Err(Error::CorruptObject(
                    "invalid character in git base85 payload".to_owned(),
                ));
            }
            acc = acc * 85 + u64::try_from(v).unwrap_or(0);
        }
        let word = u32::try_from(acc)
            .map_err(|_| Error::CorruptObject("base85 group overflows u32".to_owned()))?;
        let bytes = word.to_be_bytes();
        let take = (raw_len - out.len()).min(4);
        out.extend_from_slice(&bytes[..take]);
    }
    Ok(out)
}

/// Apply one Git pack-style binary delta buffer to `base`.
pub(crate) fn apply_git_delta(base: &[u8], delta: &[u8]) -> Result<Vec<u8>> {
    let (expected_base, mut pos) = read_delta_size(delta, 0)?;
    if expected_base != base.len() {
        return Err(Error::CorruptObject(
            "binary patch base size mismatch".to_owned(),
        ));
    }
    let (target_size, next_pos) = read_delta_size(delta, pos)?;
    pos = next_pos;
    if target_size > MAX_PATCH_BYTES {
        return Err(Error::UnsupportedRepository(
            "delta target exceeds maximum object size".to_owned(),
        ));
    }
    let mut out = Vec::with_capacity(target_size.min(64 * 1024));
    while pos < delta.len() {
        let op = delta[pos];
        pos += 1;
        if op & 0x80 != 0 {
            let mut cp_off = 0_usize;
            let mut cp_len = 0_usize;
            for shift in 0..4 {
                if op & (1 << shift) != 0 {
                    let b = *delta.get(pos).ok_or_else(|| {
                        Error::CorruptObject("truncated delta copy offset".to_owned())
                    })?;
                    pos += 1;
                    cp_off |= usize::from(b) << (shift * 8);
                }
            }
            for shift in 0..3 {
                if op & (1 << (shift + 4)) != 0 {
                    let b = *delta.get(pos).ok_or_else(|| {
                        Error::CorruptObject("truncated delta copy size".to_owned())
                    })?;
                    pos += 1;
                    cp_len |= usize::from(b) << (shift * 8);
                }
            }
            if cp_len == 0 {
                cp_len = 0x10000;
            }
            if out
                .len()
                .checked_add(cp_len)
                .is_none_or(|n| n > target_size)
            {
                return Err(Error::CorruptObject("delta overflows target".to_owned()));
            }
            let slice = base
                .get(cp_off..cp_off.saturating_add(cp_len))
                .ok_or_else(|| Error::CorruptObject("delta copy out of base bounds".to_owned()))?;
            out.extend_from_slice(slice);
        } else if op != 0 {
            let n = usize::from(op);
            if out.len().checked_add(n).is_none_or(|len| len > target_size) {
                return Err(Error::CorruptObject("delta overflows target".to_owned()));
            }
            let slice = delta
                .get(pos..pos.saturating_add(n))
                .ok_or_else(|| Error::CorruptObject("truncated delta insert".to_owned()))?;
            pos += n;
            out.extend_from_slice(slice);
        } else {
            return Err(Error::CorruptObject("reserved delta opcode 0".to_owned()));
        }
    }
    if out.len() != target_size {
        return Err(Error::CorruptObject(
            "delta result size does not match header".to_owned(),
        ));
    }
    Ok(out)
}

fn read_delta_size(buf: &[u8], mut pos: usize) -> Result<(usize, usize)> {
    let mut size = 0_usize;
    let mut shift = 0_u32;
    loop {
        if shift >= usize::BITS {
            return Err(Error::CorruptObject("delta varint overflow".to_owned()));
        }
        let b = *buf
            .get(pos)
            .ok_or_else(|| Error::CorruptObject("truncated delta varint".to_owned()))?;
        pos += 1;
        let low = usize::from(b & 0x7f);
        let shifted = low
            .checked_shl(shift)
            .ok_or_else(|| Error::CorruptObject("delta varint overflow".to_owned()))?;
        if (shifted >> shift) != low {
            return Err(Error::CorruptObject("delta varint overflow".to_owned()));
        }
        size |= shifted;
        if b & 0x80 == 0 {
            return Ok((size, pos));
        }
        shift += 7;
    }
}

fn should_include_path(path: &[u8], include: &[String], exclude: &[String]) -> bool {
    if !include.is_empty()
        && !include
            .iter()
            .any(|pat| wildcard_match(pat.as_bytes(), path))
    {
        return false;
    }
    if exclude
        .iter()
        .any(|pat| wildcard_match(pat.as_bytes(), path))
    {
        return false;
    }
    true
}

fn wildcard_match(pat: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0, 0);
    let (mut star_p, mut star_t) = (None, 0);
    while t < text.len() {
        if p < pat.len() && (pat[p] == b'?' || pat[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pat.len() && pat[p] == b'*' {
            star_p = Some(p);
            star_t = t;
            p += 1;
        } else if let Some(sp) = star_p {
            p = sp + 1;
            star_t += 1;
            t = star_t;
        } else {
            return false;
        }
    }
    while p < pat.len() && pat[p] == b'*' {
        p += 1;
    }
    p == pat.len()
}

/// Plan applying `patches` against the repository's worktree or index.
#[allow(clippy::too_many_lines, clippy::similar_names)]
pub(crate) fn plan_apply(
    repo: &LocalRepository,
    index: &gix::index::State,
    patches: &[FilePatch],
    opts: &ApplyOptions,
) -> Result<ApplyPlan> {
    if patches.is_empty() && !opts.allow_empty && !opts.stat && !opts.numstat && !opts.summary {
        return Err(Error::UnsupportedRepository(
            "No valid patches in input.".to_owned(),
        ));
    }

    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let mut ops = Vec::new();
    let mut conflicts = Vec::new();
    let mut stats = Vec::new();
    let mut warnings = Vec::new();
    let mut virtual_files: std::collections::BTreeMap<BString, Option<(Vec<u8>, u32)>> =
        std::collections::BTreeMap::new();

    for patch in patches {
        let display_rel = patch
            .new_path
            .clone()
            .or_else(|| patch.old_path.clone())
            .ok_or_else(|| {
                Error::CorruptObject("patch entry has neither old nor new path".to_owned())
            })?;
        if !should_include_path(display_rel.as_slice(), &opts.include, &opts.exclude) {
            continue;
        }

        let (ins, del, is_bin) = match &patch.body {
            PatchBody::Text { hunks } => {
                let mut a = 0;
                let mut d = 0;
                for h in hunks {
                    for line in &h.lines {
                        match line {
                            HunkLine::Add(_) => a += 1,
                            HunkLine::Remove(_) => d += 1,
                            HunkLine::Context(_) => {}
                        }
                    }
                }
                (a, d, false)
            }
            PatchBody::Binary { .. } => (0, 0, true),
            PatchBody::Empty => (0, 0, false),
        };
        stats.push(FileStat {
            path: display_rel.clone(),
            old_path: patch.old_path.clone(),
            insertions: ins,
            deletions: del,
            is_binary: is_bin,
            kind: patch.kind,
            old_mode: patch.old_mode,
            new_mode: patch.new_mode,
        });

        if opts.stat || opts.numstat || opts.summary {
            // Stat/numstat/summary can still proceed even if paths aren't applied, unless `--check` is also set.
            if !opts.check_only {
                continue;
            }
        }

        match patch.kind {
            FileChangeKind::Created => {
                let target_path = patch.new_path.as_ref().expect("created has new_path");
                let existing = read_current_entry(
                    repo,
                    index,
                    &mut reader,
                    &virtual_files,
                    opts.cached,
                    target_path.as_bstr(),
                )?;
                if existing.is_some() {
                    return Err(Error::UnsupportedRepository(format!(
                        "apply error: {}: already exists in working directory",
                        escape_rel(target_path.as_bytes())
                    )));
                }
                let new_bytes = apply_body_to_bytes(
                    &[],
                    &patch.body,
                    opts,
                    target_path.as_bytes(),
                    &mut warnings,
                )?;
                let mode = patch.new_mode.unwrap_or(0o100_644);
                virtual_files.insert(target_path.clone(), Some((new_bytes.clone(), mode)));
                ops.push(PlannedFileOp {
                    rel_path: target_path.clone(),
                    write: Some((new_bytes, mode)),
                    rename_from: None,
                });
            }
            FileChangeKind::Deleted => {
                let old_path = patch.old_path.as_ref().expect("deleted has old_path");
                let Some((cur_bytes, _cur_mode)) = read_current_entry(
                    repo,
                    index,
                    &mut reader,
                    &virtual_files,
                    opts.cached,
                    old_path.as_bstr(),
                )?
                else {
                    return Err(Error::UnsupportedRepository(format!(
                        "apply error: {}: does not exist in working directory",
                        escape_rel(old_path.as_bytes())
                    )));
                };
                let after = apply_body_to_bytes(
                    &cur_bytes,
                    &patch.body,
                    opts,
                    old_path.as_bytes(),
                    &mut warnings,
                )?;
                if !after.is_empty() {
                    return Err(Error::UnsupportedRepository(format!(
                        "apply error: patch failed: {}",
                        escape_rel(old_path.as_bytes())
                    )));
                }
                virtual_files.insert(old_path.clone(), None);
                ops.push(PlannedFileOp {
                    rel_path: old_path.clone(),
                    write: None,
                    rename_from: None,
                });
            }
            FileChangeKind::ModeOnly => {
                let rel = patch.new_path.as_ref().expect("mode-only has path");
                let Some((cur_bytes, _)) = read_current_entry(
                    repo,
                    index,
                    &mut reader,
                    &virtual_files,
                    opts.cached,
                    rel.as_bstr(),
                )?
                else {
                    return Err(Error::UnsupportedRepository(format!(
                        "apply error: {}: does not exist in working directory",
                        escape_rel(rel.as_bytes())
                    )));
                };
                let new_mode = patch.new_mode.unwrap_or(0o100_644);
                virtual_files.insert(rel.clone(), Some((cur_bytes.clone(), new_mode)));
                ops.push(PlannedFileOp {
                    rel_path: rel.clone(),
                    write: Some((cur_bytes, new_mode)),
                    rename_from: None,
                });
            }
            FileChangeKind::Modified | FileChangeKind::Renamed | FileChangeKind::Copied => {
                let src_path = patch
                    .old_path
                    .as_ref()
                    .or(patch.new_path.as_ref())
                    .expect("source path");
                let dst_path = patch
                    .new_path
                    .as_ref()
                    .or(patch.old_path.as_ref())
                    .expect("dest path");
                let Some((cur_bytes, cur_mode)) = read_current_entry(
                    repo,
                    index,
                    &mut reader,
                    &virtual_files,
                    opts.cached,
                    src_path.as_bstr(),
                )?
                else {
                    return Err(Error::UnsupportedRepository(format!(
                        "apply error: {}: does not exist in working directory",
                        escape_rel(src_path.as_bytes())
                    )));
                };

                match apply_body_to_bytes(
                    &cur_bytes,
                    &patch.body,
                    opts,
                    dst_path.as_bytes(),
                    &mut warnings,
                ) {
                    Ok(new_bytes) => {
                        let new_mode = patch.new_mode.unwrap_or(cur_mode);
                        if patch.kind == FileChangeKind::Renamed && src_path != dst_path {
                            virtual_files.insert(src_path.clone(), None);
                            ops.push(PlannedFileOp {
                                rel_path: src_path.clone(),
                                write: None,
                                rename_from: None,
                            });
                        }
                        virtual_files.insert(dst_path.clone(), Some((new_bytes.clone(), new_mode)));
                        ops.push(PlannedFileOp {
                            rel_path: dst_path.clone(),
                            write: Some((new_bytes, new_mode)),
                            rename_from: (patch.kind == FileChangeKind::Renamed
                                && src_path != dst_path)
                                .then(|| src_path.clone()),
                        });
                    }
                    Err(err) if opts.three_way => {
                        // Fall back to 3-way merge using `index <old_hex>..` ancestor if available.
                        let Some(base_hex) = &patch.old_index_hex else {
                            return Err(err);
                        };
                        let Some(base_oid) = reader.lookup_abbreviated(base_hex)? else {
                            return Err(err);
                        };
                        let base_bytes = reader.read_expected(base_oid, ObjectKind::Blob)?;
                        let theirs_bytes = apply_body_to_bytes(
                            &base_bytes,
                            &patch.body,
                            opts,
                            dst_path.as_bytes(),
                            &mut warnings,
                        )?;
                        let base_mode = patch.old_mode.unwrap_or(cur_mode);
                        let their_mode = patch.new_mode.unwrap_or(cur_mode);

                        let mut intern = gix::diff::blob::InternedInput::default();
                        let merge = Merge::new(
                            &mut intern,
                            &cur_bytes,
                            &base_bytes,
                            &theirs_bytes,
                            gix::diff::blob::Algorithm::Myers,
                        );
                        let mut merged_out = Vec::new();
                        let labels = Labels {
                            ancestor: Some("ancestor".into()),
                            current: Some("ours".into()),
                            other: Some("theirs".into()),
                        };
                        let resolution = merge.run(
                            &mut merged_out,
                            labels,
                            Conflict::Keep {
                                style: ConflictStyle::Merge,
                                marker_size: std::num::NonZeroU8::new(7).expect("7 != 0"),
                            },
                        );
                        match resolution {
                            Resolution::Complete | Resolution::CompleteWithAutoResolvedConflict => {
                                let new_mode = patch.new_mode.unwrap_or(cur_mode);
                                virtual_files
                                    .insert(dst_path.clone(), Some((merged_out.clone(), new_mode)));
                                ops.push(PlannedFileOp {
                                    rel_path: dst_path.clone(),
                                    write: Some((merged_out, new_mode)),
                                    rename_from: None,
                                });
                            }
                            Resolution::Conflict => {
                                conflicts.push(ConflictEntry {
                                    rel_path: dst_path.clone(),
                                    base_bytes: Some((base_bytes, base_mode)),
                                    ours_bytes: Some((cur_bytes, cur_mode)),
                                    theirs_bytes: Some((theirs_bytes, their_mode)),
                                    merged_worktree: merged_out,
                                    merged_mode: cur_mode,
                                });
                            }
                        }
                    }
                    Err(err) => return Err(err),
                }
            }
        }
    }

    Ok(ApplyPlan {
        ops,
        conflicts,
        stats,
        warnings,
    })
}

fn read_current_entry(
    repo: &LocalRepository,
    index: &gix::index::State,
    reader: &mut BoundedReader,
    virtual_files: &std::collections::BTreeMap<BString, Option<(Vec<u8>, u32)>>,
    cached: bool,
    rel: &BStr,
) -> Result<Option<(Vec<u8>, u32)>> {
    if let Some(v) = virtual_files.get(rel) {
        return Ok(v.clone());
    }
    if cached {
        if let Some(entry) = index.entry_by_path(rel) {
            let oid = GitOid::from_raw(entry.id.as_slice(), repo.object_format())?;
            let data = reader.read_expected(oid, ObjectKind::Blob)?;
            return Ok(Some((data, entry.mode.bits())));
        }
        return Ok(None);
    }
    let full = repo
        .workdir()
        .join(Path::new(std::ffi::OsStr::from_bytes(rel.as_bytes())));
    match std::fs::symlink_metadata(&full) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let target = std::fs::read_link(&full)?;
            Ok(Some((
                target.into_os_string().into_encoded_bytes(),
                0o120_000,
            )))
        }
        Ok(meta) if meta.is_file() => {
            let bytes = std::fs::read(&full)?;
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                if meta.permissions().mode() & 0o111 != 0 {
                    0o100_755
                } else {
                    0o100_644
                }
            };
            #[cfg(not(unix))]
            let mode = 0o100_644;
            Ok(Some((bytes, mode)))
        }
        Ok(_) => Err(Error::UnsupportedRepository(format!(
            "{} is a directory, not a file",
            escape_rel(rel.as_bytes())
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn escape_rel(path: &[u8]) -> String {
    String::from_utf8_lossy(path).into_owned()
}

fn apply_body_to_bytes(
    base: &[u8],
    body: &PatchBody,
    opts: &ApplyOptions,
    rel_path: &[u8],
    warnings: &mut Vec<String>,
) -> Result<Vec<u8>> {
    match body {
        PatchBody::Empty => Ok(base.to_vec()),
        PatchBody::Binary { forward, .. } => match forward {
            BinaryHunk::Literal(bytes) => Ok(bytes.clone()),
            BinaryHunk::Delta(delta) => apply_git_delta(base, delta),
        },
        PatchBody::Text { hunks } => apply_text_hunks(base, hunks, opts, rel_path, warnings),
    }
}

fn split_text_lines_with_nl(data: &[u8]) -> (Vec<Vec<u8>>, bool) {
    if data.is_empty() {
        return (Vec::new(), false);
    }
    let has_trailing_nl = data.ends_with(b"\n");
    let slice = if has_trailing_nl {
        &data[..data.len() - 1]
    } else {
        data
    };
    let lines = slice.split(|&b| b == b'\n').map(<[u8]>::to_vec).collect();
    (lines, !has_trailing_nl)
}

#[allow(clippy::too_many_lines)]
fn apply_text_hunks(
    base: &[u8],
    hunks: &[PatchHunk],
    opts: &ApplyOptions,
    rel_path: &[u8],
    warnings: &mut Vec<String>,
) -> Result<Vec<u8>> {
    let (mut lines, mut missing_nl) = split_text_lines_with_nl(base);
    let mut offset: isize = 0;

    for (hunk_idx, hunk) in hunks.iter().enumerate() {
        let mut old_seq: Vec<&[u8]> = Vec::new();
        let mut new_seq: Vec<Vec<u8>> = Vec::new();
        for (line_no, l) in hunk.lines.iter().enumerate() {
            match l {
                HunkLine::Context(b) => {
                    old_seq.push(b.as_slice());
                    new_seq.push(b.clone());
                }
                HunkLine::Remove(b) => {
                    old_seq.push(b.as_slice());
                }
                HunkLine::Add(b) => {
                    let fixed = check_and_fix_whitespace(
                        b,
                        opts.whitespace,
                        rel_path,
                        hunk.new_start + line_no,
                        warnings,
                    )?;
                    new_seq.push(fixed);
                }
            }
        }

        if old_seq.is_empty() {
            // Pure insertion (usually new file).
            let pos = hunk.old_start.min(lines.len());
            lines.splice(pos..pos, new_seq);
            missing_nl = hunk.new_missing_nl;
            offset += isize::try_from(hunk.new_count).unwrap_or(0);
            continue;
        }

        let hint = if hunk.old_start == 0 {
            0
        } else {
            let signed_hint = isize::try_from(hunk.old_start - 1).unwrap_or(0) + offset;
            usize::try_from(signed_hint.max(0)).unwrap_or(0)
        };
        let Some(pos) = find_hunk_position(&lines, &old_seq, hint) else {
            return Err(Error::UnsupportedRepository(format!(
                "apply error: patch failed: {}:{}",
                escape_rel(rel_path),
                hunk.old_start
            )));
        };

        let at_eof = pos + old_seq.len() == lines.len();
        if at_eof && hunk.old_missing_nl != missing_nl && !opts.inaccurate_eof {
            return Err(Error::UnsupportedRepository(format!(
                "apply error: patch failed (EOF newline mismatch): {}#{}",
                escape_rel(rel_path),
                hunk_idx + 1
            )));
        }

        let delta_len = isize::try_from(new_seq.len()).unwrap_or(0)
            - isize::try_from(old_seq.len()).unwrap_or(0);
        lines.splice(pos..pos + old_seq.len(), new_seq);
        if at_eof || pos + hunk.new_count == lines.len() {
            missing_nl = hunk.new_missing_nl;
        }
        offset += delta_len;
    }

    if lines.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        out.extend_from_slice(l);
        if i + 1 < lines.len() || !missing_nl {
            out.push(b'\n');
        }
    }
    Ok(out)
}

fn find_hunk_position(lines: &[Vec<u8>], needle: &[&[u8]], hint: usize) -> Option<usize> {
    if needle.len() > lines.len() {
        return None;
    }
    let max_pos = lines.len() - needle.len();
    let clamped = hint.min(max_pos);
    let matches_at = |idx: usize| -> bool {
        lines[idx..idx + needle.len()]
            .iter()
            .zip(needle.iter())
            .all(|(a, b)| a.as_slice() == *b)
    };
    if matches_at(clamped) {
        return Some(clamped);
    }
    let max_dist = clamped.max(max_pos - clamped);
    for d in 1..=max_dist {
        if let Some(pos) = clamped.checked_add(d)
            && pos <= max_pos
            && matches_at(pos)
        {
            return Some(pos);
        }
        if let Some(pos) = clamped.checked_sub(d)
            && matches_at(pos)
        {
            return Some(pos);
        }
    }
    None
}

fn check_and_fix_whitespace(
    line: &[u8],
    mode: WhitespaceMode,
    rel_path: &[u8],
    line_num: usize,
    warnings: &mut Vec<String>,
) -> Result<Vec<u8>> {
    let has_trailing = line.last().is_some_and(|&b| b == b' ' || b == b'\t');
    let has_space_before_tab = line.windows(2).any(|w| w == b" \t");
    if !has_trailing && !has_space_before_tab {
        return Ok(line.to_vec());
    }
    match mode {
        WhitespaceMode::Nowarn => Ok(line.to_vec()),
        WhitespaceMode::Warn => {
            warnings.push(format!(
                "{}:{line_num}: trailing whitespace.",
                escape_rel(rel_path)
            ));
            Ok(line.to_vec())
        }
        WhitespaceMode::Error | WhitespaceMode::ErrorAll => {
            Err(Error::UnsupportedRepository(format!(
                "{}:{line_num}: trailing whitespace error",
                escape_rel(rel_path)
            )))
        }
        WhitespaceMode::Fix => {
            let mut end = line.len();
            while end > 0 && (line[end - 1] == b' ' || line[end - 1] == b'\t') {
                end -= 1;
            }
            Ok(line[..end].to_vec())
        }
    }
}

/// Format `--stat`, `--numstat`, and `--summary` output for `--check`/stat runs.
#[allow(clippy::too_many_lines)]
pub(crate) fn format_stat_summary(
    stats: &[FileStat],
    want_stat: bool,
    want_numstat: bool,
    want_summary: bool,
) -> Vec<u8> {
    let mut out = Vec::new();
    if want_numstat {
        for s in stats {
            let p = crate::plumbing::ls_files::quote_git_path(s.path.as_slice());
            if s.is_binary {
                out.extend_from_slice(b"-\t-\t");
            } else {
                out.extend_from_slice(format!("{}\t{}\t", s.insertions, s.deletions).as_bytes());
            }
            out.extend_from_slice(&p);
            out.push(b'\n');
        }
    }
    if want_stat {
        let max_name = stats
            .iter()
            .map(|s| s.path.len())
            .max()
            .unwrap_or(0)
            .min(50);
        let mut total_ins = 0_usize;
        let mut total_del = 0_usize;
        for s in stats {
            total_ins += s.insertions;
            total_del += s.deletions;
            if s.is_binary {
                out.extend_from_slice(
                    format!(" {:<max_name$} | Bin\n", escape_rel(s.path.as_slice())).as_bytes(),
                );
            } else {
                let total = s.insertions + s.deletions;
                let graph_len = total.min(40);
                let plus_count = (s.insertions * graph_len + total / 2)
                    .checked_div(total)
                    .unwrap_or(0);
                let minus_count = graph_len.saturating_sub(plus_count);
                let graph = format!("{}{}", "+".repeat(plus_count), "-".repeat(minus_count));
                out.extend_from_slice(
                    format!(
                        " {:<max_name$} | {total} {graph}\n",
                        escape_rel(s.path.as_slice())
                    )
                    .as_bytes(),
                );
            }
        }
        let n = stats.len();
        let fword = if n == 1 { "file" } else { "files" };
        let mut summary_parts = vec![format!(" {n} {fword} changed")];
        if total_ins > 0 {
            let iw = if total_ins == 1 {
                "insertion"
            } else {
                "insertions"
            };
            summary_parts.push(format!("{total_ins} {iw}(+)"));
        }
        if total_del > 0 {
            let dw = if total_del == 1 {
                "deletion"
            } else {
                "deletions"
            };
            summary_parts.push(format!("{total_del} {dw}(-)"));
        }
        out.extend_from_slice(summary_parts.join(", ").as_bytes());
        out.push(b'\n');
    }
    if want_summary {
        for s in stats {
            match s.kind {
                FileChangeKind::Created => {
                    let m = s.new_mode.unwrap_or(0o100_644);
                    out.extend_from_slice(
                        format!(" create mode {m:06o} {}\n", escape_rel(s.path.as_slice()))
                            .as_bytes(),
                    );
                }
                FileChangeKind::Deleted => {
                    let m = s.old_mode.unwrap_or(0o100_644);
                    out.extend_from_slice(
                        format!(" delete mode {m:06o} {}\n", escape_rel(s.path.as_slice()))
                            .as_bytes(),
                    );
                }
                FileChangeKind::Renamed => {
                    out.extend_from_slice(
                        format!(
                            " rename {} => {}\n",
                            s.old_path
                                .as_ref()
                                .map_or_else(String::new, |p| escape_rel(p.as_slice())),
                            escape_rel(s.path.as_slice())
                        )
                        .as_bytes(),
                    );
                }
                FileChangeKind::Copied => {
                    out.extend_from_slice(
                        format!(
                            " copy {} => {}\n",
                            s.old_path
                                .as_ref()
                                .map_or_else(String::new, |p| escape_rel(p.as_slice())),
                            escape_rel(s.path.as_slice())
                        )
                        .as_bytes(),
                    );
                }
                FileChangeKind::ModeOnly => {
                    out.extend_from_slice(
                        format!(
                            " mode change {:06o} => {:06o} {}\n",
                            s.old_mode.unwrap_or(0o100_644),
                            s.new_mode.unwrap_or(0o100_644),
                            escape_rel(s.path.as_slice())
                        )
                        .as_bytes(),
                    );
                }
                FileChangeKind::Modified => {}
            }
        }
    }
    out
}

/// Parsed mailbox message from `git am` input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MboxMessage {
    pub(crate) author_name: BString,
    pub(crate) author_email: BString,
    pub(crate) author_date_raw: BString,
    pub(crate) author_timestamp: Option<i64>,
    pub(crate) author_tz_minutes: i16,
    pub(crate) subject: BString,
    pub(crate) body: BString,
    pub(crate) patch_bytes: Vec<u8>,
    pub(crate) raw_email: Vec<u8>,
}

/// Split an mbox byte stream on UNIX `From ` envelope lines.
pub(crate) fn split_mbox(bytes: &[u8]) -> Vec<Vec<u8>> {
    let lines = split_lines_raw(bytes);
    let mut messages: Vec<Vec<u8>> = Vec::new();
    let mut current: Vec<u8> = Vec::new();

    for line in lines {
        let trimmed = trim_trailing_cr(line);
        if is_mbox_from_separator(trimmed) && !current.is_empty() {
            messages.push(std::mem::take(&mut current));
        }
        current.extend_from_slice(line);
        current.push(b'\n');
    }
    if !current.is_empty() {
        messages.push(current);
    }
    messages
}

fn is_mbox_from_separator(line: &[u8]) -> bool {
    // Git mbox uses `From <hex> Mon Sep 17 00:00:00 2001` or classic `From <addr> <ctime>`.
    let Some(rest) = line.strip_prefix(b"From ") else {
        return false;
    };
    let mut parts = rest.split(|&b| b == b' ').filter(|p| !p.is_empty());
    let Some(_sender) = parts.next() else {
        return false;
    };
    parts.next().is_some()
}

/// Parse one RFC 2822 email / `format-patch` message into author, subject, body, and patch diff.
#[allow(clippy::too_many_lines)]
pub(crate) fn parse_mailinfo(
    raw: &[u8],
    keep_subject: bool,
    scissors: bool,
    signoff: Option<&str>,
) -> MboxMessage {
    let lines = split_lines_raw(raw);
    let mut idx = 0;
    if idx < lines.len() && is_mbox_from_separator(trim_trailing_cr(lines[idx])) {
        idx += 1;
    }

    // Parse unfolded headers up to first blank line.
    let mut headers: Vec<(String, Vec<u8>)> = Vec::new();
    while idx < lines.len() {
        let trimmed = trim_trailing_cr(lines[idx]);
        idx += 1;
        if trimmed.is_empty() {
            break;
        }
        if (trimmed[0] == b' ' || trimmed[0] == b'\t') && !headers.is_empty() {
            if let Some((_, prev_val)) = headers.last_mut() {
                prev_val.push(b' ');
                prev_val.extend_from_slice(trimmed.trim_ascii_start());
            }
            continue;
        }
        if let Some(colon) = trimmed.iter().position(|&b| b == b':') {
            let key = String::from_utf8_lossy(&trimmed[..colon]).to_ascii_lowercase();
            let val = trimmed[colon + 1..].trim_ascii_start().to_vec();
            headers.push((key, val));
        }
    }

    let mut raw_from = Vec::new();
    let mut raw_date = Vec::new();
    let mut raw_subj = Vec::new();
    for (k, v) in headers {
        match k.as_str() {
            "from" => raw_from = decode_rfc2047(&v),
            "date" => raw_date = v,
            "subject" => raw_subj = decode_rfc2047(&v),
            _ => {}
        }
    }

    let (author_name, author_email) = parse_from_header(&raw_from);
    let parsed_date = parse_rfc2822_date(&raw_date);
    let mut subject = if keep_subject {
        raw_subj
    } else {
        strip_subject_patch_prefix(&raw_subj)
    };

    // Split message body vs patch diff (starting at `---` separator or first `diff --git` / `--- `).
    let mut body_lines: Vec<&[u8]> = Vec::new();
    let mut patch_start_idx = lines.len();
    let mut scan = idx;

    while scan < lines.len() {
        let trimmed = trim_trailing_cr(lines[scan]);
        if trimmed == b"---"
            || trimmed.starts_with(b"diff --git ")
            || (trimmed.starts_with(b"--- ")
                && scan + 1 < lines.len()
                && trim_trailing_cr(lines[scan + 1]).starts_with(b"+++ "))
        {
            patch_start_idx = scan;
            break;
        }
        if scissors && is_scissors_line(trimmed) {
            body_lines.clear();
            scan += 1;
            continue;
        }
        body_lines.push(trimmed);
        scan += 1;
    }

    // Consume optional in-body `From:` / `Subject:` / `Date:` overrides before body text.
    let mut body_start = 0;
    while body_start < body_lines.len() && body_lines[body_start].is_empty() {
        body_start += 1;
    }
    let body_slice = &body_lines[body_start..];
    let mut clean_body = Vec::new();
    for (j, line) in body_slice.iter().enumerate() {
        if j > 0 {
            clean_body.push(b'\n');
        }
        clean_body.extend_from_slice(line);
    }
    while clean_body.ends_with(b"\n") {
        clean_body.pop();
    }

    if let Some(so) = signoff {
        let sig_line = format!("Signed-off-by: {so}");
        if !String::from_utf8_lossy(&clean_body).contains(&sig_line) {
            if !clean_body.is_empty() {
                clean_body.extend_from_slice(b"\n\n");
            }
            clean_body.extend_from_slice(sig_line.as_bytes());
        }
    }

    if subject.is_empty() {
        subject = b"(no subject)".to_vec();
    }

    let mut patch_bytes = Vec::new();
    for line in &lines[patch_start_idx..] {
        patch_bytes.extend_from_slice(line);
        patch_bytes.push(b'\n');
    }

    MboxMessage {
        author_name: BString::from(author_name),
        author_email: BString::from(author_email),
        author_date_raw: BString::from(raw_date),
        author_timestamp: parsed_date.map(|(t, _)| t),
        author_tz_minutes: parsed_date.map_or(0, |(_, tz)| tz),
        subject: BString::from(subject),
        body: BString::from(clean_body),
        patch_bytes,
        raw_email: raw.to_vec(),
    }
}

fn is_scissors_line(line: &[u8]) -> bool {
    line.windows(2)
        .any(|w| w == b">8" || w == b"8<" || w == b"%<")
        && line.windows(4).any(|w| w == b"----")
}

fn parse_from_header(raw: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let trimmed = raw.trim_ascii();
    if let Some(lt) = trimmed.iter().position(|&b| b == b'<')
        && let Some(gt_rel) = trimmed[lt + 1..].iter().position(|&b| b == b'>')
    {
        let email = trimmed[lt + 1..lt + 1 + gt_rel].trim_ascii().to_vec();
        let mut name = trimmed[..lt].trim_ascii();
        if name.starts_with(b"\"") && name.ends_with(b"\"") && name.len() >= 2 {
            name = &name[1..name.len() - 1];
        }
        return (name.to_vec(), email);
    }
    if let Some(lp) = trimmed.iter().position(|&b| b == b'(')
        && let Some(rp) = trimmed[lp + 1..].iter().rposition(|&b| b == b')')
    {
        let email = trimmed[..lp].trim_ascii().to_vec();
        let name = trimmed[lp + 1..lp + 1 + rp].trim_ascii().to_vec();
        return (name, email);
    }
    (Vec::new(), trimmed.to_vec())
}

fn strip_subject_patch_prefix(raw: &[u8]) -> Vec<u8> {
    let mut s = raw.trim_ascii();
    // Strip repeated `Re:` / `[PATCH ...]` prefixes.
    loop {
        let lower_re = s.get(..3).is_some_and(|p| p.eq_ignore_ascii_case(b"re:"));
        if lower_re {
            s = s[3..].trim_ascii_start();
            continue;
        }
        if s.starts_with(b"[")
            && let Some(close) = s.iter().position(|&b| b == b']')
        {
            s = s[close + 1..].trim_ascii_start();
            continue;
        }
        break;
    }
    s.to_vec()
}

fn decode_rfc2047(raw: &[u8]) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(raw) else {
        return raw.to_vec();
    };
    if !text.contains("=?") {
        return raw.to_vec();
    }
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("=?") {
        out.extend_from_slice(&rest.as_bytes()[..start]);
        let after = &rest[start + 2..];
        let Some(q1) = after.find('?') else {
            out.extend_from_slice(b"=?");
            rest = after;
            continue;
        };
        let after_cs = &after[q1 + 1..];
        let Some(q2) = after_cs.find('?') else {
            out.extend_from_slice(b"=?");
            rest = after;
            continue;
        };
        let enc = &after_cs[..q2];
        let body_start = &after_cs[q2 + 1..];
        let Some(end) = body_start.find("?=") else {
            out.extend_from_slice(rest.as_bytes()[start..].as_ref());
            return out;
        };
        let payload = &body_start[..end];
        if enc.eq_ignore_ascii_case("Q") {
            out.extend_from_slice(&decode_q_encoding(payload.as_bytes()));
        } else if enc.eq_ignore_ascii_case("B") {
            out.extend_from_slice(&decode_base64(payload.as_bytes()));
        } else {
            out.extend_from_slice(payload.as_bytes());
        }
        rest = &body_start[end + 2..];
    }
    out.extend_from_slice(rest.as_bytes());
    out
}

fn decode_q_encoding(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'_' => out.push(b' '),
            b'=' if i + 2 < bytes.len() => {
                if let (Some(h), Some(l)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                    out.push((h << 4) | l);
                    i += 3;
                    continue;
                }
                out.push(b'=');
            }
            other => out.push(other),
        }
        i += 1;
    }
    out
}

fn decode_base64(bytes: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(bytes.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits: u8 = 0;
    for &b in bytes {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => continue,
        };
        acc = (acc << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            buf.push(u8::try_from((acc >> bits) & 0xff).unwrap_or(0));
        }
    }
    buf
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Format Unix timestamp + timezone offset as Git RFC 2822 `Date:` string.
pub(crate) fn format_rfc2822_date(ts: i64, offset_minutes: i16) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let local = ts.saturating_add(i64::from(offset_minutes) * 60);
    let days = local.div_euclid(86_400);
    let rem = local.rem_euclid(86_400);
    let wday = usize::try_from(days.rem_euclid(7)).unwrap_or(0);
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;

    let z = days.saturating_add(719_468);
    let era = z.div_euclid(146_097);
    let doe = u64::try_from(z.rem_euclid(146_097)).unwrap_or(0);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = yoe.cast_signed() + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        y += 1;
    }

    let sign = if offset_minutes < 0 { '-' } else { '+' };
    let abs = offset_minutes.unsigned_abs();
    let month_name = MONTHS[usize::try_from(month.saturating_sub(1))
        .unwrap_or(0)
        .min(11)];
    format!(
        "{}, {} {} {:04} {:02}:{:02}:{:02} {}{:02}{:02}",
        DAYS[wday],
        day,
        month_name,
        y,
        hour,
        min,
        sec,
        sign,
        abs / 60,
        abs % 60
    )
}

/// Parse an RFC 2822 date string back into `(unix_timestamp, tz_offset_minutes)`.
pub(crate) fn parse_rfc2822_date(raw: &[u8]) -> Option<(i64, i16)> {
    let s = std::str::from_utf8(raw).ok()?.trim();
    // Accept optional weekday comma prefix `Tue, 14 Nov 2023 22:13:20 +0000`.
    let body = s.split_once(',').map_or(s, |(_, r)| r).trim();
    let parts: Vec<&str> = body.split_whitespace().collect();
    if parts.len() < 4 {
        return None;
    }
    let day: i64 = parts[0].parse().ok()?;
    let month: i64 = match parts[1].to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let year = i64::from(parts[2].parse::<i32>().ok()?);
    let hms: Vec<&str> = parts[3].split(':').collect();
    if hms.len() < 2 {
        return None;
    }
    let hour: i64 = hms[0].parse().ok()?;
    let min: i64 = hms[1].parse().ok()?;
    let sec: i64 = hms.get(2).copied().unwrap_or("0").parse().ok()?;
    if !(1..=31).contains(&day)
        || !(0..24).contains(&hour)
        || !(0..60).contains(&min)
        || !(0..=60).contains(&sec)
    {
        return None;
    }
    let tz_str = parts.get(4).copied().unwrap_or("+0000");
    let tz_mins = parse_tz_offset(tz_str)?;

    let mut y = year;
    if month <= 2 {
        y -= 1;
    }
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let local_ts = days * 86_400 + hour * 3600 + min * 60 + sec;
    Some((local_ts - i64::from(tz_mins) * 60, tz_mins))
}

fn parse_tz_offset(tz: &str) -> Option<i16> {
    if tz == "UTC" || tz == "GMT" || tz == "UT" || tz == "Z" {
        return Some(0);
    }
    let sign: i16 = if tz.starts_with('-') { -1 } else { 1 };
    let digits = tz.trim_start_matches(['+', '-']);
    if digits.len() == 4 && digits.bytes().all(|b| b.is_ascii_digit()) {
        let hh: i16 = digits[..2].parse().ok()?;
        let mm: i16 = digits[2..].parse().ok()?;
        if hh <= 23 && mm <= 59 {
            return Some(sign * (hh * 60 + mm));
        }
    }
    None
}

/// Parameters controlling `format_commit_patch`.
pub(crate) struct FormatPatchParams<'a> {
    pub(crate) oid: GitOid,
    pub(crate) commit: &'a Commit,
    pub(crate) parent_tree: Option<GitOid>,
    pub(crate) index: usize,
    pub(crate) total: usize,
    pub(crate) numbered: bool,
    pub(crate) reroll_count: Option<usize>,
    pub(crate) subject_prefix: &'a str,
    pub(crate) signature: Option<&'a str>,
    pub(crate) signoff: Option<&'a str>,
}

/// Format one commit into a Git mbox patch file, using `diff::diff_tree_pair_with_reader`
/// so stat + unified diff bytes match `git format-patch`.
pub(crate) fn format_commit_patch(
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    attributes: &mut diff::AttrResolver<'_>,
    base_diff_opts: &DiffOptions<'_>,
    params: &FormatPatchParams<'_>,
) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let hex = params.oid.to_hex();
    out.extend_from_slice(format!("From {hex} Mon Sep 17 00:00:00 2001\n").as_bytes());
    out.extend_from_slice(b"From: ");
    out.extend_from_slice(params.commit.author.name.as_slice());
    out.extend_from_slice(b" <");
    out.extend_from_slice(params.commit.author.email.as_slice());
    out.extend_from_slice(b">\n");

    let date_str = format_rfc2822_date(
        params.commit.author.timestamp,
        params.commit.author.timezone_offset_minutes,
    );
    out.extend_from_slice(format!("Date: {date_str}\n").as_bytes());

    let msg_bytes = params.commit.message.as_slice();
    let mut msg_lines = msg_bytes.split(|&b| b == b'\n');
    let subj_line = msg_lines.next().unwrap_or_default();
    let mut body_raw = Vec::new();
    for line in msg_lines {
        body_raw.extend_from_slice(line);
        body_raw.push(b'\n');
    }
    while body_raw.starts_with(b"\n") {
        body_raw.remove(0);
    }
    while body_raw.ends_with(b"\n\n") {
        body_raw.pop();
    }

    let mut tag_parts = vec![params.subject_prefix.to_owned()];
    if let Some(v) = params.reroll_count {
        tag_parts.push(format!("v{v}"));
    }
    if params.numbered || params.total > 1 {
        let width = params.total.to_string().len();
        tag_parts.push(format!("{:0width$}/{}", params.index, params.total));
    }
    let tag = tag_parts.join(" ");
    out.extend_from_slice(format!("Subject: [{tag}] ").as_bytes());
    out.extend_from_slice(subj_line);
    out.push(b'\n');
    out.push(b'\n');

    if !body_raw.is_empty() {
        out.extend_from_slice(&body_raw);
        if !body_raw.ends_with(b"\n") {
            out.push(b'\n');
        }
    }
    if let Some(so) = params.signoff {
        let sig_line = format!("Signed-off-by: {so}\n");
        if !String::from_utf8_lossy(&body_raw).contains(sig_line.trim_end()) {
            out.extend_from_slice(sig_line.as_bytes());
        }
    }

    out.extend_from_slice(b"---\n");

    let old_tree = match params.parent_tree {
        Some(t) => t,
        None => empty_tree_oid(repo.object_format()),
    };
    let spec = crate::pathspec::Pathspec::default();
    let mut stat_opts = *base_diff_opts;
    stat_opts.stat = true;
    stat_opts.summary = true;
    stat_opts.patch = false;
    let stat_bytes = diff::diff_tree_pair_with_reader(
        repo,
        reader,
        old_tree,
        params.commit.tree,
        &spec,
        attributes,
        &stat_opts,
    )?;
    let mut patch_opts = *base_diff_opts;
    patch_opts.stat = false;
    patch_opts.patch = true;
    let patch_bytes = diff::diff_tree_pair_with_reader(
        repo,
        reader,
        old_tree,
        params.commit.tree,
        &spec,
        attributes,
        &patch_opts,
    )?;

    if !stat_bytes.is_empty() {
        out.extend_from_slice(&stat_bytes);
        out.push(b'\n');
    }
    out.extend_from_slice(&patch_bytes);

    if let Some(sig) = params.signature {
        out.extend_from_slice(format!("-- \n{sig}\n\n").as_bytes());
    }
    Ok(out)
}

fn empty_tree_oid(format: ObjectFormat) -> GitOid {
    match format {
        ObjectFormat::Sha1 => {
            GitOid::from_hex_for(b"4b825dc642cb6eb9a060e54bf8d69288fbee4904", format)
                .expect("empty sha1 tree")
        }
        ObjectFormat::Sha256 => GitOid::from_hex_for(
            b"6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321",
            format,
        )
        .expect("empty sha256 tree"),
    }
}

/// Compute sanitized Git patch output filename `NNNN-subject.patch`.
pub(crate) fn format_patch_filename(index: usize, subject: &[u8], suffix: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for &b in subject {
        let c = char::from(b);
        if c.is_ascii_alphanumeric() || c == '.' || c == '_' {
            slug.push(c);
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
        if slug.len() >= 52 {
            break;
        }
    }
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "patch" } else { slug };
    format!("{index:04}-{slug}{suffix}")
}

/// Panic-free fuzz entrypoint exercising mbox splitting, mailinfo, patch parsing, base85, and deltas.
pub(crate) fn fuzz_bytes(data: &[u8]) {
    let msgs = split_mbox(data);
    for msg in msgs.iter().take(4) {
        let info = parse_mailinfo(msg, false, true, None);
        let _ = parse_patch_set(&info.patch_bytes, 1, None, false);
    }
    let _ = parse_patch_set(data, 1, None, false);
    let _ = parse_patch_set(data, 0, None, true);
    let _ = decode_git_base85_line(data);
    let _ = apply_git_delta(b"fuzz-base\n", data);
    let _ = parse_rfc2822_date(data);
    let _ = Regex::new("a").map(|re| re.is_match(data));
    let _ = Signature {
        name: BString::from("Fuzz"),
        email: BString::from("f@e"),
        timestamp: 0,
        timezone_offset_minutes: 0,
    };
}

/// Ensure all unique directories referenced by `ops` are collected in creation order.
pub(crate) fn collect_parent_dirs(ops: &[PlannedFileOp]) -> BTreeSet<BString> {
    let mut dirs = BTreeSet::new();
    for op in ops {
        if op.write.is_none() {
            continue;
        }
        let mut cur = op.rel_path.as_slice();
        while let Some(pos) = cur.rfind_byte(b'/') {
            cur = &cur[..pos];
            if !cur.is_empty() {
                dirs.insert(BString::from(cur));
            }
        }
    }
    dirs
}
