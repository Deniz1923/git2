//! Interactive hunk selection for `git2 add -p` and `git2 restore -p`.
//!
//! The session displays Git's unified diff for every changed tracked file, reads line-based
//! answers from stdin, and applies only the selected hunks. All resulting index and worktree
//! changes run through one pending-journal operation so the whole selection is undoable.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io::{BufRead, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use bstr::{BString, ByteSlice};
use gix::diff::blob::unified_diff::DiffLineKind;
use gix::index::entry::{Flags, Mode, Stat};

use crate::diff::{self, AttrResolver, LineHunk, Side, SideFile};
use crate::editor::{self, EditorEnv};
use crate::object::{GitOid, ObjectKind, RawObject, hash_object_in};
use crate::pathspec::Pathspec;
use crate::recovery::{
    CapturePolicy, ContentId, FileKind, FileRecord, MAX_CAS_BYTES, RecoveryStore,
};
use crate::repository::{LocalRepository, decode_index, validate_index};
use crate::restore::{
    self, MAX_SYMLINK_TARGET_BYTES, decode_view_index_readonly, ensure_no_foreign_locks, file_map,
};
use crate::restore_path::{self, IndexInfo};
use crate::retention::MAX_OBJECT_BYTES;
use crate::stage::{self, PendingBlobMap, RepoFilter};
use crate::store::{BoundedReader, ObjectStore};
use crate::transaction::{self, Failpoint, escape_path_bytes};
use crate::{Error, Result};

const MAX_COMMAND_BYTES: usize = 4096;

/// Compile Git's `/` search pattern. Git uses POSIX extended regexes, where a backslash before
/// an ordinary character quotes it (`\d` is a literal `d`); Rust's engine would read `\d` as a
/// digit class, so translate the escapes before compiling.
fn compile_posix_regex(pattern: &str) -> std::result::Result<regex::bytes::Regex, regex::Error> {
    let translated = translate_posix_ere(pattern);
    regex::bytes::RegexBuilder::new(&translated)
        .multi_line(true)
        .build()
}

fn translate_posix_ere(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(character) = chars.next() {
        if character != '\\' {
            out.push(character);
            continue;
        }
        match chars.next() {
            Some(escaped)
                if matches!(
                    escaped,
                    '^' | '$'
                        | '.'
                        | '['
                        | ']'
                        | '('
                        | ')'
                        | '*'
                        | '+'
                        | '?'
                        | '{'
                        | '}'
                        | '|'
                        | '\\'
                ) =>
            {
                out.push('\\');
                out.push(escaped);
            }
            Some(escaped) => out.push_str(&regex::escape(&escaped.to_string())),
            // Git's regcomp rejects a trailing backslash as a malformed regexp.
            None => out.push('\\'),
        }
    }
    out
}

/// Parse Git's `g` argument like `strtoul`: an optional sign followed by decimal digits,
/// saturated to `ULONG_MAX` on overflow. Negative values wrap, so `-1` becomes out of range
/// instead of an "invalid number".
fn parse_goto_number(argument: &str) -> Option<usize> {
    let bytes = argument.as_bytes();
    let (negative, digits) = match bytes.first() {
        Some(b'-') => (true, &bytes[1..]),
        Some(b'+') => (false, &bytes[1..]),
        _ => (false, bytes),
    };
    if digits.is_empty() {
        return None;
    }
    let mut value = 0_u64;
    let mut overflow = false;
    for &byte in digits {
        if !byte.is_ascii_digit() {
            return None;
        }
        if let Some(next) = value
            .checked_mul(10)
            .and_then(|value| value.checked_add(u64::from(byte - b'0')))
        {
            value = next;
        } else {
            overflow = true;
            break;
        }
    }
    let value = if overflow {
        u64::MAX
    } else if negative {
        value.wrapping_neg()
    } else {
        value
    };
    Some(usize::try_from(value).unwrap_or(usize::MAX))
}

/// Summary returned by an interactive patch command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchOutcome {
    /// The durable operation, or `None` when the user selected nothing.
    pub operation_id: Option<ContentId>,
    /// The resulting view, or `None` when nothing was selected.
    pub after_view: Option<ContentId>,
    /// Number of files with at least one selected change.
    pub changed_files: usize,
}

/// Options for `git2 restore -p`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchRestoreOptions {
    /// Update the index.
    pub staged: bool,
    /// Update worktree files.
    pub worktree: bool,
    /// Source revision; when present hunks are applied from it instead of reversed.
    pub source: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    Forward,
    Reverse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Labels {
    Normal,
    Swapped,
}

