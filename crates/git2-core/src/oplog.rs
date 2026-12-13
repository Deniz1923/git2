//! Read-only operation-history queries with filters and change summaries.
//!
//! The CLI owns argument parsing and printing; this module computes the
//! newest-first entries, applies exact filters, and derives byte-safe summary
//! text by comparing each operation's durable before/after views.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

use bstr::BString;
use gix::index::entry::Flags;

use crate::pathspec::Pathspec;
use crate::recovery::{
    ContentId, FileRecord, MAX_CAS_BYTES, Operation, OperationKind, RecoveryStore,
    SHORT_PREFIX_HEX_LEN, View,
};
use crate::repository::{decode_index_in, validate_index_with};
use crate::transaction::escape_path_bytes;
use crate::{Error, Result};

/// Filters applied while walking the operation history, newest first.
#[derive(Debug, Clone, Default)]
pub struct OplogOptions {
    /// Maximum number of matching entries to return; `None` means unlimited.
    pub max_count: Option<usize>,
    /// Exact kind match, accepted with or without the `git2:` prefix.
    pub kind: Option<BString>,
    /// Inclusive lower bound in Unix seconds.
    pub since: Option<i64>,
    /// CWD-relative pathspecs limiting which operations are shown.
    pub paths: Pathspec,
}

/// One durable operation together with its rendered kind and change summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OplogEntry {
    /// The operation's SHA-256 identifier.
    pub id: ContentId,
    /// The immutable operation record.
    pub operation: Operation,
    /// Human-readable kind, such as `adopt`, `external-git`, or `git2:reset --hard HEAD~1`.
    pub kind: BString,
    /// Counts and names derived from the before/after views.
    pub summary: ChangeSummary,
}

/// Counts and names of differences between two recovery views.
///
/// Lists preserve the byte-sorted order of the underlying views and are
/// truncated only when formatted, never when computed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChangeSummary {
    /// Worktree paths present only in the after view.
    pub files_added: Vec<BString>,
    /// Worktree paths whose kind or content changed.
    pub files_modified: Vec<BString>,
    /// Worktree paths present only in the before view.
    pub files_removed: Vec<BString>,
    /// Whether the raw index identifier differs.
    pub index_changed: bool,
    /// Reference names present only in the after view.
    pub refs_added: Vec<BString>,
    /// Reference names whose value differs.
    pub refs_updated: Vec<BString>,
    /// Reference names present only in the before view.
    pub refs_deleted: Vec<BString>,
    /// Whether the raw `HEAD` bytes differ.
    pub head_moved: bool,
    /// Whether the `.git/shallow` boundary list differs.
    pub shallow_changed: bool,
}

impl ChangeSummary {
    /// Compare two stored views and summarize every modeled scope.
    ///
    /// # Errors
    ///
    /// Returns an error if either view is missing, unsafe, or corrupt.
    pub fn between(store: &RecoveryStore, before: ContentId, after: ContentId) -> Result<Self> {
        let before_view = store.read_view(before)?;
        let after_view = store.read_view(after)?;
        Ok(Self::between_views(&before_view, &after_view))
    }