impl Labels {
    const fn old_prefix(self) -> &'static [u8] {
        match self {
            Self::Normal => b"a/",
            Self::Swapped => b"b/",
        }
    }

    const fn new_prefix(self) -> &'static [u8] {
        match self {
            Self::Normal => b"b/",
            Self::Swapped => b"a/",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flavor {
    Add,
    RestoreWorktree,
    RestoreIndex,
    RestoreBoth,
    ApplyWorktree,
    ApplyIndex,
    ApplyBoth,
}

impl Flavor {
    const fn hunk_prompt(self) -> &'static str {
        match self {
            Self::Add => "Stage this hunk",
            Self::RestoreWorktree => "Discard this hunk from worktree",
            Self::RestoreIndex => "Unstage this hunk",
            Self::RestoreBoth => "Discard this hunk from index and worktree",
            Self::ApplyWorktree => "Apply this hunk to worktree",
            Self::ApplyIndex => "Apply this hunk to index",
            Self::ApplyBoth => "Apply this hunk to index and worktree",
        }
    }

    const fn mode_prompt(self) -> &'static str {
        match self {
            Self::Add => "Stage mode change",
            Self::RestoreWorktree => "Discard mode change from worktree",
            Self::RestoreIndex => "Unstage mode change",
            Self::RestoreBoth => "Discard mode change from index and worktree",
            Self::ApplyWorktree => "Apply mode change to worktree",
            Self::ApplyIndex => "Apply mode change to index",
            Self::ApplyBoth => "Apply mode change to index and worktree",
        }
    }

    const fn deletion_prompt(self) -> &'static str {
        match self {
            Self::Add => "Stage deletion",
            Self::RestoreWorktree => "Discard deletion from worktree",
            Self::RestoreIndex => "Unstage deletion",
            Self::RestoreBoth => "Discard deletion from index and worktree",
            Self::ApplyWorktree => "Apply deletion to worktree",
            Self::ApplyIndex => "Apply deletion to index",
            Self::ApplyBoth => "Apply deletion to index and worktree",
        }
    }

    const fn addition_prompt(self) -> &'static str {
        match self {
            Self::Add => "Stage addition",
            Self::RestoreWorktree => "Discard addition from worktree",
            Self::RestoreIndex => "Unstage addition",
            Self::RestoreBoth => "Discard addition from index and worktree",
            Self::ApplyWorktree => "Apply addition to worktree",
            Self::ApplyIndex => "Apply addition to index",
            Self::ApplyBoth => "Apply addition to index and worktree",
        }
    }

    const fn help_verb(self) -> &'static str {
        match self {
            Self::Add => "stage this hunk",
            Self::RestoreWorktree => "discard this hunk from worktree",
            Self::RestoreIndex => "unstage this hunk",
            Self::RestoreBoth => "discard this hunk from index and worktree",
            Self::ApplyWorktree => "apply this hunk to worktree",
            Self::ApplyIndex => "apply this hunk to index",
            Self::ApplyBoth => "apply this hunk to index and worktree",
        }
    }

    const fn edit_mode(self) -> EditMode {
        match self {
            Self::Add => EditMode::Stage,
            Self::RestoreWorktree | Self::RestoreIndex | Self::RestoreBoth => EditMode::Discard,
            Self::ApplyWorktree | Self::ApplyIndex | Self::ApplyBoth => EditMode::Apply,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditMode {
    Stage,
    Discard,
    Apply,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineKind {
    Context,
    Add,
    Remove,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Line {
    kind: LineKind,
    content: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Hunk {
    old_start: u32,
    old_len: u32,
    new_start: u32,
    new_len: u32,
    section: Vec<u8>,
    lines: Vec<Line>,
}

impl Hunk {
    fn from_collected(collected: LineHunk) -> Self {
        let lines: Vec<Line> = collected
            .lines
            .into_iter()
            .map(|(kind, content)| Line {
                kind: match kind {
                    DiffLineKind::Context => LineKind::Context,
                    DiffLineKind::Add => LineKind::Add,
                    DiffLineKind::Remove => LineKind::Remove,
                },
                content,
            })
            .collect();
        Self::with_recounted_lengths(
            collected.before_start,
            collected.after_start,
            collected.function.unwrap_or_default(),
            lines,
        )
    }

    fn with_recounted_lengths(
        old_start: u32,
        new_start: u32,
        section: Vec<u8>,
        lines: Vec<Line>,
    ) -> Self {
        let old_len = count_u32(
            lines
                .iter()
                .filter(|line| line.kind != LineKind::Add)
                .count(),
        );
        let new_len = count_u32(
            lines
                .iter()
                .filter(|line| line.kind != LineKind::Remove)
                .count(),
        );
        Self {
            old_start,
            old_len,
            new_start,
            new_len,
            section,
            lines,
        }
    }

    fn render(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"@@ -");
        out.extend_from_slice(hunk_range(self.old_start, self.old_len).as_bytes());
        out.extend_from_slice(b" +");
        out.extend_from_slice(hunk_range(self.new_start, self.new_len).as_bytes());
        out.extend_from_slice(b" @@");
        if !self.section.is_empty() {
            out.push(b' ');
            out.extend_from_slice(&self.section);
        }
        out.push(b'\n');
        for line in &self.lines {
            out.push(match line.kind {
                LineKind::Context => b' ',
                LineKind::Add => b'+',
                LineKind::Remove => b'-',
            });
            out.extend_from_slice(&line.content);
            if !line.content.ends_with(b"\n") {
                out.push(b'\n');
                out.extend_from_slice(b"\\ No newline at end of file\n");
            }
        }
        out
    }

    fn can_split(&self) -> bool {
        self.split().len() > 1
    }

    fn split(&self) -> Vec<Self> {
        let runs = change_runs(&self.lines);
        if runs.len() < 2 {
            return vec![self.clone()];
        }
        // Each chunk keeps the whole context gap on both sides, so adjacent chunks share
        // those context lines exactly like Git's interactive split.
        let mut chunks = Vec::with_capacity(runs.len());
        for index in 0..runs.len() {
            let start = if index == 0 { 0 } else { runs[index - 1].1 };
            let end = if index + 1 == runs.len() {
                self.lines.len()
            } else {
                runs[index + 1].0
            };
            chunks.push((start, end));
        }
        let mut out = Vec::with_capacity(chunks.len());
        for (index, (start, end)) in chunks.into_iter().enumerate() {
            let old_before = count_u32(
                self.lines[..start]
                    .iter()
                    .filter(|line| line.kind != LineKind::Add)
                    .count(),
            );
            let new_before = count_u32(
                self.lines[..start]
                    .iter()
                    .filter(|line| line.kind != LineKind::Remove)
                    .count(),
            );
            let old_start = self.old_start + old_before;
            let new_start = self.new_start + new_before;
            let section = if index == 0 {
                self.section.clone()
            } else {
                Vec::new()
            };
            out.push(Self::with_recounted_lengths(
                old_start,
                new_start,
                section,
                self.lines[start..end].to_vec(),
            ));
        }
        out
    }
}

fn count_u32(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

fn change_runs(lines: &[Line]) -> Vec<(usize, usize)> {
    let mut runs = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        if lines[index].kind == LineKind::Context {
            index += 1;
            continue;
        }
        let start = index;
        while index < lines.len() && lines[index].kind != LineKind::Context {
            index += 1;
        }
        runs.push((start, index));
    }
    runs
}

fn hunk_range(start: u32, len: u32) -> String {
    match len {
        0 => format!("{},0", start.saturating_sub(1)),
        1 => start.to_string(),
        _ => format!("{start},{len}"),
    }
}

#[derive(Debug, Clone)]
enum ItemKind {
    Mode,
    Hunk(Hunk),
    Special(Vec<Hunk>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ItemUse {
    Undecided,
    Skip,
    Use,
}

#[derive(Debug, Clone)]
struct Item {
    kind: ItemKind,
    decision: ItemUse,
}

#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)]
struct SessionFile {
    path: BString,
    old: Option<SideFile>,
    new: Option<SideFile>,
    special: bool,
    addition: bool,
    deletion: bool,
    /// Addition half of a type change: Git refuses to add over the still-present index entry.
    type_change_addition: bool,
    header: Vec<u8>,
    items: Vec<Item>,
}

impl SessionFile {
    fn new(
        old: Option<SideFile>,
        new: Option<SideFile>,
        path: BString,
        labels: Labels,
    ) -> Result<Self> {
        let special = old.is_none() || new.is_none();
        let addition = old.is_none();
        let deletion = new.is_none();
        let mode_change = matches!((&old, &new), (Some(a), Some(b)) if a.mode != b.mode);
        let content_change = match (&old, &new) {
            (Some(a), Some(b)) => a.oid != b.oid,
            _ => true,
        };
        let hunks = if content_change {
            let old_data = old.as_ref().map_or(&[][..], |file| file.data.as_slice());
            let new_data = new.as_ref().map_or(&[][..], |file| file.data.as_slice());
            diff::collect_hunks(old_data, new_data)?
                .into_iter()
                .map(Hunk::from_collected)
                .collect()
        } else {
            Vec::new()
        };
        let has_hunks = !hunks.is_empty();
        let header = render_file_header(&path, old.as_ref(), new.as_ref(), labels, has_hunks);
        let mut items = Vec::new();
        if mode_change {
            items.push(Item {
                kind: ItemKind::Mode,
                decision: ItemUse::Undecided,
            });
        }
        if special {
            items.push(Item {
                kind: ItemKind::Special(hunks),
                decision: ItemUse::Undecided,
            });
        } else {
            for hunk in hunks {
                items.push(Item {
                    kind: ItemKind::Hunk(hunk),
                    decision: ItemUse::Undecided,
                });
            }
        }
        Ok(Self {
            path,
            old,
            new,
            special,
            addition,
            deletion,
            type_change_addition: false,
            header,
            items,
        })
    }

    fn body(&self, item: &Item) -> Vec<u8> {
        match &item.kind {
            ItemKind::Mode => {
                let (Some(old), Some(new)) = (&self.old, &self.new) else {
                    return Vec::new();
                };
                format!("old mode {:o}\nnew mode {:o}\n", old.mode, new.mode).into_bytes()
            }
            ItemKind::Hunk(hunk) => hunk.render(),
            ItemKind::Special(hunks) => {
                let mut out = Vec::new();
                for hunk in hunks {
                    out.extend_from_slice(&hunk.render());
                }
                out
            }
        }
    }

    /// Git's `p` repeats a deleted file's header (everything after `diff --git`) before its
    /// hunk; for additions and modifications it repeats only the hunk.
    fn display_body(&self, item: &Item) -> Vec<u8> {
        if !self.deletion || !matches!(item.kind, ItemKind::Special(_)) {
            return self.body(item);
        }
        let mut out = Vec::new();
        if let Some(newline) = self.header.iter().position(|&byte| byte == b'\n') {
            out.extend_from_slice(&self.header[newline + 1..]);
        }
        out.extend_from_slice(&self.body(item));
        out
    }
}

fn write_colored_patch(
    out: &mut dyn Write,
    bytes: &[u8],
    palette: Option<&crate::color::Palette>,
    body: bool,
) -> Result<()> {
    let Some(palette) = palette else {
        out.write_all(bytes)?;
        return Ok(());
    };
    for line in bytes.split_inclusive(|&byte| byte == b'\n') {
        let content = line.strip_suffix(b"\n").unwrap_or(line);
        let color = if body {
            match content.first() {
                Some(b'@') => &palette.diff_frag,
                Some(b'+') => &palette.diff_new,
                Some(b'-') => &palette.diff_old,
                _ => &palette.diff_context,
            }
        } else {
            &palette.diff_meta
        };
        let mut painted = Vec::new();
        crate::color::Palette::paint(&mut painted, color, content);
        out.write_all(&painted)?;
        out.write_all(b"\n")?;
    }
    Ok(())
}

fn render_file_header(
    path: &BString,
    old: Option<&SideFile>,
    new: Option<&SideFile>,
    labels: Labels,
    has_hunks: bool,
) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"diff --git ");
    out.extend_from_slice(&diff::quoted_two(labels.old_prefix(), path));
    out.push(b' ');
    out.extend_from_slice(&diff::quoted_two(labels.new_prefix(), path));
    out.push(b'\n');
    let mut p_prefix = Vec::new();
    match (old, new) {
        (None, Some(new)) => {
            let body = &mut p_prefix;
            body.extend_from_slice(b"new file mode ");
            extend_mode(body, new.mode);
            body.push(b'\n');
            extend_index_line(body, None, Some(new), None);
            if has_hunks {
                body.extend_from_slice(b"--- /dev/null\n+++ ");
                body.extend_from_slice(&diff::quoted_file_label(labels.new_prefix(), path));
                body.push(b'\n');
            }
        }
        (Some(old), None) => {
            let body = &mut p_prefix;
            body.extend_from_slice(b"deleted file mode ");
            extend_mode(body, old.mode);
            body.push(b'\n');
            extend_index_line(body, Some(old), None, None);
            if has_hunks {
                body.extend_from_slice(b"--- ");
                body.extend_from_slice(&diff::quoted_file_label(labels.old_prefix(), path));
                body.extend_from_slice(b"\n+++ /dev/null\n");
            }
        }
        (Some(old), Some(new)) => {
            if old.oid != new.oid {
                let suffix = (old.mode == new.mode).then_some(new.mode);
                extend_index_line(&mut out, Some(old), Some(new), suffix);
                out.extend_from_slice(b"--- ");
                out.extend_from_slice(&diff::quoted_file_label(labels.old_prefix(), path));
                out.extend_from_slice(b"\n+++ ");
                out.extend_from_slice(&diff::quoted_file_label(labels.new_prefix(), path));
                out.push(b'\n');
            }
        }
        (None, None) => {}
    }
    out.extend_from_slice(&p_prefix);
    out
}

fn extend_index_line(
    out: &mut Vec<u8>,
    old: Option<&SideFile>,
    new: Option<&SideFile>,
    suffix: Option<u32>,
) {
    let width = old.or(new).map_or(40, |file| file.oid.format().hex_len());
    let zero = "0".repeat(width);
    let old_hex = old.map_or_else(|| zero.clone(), |file| file.oid.to_hex());
    let new_hex = new.map_or_else(|| zero.clone(), |file| file.oid.to_hex());
    out.extend_from_slice(b"index ");
    out.extend_from_slice(&old_hex.as_bytes()[..7.min(width)]);
    out.extend_from_slice(b"..");
    out.extend_from_slice(&new_hex.as_bytes()[..7.min(width)]);
    if let Some(mode) = suffix {
        out.push(b' ');
        extend_mode(out, mode);
    }
    out.push(b'\n');
}

fn extend_mode(out: &mut Vec<u8>, mode: u32) {
    out.extend_from_slice(format!("{mode:o}").as_bytes());
}

fn item_can_split(item: &Item) -> bool {
    matches!(&item.kind, ItemKind::Hunk(hunk) if hunk.can_split())
}

fn item_supports_edit(file: &SessionFile, item: &Item) -> bool {
    match &item.kind {
        ItemKind::Hunk(_) => true,
        ItemKind::Special(hunks) => file.addition && hunks.len() == 1 && !hunks.is_empty(),
        ItemKind::Mode => false,
    }
}

/// Git's optional navigation/split/edit letters, in Git's prompt order. The leading comma is
/// part of the string because Git appends it directly after `d` in the prompt.
fn navigation_letters(
    file: &SessionFile,
    current: usize,
    previous_undecided: Option<usize>,
    next_undecided: Option<usize>,
) -> String {
    let total = file.items.len();
    let mut letters = String::new();
    if previous_undecided.is_some() {
        letters.push_str(",k");
    }
    if total > 1 {
        letters.push_str(",K");
    }
    if next_undecided.is_some() {
        letters.push_str(",j");
    }
    if total > 1 {
        letters.push_str(",J");
    }
    if total > 1 {
        letters.push_str(",g,/");
    }
    if item_can_split(&file.items[current]) {
        letters.push_str(",s");
    }
    if item_supports_edit(file, &file.items[current]) {
        letters.push_str(",e");
    }
    letters
}

fn item_label(file: &SessionFile, item: &Item, flavor: Flavor) -> &'static str {
    match &item.kind {
        ItemKind::Mode => flavor.mode_prompt(),
        _ if file.addition => flavor.addition_prompt(),
        _ if file.deletion => flavor.deletion_prompt(),
        _ => flavor.hunk_prompt(),
    }
}

fn print_help(
    flavor: Flavor,
    permitted: &str,
    out: &mut dyn Write,
    palette: Option<&crate::color::Palette>,
) -> Result<()> {
    let mut text = Vec::new();
    let verb = flavor.help_verb();
    writeln!(text, "y - {verb}")?;
    writeln!(text, "n - do not {verb}")?;
    writeln!(text, "q - quit; do not {verb} or any of the remaining ones")?;
    writeln!(text, "a - {verb} and all later hunks in the file")?;
    writeln!(
        text,
        "d - do not {verb} or any of the later hunks in the file"
    )?;
    let remainder = [
        (
            'j',
            "j - go to the next undecided hunk, roll over at the bottom",
        ),
        ('J', "J - go to the next hunk, roll over at the bottom"),
        (
            'k',
            "k - go to the previous undecided hunk, roll over at the top",
        ),
        ('K', "K - go to the previous hunk, roll over at the top"),
        ('g', "g - select a hunk to go to"),
        ('/', "/ - search for a hunk matching the given regex"),
        ('s', "s - split the current hunk into smaller hunks"),
        ('e', "e - manually edit the current hunk"),
        ('p', "p - print the current hunk"),
        ('P', "P - print the current hunk using the pager"),
        ('?', "? - print help"),
    ];
    for (letter, line) in remainder {
        if matches!(letter, '?' | 'p' | 'P') || permitted.contains(letter) {
            writeln!(text, "{line}")?;
        }
    }
    if let Some(palette) = palette {
        let mut painted = Vec::new();
        crate::color::Palette::paint(&mut painted, &palette.interactive_help, &text);
        out.write_all(&painted)?;
    } else {
        out.write_all(&text)?;
    }
    Ok(())
}

fn undecided_previous(items: &[Item], current: usize) -> Option<usize> {
    let total = items.len();
    if total == 0 {
        return None;
    }
    let mut index = if current == 0 { total - 1 } else { current - 1 };
    while index != current {
        if items[index].decision == ItemUse::Undecided {
            return Some(index);
        }
        index = if index == 0 { total - 1 } else { index - 1 };
    }
    None
}

fn undecided_next(items: &[Item], current: usize) -> Option<usize> {
    let total = items.len();
    if total == 0 {
        return None;
    }
    let mut index = (current + 1) % total;
    while index != current {
        if items[index].decision == ItemUse::Undecided {
            return Some(index);
        }
        index = (index + 1) % total;
    }
    None
}

fn first_undecided(items: &[Item]) -> Option<usize> {
    items
        .iter()
        .position(|item| item.decision == ItemUse::Undecided)
}

fn summarize_item(file: &SessionFile, item: &Item) -> Vec<u8> {
    let (old_start, old_len, new_start, new_len) = match &item.kind {
        ItemKind::Mode => (0, 0, 0, 0),
        ItemKind::Hunk(hunk) => (hunk.old_start, hunk.old_len, hunk.new_start, hunk.new_len),
        ItemKind::Special(hunks) => hunks.first().map_or((0, 0, 0, 0), |hunk| {
            (hunk.old_start, hunk.old_len, hunk.new_start, hunk.new_len)
        }),
    };
    let mut summary = format!(" -{old_start},{old_len} +{new_start},{new_len} ");
    while summary.len() < 20 {
        summary.push(' ');
    }
    match &item.kind {
        ItemKind::Mode => {
            for line in file.body(item).split_inclusive(|&byte| byte == b'\n') {
                let line = line.strip_suffix(b"\n").unwrap_or(line);
                if line.first() != Some(&b' ') {
                    summary.push_str(&String::from_utf8_lossy(line));
                    break;
                }
            }
        }
        ItemKind::Hunk(hunk) => {
            if let Some(line) = hunk
                .lines
                .iter()
                .find(|line| line.kind != LineKind::Context)
            {
                summary.push(match line.kind {
                    LineKind::Add => '+',
                    LineKind::Remove => '-',
                    LineKind::Context => ' ',
                });
                let content = line.content.strip_suffix(b"\n").unwrap_or(&line.content);
                summary.push_str(&String::from_utf8_lossy(content));
            }
        }
        ItemKind::Special(hunks) => {
            if let Some(line) = hunks.first().and_then(|hunk| {
                hunk.lines
                    .iter()
                    .find(|line| line.kind != LineKind::Context)
            }) {
                summary.push(match line.kind {
                    LineKind::Add => '+',
                    LineKind::Remove => '-',
                    LineKind::Context => ' ',
                });
                let content = line.content.strip_suffix(b"\n").unwrap_or(&line.content);
                summary.push_str(&String::from_utf8_lossy(content));
            }
        }
    }
    summary.into_bytes()
}

fn display_hunks(file: &SessionFile, start: usize, out: &mut dyn Write) -> Result<usize> {
    let end = (start + 20).min(file.items.len());
    for index in start..end {
        let item = &file.items[index];
        let marker = match item.decision {
            ItemUse::Use => '+',
            ItemUse::Skip => '-',
            ItemUse::Undecided => ' ',
        };
        let mut line = format!("{marker}{:>2}: ", index + 1).into_bytes();
        line.extend_from_slice(&summarize_item(file, item));
        if line.len() > 80 {
            line.truncate(80);
        }
        line.push(b'\n');
        out.write_all(&line)?;
    }
    Ok(end)
}

struct Session<'a> {
    repo: &'a LocalRepository,
    env: &'a EditorEnv,
    flavor: Flavor,
    palette: Option<&'a crate::color::Palette>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decision {
    Continue,
    Quit,
}

impl Session<'_> {
    fn write_header(&self, out: &mut dyn Write, header: &[u8]) -> Result<()> {
        write_colored_patch(out, header, self.palette, false)
    }

    fn prompt(
        &self,
        file: &SessionFile,
        index: usize,
        total: usize,
        navigation: &str,
        out: &mut dyn Write,
    ) -> Result<()> {
        let item = &file.items[index];
        let decision = match item.decision {
            ItemUse::Use => " (was: y)",
            ItemUse::Skip => " (was: n)",
            ItemUse::Undecided => "",
        };
        let text = format!(
            "({}/{}) {}{} [y,n,q,a,d{navigation},p,P,?]? ",
            index + 1,
            total,
            item_label(file, item, self.flavor),
            decision,
        );
        if let Some(palette) = self.palette {
            let mut painted = Vec::new();
            crate::color::Palette::paint(
                &mut painted,
                &palette.interactive_prompt,
                text.as_bytes(),
            );
            out.write_all(&painted)?;
        } else {
            out.write_all(text.as_bytes())?;
        }
        out.flush()?;
        Ok(())
    }

    fn read_line(input: &mut dyn BufRead) -> Result<Option<Vec<u8>>> {
        let mut line = Vec::new();
        let read = input.read_until(b'\n', &mut line)?;
        if read == 0 {
            return Ok(None);
        }
        let trimmed = line.strip_suffix(b"\n").unwrap_or(&line);
        let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
        Ok(Some(trimmed.to_vec()))
    }

    fn read_answer(input: &mut dyn BufRead) -> Result<Option<u8>> {
        Ok(Self::read_line(input)?
            .and_then(|line| line.into_iter().find(|byte| !byte.is_ascii_whitespace())))
    }

    #[allow(clippy::too_many_lines)]
    fn run_file(
        &self,
        file: &mut SessionFile,
        input: &mut dyn BufRead,
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> Result<Decision> {
        self.write_header(out, &file.header)?;
        let mut current = 0_usize;
        let mut rendered: Option<usize> = None;
        let mut repeat_header = false;
        loop {
            let total = file.items.len();
            if total == 0 {
                out.write_all(b"\n")?;
                return Ok(Decision::Continue);
            }
            if current >= total {
                current = 0;
            }
            let previous_undecided = undecided_previous(&file.items, current);
            let next_undecided = undecided_next(&file.items, current);
            if previous_undecided.is_none()
                && next_undecided.is_none()
                && file.items[current].decision != ItemUse::Undecided
            {
                out.write_all(b"\n")?;
                return Ok(Decision::Continue);
            }
            if rendered != Some(current) {
                let body = if repeat_header {
                    file.display_body(&file.items[current])
                } else {
                    file.body(&file.items[current])
                };
                write_colored_patch(out, &body, self.palette, true)?;
                repeat_header = false;
                rendered = Some(current);
            }
            let navigation = navigation_letters(file, current, previous_undecided, next_undecided);
            self.prompt(file, current, total, &navigation, out)?;
            let Some(answer) = Self::read_line(input)? else {
                out.write_all(b"\n")?;
                return Ok(Decision::Quit);
            };
            if answer.is_empty() {
                continue;
            }
            let first = answer[0];
            let lower = first.to_ascii_lowercase();
            if answer.len() != 1 && first != b'g' && first != b'/' {
                writeln!(
                    out,
                    "Only one letter is expected, got '{}'",
                    String::from_utf8_lossy(&answer)
                )?;
                continue;
            }
            match first {
                b'K' => {
                    if total > 1 {
                        current = if current == 0 { total - 1 } else { current - 1 };
                    } else {
                        writeln!(out, "No other hunk")?;
                    }
                }
                b'J' => {
                    if total > 1 {
                        current = (current + 1) % total;
                    } else {
                        writeln!(out, "No other hunk")?;
                    }
                }
                b'k' => {
                    if let Some(index) = previous_undecided {
                        current = index;
                    } else {
                        writeln!(out, "No other undecided hunk")?;
                    }
                }
                b'j' => {
                    if let Some(index) = next_undecided {
                        current = index;
                    } else {
                        writeln!(out, "No other undecided hunk")?;
                    }
                }
                b'g' => {
                    if total <= 1 {
                        writeln!(out, "No other hunks to goto")?;
                        continue;
                    }
                    let mut argument = String::from_utf8_lossy(&answer[1..]).trim().to_owned();
                    let mode_offset = usize::from(matches!(file.items[0].kind, ItemKind::Mode));
                    let mut start = current.saturating_sub(10).max(mode_offset);
                    while argument.is_empty() {
                        start = display_hunks(file, start, out)?;
                        if start < total {
                            out.write_all(b"go to which hunk (<ret> to see more)? ")?;
                        } else {
                            out.write_all(b"go to which hunk? ")?;
                        }
                        out.flush()?;
                        let Some(line) = Self::read_line(input)? else {
                            break;
                        };
                        String::from_utf8_lossy(&line)
                            .trim()
                            .clone_into(&mut argument);
                    }
                    if argument.is_empty() {
                        continue;
                    }
                    match parse_goto_number(&argument) {
                        None => {
                            writeln!(out, "Invalid number: '{argument}'")?;
                        }
                        Some(response) if response > 0 && response <= total => {
                            current = response - 1;
                        }
                        Some(_) => {
                            let plural = if total == 1 { "hunk" } else { "hunks" };
                            writeln!(out, "Sorry, only {total} {plural} available.")?;
                        }
                    }
                }
                b'/' => {
                    if total <= 1 {
                        writeln!(out, "No other hunks to search")?;
                        continue;
                    }
                    let mut pattern = String::from_utf8_lossy(&answer[1..]).to_string();
                    if pattern.is_empty() {
                        out.write_all(b"search for regex? ")?;
                        out.flush()?;
                        let Some(line) = Self::read_line(input)? else {
                            continue;
                        };
                        pattern = String::from_utf8_lossy(&line).to_string();
                        if pattern.is_empty() {
                            continue;
                        }
                    }
                    let regex = match compile_posix_regex(&pattern) {
                        Ok(regex) => regex,
                        Err(error) => {
                            writeln!(out, "Malformed search regexp {pattern}: {error}")?;
                            continue;
                        }
                    };
                    let mut index = current;
                    let mut found = None;
                    loop {
                        if regex.is_match(&file.body(&file.items[index])) {
                            found = Some(index);
                            break;
                        }
                        index = (index + 1) % total;
                        if index == current {
                            break;
                        }
                    }
                    match found {
                        Some(index) => current = index,
                        None => writeln!(out, "No hunk matches the given pattern")?,
                    }
                }
                b's' => {
                    if let ItemKind::Hunk(hunk) = &file.items[current].kind {
                        let parts = hunk.split();
                        if parts.len() <= 1 {
                            writeln!(out, "Sorry, cannot split this hunk")?;
                            continue;
                        }
                        let count = parts.len();
                        writeln!(out, "Split into {count} hunks.")?;
                        let replacement: Vec<Item> = parts
                            .into_iter()
                            .map(|hunk| Item {
                                kind: ItemKind::Hunk(hunk),
                                decision: ItemUse::Undecided,
                            })
                            .collect();
                        file.items.splice(current..=current, replacement);
                        rendered = None;
                    } else {
                        writeln!(out, "Sorry, cannot split this hunk")?;
                    }
                }
                b'e' => {
                    if !item_supports_edit(file, &file.items[current]) {
                        writeln!(out, "Sorry, cannot edit this hunk")?;
                        continue;
                    }
                    let edited = self.edit_hunk(file, current, input, out, err)?;
                    if let Some(hunk) = edited {
                        let kind = if file.special {
                            ItemKind::Special(vec![hunk])
                        } else {
                            ItemKind::Hunk(hunk)
                        };
                        file.items[current] = Item {
                            kind,
                            decision: ItemUse::Use,
                        };
                        current = next_undecided.unwrap_or(total);
                    }
                }
                b'p' | b'P' => {
                    repeat_header = true;
                    rendered = None;
                }
                b'?' => {
                    print_help(self.flavor, &navigation, out, self.palette)?;
                }
                _ => match lower {
                    b'y' => {
                        file.items[current].decision = ItemUse::Use;
                        current = next_undecided.unwrap_or(total);
                    }
                    b'n' => {
                        file.items[current].decision = ItemUse::Skip;
                        current = next_undecided.unwrap_or(total);
                    }
                    b'a' => {
                        for item in &mut file.items[current..] {
                            if item.decision == ItemUse::Undecided {
                                item.decision = ItemUse::Use;
                            }
                        }
                        current = first_undecided(&file.items).unwrap_or(0);
                    }
                    b'd' => {
                        for item in &mut file.items[current..] {
                            if item.decision == ItemUse::Undecided {
                                item.decision = ItemUse::Skip;
                            }
                        }
                        current = first_undecided(&file.items).unwrap_or(0);
                    }
                    b'q' => {
                        out.write_all(b"\n")?;
                        return Ok(Decision::Quit);
                    }
                    _ => {
                        writeln!(
                            out,
                            "Unknown command '{}' (use '?' for help)",
                            String::from_utf8_lossy(&answer)
                        )?;
                    }
                },
            }
        }
    }

    fn edit_hunk(
        &self,
        file: &SessionFile,
        index: usize,
        input: &mut dyn BufRead,
        out: &mut dyn Write,
        err: &mut dyn Write,
    ) -> Result<Option<Hunk>> {
        let item = &file.items[index];
        let hunk = match &item.kind {
            ItemKind::Hunk(hunk) => hunk,
            ItemKind::Special(hunks) if hunks.len() == 1 => &hunks[0],
            _ => return Ok(None),
        };
        loop {
            let template = edit_template(hunk, self.flavor.edit_mode());
            let name = b"git2-patch-hunk.tmp";
            self.repo.meta_root()?.write_entry_atomic(
                name,
                FileKind::Regular,
                &template,
                "git2-patch-hunk-temp.tmp",
            )?;
            let path = self.repo.git_dir().join(OsStr::from_bytes(name));
            let edit_result = editor::edit_file_with_env(self.repo, &path, self.env);
            let edited = std::fs::read(&path);
            let _ = std::fs::remove_file(&path);
            edit_result?;
            let bytes = edited?;
            let parsed = match parse_edited_hunk(&bytes) {
                Ok(Some(parsed)) => parsed,
                Ok(None) => return Ok(None),
                Err(message) => {
                    writeln!(err, "{message}")?;
                    if message.starts_with("error: could not parse hunk header") {
                        writeln!(err, "error: could not parse hunk header")?;
                    }
                    write!(
                        out,
                        "Your edited hunk does not apply. Edit again (saying \"no\" discards!) [y/n]? "
                    )?;
                    out.flush()?;
                    match Self::read_answer(input)? {
                        Some(b'y') => continue,
                        _ => return Ok(None),
                    }
                }
            };
            let direction = match self.flavor {
                Flavor::Add | Flavor::ApplyWorktree | Flavor::ApplyIndex | Flavor::ApplyBoth => {
                    Direction::Forward
                }
                Flavor::RestoreWorktree | Flavor::RestoreIndex | Flavor::RestoreBoth => {
                    Direction::Reverse
                }
            };
            let base = match direction {
                Direction::Forward => file.old.as_ref(),
                Direction::Reverse => file.new.as_ref(),
            };
            let base_data = base.map_or(&[][..], |side| side.data.as_slice());
            let mut lines = split_byte_lines(base_data);
            let mut delta = 0_isize;
            if let Err(failed_line) = apply_hunk(&mut lines, &parsed, direction, &mut delta) {
                write!(
                    err,
                    "error: patch failed: {}:{failed_line}\nerror: {}: patch does not apply\nerror: 'git apply --cached' failed\n",
                    file.path.to_str_lossy(),
                    file.path.to_str_lossy()
                )?;
                write!(
                    out,
                    "Your edited hunk does not apply. Edit again (saying \"no\" discards!) [y/n]? "
                )?;
                out.flush()?;
                match Self::read_answer(input)? {
                    Some(b'y') => continue,
                    _ => return Ok(None),
                }
            }
            return Ok(Some(parsed));
        }
    }
}

fn edit_template(hunk: &Hunk, mode: EditMode) -> Vec<u8> {
    let mut out = b"# Manual hunk edit mode -- see bottom for a quick guide.\n".to_vec();
    out.extend_from_slice(&hunk.render());
    out.extend_from_slice(b"# ---\n");
    match mode {
        EditMode::Stage | EditMode::Apply => {
            out.extend_from_slice(b"# To remove '-' lines, make them ' ' lines (context).\n");
            out.extend_from_slice(b"# To remove '+' lines, delete them.\n");
        }
        EditMode::Discard => {
            out.extend_from_slice(b"# To remove '+' lines, make them ' ' lines (context).\n");
            out.extend_from_slice(b"# To remove '-' lines, delete them.\n");
        }
    }
    out.extend_from_slice(b"# Lines starting with # will be removed.\n");
    let action = match mode {
        EditMode::Stage => "staging",
        EditMode::Discard => "discarding",
        EditMode::Apply => "applying",
    };
    out.extend_from_slice(
        format!(
            "# If the patch applies cleanly, the edited hunk will immediately be marked for {action}.\n"
        )
        .as_bytes(),
    );
    out.extend_from_slice(b"# If it does not apply cleanly, you will be given an opportunity to\n");
    out.extend_from_slice(
        b"# edit again.  If all lines of the hunk are removed, then the edit is\n",
    );
    out.extend_from_slice(b"# aborted and the hunk is left unchanged.\n");
    out
}

fn parse_edited_hunk(bytes: &[u8]) -> std::result::Result<Option<Hunk>, String> {
    let mut header: Option<(u32, u32, Vec<u8>)> = None;
    let mut lines: Vec<Line> = Vec::new();
    for raw in bytes.split(|&byte| byte == b'\n') {
        // A trailing `\r` is content, not a line ending: CRLF files carry it inside the diff
        // line. Git rejects an edit that turns LF lines into CRLF for the same reason.
        if raw.is_empty() {
            continue;
        }
        if raw[0] == b'#' {
            continue;
        }
        if raw.starts_with(b"\\ ") {
            if let Some(last) = lines.last_mut()
                && last.content.ends_with(b"\n")
            {
                last.content.pop();
            }
            continue;
        }
        if raw.starts_with(b"@@") {
            header = Some(parse_hunk_header(raw)?);
            continue;
        }
        let (kind, content) = match raw[0] {
            b' ' => (LineKind::Context, &raw[1..]),
            b'+' => (LineKind::Add, &raw[1..]),
            b'-' => (LineKind::Remove, &raw[1..]),
            _ => {
                return Err(format!(
                    "error: could not parse hunk header '{}'",
                    BString::from(raw).to_str_lossy()
                ));
            }
        };
        let mut content = content.to_vec();
        content.push(b'\n');
        lines.push(Line { kind, content });
    }
    let Some((old_start, new_start, section)) = header else {
        return Err("error: could not parse hunk header ''".to_owned());
    };
    if lines.is_empty() {
        return Ok(None);
    }
    Ok(Some(Hunk::with_recounted_lengths(
        old_start, new_start, section, lines,
    )))
}

fn parse_hunk_header(raw: &[u8]) -> std::result::Result<(u32, u32, Vec<u8>), String> {
    let text = raw.to_str_lossy();
    let Some(rest) = text.strip_prefix("@@ -") else {
        return Err(format!("error: could not parse hunk header '{text}'"));
    };
    let Some((old, rest)) = rest.split_once(' ') else {
        return Err(format!("error: could not parse hunk header '{text}'"));
    };
    let Some((new, tail)) = rest.split_once(" @@") else {
        return Err(format!("error: could not parse hunk header '{text}'"));
    };
    let old_start = old
        .split(',')
        .next()
        .and_then(|value| value.parse::<u32>().ok())
        .ok_or_else(|| format!("error: could not parse hunk header '{text}'"))?;
    let new = new
        .strip_prefix('+')
        .ok_or_else(|| format!("error: could not parse hunk header '{text}'"))?;
    let new_start = new
        .split(',')
        .next()
        .and_then(|value| value.parse::<u32>().ok())
        .ok_or_else(|| format!("error: could not parse hunk header '{text}'"))?;
    let section = tail.strip_prefix(' ').unwrap_or(tail).as_bytes().to_vec();
    Ok((old_start, new_start, section))
}

#[derive(Debug, Clone, Default)]
struct Selection {
    mode: bool,
    hunks: Vec<Hunk>,
    any_content: bool,
}

impl Selection {
    fn any(&self) -> bool {
        self.mode || self.any_content
    }
}

fn collect_selection(file: &SessionFile) -> Selection {
    let mut selection = Selection::default();
    for item in &file.items {
        if item.decision != ItemUse::Use {
            continue;
        }
        match &item.kind {
            ItemKind::Mode => selection.mode = true,
            ItemKind::Hunk(hunk) => {
                selection.any_content = true;
                selection.hunks.push(hunk.clone());
            }
            ItemKind::Special(hunks) => {
                selection.any_content = true;
                selection.hunks.extend(hunks.iter().cloned());
            }
        }
    }
    selection
}

#[derive(Debug)]
struct ResolvedFile {
    exists: bool,
    bytes: Vec<u8>,
    mode: Mode,
    changed: bool,
}

fn resolve_surface(
    file: &SessionFile,
    selection: &Selection,
    direction: Direction,
    base_data: &[u8],
    base_exists: bool,
    base_mode: Mode,
) -> Result<ResolvedFile> {
    let (target_side, target_mode) = match direction {
        Direction::Forward => (
            &file.new,
            file.new.as_ref().map(|side| bits_mode(side.mode)),
        ),
        Direction::Reverse => (
            &file.old,
            file.old.as_ref().map(|side| bits_mode(side.mode)),
        ),
    };
    let target_exists = target_side.is_some();
    let exists = if selection.any_content {
        target_exists
    } else {
        base_exists
    };
    let mut lines = split_byte_lines(base_data);
    let mut delta = 0_isize;
    if selection.any_content {
        for hunk in &selection.hunks {
            if let Err(failed_line) = apply_hunk(&mut lines, hunk, direction, &mut delta) {
                return Err(Error::UnsupportedRepository(format!(
                    "selected hunks do not apply to {} at line {failed_line}",
                    escape_path_bytes(file.path.as_slice())
                )));
            }
        }
    }
    let bytes = if exists {
        join_byte_lines(&lines)
    } else {
        Vec::new()
    };
    let mode = if selection.mode || (file.special && selection.any_content) {
        target_mode.unwrap_or(base_mode)
    } else {
        base_mode
    };
    let changed =
        selection.any() && (exists != base_exists || bytes != base_data || mode != base_mode);
    Ok(ResolvedFile {
        exists,
        bytes,
        mode,
        changed,
    })
}

fn split_byte_lines(data: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut start = 0;
    for (index, &byte) in data.iter().enumerate() {
        if byte == b'\n' {
            out.push(data[start..=index].to_vec());
            start = index + 1;
        }
    }
    if start < data.len() {
        out.push(data[start..].to_vec());
    }
    out
}

fn join_byte_lines(lines: &[Vec<u8>]) -> Vec<u8> {
    let total: usize = lines.iter().map(Vec::len).sum();
    let mut out = Vec::with_capacity(total);
    for line in lines {
        out.extend_from_slice(line);
    }
    out
}

fn apply_hunk(
    lines: &mut Vec<Vec<u8>>,
    hunk: &Hunk,
    direction: Direction,
    delta: &mut isize,
) -> std::result::Result<(), u32> {
    let (start, len, expected_kinds, output_kinds) = match direction {
        Direction::Forward => (
            hunk.old_start,
            hunk.old_len,
            [LineKind::Context, LineKind::Remove],
            [LineKind::Context, LineKind::Add],
        ),
        Direction::Reverse => (
            hunk.new_start,
            hunk.new_len,
            [LineKind::Context, LineKind::Add],
            [LineKind::Context, LineKind::Remove],
        ),
    };
    let base = isize::try_from(start)
        .unwrap_or(isize::MAX)
        .saturating_sub(1);
    let position = base.saturating_add(*delta);
    if position < 0 {
        return Err(start);
    }
    let position = usize::try_from(position).map_err(|_| start)?;
    let len = usize::try_from(len).map_err(|_| start)?;
    if position + len > lines.len() {
        return Err(start);
    }
    let expected: Vec<&[u8]> = hunk
        .lines
        .iter()
        .filter(|line| expected_kinds.contains(&line.kind))
        .map(|line| line.content.as_slice())
        .collect();
    if lines[position..position + len]
        .iter()
        .zip(expected.iter())
        .any(|(actual, expected)| actual.as_slice() != *expected)
    {
        return Err(start);
    }
    let replacement: Vec<Vec<u8>> = hunk
        .lines
        .iter()
        .filter(|line| output_kinds.contains(&line.kind))
        .map(|line| line.content.clone())
        .collect();
    let output_len = replacement.len();
    lines.splice(position..position + len, replacement);
    *delta += isize::try_from(output_len).unwrap_or(isize::MAX)
        - isize::try_from(len).unwrap_or(isize::MAX);
    Ok(())
}

/// Apply the line hunks between `base` and `target` to `current`, like `git apply`.
///
/// Returns `None` when a hunk's context does not match `current`. Binary content has no line
/// hunks and is handled by the caller.
pub(crate) fn apply_text_patch(
    base: &[u8],
    target: &[u8],
    current: &[u8],
) -> Result<Option<Vec<u8>>> {
    let hunks = diff::collect_hunks(base, target)?;
    let mut lines = split_byte_lines(current);
    let mut delta = 0_isize;
    for collected in hunks {
        let hunk = Hunk::from_collected(collected);
        if apply_hunk(&mut lines, &hunk, Direction::Forward, &mut delta).is_err() {
            return Ok(None);
        }
    }
    Ok(Some(join_byte_lines(&lines)))
}

const fn bits_mode(bits: u32) -> Mode {
    match bits {
        0o120_000 => Mode::SYMLINK,
        0o100_755 => Mode::FILE_EXECUTABLE,
        _ => Mode::FILE,
    }
}

const fn kind_from_mode(mode: Mode) -> FileKind {
    if matches!(mode, Mode::SYMLINK) {
        FileKind::Symlink
    } else if matches!(mode, Mode::FILE_EXECUTABLE) {
        FileKind::Executable
    } else {
        FileKind::Regular
    }
}

/// Run `git2 add -p` through the pending journal.
///
/// # Errors
///
/// Returns an error if a pending transaction exists, a selected index entry is unmerged or has
/// an unsupported mode, ordinary Git changes state while prompts are open, the editor fails, a
/// selected hunk cannot be applied, or durable execution fails. A pathspec that matches nothing
/// is a no-op like Git's, not an error.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub fn add_with_hook(
    repo: &LocalRepository,
    cwd: &Path,
    paths: &[OsString],
    env: &EditorEnv,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<PatchOutcome> {
    add_with_hook_colored(repo, cwd, paths, env, input, out, err, None, hook)
}

/// Colored variant of [`add_with_hook`] used by the CLI.
///
/// # Errors
///
/// Same as [`add_with_hook`].
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub fn add_with_hook_colored(
    repo: &LocalRepository,
    cwd: &Path,
    paths: &[OsString],
    env: &EditorEnv,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
    palette: Option<&crate::color::Palette>,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<PatchOutcome> {
    let store = RecoveryStore::open(repo.git_dir())?.with_format(repo.object_format());
    let lock = store.try_lock()?;
    reject_pending(&store)?;
    repo.import_external_changes_locked(&store, &lock)?;
    let expected_head = store.head()?;
    let policy = store.policy()?;
    let (live_view_id, live_view) = repo.capture_live_view_readonly(policy)?;
    let live_index = decode_view_index_readonly(repo.git_dir(), &live_view)?;
    let base_index = live_index
        .clone()
        .unwrap_or_else(|| gix::index::State::new(repo.object_format().to_gix()));
    let specs = Pathspec::parse(repo.workdir(), cwd, paths)?;
    refuse_unmerged(&base_index, &specs)?;
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;

    let mut attributes = AttrResolver::new(&repo.inner, &base_index);
    let old = diff::index_side(&mut reader, &base_index, &specs, &mut attributes)?;
    let new = diff::worktree_side(repo, &mut reader, &base_index, &specs, &mut attributes)?;
    let (files, binary_count) = collect_file_sessions(old, new, Labels::Normal, true)?;
    refuse_gitlinks(&files)?;
    if files.is_empty() {
        report_no_text_changes(out, binary_count)?;
        return Ok(PatchOutcome {
            operation_id: None,
            after_view: None,
            changed_files: 0,
        });
    }

    let session = Session {
        repo,
        env,
        flavor: Flavor::Add,
        palette,
    };
    let mut sessions: Vec<SessionFile> = files;
    run_session(&session, &mut sessions, input, out, err)?;
    ensure_view_unchanged(repo, policy, live_view_id)?;

    let mut index_map =
        restore_path::extract_index_map_preserving_gitlinks(&base_index, repo.object_format())?;
    let empty = BTreeMap::new();
    let mut new_blobs: PendingBlobMap = BTreeMap::new();
    let mut changed_files = 0_usize;
    for file in &sessions {
        let selection = collect_selection(file);
        if !selection.any() {
            continue;
        }
        let old_data = file
            .old
            .as_ref()
            .map_or(&[][..], |side| side.data.as_slice());
        let base_exists = file.old.is_some();
        let base_mode = file
            .old
            .as_ref()
            .map_or(Mode::FILE, |side| bits_mode(side.mode));
        let resolved = resolve_surface(
            file,
            &selection,
            Direction::Forward,
            old_data,
            base_exists,
            base_mode,
        )?;
        if !resolved.changed {
            continue;
        }
        if resolved.exists && file.type_change_addition && index_map.contains_key(&file.path) {
            // The matching deletion hunk was declined, so the old index entry is still there.
            // Git's `apply` rejects the addition, but `add -p` continues and exits successfully.
            continue;
        }
        changed_files += 1;
        if resolved.exists {
            let oid = record_blob(&mut reader, &resolved.bytes, &mut new_blobs)?;
            let mut flags = index_map
                .get(&file.path)
                .map_or(Flags::empty(), |entry| entry.flags);
            flags.remove(Flags::INTENT_TO_ADD);
            index_map.insert(
                file.path.clone(),
                IndexInfo {
                    stat: Stat::default(),
                    flags,
                    mode: resolved.mode,
                    oid,
                },
            );
        } else {
            index_map.remove(&file.path);
        }
    }

    if changed_files == 0 {
        return Ok(PatchOutcome {
            operation_id: None,
            after_view: None,
            changed_files: 0,
        });
    }

    let index_bytes = restore_path::index_bytes_from_map(repo, &index_map)?;
    let decoded_raw = decode_index(&index_bytes)?;
    validate_index(&decoded_raw)?;
    let decoded = crate::repository::expand_index_from_git_dir(repo.git_dir(), &decoded_raw)?;
    let target = stage::persist_view_with_blobs(
        &store,
        &objects,
        &live_view,
        Some(&index_bytes),
        Some(&decoded_raw),
        &new_blobs,
        &live_view.files,
        &[],
    )?;
    let target_view = store.read_view(target)?;
    if target == live_view_id {
        return Ok(PatchOutcome {
            operation_id: None,
            after_view: None,
            changed_files: 0,
        });
    }
    let plan = restore::plan_prepared(
        repo,
        &store,
        target,
        &target_view,
        Some(&decoded),
        add_patch_command(paths),
        Some(&empty),
        None,
    )?
    .require_source(expected_head, live_view_id)?;
    ensure_no_foreign_locks(&repo.meta_root()?, &plan.actions)?;
    let operation_id = transaction::run_locked_with_hook(repo, &store, &lock, &plan, hook)?;
    Ok(PatchOutcome {
        operation_id: Some(operation_id),
        after_view: Some(target),
        changed_files,
    })
}

/// Run `git2 restore -p` through the pending journal.
///
/// # Errors
///
/// Returns an error if a pending transaction exists, the source revision is unknown, a selected
/// index entry is unmerged or has an unsupported mode, ordinary Git changes state while prompts
/// are open, the editor fails, a selected hunk cannot be applied to the requested surfaces, or
/// durable execution fails. A pathspec that matches nothing is a no-op like Git's, not an error.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub fn restore_with_hook(
    repo: &LocalRepository,
    cwd: &Path,
    options: &PatchRestoreOptions,
    paths: &[OsString],
    env: &EditorEnv,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<PatchOutcome> {
    restore_with_hook_colored(repo, cwd, options, paths, env, input, out, err, None, hook)
}

/// Colored variant of [`restore_with_hook`] used by the CLI.
///
/// # Errors
///
/// Same as [`restore_with_hook`].
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub fn restore_with_hook_colored(
    repo: &LocalRepository,
    cwd: &Path,
    options: &PatchRestoreOptions,
    paths: &[OsString],
    env: &EditorEnv,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
    palette: Option<&crate::color::Palette>,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<PatchOutcome> {
    let store = RecoveryStore::open(repo.git_dir())?.with_format(repo.object_format());
    let lock = store.try_lock()?;
    reject_pending(&store)?;
    repo.import_external_changes_locked(&store, &lock)?;
    let expected_head = store.head()?;
    let policy = store.policy()?;
    let (live_view_id, live_view) = repo.capture_live_view_readonly(policy)?;
    let live_index = decode_view_index_readonly(repo.git_dir(), &live_view)?;
    let base_index = live_index
        .clone()
        .unwrap_or_else(|| gix::index::State::new(repo.object_format().to_gix()));
    let specs = Pathspec::parse(repo.workdir(), cwd, paths)?;
    refuse_unmerged(&base_index, &specs)?;
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;

    let (staged, worktree) = (options.staged, options.worktree);
    let worktree = worktree || !staged;
    let source = options.source.as_deref();
    // Git only treats a literal `--source=HEAD` as the default source (discard); any other
    // tree-ish, even `HEAD~0`, is a forward apply from that tree.
    let forward_source = source.is_some_and(|revision| revision != "HEAD");
    let direction = if forward_source {
        Direction::Forward
    } else {
        Direction::Reverse
    };
    let labels = if forward_source {
        Labels::Swapped
    } else {
        Labels::Normal
    };
    let flavor = match (forward_source, staged, worktree) {
        (true, true, true) => Flavor::ApplyBoth,
        (true, false, true) => Flavor::ApplyWorktree,
        (true, true, false) => Flavor::ApplyIndex,
        (false, true, true) => Flavor::RestoreBoth,
        (false, true, false) => Flavor::RestoreIndex,
        _ => Flavor::RestoreWorktree,
    };

    let mut attributes = AttrResolver::new(&repo.inner, &base_index);
    let old = if forward_source {
        if worktree {
            diff::worktree_side(repo, &mut reader, &base_index, &specs, &mut attributes)?
        } else {
            diff::index_side(&mut reader, &base_index, &specs, &mut attributes)?
        }
    } else if let Some(revision) = source {
        diff::tree_for_revision(repo, &mut reader, revision, &specs, &mut attributes)?
    } else if staged {
        diff::head_tree(repo, &mut reader, &specs, &mut attributes)?
    } else {
        diff::index_side(&mut reader, &base_index, &specs, &mut attributes)?
    };
    let new = if let Some(revision) = source.filter(|_| forward_source) {
        diff::tree_for_revision(repo, &mut reader, revision, &specs, &mut attributes)?
    } else if source.is_some() {
        if worktree {
            diff::worktree_side(repo, &mut reader, &base_index, &specs, &mut attributes)?
        } else {
            diff::index_side(&mut reader, &base_index, &specs, &mut attributes)?
        }
    } else if staged && !worktree {
        diff::index_side(&mut reader, &base_index, &specs, &mut attributes)?
    } else {
        diff::worktree_side(repo, &mut reader, &base_index, &specs, &mut attributes)?
    };
    let (files, binary_count) = collect_file_sessions(old, new, labels, false)?;
    refuse_gitlinks(&files)?;
    if files.is_empty() {
        report_no_text_changes(out, binary_count)?;
        return Ok(PatchOutcome {
            operation_id: None,
            after_view: None,
            changed_files: 0,
        });
    }

    let session = Session {
        repo,
        env,
        flavor,
        palette,
    };
    let mut sessions: Vec<SessionFile> = files;
    run_session(&session, &mut sessions, input, out, err)?;
    ensure_view_unchanged(repo, policy, live_view_id)?;

    let mut index_map =
        restore_path::extract_index_map_preserving_gitlinks(&base_index, repo.object_format())?;
    let mut new_blobs: PendingBlobMap = BTreeMap::new();
    let mut changed_paths: BTreeSet<BString> = BTreeSet::new();

    if staged {
        for file in &sessions {
            let selection = collect_selection(file);
            if !selection.any() {
                continue;
            }
            let entry = base_index.entry_by_path(file.path.as_bstr());
            let (index_data, index_exists, index_mode) = if let Some(entry) = entry {
                let oid = GitOid::from_raw(entry.id.as_slice(), reader.format())?;
                (reader.read(oid)?.data, true, entry.mode)
            } else {
                (Vec::new(), false, Mode::FILE)
            };
            let resolved = resolve_surface(
                file,
                &selection,
                direction,
                &index_data,
                index_exists,
                index_mode,
            )?;
            if !resolved.changed {
                continue;
            }
            changed_paths.insert(file.path.clone());
            if resolved.exists {
                let oid = record_blob(&mut reader, &resolved.bytes, &mut new_blobs)?;
                let mut flags = index_map
                    .get(&file.path)
                    .map_or(Flags::empty(), |entry| entry.flags);
                flags.remove(Flags::INTENT_TO_ADD);
                index_map.insert(
                    file.path.clone(),
                    IndexInfo {
                        stat: Stat::default(),
                        flags,
                        mode: resolved.mode,
                        oid,
                    },
                );
            } else {
                index_map.remove(&file.path);
            }
        }
    }

    let index_bytes = restore_path::index_bytes_from_map(repo, &index_map)?;
    let decoded_raw = decode_index(&index_bytes)?;
    validate_index(&decoded_raw)?;
    let decoded = crate::repository::expand_index_from_git_dir(repo.git_dir(), &decoded_raw)?;
    let filter_index = if staged { &decoded } else { &base_index };

    let mut target_files: BTreeMap<BString, FileRecord> = live_view
        .files
        .iter()
        .map(|file| (file.path.clone(), file.clone()))
        .collect();
    let live_map = file_map(&live_view);
    let mut cas_writes: Vec<Vec<u8>> = Vec::new();
    let mut target_bytes: BTreeMap<ContentId, Vec<u8>> = BTreeMap::new();

    if worktree {
        for file in &sessions {
            let selection = collect_selection(file);
            if !selection.any() {
                continue;
            }
            let base_data = match direction {
                Direction::Forward => file
                    .old
                    .as_ref()
                    .map_or(&[][..], |side| side.data.as_slice()),
                Direction::Reverse => file
                    .new
                    .as_ref()
                    .map_or(&[][..], |side| side.data.as_slice()),
            };
            let base_side = match direction {
                Direction::Forward => file.old.as_ref(),
                Direction::Reverse => file.new.as_ref(),
            };
            let base_mode = base_side.map_or(Mode::FILE, |side| bits_mode(side.mode));
            let resolved = resolve_surface(
                file,
                &selection,
                direction,
                base_data,
                base_side.is_some(),
                base_mode,
            )?;
            if !resolved.changed {
                continue;
            }
            changed_paths.insert(file.path.clone());
            if resolved.exists {
                let kind = kind_from_mode(resolved.mode);
                let worktree_bytes = if kind == FileKind::Symlink {
                    if resolved.bytes.len() > MAX_SYMLINK_TARGET_BYTES {
                        return Err(Error::UnsupportedRepository(format!(
                            "symlink {} target exceeds maximum length",
                            escape_path_bytes(file.path.as_slice())
                        )));
                    }
                    resolved.bytes.clone()
                } else {
                    let max_file = usize::try_from(policy.max_file_bytes)
                        .unwrap_or(usize::MAX)
                        .min(MAX_CAS_BYTES);
                    let mut smudge = RepoFilter::new_smudge(repo, filter_index)?;
                    smudge.convert_to_worktree(file.path.as_slice(), &resolved.bytes, max_file)?
                };
                let state = transaction::EntryState {
                    kind,
                    content: ContentId::for_bytes(&worktree_bytes),
                    mode: None,
                };
                if live_map.get(&file.path) != Some(&state) {
                    cas_writes.push(worktree_bytes.clone());
                    target_bytes.insert(state.content, worktree_bytes.clone());
                }
                target_files.insert(
                    file.path.clone(),
                    FileRecord {
                        path: file.path.clone(),
                        kind,
                        content: state.content,
                    },
                );
            } else {
                target_files.remove(&file.path);
            }
        }
    }

    let changed_files = changed_paths.len();
    if changed_files == 0 {
        return Ok(PatchOutcome {
            operation_id: None,
            after_view: None,
            changed_files: 0,
        });
    }

    if worktree
        && changed_paths
            .iter()
            .any(|path| restore::is_gitignore_path(path.as_slice()))
    {
        let worktree_root = crate::paths::CheckedRoot::open(repo.workdir())?;
        let payloads = restore::capture_newly_unignored_files(
            repo,
            &store,
            &worktree_root,
            &live_view,
            Some(&base_index),
            &mut target_files,
            &decoded,
            policy,
            Some(&target_bytes),
        )?;
        cas_writes.extend(payloads);
    }

    let files: Vec<FileRecord> = target_files.into_values().collect();
    let target = stage::persist_view_with_blobs(
        &store,
        &objects,
        &live_view,
        Some(&index_bytes),
        Some(&decoded_raw),
        &new_blobs,
        &files,
        &cas_writes,
    )?;
    let target_view = store.read_view(target)?;
    if target == live_view_id {
        return Ok(PatchOutcome {
            operation_id: None,
            after_view: None,
            changed_files: 0,
        });
    }
    let plan = restore::plan_prepared(
        repo,
        &store,
        target,
        &target_view,
        Some(&decoded),
        restore_patch_command(options, paths),
        Some(&target_bytes),
        None,
    )?
    .require_source(expected_head, live_view_id)?;
    ensure_no_foreign_locks(&repo.meta_root()?, &plan.actions)?;
    let operation_id = transaction::run_locked_with_hook(repo, &store, &lock, &plan, hook)?;
    Ok(PatchOutcome {
        operation_id: Some(operation_id),
        after_view: Some(target),
        changed_files,
    })
}

fn run_session(
    session: &Session<'_>,
    sessions: &mut [SessionFile],
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<bool> {
    for file in sessions {
        match session.run_file(file, input, out, err)? {
            Decision::Continue => {}
            Decision::Quit => return Ok(true),
        }
    }
    Ok(false)
}

fn collect_file_sessions(
    mut old: Side,
    mut new: Side,
    labels: Labels,
    split_type_change: bool,
) -> Result<(Vec<SessionFile>, usize)> {
    let mut paths: BTreeSet<BString> = old.keys().cloned().collect();
    paths.extend(new.keys().cloned());
    let mut files = Vec::new();
    let mut binary = 0_usize;
    for path in paths {
        let old_file = old.remove(&path);
        let new_file = new.remove(&path);
        if let (Some(before), Some(after)) = (&old_file, &new_file)
            && before.oid == after.oid
            && before.mode == after.mode
        {
            continue;
        }
        let content_changed = match (&old_file, &new_file) {
            (Some(before), Some(after)) => before.oid != after.oid,
            _ => true,
        };
        if content_changed
            && (diff::side_is_binary(old_file.as_ref()) || diff::side_is_binary(new_file.as_ref()))
        {
            binary += 1;
            continue;
        }
        let type_change = split_type_change
            && matches!(
                (&old_file, &new_file),
                (Some(before), Some(after))
                    if before.mode & 0o170_000 != after.mode & 0o170_000
            );
        if type_change {
            // Git patches a type change as a full deletion followed by a full addition. Splitting
            // the interactive session the same way keeps add -p from updating a blob while the
            // index still records the old file type.
            let (Some(before), Some(after)) = (old_file, new_file) else {
                unreachable!("type change has both sides");
            };
            files.push(SessionFile::new(Some(before), None, path.clone(), labels)?);
            let mut addition = SessionFile::new(None, Some(after), path, labels)?;
            addition.type_change_addition = true;
            files.push(addition);
        } else {
            files.push(SessionFile::new(old_file, new_file, path, labels)?);
        }
    }
    Ok((files, binary))
}

fn report_no_text_changes(out: &mut dyn Write, binary_count: usize) -> Result<()> {
    if binary_count == 0 {
        out.write_all(b"No changes.\n")?;
    } else {
        out.write_all(b"Only binary files changed.\n")?;
    }
    Ok(())
}

fn refuse_unmerged(index: &gix::index::State, specs: &Pathspec) -> Result<()> {
    for entry in index.entries() {
        let path = entry.path(index);
        if !specs.matches(path, false) {
            continue;
        }
        if entry.stage_raw() != 0 {
            return Err(Error::UnsupportedRepository(format!(
                "unmerged entry for {} cannot be patched",
                escape_path_bytes(path.as_bytes())
            )));
        }
    }
    Ok(())
}

/// Refuse gitlinks that actually carry a change in this session.
///
/// An unchanged submodule entry is part of every index, so refusing the whole index would make
/// `add -p` unusable in any repository with a submodule. Only a gitlink whose pinned commit or
/// presence differs reaches a session; patching it would rewrite the gitlink as a blob.
fn refuse_gitlinks(files: &[SessionFile]) -> Result<()> {
    for file in files {
        for side in [file.old.as_ref(), file.new.as_ref()].into_iter().flatten() {
            if side.mode == 0o160_000 {
                return Err(Error::UnsupportedRepository(format!(
                    "submodule {} cannot be patched interactively",
                    escape_path_bytes(file.path.as_slice())
                )));
            }
        }
    }
    Ok(())
}

/// Refuse when ordinary Git changed captured state while the user was answering prompts.
///
/// The target index is built from the index captured before the session, so writing it against
/// a newer live view would silently drop that concurrent update. `plan_prepared` repeats this
/// check; doing it here keeps the refusal ahead of the durable target-view write.
fn ensure_view_unchanged(
    repo: &LocalRepository,
    policy: CapturePolicy,
    expected: ContentId,
) -> Result<()> {
    let (current, _) = repo.capture_live_view_readonly(policy)?;
    if current != expected {
        return Err(crate::consistency::retry_error());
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

fn record_blob(
    reader: &mut BoundedReader,
    bytes: &[u8],
    new_blobs: &mut PendingBlobMap,
) -> Result<GitOid> {
    let oid = hash_object_in(ObjectKind::Blob, bytes, reader.format());
    match reader.read(oid) {
        Ok(_) => {}
        Err(Error::ObjectNotFound(_)) => {
            let raw = RawObject {
                kind: ObjectKind::Blob,
                data: bytes.to_vec(),
            };
            let canonical = raw.canonical_bytes();
            let content = ContentId::for_bytes(&canonical);
            new_blobs.entry(oid).or_insert((content, canonical));
        }
        Err(error) => return Err(error),
    }
    Ok(oid)
}

fn add_patch_command(paths: &[OsString]) -> BString {
    let mut out = String::from("add -p");
    append_paths(&mut out, paths);
    BString::from(out)
}

fn restore_patch_command(options: &PatchRestoreOptions, paths: &[OsString]) -> BString {
    let mut out = String::from("restore -p");
    if options.staged {
        out.push_str(" --staged");
    }
    if options.worktree {
        out.push_str(" --worktree");
    }
    if let Some(revision) = &options.source {
        out.push_str(" -s ");
        out.push_str(&escape_path_bytes(revision.as_bytes()));
    }
    append_paths(&mut out, paths);
    BString::from(out)
}

fn append_paths(out: &mut String, paths: &[OsString]) {
    if paths.is_empty() {
        return;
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
}