    fn between_views(before_view: &View, after_view: &View) -> Self {
        let before_files: BTreeMap<Vec<u8>, &FileRecord> = before_view
            .files
            .iter()
            .map(|file| (file.path.to_vec(), file))
            .collect();
        let after_files: BTreeMap<Vec<u8>, &FileRecord> = after_view
            .files
            .iter()
            .map(|file| (file.path.to_vec(), file))
            .collect();
        let mut files_added = Vec::new();
        let mut files_modified = Vec::new();
        let mut files_removed = Vec::new();
        for (path, after_file) in &after_files {
            match before_files.get(path.as_slice()) {
                None => files_added.push(BString::from(path.as_slice())),
                Some(before_file)
                    if before_file.kind != after_file.kind
                        || before_file.content != after_file.content =>
                {
                    files_modified.push(after_file.path.clone());
                }
                Some(_) => {}
            }
        }
        for path in before_files.keys() {
            if !after_files.contains_key(path.as_slice()) {
                files_removed.push(BString::from(path.as_slice()));
            }
        }

        let before_refs: BTreeMap<Vec<u8>, &BString> = before_view
            .refs
            .iter()
            .map(|(name, value)| (name.to_vec(), value))
            .collect();
        let after_refs: BTreeMap<Vec<u8>, &BString> = after_view
            .refs
            .iter()
            .map(|(name, value)| (name.to_vec(), value))
            .collect();
        let mut refs_added = Vec::new();
        let mut refs_updated = Vec::new();
        let mut refs_deleted = Vec::new();
        for (name, after_value) in &after_refs {
            match before_refs.get(name.as_slice()) {
                None => refs_added.push(BString::from(name.as_slice())),
                Some(before_value) if before_value != after_value => {
                    refs_updated.push(BString::from(name.as_slice()));
                }
                Some(_) => {}
            }
        }
        for name in before_refs.keys() {
            if !after_refs.contains_key(name.as_slice()) {
                refs_deleted.push(BString::from(name.as_slice()));
            }
        }

        Self {
            files_added,
            files_modified,
            files_removed,
            index_changed: before_view.index != after_view.index,
            refs_added,
            refs_updated,
            refs_deleted,
            head_moved: before_view.head != after_view.head,
            shallow_changed: before_view.shallow_oids != after_view.shallow_oids,
        }
    }

    /// Compact single-token-per-scope summary used by `--oneline`.
    #[must_use]
    pub fn oneline(&self) -> String {
        let mut out = format!(
            "files+{}/~{}/-{},index:{},refs+{}/~{}/-{},head:{}",
            self.files_added.len(),
            self.files_modified.len(),
            self.files_removed.len(),
            changed_word(self.index_changed, "changed", "same"),
            self.refs_added.len(),
            self.refs_updated.len(),
            self.refs_deleted.len(),
            changed_word(self.head_moved, "moved", "same")
        );
        if self.shallow_changed {
            out.push_str(",shallow:changed");
        }
        out
    }
}

/// Normalize a textual `--kind` value into the byte-safe filter used by [`read`].
#[must_use]
pub fn kind_filter(text: &str) -> BString {
    BString::from(text.as_bytes())
}

/// Render an operation kind exactly as the existing default `oplog` output does.
#[must_use]
pub fn kind_label(kind: &OperationKind) -> String {
    match kind {
        OperationKind::Adopt => "adopt".to_owned(),
        OperationKind::ExternalGit => "external-git".to_owned(),
        OperationKind::Git2(command) => {
            format!("git2:{}", String::from_utf8_lossy(command.as_ref()))
        }
        OperationKind::Watch => "git2:watch".to_owned(),
    }
}

/// Parse CWD-relative CLI path filters into a shared pathspec.
///
/// # Errors
///
/// Returns an error if any argument is empty, contains NUL, uses unknown or attribute magic,
/// escapes the worktree, or targets `.git` metadata.
pub fn normalize_paths(workdir: &Path, cwd: &Path, paths: &[OsString]) -> Result<Pathspec> {
    Pathspec::parse(workdir, cwd, paths)
}

/// Walk the durable history newest first, applying `options` before computing summaries.
///
/// # Errors
///
/// Returns an error if the recovery `HEAD`, an operation record, or a referenced
/// before/after view visited by the query is missing or corrupt. The walk stops at the
/// published collection horizon, so a pruned parent is never read.
pub fn read(store: &RecoveryStore, options: &OplogOptions) -> Result<Vec<OplogEntry>> {
    let mut entries = Vec::new();
    if options.max_count == Some(0) {
        return Ok(entries);
    }
    let horizon = store.horizon()?;
    let mut cursor = Some(store.head()?);
    while let Some(id) = cursor {
        let operation = store.read_operation(id)?;
        cursor = if horizon == Some(id) {
            None
        } else {
            operation.parent
        };
        if options
            .since
            .is_some_and(|since| operation.timestamp_seconds < since)
        {
            continue;
        }
        if let Some(wanted) = &options.kind
            && !kind_matches(&operation.kind, wanted.as_slice())
        {
            continue;
        }
        let before_view = store.read_view(operation.before)?;
        let after_view = if operation.after == operation.before {
            before_view.clone()
        } else {
            store.read_view(operation.after)?
        };
        let summary = ChangeSummary::between_views(&before_view, &after_view);
        if !options.paths.is_empty()
            && !operation_touches_paths(store, &before_view, &after_view, &summary, &options.paths)?
        {
            continue;
        }
        let kind = BString::from(kind_label(&operation.kind).into_bytes());
        entries.push(OplogEntry {
            id,
            operation,
            kind,
            summary,
        });
        if options.max_count == Some(entries.len()) {
            break;
        }
    }
    Ok(entries)
}

fn operation_touches_paths(
    store: &RecoveryStore,
    before_view: &View,
    after_view: &View,
    summary: &ChangeSummary,
    specs: &Pathspec,
) -> Result<bool> {
    if summary
        .files_added
        .iter()
        .chain(summary.files_modified.iter())
        .chain(summary.files_removed.iter())
        .any(|path| specs.matches(path.as_slice(), false))
    {
        return Ok(true);
    }
    if !summary.index_changed {
        return Ok(false);
    }
    let touched = index_touched_paths(store, before_view, after_view)?;
    Ok(touched
        .iter()
        .any(|path| specs.matches(path.as_slice(), false)))
}

type IndexEntryMap = BTreeMap<(BString, u32), (gix::index::entry::Mode, gix::ObjectId, Flags)>;

fn index_touched_paths(
    store: &RecoveryStore,
    before_view: &View,
    after_view: &View,
) -> Result<Vec<BString>> {
    let before = load_semantic_index_map(store, before_view)?;
    let after = load_semantic_index_map(store, after_view)?;
    let mut touched = Vec::new();
    for (key, after_val) in &after {
        if before.get(key) != Some(after_val) {
            touched.push(key.0.clone());
        }
    }
    for key in before.keys() {
        if !after.contains_key(key) {
            touched.push(key.0.clone());
        }
    }
    Ok(touched)
}

fn load_semantic_index_map(store: &RecoveryStore, view: &View) -> Result<IndexEntryMap> {
    let Some(index_id) = view.index else {
        return Ok(IndexEntryMap::new());
    };
    let bytes = store.read_content_bounded(index_id, MAX_CAS_BYTES)?;
    let state = decode_index_in(&bytes, view.object_format)?;
    validate_index_with(&state, view.has_conflicts())?;
    let state = crate::repository::expand_index_from_view(store, view, &state)?;
    let mask =
        Flags::STAGE_MASK | Flags::ASSUME_VALID | Flags::INTENT_TO_ADD | Flags::SKIP_WORKTREE;
    let mut map = IndexEntryMap::new();
    for entry in state.entries() {
        map.insert(
            (
                BString::from(entry.path(&state).to_vec()),
                entry.stage_raw(),
            ),
            (entry.mode, entry.id, entry.flags & mask),
        );
    }
    Ok(map)
}

/// Format the unchanged default `oplog` record line.
#[must_use]
pub fn format_default_line(entry: &OplogEntry) -> String {
    format!(
        "{} {} {} {} -> {}",
        entry.id,
        entry.operation.timestamp_seconds,
        kind_label(&entry.operation.kind),
        entry.operation.before,
        entry.operation.after
    )
}

/// Format one abbreviated `--oneline` record.
#[must_use]
pub fn format_oneline(entry: &OplogEntry) -> String {
    let hex = entry.id.to_hex();
    let base = format!(
        "{} {} {} {}",
        &hex[..SHORT_PREFIX_HEX_LEN],
        entry.operation.timestamp_seconds,
        kind_label(&entry.operation.kind),
        entry.summary.oneline()
    );
    match &entry.operation.message {
        Some(message) => format!("{base} # {}", escape_message_bytes(message.as_ref())),
        None => base,
    }
}

/// Format the optional human/script label line printed after the summary line.
#[must_use]
pub fn format_message_line(operation: &Operation) -> Option<String> {
    operation
        .message
        .as_ref()
        .map(|message| format!("  message: {}", escape_message_bytes(message.as_ref())))
}

/// Format one `--oneline` record with a small local palette.
#[must_use]
pub fn format_oneline_colored(entry: &OplogEntry, palette: &crate::color::Palette) -> Vec<u8> {
    let hex = entry.id.to_hex();
    let mut out = Vec::new();
    crate::color::Palette::paint(
        &mut out,
        &palette.oplog_id,
        &hex.as_bytes()[..SHORT_PREFIX_HEX_LEN],
    );
    out.push(b' ');
    out.extend_from_slice(entry.operation.timestamp_seconds.to_string().as_bytes());
    out.push(b' ');
    crate::color::Palette::paint(
        &mut out,
        &palette.oplog_kind,
        kind_label(&entry.operation.kind).as_bytes(),
    );
    out.push(b' ');
    crate::color::Palette::paint(
        &mut out,
        &palette.oplog_summary,
        entry.summary.oneline().as_bytes(),
    );
    if let Some(message) = &entry.operation.message {
        out.extend_from_slice(b" # ");
        crate::color::Palette::paint(
            &mut out,
            &palette.oplog_message,
            escape_message_bytes(message.as_ref()).as_bytes(),
        );
    }
    out
}

/// Format the default operation record with a small local palette.
#[must_use]
pub fn format_default_line_colored(entry: &OplogEntry, palette: &crate::color::Palette) -> Vec<u8> {
    let mut out = Vec::new();
    crate::color::Palette::paint(&mut out, &palette.oplog_id, entry.id.to_hex().as_bytes());
    out.extend_from_slice(format!(" {} ", entry.operation.timestamp_seconds).as_bytes());
    crate::color::Palette::paint(
        &mut out,
        &palette.oplog_kind,
        kind_label(&entry.operation.kind).as_bytes(),
    );
    out.extend_from_slice(
        format!(" {} -> {}", entry.operation.before, entry.operation.after).as_bytes(),
    );
    out
}

/// Format the summary line with a small local palette.
#[must_use]
pub fn format_summary_line_colored(
    summary: &ChangeSummary,
    palette: &crate::color::Palette,
) -> Vec<u8> {
    let mut out = Vec::new();
    crate::color::Palette::paint(
        &mut out,
        &palette.oplog_summary,
        format_summary_line(summary).as_bytes(),
    );
    out
}

/// Format the optional message line with a small local palette.
#[must_use]
pub fn format_message_line_colored(
    operation: &Operation,
    palette: &crate::color::Palette,
) -> Option<Vec<u8>> {
    operation.message.as_ref().map(|message| {
        let mut out = Vec::new();
        crate::color::Palette::paint(
            &mut out,
            &palette.oplog_message,
            format!("  message: {}", escape_message_bytes(message.as_ref())).as_bytes(),
        );
        out
    })
}

pub(crate) fn escape_message_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        for ch in chunk.valid().chars() {
            match ch {
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\\' => out.push_str("\\\\"),
                c if c.is_control() => {
                    use std::fmt::Write as _;
                    let _ = write!(out, "\\x{:02x}", c as u32);
                }
                c => out.push(c),
            }
        }
        for &byte in chunk.invalid() {
            use std::fmt::Write as _;
            let _ = write!(out, "\\x{byte:02x}");
        }
    }
    out
}

/// Format the additional human-readable summary line printed after each default record.
#[must_use]
pub fn format_summary_line(summary: &ChangeSummary) -> String {
    let mut out = format!(
        "  summary: files +{} added{}, ~{} modified{}, -{} removed{}; index {}; \
         refs +{} added{}, ~{} updated{}, -{} deleted{}; HEAD {}",
        summary.files_added.len(),
        format_names(&summary.files_added),
        summary.files_modified.len(),
        format_names(&summary.files_modified),
        summary.files_removed.len(),
        format_names(&summary.files_removed),
        changed_word(summary.index_changed, "changed", "unchanged"),
        summary.refs_added.len(),
        format_names(&summary.refs_added),
        summary.refs_updated.len(),
        format_names(&summary.refs_updated),
        summary.refs_deleted.len(),
        format_names(&summary.refs_deleted),
        changed_word(summary.head_moved, "moved", "unchanged")
    );
    if summary.shallow_changed {
        out.push_str("; shallow changed");
    }
    out
}

/// Parse `--since` as Unix seconds, `YYYY-MM-DD`, or `YYYY-MM-DDTHH:MM:SSZ` (UTC).
///
/// # Errors
///
/// Returns [`Error::UnsupportedRepository`] for an unknown layout, out-of-range
/// date or time component, or a number that does not fit in a signed 64-bit integer.
pub fn parse_since(text: &[u8]) -> Result<i64> {
    if let Ok(value) = std::str::from_utf8(text)
        && let Ok(seconds) = value.parse::<i64>()
    {
        return Ok(seconds);
    }
    let (date, time) = match text.len() {
        10 => (text, None),
        20 if text[10] == b'T' && text[19] == b'Z' => (&text[..10], Some(&text[11..19])),
        _ => return Err(invalid_since(text)),
    };
    let (year, month, day) = parse_date(date)?;
    let (hour, minute, second) = match time {
        None => (0_i64, 0_i64, 0_i64),
        Some(time) => parse_time(time, text)?,
    };
    Ok(days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second)
}

fn invalid_since(text: &[u8]) -> Error {
    Error::UnsupportedRepository(format!(
        "invalid --since value {}; expected Unix seconds, YYYY-MM-DD, or YYYY-MM-DDTHH:MM:SSZ",
        escape_path_bytes(text)
    ))
}

fn parse_date(text: &[u8]) -> Result<(i64, i64, i64)> {
    let parts: Vec<&[u8]> = text.split(|&byte| byte == b'-').collect();
    let [year, month, day] = parts.as_slice() else {
        return Err(invalid_since(text));
    };
    if year.len() != 4 || month.len() != 2 || day.len() != 2 {
        return Err(invalid_since(text));
    }
    let year = parse_u64_field(year, text)?;
    let month = parse_u64_field(month, text)?;
    let day = parse_u64_field(day, text)?;
    if !(1..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=days_in_month(year, month)).contains(&day)
    {
        return Err(invalid_since(text));
    }
    Ok((year, month, day))
}

fn parse_time(text: &[u8], whole: &[u8]) -> Result<(i64, i64, i64)> {
    let parts: Vec<&[u8]> = text.split(|&byte| byte == b':').collect();
    let [hour, minute, second] = parts.as_slice() else {
        return Err(invalid_since(whole));
    };
    if hour.len() != 2 || minute.len() != 2 || second.len() != 2 {
        return Err(invalid_since(whole));
    }
    let hour = parse_u64_field(hour, whole)?;
    let minute = parse_u64_field(minute, whole)?;
    let second = parse_u64_field(second, whole)?;
    if hour > 23 || minute > 59 || second > 59 {
        return Err(invalid_since(whole));
    }
    Ok((hour, minute, second))
}

fn parse_u64_field(text: &[u8], whole: &[u8]) -> Result<i64> {
    if text.is_empty() || !text.iter().all(u8::is_ascii_digit) {
        return Err(invalid_since(whole));
    }
    let mut value = 0_i64;
    for &byte in text {
        value = value
            .checked_mul(10)
            .and_then(|accumulator| accumulator.checked_add(i64::from(byte - b'0')))
            .ok_or_else(|| invalid_since(whole))?;
    }
    Ok(value)
}

const fn is_leap_year(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

const fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Days since 1970-01-01 in the proleptic Gregorian calendar (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let shifted_year = year - i64::from(month <= 2);
    let era = if shifted_year >= 0 {
        shifted_year
    } else {
        shifted_year - 399
    } / 400;
    let year_of_era = shifted_year - era * 400;
    let shifted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn kind_matches(kind: &OperationKind, wanted: &[u8]) -> bool {
    let wanted = wanted.strip_prefix(b"git2:").unwrap_or(wanted);
    let label = kind_label(kind);
    let label = label.as_bytes();
    label.strip_prefix(b"git2:").unwrap_or(label) == wanted
}

fn changed_word(flag: bool, yes: &'static str, no: &'static str) -> &'static str {
    if flag { yes } else { no }
}

/// Maximum number of names shown before the summary abbreviates the rest.
const NAME_SUMMARY_LIMIT: usize = 5;

fn format_names(names: &[BString]) -> String {
    if names.is_empty() {
        return String::new();
    }
    let shown = names.len().min(NAME_SUMMARY_LIMIT);
    let mut rendered: Vec<String> = names[..shown]
        .iter()
        .map(|name| escape_path_bytes(name.as_slice()))
        .collect();
    if names.len() > shown {
        rendered.push(format!("... and {} more", names.len() - shown));
    }
    format!(" ({})", rendered.join(", "))
}
