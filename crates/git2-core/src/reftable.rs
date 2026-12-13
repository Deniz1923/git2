//! Standalone implementation of Git's reftable reference storage format.
//!
//! The module decodes a repository's `reftable/tables.list` stack into merged refs and
//! reflogs, merges the common and per-worktree stacks of a linked worktree, and encodes new
//! tables that Git can append to either stack.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use bstr::BString;
use flate2::write::ZlibEncoder;
use flate2::{Compression, Decompress, FlushDecompress, Status};

use crate::object::{GitOid, ObjectFormat};
use crate::{Error, Result};

const MAGIC: &[u8; 4] = b"REFT";
const HEADER_V1: usize = 24;
const HEADER_V2: usize = 28;
const FOOTER_V1: usize = 68;
const FOOTER_V2: usize = 72;
const DEFAULT_BLOCK_SIZE: usize = 4096;
/// Maximum encodable 24-bit reftable block length.
const MAX_BLOCK_LEN: usize = 0x00ff_ffff;
/// Git prepares log blocks with a buffer like `2 * block_size`; log blocks are variable size
/// and a single record larger than the buffer still gets its own block.
const LOG_BLOCK_SIZE: usize = DEFAULT_BLOCK_SIZE * 2;
const RESTART_INTERVAL: usize = 16;

type BlockMeta = (Vec<u8>, u64);
const MAX_TABLE_BYTES: usize = crate::recovery::MAX_CAS_BYTES;
const MAX_LIST_BYTES: usize = crate::recovery::MAX_FIELD_BYTES;
const MAX_TABLES: usize = 4096;
/// Git's auto-compaction target. Above this many tables the newest suffix is always merged.
const COMPACTION_TARGET_TABLES: usize = 64;
const BLOCK_REF: u8 = b'r';
const BLOCK_LOG: u8 = b'g';
const BLOCK_INDEX: u8 = b'i';

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A leaf value stored for a reference.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RefValue {
    /// A direct object reference, plus the peeled object for annotated tags.
    Oid { oid: GitOid, peeled: Option<GitOid> },
    /// A symbolic reference target.
    Symref(BString),
}

/// One reference record read from a table. `None` is a deletion tombstone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefEntry {
    pub name: BString,
    pub value: Option<RefValue>,
    pub update_index: u64,
}

/// One reflog record read from a table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogRecord {
    pub refname: BString,
    pub update_index: u64,
    pub value: LogValue,
}

/// A reflog value. Deletions remove an entry with the same key from older tables.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LogValue {
    Deletion,
    Update {
        old_oid: GitOid,
        new_oid: GitOid,
        name: BString,
        email: BString,
        time: u64,
        tz_offset: i16,
        message: BString,
    },
}

/// The decoded contents of one immutable reftable file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableData {
    pub format: ObjectFormat,
    pub min_update_index: u64,
    pub max_update_index: u64,
    pub refs: Vec<RefEntry>,
    pub logs: Vec<LogRecord>,
}

/// Metadata about one table in a repository's stack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableInfo {
    pub name: BString,
    pub format: ObjectFormat,
    pub min_update_index: u64,
    pub max_update_index: u64,
}

/// A merged view of the whole reftable stack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefStack {
    pub format: ObjectFormat,
    pub refs: BTreeMap<BString, RefValue>,
    /// Entries are newest first, matching Git's reflog order.
    pub logs: BTreeMap<BString, Vec<LogRecord>>,
    pub tables: Vec<TableInfo>,
}

/// A writer update. `None` deletes `name`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefUpdate {
    pub name: BString,
    pub value: Option<RefValue>,
}

/// Deterministic failure-injection points used by compaction crash-recovery tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactionFailpoint {
    /// The compacted table was published, but `tables.list` still names the old stack.
    AfterTablePublish,
}

/// Decode one complete reftable file, verifying its header, footer, CRC-32 and restart
/// offsets. Object and index blocks are skipped.
///
/// # Errors
///
/// Returns [`Error::CorruptObject`] for malformed or truncated input.
pub fn decode_table(bytes: &[u8]) -> Result<TableData> {
    let header = decode_header(bytes)?;
    let footer = decode_footer(bytes, &header)?;
    let footer_start = bytes.len() - header.footer_size;
    let first_type = if header.size < footer_start {
        Some(bytes[header.size])
    } else {
        None
    };

    let mut refs = Vec::new();
    let mut logs = Vec::new();
    match first_type {
        Some(BLOCK_REF) => {
            let boundary = first_boundary(footer_start, [footer.ref_index, footer.obj, footer.log]);
            refs = decode_ref_section(bytes, &header, boundary)?;
        }
        Some(BLOCK_LOG) | None => {}
        Some(other) => {
            return Err(corrupt(format!(
                "reftable starts with unknown block type {other:#04x}"
            )));
        }
    }

    let log_start = if first_type == Some(BLOCK_LOG) && footer.log == 0 {
        Some((0_usize, header.size))
    } else if footer.log != 0 {
        Some((
            usize::try_from(footer.log)
                .map_err(|_| corrupt("reftable log position overflow".to_owned()))?,
            0,
        ))
    } else {
        None
    };
    if let Some((start, header_off)) = log_start {
        let boundary = if footer.log_index == 0 {
            footer_start
        } else {
            usize::try_from(footer.log_index)
                .map_err(|_| corrupt("reftable log index position overflow".to_owned()))?
        };
        logs = decode_log_section(bytes, &header, start, header_off, boundary)?;
    }

    Ok(TableData {
        format: header.format,
        min_update_index: header.min_update_index,
        max_update_index: header.max_update_index,
        refs,
        logs,
    })
}

/// Encode one immutable reftable file. The output is unaligned (`block_size = 0`), includes
/// a ref or log index when a section has more than one block, and omits object indexes.
///
/// # Errors
///
/// Returns an error for duplicate keys, out-of-range update indexes, mismatched object
/// formats, or records too large for a block.
pub fn encode_table(table: &TableData) -> Result<Vec<u8>> {
    if table.min_update_index > table.max_update_index {
        return Err(Error::UnsupportedRepository(
            "reftable min update index exceeds max".to_owned(),
        ));
    }
    let mut refs = table.refs.clone();
    refs.sort_by(|left, right| left.name.cmp(&right.name));
    for pair in refs.windows(2) {
        if pair[0].name == pair[1].name {
            return Err(Error::UnsupportedRepository(
                "duplicate reference name in reftable update".to_owned(),
            ));
        }
    }
    let mut logs = table.logs.clone();
    logs.sort_by(|left, right| {
        left.refname
            .cmp(&right.refname)
            .then_with(|| right.update_index.cmp(&left.update_index))
    });
    for pair in logs.windows(2) {
        if pair[0].refname == pair[1].refname && pair[0].update_index == pair[1].update_index {
            return Err(Error::UnsupportedRepository(
                "duplicate reflog key in reftable update".to_owned(),
            ));
        }
    }

    for entry in &refs {
        if invalid_ref_name(&entry.name) {
            return Err(Error::UnsupportedRepository(
                "invalid reftable reference name".to_owned(),
            ));
        }
        validate_ref_value(entry.value.as_ref(), table.format)?;
    }
    for log in &logs {
        if invalid_ref_name(&log.refname) {
            return Err(Error::UnsupportedRepository(
                "invalid reftable reflog name".to_owned(),
            ));
        }
        if let LogValue::Update {
            old_oid, new_oid, ..
        } = &log.value
            && (old_oid.format() != table.format || new_oid.format() != table.format)
        {
            return Err(Error::UnsupportedRepository(
                "reftable object id format does not match the table".to_owned(),
            ));
        }
    }

    let header = encode_header(table, table.format);
    let header_size = header.len();
    let mut out = Vec::new();
    let mut ref_index_position = 0_u64;

    if !refs.is_empty() {
        let blocks = encode_ref_section(&mut out, &header, &refs, table)?;
        if blocks.len() > 1 {
            ref_index_position = encode_index_section(&mut out, blocks)?;
        }
    }

    let mut log_position = 0_u64;
    let mut log_index_position = 0_u64;
    if !logs.is_empty() {
        let (first, blocks) = encode_log_section(&mut out, &header, &logs)?;
        log_position = first;
        if blocks.len() > 1 {
            log_index_position = encode_index_section(&mut out, blocks)?;
        }
    }

    if out.is_empty() {
        out.extend_from_slice(&header);
    }

    let mut footer = Vec::with_capacity(header_size + 44);
    footer.extend_from_slice(&header);
    put_be64(&mut footer, ref_index_position);
    put_be64(&mut footer, 0);
    put_be64(&mut footer, 0);
    put_be64(&mut footer, log_position);
    put_be64(&mut footer, log_index_position);
    let crc = crc32(&footer);
    put_be32(&mut footer, crc);
    out.extend_from_slice(&footer);
    Ok(out)
}

/// Read and merge the reftable stack below `common_dir` (a repository's common Git
/// directory).
///
/// # Errors
///
/// Returns an error when `tables.list` or a listed table is missing, unsafe, oversized, or
/// corrupt, or when tables use different object formats.
pub fn read_stack(common_dir: &Path) -> Result<RefStack> {
    let dir = common_dir.join("reftable");
    let names = read_table_list(&dir)?;
    if names.len() > MAX_TABLES {
        return Err(Error::UnsupportedRepository(
            "reftable stack has too many tables".to_owned(),
        ));
    }
    let mut tables = Vec::with_capacity(names.len());
    let mut formats = Vec::with_capacity(names.len());
    for name in &names {
        let bytes = read_table_file(&dir, name)?;
        let table = decode_table(&bytes)?;
        formats.push(table.format);
        tables.push((name.clone(), table));
    }
    let format = formats.first().copied().unwrap_or(ObjectFormat::Sha1);
    if formats.iter().any(|other| *other != format) {
        return Err(corrupt(
            "reftable stack mixes mismatched hash formats".to_owned(),
        ));
    }

    let mut refs = BTreeMap::new();
    let mut log_map: BTreeMap<(BString, u64), LogValue> = BTreeMap::new();
    let mut infos = Vec::with_capacity(tables.len());
    for (name, table) in &tables {
        infos.push(TableInfo {
            name: name.clone(),
            format: table.format,
            min_update_index: table.min_update_index,
            max_update_index: table.max_update_index,
        });
        for entry in &table.refs {
            match &entry.value {
                Some(value) => {
                    refs.insert(entry.name.clone(), value.clone());
                }
                None => {
                    refs.remove(&entry.name);
                }
            }
        }
        for log in &table.logs {
            let key = (log.refname.clone(), log.update_index);
            if matches!(log.value, LogValue::Deletion) {
                log_map.remove(&key);
            } else {
                log_map.insert(key, log.value.clone());
            }
        }
    }

    let mut logs: BTreeMap<BString, Vec<LogRecord>> = BTreeMap::new();
    for ((refname, update_index), value) in log_map {
        logs.entry(refname.clone()).or_default().push(LogRecord {
            refname,
            update_index,
            value,
        });
    }
    for entries in logs.values_mut() {
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.update_index));
    }

    Ok(RefStack {
        format,
        refs,
        logs,
        tables: infos,
    })
}

/// Read and merge the stacks of one worktree: shared refs from `common_dir` and per-worktree
/// refs from `git_dir`.
///
/// Git stores `HEAD`, `refs/worktree/*`, `refs/bisect/*`, `refs/rewritten/*`, and their reflogs
/// in the worktree's own stack, and everything else in the common stack. The common stack of a
/// linked worktree is the main worktree's stack, so its `HEAD` and private refs must not leak
/// into this worktree's view.
///
/// # Errors
///
/// Returns an error for the same reasons as [`read_stack`], or when the two stacks use
/// different object formats.
pub(crate) fn read_stack_scoped(git_dir: &Path, common_dir: &Path) -> Result<RefStack> {
    if git_dir == common_dir {
        return read_stack(common_dir);
    }
    let common = read_stack(common_dir)?;
    let worktree = read_stack(git_dir)?;
    if !common.tables.is_empty() && !worktree.tables.is_empty() && common.format != worktree.format
    {
        return Err(corrupt(
            "reftable stacks use mismatched hash formats".to_owned(),
        ));
    }
    let format = if worktree.tables.is_empty() {
        common.format
    } else {
        worktree.format
    };
    let mut refs = BTreeMap::new();
    for (name, value) in &common.refs {
        if crate::paths::metadata_is_shared(name) {
            refs.insert(name.clone(), value.clone());
        }
    }
    for (name, value) in &worktree.refs {
        if !crate::paths::metadata_is_shared(name) {
            refs.insert(name.clone(), value.clone());
        }
    }
    let mut logs = BTreeMap::new();
    for (refname, entries) in &common.logs {
        if crate::paths::metadata_is_shared(refname) {
            logs.insert(refname.clone(), entries.clone());
        }
    }
    for (refname, entries) in &worktree.logs {
        if !crate::paths::metadata_is_shared(refname) {
            logs.insert(refname.clone(), entries.clone());
        }
    }
    let mut tables = common.tables;
    tables.extend(worktree.tables);
    Ok(RefStack {
        format,
        refs,
        logs,
        tables,
    })
}

/// Return the directory whose `reftable/` stack holds the logical `path`.
///
/// `HEAD`, pseudo-refs, and Git's per-worktree ref prefixes live in `git_dir`; everything else
/// is shared through `common_dir`. For an ordinary repository both are the same.
pub(crate) fn stack_dir_for<'a>(git_dir: &'a Path, common_dir: &'a Path, path: &[u8]) -> &'a Path {
    if git_dir != common_dir && !crate::paths::metadata_is_shared(path) {
        git_dir
    } else {
        common_dir
    }
}

/// Render one merged reference value as the bytes a files-backend ref file would contain.
#[must_use]
pub fn synthesize_ref_value(value: &RefValue) -> BString {
    match value {
        RefValue::Oid { oid, .. } => BString::from(format!("{oid}\n").into_bytes()),
        RefValue::Symref(target) => {
            let mut out = BString::from(b"ref: ".to_vec());
            out.extend_from_slice(target.as_slice());
            out.push(b'\n');
            out
        }
    }
}

/// Render the merged stack's refs as files-backend ref records, excluding `HEAD`, which views
/// capture separately.
#[must_use]
pub fn synthesize_refs(stack: &RefStack) -> Vec<(BString, BString)> {
    stack
        .refs
        .iter()
        .filter(|(name, _)| name.as_slice() != b"HEAD")
        .map(|(name, value)| (name.clone(), synthesize_ref_value(value)))
        .collect()
}

/// Render the reftable `HEAD` record as the raw bytes `.git/HEAD` would contain.
#[must_use]
pub fn synthesize_head(stack: &RefStack) -> Option<BString> {
    stack.refs.get(b"HEAD".as_slice()).map(synthesize_ref_value)
}

/// Render one ref's reflog as files-format lines, oldest first.
#[must_use]
pub fn synthesize_log(stack: &RefStack, refname: &[u8]) -> Option<BString> {
    let entries = stack.logs.get(refname)?;
    let mut out = BString::new(Vec::new());
    for entry in entries.iter().rev() {
        let LogValue::Update {
            old_oid,
            new_oid,
            name,
            email,
            time,
            tz_offset,
            message,
        } = &entry.value
        else {
            continue;
        };
        // Git encodes a rename as a zero-new-oid deletion plus a zero-old-oid creation. Both are
        // reflog slots: the deletion is not printed by `log -g`/`reflog show`, but it occupies an
        // `@{N}` index so the creation and the copied history keep Git's numbering.
        out.extend_from_slice(old_oid.to_hex().as_bytes());
        out.push(b' ');
        out.extend_from_slice(new_oid.to_hex().as_bytes());
        out.push(b' ');
        out.extend_from_slice(name.as_slice());
        out.extend_from_slice(b" <");
        out.extend_from_slice(email.as_slice());
        out.extend_from_slice(b"> ");
        out.extend_from_slice(time.to_string().as_bytes());
        out.push(b' ');
        // Git stores the signed HHMM integer (`+0230` is 230), not a minute count.
        let sign = if *tz_offset < 0 { b'-' } else { b'+' };
        out.extend_from_slice(
            format!("{}{:04}", char::from(sign), tz_offset.unsigned_abs()).as_bytes(),
        );
        out.push(b'\t');
        out.extend_from_slice(message.as_slice());
        if !message.ends_with(b"\n") {
            out.push(b'\n');
        }
    }
    Some(out)
}

/// Parse one files-format reflog line into a reftable log value. The trailing newline becomes
/// part of the reftable message, matching Git.
///
/// # Errors
///
/// Returns an error for a malformed line, non-lowercase object id, or invalid timezone.
pub fn parse_reflog_line(line: &[u8]) -> Result<LogValue> {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let tab = line
        .iter()
        .position(|&byte| byte == b'\t')
        .ok_or_else(|| corrupt("reflog line is missing its message tab".to_owned()))?;
    let left = &line[..tab];
    let mut message = line[tab + 1..].to_vec();
    message.push(b'\n');
    let mut fields = left.splitn(3, |&byte| byte == b' ');
    let old = parse_reflog_oid(fields.next())?;
    let new = parse_reflog_oid(fields.next())?;
    let ident_time = fields
        .next()
        .ok_or_else(|| corrupt("reflog line is missing identity and time".to_owned()))?;
    let tz_start = ident_time
        .iter()
        .rposition(|&byte| byte == b' ')
        .ok_or_else(|| corrupt("reflog line is missing its timezone".to_owned()))?;
    let time_start = ident_time[..tz_start]
        .iter()
        .rposition(|&byte| byte == b' ')
        .ok_or_else(|| corrupt("reflog line is missing its timestamp".to_owned()))?;
    let ident = &ident_time[..time_start];
    let time = std::str::from_utf8(&ident_time[time_start + 1..tz_start])
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(|| corrupt("reflog timestamp is malformed".to_owned()))?;
    let tz = &ident_time[tz_start + 1..];
    if tz.len() != 5 || !matches!(tz[0], b'+' | b'-') || !tz[1..].iter().all(u8::is_ascii_digit) {
        return Err(corrupt("reflog timezone is malformed".to_owned()));
    }
    let hours = u64::from(tz[1] - b'0') * 10 + u64::from(tz[2] - b'0');
    let minutes = u64::from(tz[3] - b'0') * 10 + u64::from(tz[4] - b'0');
    // Git stores the signed HHMM integer, so `+0230` becomes 230 (not 150 minutes).
    let total = i16::try_from(hours * 100 + minutes)
        .map_err(|_| corrupt("reflog timezone is out of range".to_owned()))?;
    let tz_offset = if tz[0] == b'-' { -total } else { total };
    let (name, email) = if ident.ends_with(b">") {
        ident[..ident.len() - 1]
            .iter()
            .rposition(|&byte| byte == b'<')
            .map(|open| {
                let name = ident[..open].strip_suffix(b" ").unwrap_or(&ident[..open]);
                let email = &ident[open + 1..ident.len() - 1];
                (BString::from(name), BString::from(email))
            })
            .ok_or_else(|| corrupt("reflog identity is malformed".to_owned()))?
    } else {
        return Err(corrupt("reflog identity is malformed".to_owned()));
    };
    Ok(LogValue::Update {
        old_oid: old,
        new_oid: new,
        name,
        email,
        time,
        tz_offset,
        message: BString::from(message),
    })
}

fn parse_reflog_oid(field: Option<&[u8]>) -> Result<GitOid> {
    let field = field.ok_or_else(|| corrupt("reflog line is missing an object id".to_owned()))?;
    GitOid::from_hex(field).map_err(|_| corrupt("reflog object id is malformed".to_owned()))
}

/// Return the `update_index` the next appended table must use.
///
/// # Errors
///
/// Returns an error when the stack cannot be read or its last header is corrupt.
pub fn next_update_index(common_dir: &Path) -> Result<u64> {
    let dir = common_dir.join("reftable");
    let names = read_table_list(&dir)?;
    let Some(last) = names.last() else {
        return Ok(1);
    };
    let bytes = read_table_file(&dir, last)?;
    let header = decode_header(&bytes)?;
    header
        .max_update_index
        .checked_add(1)
        .ok_or_else(|| corrupt("reftable update index overflow".to_owned()))
}

/// Append one new table to the stack using the spec's update transaction. Ref updates and
/// log entries are all stamped with the next update index.
///
/// # Errors
///
/// Returns an error if the stack is locked, cannot be read, or the new table cannot be
/// written and published durably.
pub fn append_updates(
    common_dir: &Path,
    format: ObjectFormat,
    updates: &[RefUpdate],
    logs: &[LogRecord],
) -> Result<u64> {
    append_updates_impl(common_dir, format, &[], updates, logs, false)
}

/// Append one table after verifying the logical bytes the caller based its update on.
///
/// `expected` maps a files-backend-shaped path (`HEAD`, `refs/...`, `logs/...`) to the exact
/// bytes the caller read. The check happens after acquiring `tables.list.lock`, so an update
/// cannot silently overwrite a concurrent writer's change.
///
/// # Errors
///
/// Returns an error for the same reasons as [`append_updates`], or when a logical value differs
/// from `expected`.
pub fn append_updates_checked(
    common_dir: &Path,
    format: ObjectFormat,
    expected: &[(BString, Option<BString>)],
    updates: &[RefUpdate],
    logs: &[LogRecord],
) -> Result<u64> {
    append_updates_impl(common_dir, format, expected, updates, logs, true)
}

/// Append updates to the stack that owns each logical path.
///
/// `HEAD`, pseudo-refs, and Git's per-worktree ref prefixes are written to `git_dir`; shared refs
/// and their reflogs are written to `common_dir`. Each stack has its own `tables.list.lock`, so
/// the two writes are serialized independently and a crash between them leaves a recoverable
/// pending action.
///
/// # Errors
///
/// Returns an error for the same reasons as [`append_updates_checked`].
pub(crate) fn append_updates_scoped(
    git_dir: &Path,
    common_dir: &Path,
    format: ObjectFormat,
    expected: &[(BString, Option<BString>)],
    updates: &[RefUpdate],
    logs: &[LogRecord],
) -> Result<u64> {
    if updates.is_empty() && logs.is_empty() {
        return Err(Error::UnsupportedRepository(
            "refusing to append an empty reftable".to_owned(),
        ));
    }
    let mut worktree_updates = Vec::new();
    let mut common_updates = Vec::new();
    for update in updates {
        if stack_dir_for(git_dir, common_dir, update.name.as_slice()) == git_dir {
            worktree_updates.push(update.clone());
        } else {
            common_updates.push(update.clone());
        }
    }
    let mut worktree_logs = Vec::new();
    let mut common_logs = Vec::new();
    for log in logs {
        let path = log_path_bytes(log.refname.as_slice());
        if stack_dir_for(git_dir, common_dir, path.as_slice()) == git_dir {
            worktree_logs.push(log.clone());
        } else {
            common_logs.push(log.clone());
        }
    }
    let mut worktree_expected = Vec::new();
    let mut common_expected = Vec::new();
    for (path, bytes) in expected {
        if stack_dir_for(git_dir, common_dir, path.as_slice()) == git_dir {
            worktree_expected.push((path.clone(), bytes.clone()));
        } else {
            common_expected.push((path.clone(), bytes.clone()));
        }
    }

    let mut appended = Vec::new();
    if !worktree_updates.is_empty() || !worktree_logs.is_empty() {
        appended.push(append_updates_checked(
            git_dir,
            format,
            &worktree_expected,
            &worktree_updates,
            &worktree_logs,
        )?);
    }
    if !common_updates.is_empty() || !common_logs.is_empty() {
        appended.push(append_updates_checked(
            common_dir,
            format,
            &common_expected,
            &common_updates,
            &common_logs,
        )?);
    }
    Ok(appended.into_iter().max().unwrap_or(0))
}

fn log_path_bytes(refname: &[u8]) -> BString {
    let mut path = BString::from(b"logs/".to_vec());
    path.extend_from_slice(refname);
    path
}

fn append_updates_impl(
    common_dir: &Path,
    format: ObjectFormat,
    expected: &[(BString, Option<BString>)],
    updates: &[RefUpdate],
    logs: &[LogRecord],
    compact: bool,
) -> Result<u64> {
    if updates.is_empty() && logs.is_empty() {
        return Err(Error::UnsupportedRepository(
            "refusing to append an empty reftable".to_owned(),
        ));
    }
    validate_append_input(format, updates, logs)?;
    let dir = common_dir.join("reftable");
    ensure_reftable_dir(&dir)?;
    let lock_path = dir.join("tables.list.lock");
    let lock = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock_path)
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                Error::UnsupportedRepository("reftable stack is locked".to_owned())
            } else {
                Error::Io(error)
            }
        })?;

    let result = append_locked(
        &dir, &lock_path, lock, format, expected, updates, logs, compact,
    );
    if result.is_err() {
        let _ = fs::remove_file(&lock_path);
    }
    result
}

fn logical_path_bytes(stack: &RefStack, path: &[u8]) -> Option<BString> {
    if path == b"HEAD" {
        return synthesize_head(stack);
    }
    if let Some(refname) = path.strip_prefix(b"logs/") {
        return synthesize_log(stack, refname);
    }
    stack.refs.get(path).map(synthesize_ref_value)
}

fn validate_append_input(
    format: ObjectFormat,
    updates: &[RefUpdate],
    logs: &[LogRecord],
) -> Result<()> {
    let mut names: Vec<&[u8]> = updates
        .iter()
        .map(|update| update.name.as_slice())
        .collect();
    names.sort_unstable();
    for name in &names {
        if invalid_ref_name(name) {
            return Err(Error::UnsupportedRepository(
                "invalid reftable reference name".to_owned(),
            ));
        }
    }
    if names.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(Error::UnsupportedRepository(
            "duplicate reference name in reftable update".to_owned(),
        ));
    }
    for update in updates {
        validate_ref_value(update.value.as_ref(), format)?;
    }
    for log in logs {
        if invalid_ref_name(&log.refname) {
            return Err(Error::UnsupportedRepository(
                "invalid reftable reflog name".to_owned(),
            ));
        }
        if let LogValue::Update {
            old_oid, new_oid, ..
        } = &log.value
            && (old_oid.format() != format || new_oid.format() != format)
        {
            return Err(Error::UnsupportedRepository(
                "reftable object id format does not match the table".to_owned(),
            ));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn append_locked(
    dir: &Path,
    lock_path: &Path,
    mut lock: File,
    format: ObjectFormat,
    expected: &[(BString, Option<BString>)],
    updates: &[RefUpdate],
    logs: &[LogRecord],
    compact: bool,
) -> Result<u64> {
    let names = read_table_list(dir)?;
    let initial_tables = names.len();
    crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::ReftableStep {
        event: "begin",
        table_count: initial_tables,
    });
    if !expected.is_empty() {
        let common_dir = dir
            .parent()
            .ok_or_else(|| corrupt("reftable directory has no parent".to_owned()))?;
        let stack = read_stack(common_dir)?;
        for (path, expected_bytes) in expected {
            let actual = logical_path_bytes(&stack, path.as_slice());
            if actual.as_ref() != expected_bytes.as_ref() {
                return Err(Error::UnsupportedRepository(format!(
                    "reftable {} changed concurrently; retry the operation",
                    BString::from(path.as_slice())
                )));
            }
        }
    }
    let update_index = match names.last() {
        Some(last) => {
            let bytes = read_table_file(dir, last)?;
            let header = decode_header(&bytes)?;
            if header.format != format {
                return Err(Error::UnsupportedRepository(
                    "reftable stack object format does not match the new table".to_owned(),
                ));
            }
            header.max_update_index.checked_add(1)
        }
        None => Some(1),
    }
    .ok_or_else(|| corrupt("reftable update index overflow".to_owned()))?;

    let mut refs: Vec<RefEntry> = updates
        .iter()
        .map(|update| RefEntry {
            name: update.name.clone(),
            value: update.value.clone(),
            update_index,
        })
        .collect();
    refs.sort_by(|left, right| left.name.cmp(&right.name));
    // A zero log index means "this transaction". Explicit indexes are preserved: reftable
    // deletions and renames must keep the key of the record they remove or copy.
    let mut assigned = 0_u64;
    let mut log_records: Vec<LogRecord> = logs
        .iter()
        .map(|log| {
            let index = if log.update_index == 0 {
                let index = update_index
                    .checked_add(assigned)
                    .ok_or_else(|| corrupt("reftable update index overflow".to_owned()))?;
                assigned = assigned.saturating_add(1);
                index
            } else {
                log.update_index
            };
            Ok(LogRecord {
                refname: log.refname.clone(),
                update_index: index,
                value: log.value.clone(),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    log_records.sort_by(|left, right| {
        left.refname
            .cmp(&right.refname)
            .then_with(|| right.update_index.cmp(&left.update_index))
    });
    let max_update_index = log_records
        .iter()
        .map(|log| log.update_index)
        .max()
        .unwrap_or(update_index)
        .max(update_index);

    let table = TableData {
        format,
        min_update_index: update_index,
        max_update_index,
        refs,
        logs: log_records,
    };
    let bytes = encode_table(&table)?;

    let temp_name = temp_name();
    let temp_path = dir.join(&temp_name);
    write_new_file(&temp_path, &bytes)?;
    let final_name = match publish_table(dir, &temp_path, update_index, max_update_index) {
        Ok(name) => name,
        Err(error) => {
            let _ = fs::remove_file(&temp_path);
            return Err(error);
        }
    };
    crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::ReftableStep {
        event: "write_table",
        table_count: initial_tables,
    });

    let mut list = Vec::new();
    for name in &names {
        list.extend_from_slice(name.as_slice());
        list.push(b'\n');
    }
    list.extend_from_slice(final_name.as_slice());
    list.push(b'\n');

    if let Err(error) = lock.write_all(&list).and_then(|()| lock.sync_all()) {
        let _ = fs::remove_file(dir.join(std::ffi::OsStr::from_bytes(final_name.as_slice())));
        let _ = fs::remove_file(lock_path);
        return Err(Error::Io(error));
    }
    drop(lock);

    fs::rename(lock_path, dir.join("tables.list"))?;
    sync_dir(dir)?;
    let new_tables = initial_tables + 1;
    crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::ReftableStep {
        event: "rename_list",
        table_count: new_tables,
    });
    // Auto-compaction is best effort: it changes no logical value, so a lock conflict or an
    // I/O error must never fail the command that just appended a table. The plain
    // `append_updates` helper writes exactly one table so callers can inspect it.
    if compact {
        let _ = compact_dir_with_hook(dir, &mut |_| Ok(()));
    }
    crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::ReftableStep {
        event: "finish",
        table_count: new_tables,
    });
    Ok(update_index)
}

/// Compact the reftable stack like Git's auto-compaction.
///
/// Merges the newest suffix whose table sizes do not form a factor-2 geometric sequence, and
/// always keeps the stack at 64 tables or fewer. Returns `Ok(true)`
/// when a compacted table was published and `Ok(false)` when no compaction was needed or
/// another writer holds `tables.list.lock` (Git skips compaction in that case too).
///
/// # Errors
///
/// Returns an error when the stack cannot be read, merged, encoded, or published. Callers that
/// run this after an append deliberately ignore the error.
pub fn compact_stack(common_dir: &Path) -> Result<bool> {
    compact_stack_with_hook(common_dir, |_| Ok(()))
}

/// [`compact_stack`] with a failure-injection hook for crash-recovery tests.
///
/// # Errors
///
/// Returns an error for the same reasons as [`compact_stack`], or when `hook` fails.
#[doc(hidden)]
pub fn compact_stack_with_hook(
    common_dir: &Path,
    mut hook: impl FnMut(CompactionFailpoint) -> Result<()>,
) -> Result<bool> {
    compact_dir_with_hook(&common_dir.join("reftable"), &mut hook)
}

fn compact_dir_with_hook(
    dir: &Path,
    hook: &mut impl FnMut(CompactionFailpoint) -> Result<()>,
) -> Result<bool> {
    match fs::symlink_metadata(dir) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => {
            return Err(Error::UnsupportedRepository(
                "reftable path must be a real directory".to_owned(),
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(Error::Io(error)),
    }
    let lock_path = dir.join("tables.list.lock");
    let lock = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock_path)
    {
        Ok(lock) => lock,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        Err(error) => return Err(Error::Io(error)),
    };
    let result = compact_locked(dir, &lock_path, lock, hook);
    match &result {
        // A published compaction renamed the lock to `tables.list`.
        Ok(true) => {}
        _ => {
            let _ = fs::remove_file(&lock_path);
        }
    }
    result
}

/// Return the oldest table index of the suffix that should be merged, if any.
///
/// Git keeps older tables at least twice the size of the following table. Scanning backwards
/// from the newest table therefore finds the first boundary that already satisfies that rule;
/// everything newer is merged into one table. A stack taller than the target count is forced
/// down even when the sizes are otherwise geometric.
fn compaction_start(sizes: &[u64]) -> Option<usize> {
    if sizes.len() < 2 {
        return None;
    }
    let last = sizes.len() - 1;
    let mut total = sizes[last];
    let mut start = last;
    for index in (0..last).rev() {
        if sizes[index] >= total.saturating_mul(2) {
            break;
        }
        total = total.saturating_add(sizes[index]);
        start = index;
    }
    if start == last && sizes.len() <= COMPACTION_TARGET_TABLES {
        return None;
    }
    if start + 1 > COMPACTION_TARGET_TABLES {
        start = COMPACTION_TARGET_TABLES - 1;
    }
    Some(start)
}

fn compact_locked(
    dir: &Path,
    lock_path: &Path,
    mut lock: File,
    hook: &mut impl FnMut(CompactionFailpoint) -> Result<()>,
) -> Result<bool> {
    let names = read_table_list(dir)?;
    if names.len() < 2 {
        return Ok(false);
    }
    let mut sizes = Vec::with_capacity(names.len());
    for name in &names {
        let metadata =
            fs::symlink_metadata(dir.join(std::ffi::OsStr::from_bytes(name.as_slice())))?;
        if !metadata.file_type().is_file() {
            return Err(Error::UnsupportedRepository(
                "reftable table must be a regular file".to_owned(),
            ));
        }
        sizes.push(metadata.len());
    }
    let Some(start) = compaction_start(&sizes) else {
        return Ok(false);
    };

    // Decode the whole stack: the prefix decides which tombstones are still observable, and
    // the suffix is merged into one table.
    let mut tables = Vec::with_capacity(names.len());
    for name in &names {
        let bytes = read_table_file(dir, name)?;
        tables.push(decode_table(&bytes)?);
    }
    let table = merge_tables(&tables, start)?;
    let min_update_index = table.min_update_index;
    let max_update_index = table.max_update_index;
    let bytes = encode_table(&table)?;
    let temp_path = dir.join(temp_name());
    write_new_file(&temp_path, &bytes)?;
    let final_name = match publish_table(dir, &temp_path, min_update_index, max_update_index) {
        Ok(name) => name,
        Err(error) => {
            let _ = fs::remove_file(&temp_path);
            return Err(error);
        }
    };
    let before_compact_count = names.len();
    crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::ReftableStep {
        event: "compact_table_published",
        table_count: before_compact_count,
    });
    if let Err(err) = hook(CompactionFailpoint::AfterTablePublish) {
        crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::ReftableStep {
            event: "compact_crash",
            table_count: before_compact_count,
        });
        return Err(err);
    }

    let mut list = Vec::new();
    for name in &names[..start] {
        list.extend_from_slice(name.as_slice());
        list.push(b'\n');
    }
    list.extend_from_slice(final_name.as_slice());
    list.push(b'\n');
    if let Err(error) = lock.write_all(&list).and_then(|()| lock.sync_all()) {
        let _ = fs::remove_file(dir.join(std::ffi::OsStr::from_bytes(final_name.as_slice())));
        return Err(Error::Io(error));
    }
    drop(lock);

    fs::rename(lock_path, dir.join("tables.list"))?;
    sync_dir(dir)?;
    let after_compact_count = start + 1;
    crate::trace::emit_hook(|| crate::trace::ProtocolHookEvent::ReftableStep {
        event: "compact_done",
        table_count: after_compact_count,
    });
    // The replaced files are no longer listed. Deleting them is best effort and may race a
    // reader that opened the old list; such readers retry from `tables.list`.
    for name in &names[start..] {
        let _ = fs::remove_file(dir.join(std::ffi::OsStr::from_bytes(name.as_slice())));
    }
    Ok(true)
}

/// Merge `tables[start..]` into one table covering the same update-index range.
///
/// The newest record wins. A tombstone is kept only when an older, still-listed table could
/// hold the same reference or log key; otherwise it would be unobservable.
fn merge_tables(tables: &[TableData], start: usize) -> Result<TableData> {
    let format = tables[start].format;
    if tables.iter().any(|table| table.format != format) {
        return Err(corrupt(
            "reftable stack mixes mismatched hash formats".to_owned(),
        ));
    }

    let older_refs: HashSet<&[u8]> = tables[..start]
        .iter()
        .flat_map(|table| table.refs.iter().map(|entry| entry.name.as_slice()))
        .collect();
    let older_logs: HashSet<(&[u8], u64)> = tables[..start]
        .iter()
        .flat_map(|table| {
            table
                .logs
                .iter()
                .map(|log| (log.refname.as_slice(), log.update_index))
        })
        .collect();

    let mut merged_refs: BTreeMap<BString, RefEntry> = BTreeMap::new();
    for table in &tables[start..] {
        for entry in &table.refs {
            merged_refs.insert(entry.name.clone(), entry.clone());
        }
    }
    let refs = merged_refs
        .into_values()
        .filter(|entry| entry.value.is_some() || older_refs.contains(entry.name.as_slice()))
        .collect();

    let mut merged_logs: BTreeMap<(BString, u64), LogValue> = BTreeMap::new();
    for table in &tables[start..] {
        for log in &table.logs {
            merged_logs.insert((log.refname.clone(), log.update_index), log.value.clone());
        }
    }
    let logs = merged_logs
        .into_iter()
        .filter(|((refname, update_index), value)| {
            !matches!(value, LogValue::Deletion)
                || older_logs.contains(&(refname.as_slice(), *update_index))
        })
        .map(|((refname, update_index), value)| LogRecord {
            refname,
            update_index,
            value,
        })
        .collect();

    let min_update_index = tables[start..]
        .iter()
        .map(|table| table.min_update_index)
        .min()
        .unwrap_or(0);
    let max_update_index = tables[start..]
        .iter()
        .map(|table| table.max_update_index)
        .max()
        .unwrap_or(min_update_index);
    Ok(TableData {
        format,
        min_update_index,
        max_update_index,
        refs,
        logs,
    })
}

fn ensure_reftable_dir(dir: &Path) -> Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(Error::UnsupportedRepository(
            "reftable path must be a real directory".to_owned(),
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(dir)?;
            sync_dir(
                dir.parent()
                    .ok_or_else(|| corrupt("reftable directory has no parent".to_owned()))?,
            )
        }
        Err(error) => Err(Error::Io(error)),
    }
}

fn write_new_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let result = (|| {
        let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(path);
    }
    result
}

fn publish_table(dir: &Path, temp: &Path, min: u64, max: u64) -> Result<BString> {
    for _ in 0..100 {
        let name = format!("0x{min:012x}-0x{max:012x}-{:08x}.ref", random_u32());
        let path = dir.join(&name);
        match fs::symlink_metadata(&path) {
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(Error::Io(error)),
        }
        fs::rename(temp, &path)?;
        sync_dir(dir)?;
        return Ok(BString::from(name.into_bytes()));
    }
    Err(Error::UnsupportedRepository(
        "could not allocate a unique reftable file name".to_owned(),
    ))
}

fn temp_name() -> String {
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!(".tmp-{}-{counter}", std::process::id())
}

fn random_u32() -> u32 {
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.subsec_nanos());
    let mut value = counter
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(u64::from(nanos))
        .wrapping_add(u64::from(std::process::id()));
    value ^= value >> 33;
    value = value.wrapping_mul(0xff51_afd7_ed55_8ccd);
    value ^= value >> 33;
    (value & 0xffff_ffff) as u32
}

fn sync_dir(dir: &Path) -> Result<()> {
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn read_table_list(dir: &Path) -> Result<Vec<BString>> {
    match fs::symlink_metadata(dir) {
        Ok(metadata) if metadata.file_type().is_dir() => {}
        Ok(_) => {
            return Err(Error::UnsupportedRepository(
                "reftable path must be a real directory".to_owned(),
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(Error::Io(error)),
    }
    let path = dir.join("tables.list");
    let bytes = match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            if !metadata.file_type().is_file() {
                return Err(Error::UnsupportedRepository(
                    "reftable tables.list must be a regular file".to_owned(),
                ));
            }
            if metadata.len() > MAX_LIST_BYTES as u64 {
                return Err(Error::UnsupportedRepository(
                    "reftable tables.list is too large".to_owned(),
                ));
            }
            fs::read(&path)?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(Error::Io(error)),
    };
    let mut names = Vec::new();
    for line in bytes.split(|byte| *byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        validate_table_name(line)?;
        names.push(BString::from(line.to_vec()));
    }
    Ok(names)
}

fn read_table_file(dir: &Path, name: &BString) -> Result<Vec<u8>> {
    validate_table_name(name.as_slice())?;
    let path = dir.join(std::ffi::OsStr::from_bytes(name.as_slice()));
    let metadata = fs::symlink_metadata(&path)?;
    if !metadata.file_type().is_file() {
        return Err(Error::UnsupportedRepository(
            "reftable table must be a regular file".to_owned(),
        ));
    }
    if metadata.len() > MAX_TABLE_BYTES as u64 {
        return Err(Error::UnsupportedRepository(
            "reftable table is too large".to_owned(),
        ));
    }
    Ok(fs::read(path)?)
}

fn validate_table_name(name: &[u8]) -> Result<()> {
    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') || name.contains(&0)
    {
        return Err(corrupt("unsafe reftable table name".to_owned()));
    }
    Ok(())
}

struct Header {
    version: u8,
    size: usize,
    footer_size: usize,
    block_size: usize,
    min_update_index: u64,
    max_update_index: u64,
    format: ObjectFormat,
}

struct Footer {
    ref_index: u64,
    obj: u64,
    log: u64,
    log_index: u64,
}

fn decode_header(bytes: &[u8]) -> Result<Header> {
    if bytes.len() < 5 || &bytes[..4] != MAGIC {
        return Err(corrupt("reftable magic is invalid".to_owned()));
    }
    let version = bytes[4];
    let (header_size, footer_size) = match version {
        1 => (HEADER_V1, FOOTER_V1),
        2 => (HEADER_V2, FOOTER_V2),
        other => {
            return Err(corrupt(format!("unsupported reftable version {other}")));
        }
    };
    if bytes.len() < header_size + footer_size {
        return Err(corrupt("reftable file is truncated".to_owned()));
    }
    let block_size = read_be24(bytes, 5)?;
    let min_update_index = read_be64(bytes, 8)?;
    let max_update_index = read_be64(bytes, 16)?;
    if min_update_index > max_update_index {
        return Err(corrupt("reftable min update index exceeds max".to_owned()));
    }
    let format = if version == 1 {
        ObjectFormat::Sha1
    } else {
        match &bytes[24..28] {
            b"sha1" => ObjectFormat::Sha1,
            b"s256" => ObjectFormat::Sha256,
            _ => {
                return Err(corrupt("unsupported reftable hash identifier".to_owned()));
            }
        }
    };
    Ok(Header {
        version,
        size: header_size,
        footer_size,
        block_size,
        min_update_index,
        max_update_index,
        format,
    })
}

fn decode_footer(bytes: &[u8], header: &Header) -> Result<Footer> {
    let start = bytes.len() - header.footer_size;
    let footer = &bytes[start..];
    if &footer[..4] != MAGIC {
        return Err(corrupt("reftable footer magic is invalid".to_owned()));
    }
    if footer[4] != header.version {
        return Err(corrupt(
            "reftable footer version disagrees with header".to_owned(),
        ));
    }
    if footer[..header.size] != bytes[..header.size] {
        return Err(corrupt(
            "reftable footer header copy disagrees with header".to_owned(),
        ));
    }
    let computed = crc32(&footer[..footer.len() - 4]);
    let stored = read_be32(footer, footer.len() - 4)?;
    if computed != stored {
        return Err(corrupt("reftable footer CRC-32 mismatch".to_owned()));
    }

    let mut offset = header.size;
    let ref_index_position = read_be64(footer, offset)?;
    offset += 8;
    let obj_field = read_be64(footer, offset)?;
    offset += 8;
    let obj_position = obj_field >> 5;
    let obj_index_position = read_be64(footer, offset)?;
    offset += 8;
    let log_position = read_be64(footer, offset)?;
    offset += 8;
    let log_index_position = read_be64(footer, offset)?;

    let file_end = u64::try_from(start).unwrap_or(u64::MAX);
    for (label, value) in [
        ("ref index", ref_index_position),
        ("object", obj_position),
        ("object index", obj_index_position),
        ("log", log_position),
        ("log index", log_index_position),
    ] {
        if value > file_end {
            return Err(corrupt(format!(
                "reftable {label} position lies past the footer"
            )));
        }
        if value != 0 && value < header.size as u64 {
            return Err(corrupt(format!(
                "reftable {label} position lies inside the header"
            )));
        }
    }
    Ok(Footer {
        ref_index: ref_index_position,
        obj: obj_position,
        log: log_position,
        log_index: log_index_position,
    })
}

fn first_boundary(footer_start: usize, positions: [u64; 3]) -> usize {
    let mut boundary = footer_start;
    for position in positions {
        if position != 0 {
            let position = usize::try_from(position).unwrap_or(usize::MAX);
            if position < boundary {
                boundary = position;
            }
        }
    }
    boundary
}

fn decode_ref_section(bytes: &[u8], header: &Header, boundary: usize) -> Result<Vec<RefEntry>> {
    let mut refs = Vec::new();
    let mut start = 0_usize;
    let mut header_off = header.size;
    let mut last_name: Option<Vec<u8>> = None;
    while start < boundary {
        if start + header_off + 4 > bytes.len() {
            return Err(corrupt("reftable ref block header is truncated".to_owned()));
        }
        let block_type = bytes[start + header_off];
        if block_type != BLOCK_REF {
            break;
        }
        let block_len = read_be24(bytes, start + header_off + 1)?;
        if block_len < header_off + 6 {
            return Err(corrupt("reftable ref block is too short".to_owned()));
        }
        let end = start
            .checked_add(block_len)
            .ok_or_else(|| corrupt("reftable ref block length overflow".to_owned()))?;
        if end > bytes.len() || end > boundary {
            return Err(corrupt(
                "reftable ref block extends past its section".to_owned(),
            ));
        }
        let block = &bytes[start..end];
        let block_refs = decode_ref_block(block, header_off, header)?;
        for entry in block_refs {
            if let Some(previous) = &last_name
                && entry.name.as_slice() <= previous.as_slice()
            {
                return Err(corrupt(
                    "reftable ref records are not strictly sorted".to_owned(),
                ));
            }
            last_name = Some(entry.name.as_slice().to_vec());
            refs.push(entry);
        }

        let candidate = end;
        let next = aligned_or_exact(bytes, start, candidate, header.block_size, boundary);
        if next <= start {
            return Err(corrupt("reftable ref block made no progress".to_owned()));
        }
        start = next;
        header_off = 0;
    }
    if refs.is_empty() {
        return Err(corrupt("reftable has no ref records".to_owned()));
    }
    Ok(refs)
}

fn decode_log_section(
    bytes: &[u8],
    header: &Header,
    start: usize,
    mut header_off: usize,
    boundary: usize,
) -> Result<Vec<LogRecord>> {
    let mut logs = Vec::new();
    let mut position = start;
    let mut last_key: Option<(BString, u64)> = None;
    let mut total_inflated = 0_usize;
    while position < boundary {
        if position + header_off + 4 > bytes.len() {
            return Err(corrupt("reftable log block header is truncated".to_owned()));
        }
        if bytes[position + header_off] != BLOCK_LOG {
            // The footer may point at a multi-level log index root, which sits after the first
            // index level. Stop at the first index block instead of inflating it.
            if bytes[position + header_off] == BLOCK_INDEX && !logs.is_empty() {
                break;
            }
            return Err(corrupt(
                "reftable log section contains a non-log block".to_owned(),
            ));
        }
        let block_len = read_be24(bytes, position + header_off + 1)?;
        if block_len < header_off + 6 {
            return Err(corrupt("reftable log block is too short".to_owned()));
        }
        let payload_start = position
            .checked_add(header_off + 4)
            .ok_or_else(|| corrupt("reftable log block offset overflow".to_owned()))?;
        if payload_start > boundary {
            return Err(corrupt(
                "reftable log block extends past its section".to_owned(),
            ));
        }
        let expected = block_len - (header_off + 4);
        total_inflated = total_inflated
            .checked_add(expected)
            .filter(|&sum| sum <= MAX_TABLE_BYTES)
            .ok_or_else(|| {
                corrupt("reftable log section inflated size exceeds limit".to_owned())
            })?;
        let input = &bytes[payload_start..boundary];
        let (inflated, consumed) = inflate(input, expected)?;
        let mut block = Vec::with_capacity(block_len);
        block.extend_from_slice(&bytes[position..payload_start]);
        block.extend_from_slice(&inflated);
        if block.len() != block_len {
            return Err(corrupt("reftable log block size mismatch".to_owned()));
        }
        for record in decode_log_block(&block, header_off, header)? {
            let key = (record.refname.clone(), !record.update_index);
            if let Some(previous) = &last_key
                && key <= *previous
            {
                return Err(corrupt(
                    "reftable log records are not strictly sorted".to_owned(),
                ));
            }
            last_key = Some(key);
            logs.push(record);
        }

        let next = payload_start
            .checked_add(consumed)
            .ok_or_else(|| corrupt("reftable log block length overflow".to_owned()))?;
        if next <= position {
            return Err(corrupt("reftable log block made no progress".to_owned()));
        }
        position = next;
        header_off = 0;
    }
    Ok(logs)
}

fn aligned_or_exact(
    bytes: &[u8],
    start: usize,
    candidate: usize,
    block_size: usize,
    boundary: usize,
) -> usize {
    if block_size == 0 || candidate >= boundary {
        return candidate.min(boundary);
    }
    let aligned = start.saturating_add(block_size);
    if aligned <= boundary
        && candidate < aligned
        && bytes[candidate..aligned].iter().all(|byte| *byte == 0)
    {
        aligned
    } else {
        candidate
    }
}

fn decode_ref_block(block: &[u8], header_off: usize, header: &Header) -> Result<Vec<RefEntry>> {
    let (restart_off, restart_offsets) = block_restarts(block, header_off)?;
    let mut refs = Vec::new();
    let mut position = header_off + 4;
    let mut last_key = Vec::new();
    let mut starts = HashSet::new();
    let mut total_key_bytes = 0_usize;
    while position < restart_off {
        starts.insert(position);
        let (value_type, name) = decode_key(block, &mut position, restart_off, &mut last_key)?;
        total_key_bytes = total_key_bytes
            .checked_add(name.len())
            .filter(|&n| n <= MAX_BLOCK_LEN)
            .ok_or_else(|| corrupt("reftable ref block expanded keys exceed limit".to_owned()))?;
        let delta = get_varint(block, &mut position, restart_off)?;
        let update_index = header
            .min_update_index
            .checked_add(delta)
            .ok_or_else(|| corrupt("reftable ref update index overflow".to_owned()))?;
        if update_index > header.max_update_index {
            return Err(corrupt(
                "reftable ref update index exceeds table maximum".to_owned(),
            ));
        }
        let value = match value_type {
            0 => None,
            1 => Some(RefValue::Oid {
                oid: read_oid(block, &mut position, restart_off, header.format)?,
                peeled: None,
            }),
            2 => Some(RefValue::Oid {
                oid: read_oid(block, &mut position, restart_off, header.format)?,
                peeled: Some(read_oid(block, &mut position, restart_off, header.format)?),
            }),
            3 => {
                let length = get_varint(block, &mut position, restart_off)?;
                let length = usize::try_from(length)
                    .map_err(|_| corrupt("reftable symref length overflow".to_owned()))?;
                let end = position
                    .checked_add(length)
                    .ok_or_else(|| corrupt("reftable symref length overflow".to_owned()))?;
                if end > restart_off {
                    return Err(corrupt("reftable symref target is truncated".to_owned()));
                }
                if invalid_ref_name(&block[position..end]) {
                    return Err(corrupt("invalid reftable symref target".to_owned()));
                }
                let target = BString::from(&block[position..end]);
                position = end;
                Some(RefValue::Symref(target))
            }
            other => {
                return Err(corrupt(format!("unknown reftable ref value type {other}")));
            }
        };
        if invalid_ref_name(&name) {
            return Err(corrupt("invalid reftable reference name".to_owned()));
        }
        refs.push(RefEntry {
            name: BString::from(name),
            value,
            update_index,
        });
    }
    if position != restart_off {
        return Err(corrupt(
            "reftable ref block records overrun its restart table".to_owned(),
        ));
    }
    if !restart_offsets.is_subset(&starts) {
        return Err(corrupt(
            "reftable ref restart offset does not point at a record".to_owned(),
        ));
    }
    Ok(refs)
}

fn decode_log_block(block: &[u8], header_off: usize, header: &Header) -> Result<Vec<LogRecord>> {
    let (restart_off, restart_offsets) = block_restarts(block, header_off)?;
    let mut logs = Vec::new();
    let mut position = header_off + 4;
    let mut last_key = Vec::new();
    let mut starts = HashSet::new();
    let mut previous_key: Option<Vec<u8>> = None;
    let mut total_key_bytes = 0_usize;
    while position < restart_off {
        starts.insert(position);
        let (value_type, key) = decode_key(block, &mut position, restart_off, &mut last_key)?;
        total_key_bytes = total_key_bytes
            .checked_add(key.len())
            .filter(|&n| n <= MAX_BLOCK_LEN)
            .ok_or_else(|| corrupt("reftable log block expanded keys exceed limit".to_owned()))?;
        if let Some(previous) = &previous_key
            && key.as_slice() <= previous.as_slice()
        {
            return Err(corrupt(
                "reftable log records are not strictly sorted".to_owned(),
            ));
        }
        previous_key = Some(key.clone());
        if key.len() < 9 || key[key.len() - 9] != 0 || invalid_ref_name(&key[..key.len() - 9]) {
            return Err(corrupt("reftable log key is malformed".to_owned()));
        }
        let refname = BString::from(&key[..key.len() - 9]);
        let mut reversed = [0_u8; 8];
        reversed.copy_from_slice(&key[key.len() - 8..]);
        let update_index = !u64::from_be_bytes(reversed);
        if update_index > header.max_update_index {
            return Err(corrupt(
                "reftable log update index exceeds table maximum".to_owned(),
            ));
        }
        let value = match value_type {
            0 => LogValue::Deletion,
            1 => {
                let old_oid = read_oid(block, &mut position, restart_off, header.format)?;
                let new_oid = read_oid(block, &mut position, restart_off, header.format)?;
                let name = read_string(block, &mut position, restart_off)?;
                let email = read_string(block, &mut position, restart_off)?;
                let time = get_varint(block, &mut position, restart_off)?;
                if position + 2 > restart_off {
                    return Err(corrupt("reftable log timezone is truncated".to_owned()));
                }
                let tz_offset = i16::from_be_bytes([block[position], block[position + 1]]);
                position += 2;
                let message = read_string(block, &mut position, restart_off)?;
                LogValue::Update {
                    old_oid,
                    new_oid,
                    name,
                    email,
                    time,
                    tz_offset,
                    message,
                }
            }
            other => {
                return Err(corrupt(format!("unknown reftable log value type {other}")));
            }
        };
        logs.push(LogRecord {
            refname,
            update_index,
            value,
        });
    }
    if position != restart_off {
        return Err(corrupt(
            "reftable log block records overrun its restart table".to_owned(),
        ));
    }
    if !restart_offsets.is_subset(&starts) {
        return Err(corrupt(
            "reftable log restart offset does not point at a record".to_owned(),
        ));
    }
    Ok(logs)
}

fn block_restarts(block: &[u8], header_off: usize) -> Result<(usize, HashSet<usize>)> {
    if block.len() < header_off + 6 {
        return Err(corrupt("reftable block is too short".to_owned()));
    }
    let count = usize::from(read_be16(block, block.len() - 2)?);
    let restart_off = block
        .len()
        .checked_sub(2 + 3 * count)
        .ok_or_else(|| corrupt("reftable restart table is too large".to_owned()))?;
    if restart_off < header_off + 4 || restart_off > block.len() - 2 {
        return Err(corrupt(
            "reftable restart table offset is invalid".to_owned(),
        ));
    }
    if count == 0 {
        return Err(corrupt("reftable block has no restart points".to_owned()));
    }
    let mut offsets = HashSet::with_capacity(count);
    let mut previous = None;
    let mut first = true;
    for index in 0..count {
        let offset = read_be24(block, restart_off + 3 * index)?;
        if offset < header_off + 4 || offset >= restart_off {
            return Err(corrupt(
                "reftable restart offset is out of range".to_owned(),
            ));
        }
        if let Some(previous) = previous
            && offset <= previous
        {
            return Err(corrupt(
                "reftable restart offsets are not ascending".to_owned(),
            ));
        }
        if first && offset != header_off + 4 {
            return Err(corrupt(
                "reftable first restart offset does not point at the first record".to_owned(),
            ));
        }
        first = false;
        previous = Some(offset);
        offsets.insert(offset);
    }
    Ok((restart_off, offsets))
}

fn decode_key(
    block: &[u8],
    position: &mut usize,
    end: usize,
    last_key: &mut Vec<u8>,
) -> Result<(u8, Vec<u8>)> {
    let prefix = get_varint(block, position, end)?;
    let prefix = usize::try_from(prefix)
        .map_err(|_| corrupt("reftable key prefix length overflow".to_owned()))?;
    let suffix_and_type = get_varint(block, position, end)?;
    let suffix = usize::try_from(suffix_and_type >> 3)
        .map_err(|_| corrupt("reftable key suffix length overflow".to_owned()))?;
    let value_type = (suffix_and_type & 0x7) as u8;
    let key_end = position
        .checked_add(suffix)
        .ok_or_else(|| corrupt("reftable key length overflow".to_owned()))?;
    if prefix > last_key.len() || key_end > end {
        return Err(corrupt("reftable key is truncated".to_owned()));
    }
    let mut key = Vec::with_capacity(prefix + suffix);
    key.extend_from_slice(&last_key[..prefix]);
    key.extend_from_slice(&block[*position..key_end]);
    *position = key_end;
    *last_key = key.clone();
    Ok((value_type, key))
}

fn read_oid(
    block: &[u8],
    position: &mut usize,
    end: usize,
    format: ObjectFormat,
) -> Result<GitOid> {
    let length = format.raw_len();
    let end_position = position
        .checked_add(length)
        .ok_or_else(|| corrupt("reftable object id length overflow".to_owned()))?;
    if end_position > end {
        return Err(corrupt("reftable object id is truncated".to_owned()));
    }
    let oid = GitOid::from_raw(&block[*position..end_position], format)?;
    *position = end_position;
    Ok(oid)
}

fn read_string(block: &[u8], position: &mut usize, end: usize) -> Result<BString> {
    let length = get_varint(block, position, end)?;
    let length = usize::try_from(length)
        .map_err(|_| corrupt("reftable string length overflow".to_owned()))?;
    let end_position = position
        .checked_add(length)
        .ok_or_else(|| corrupt("reftable string length overflow".to_owned()))?;
    if end_position > end {
        return Err(corrupt("reftable string is truncated".to_owned()));
    }
    let value = BString::from(&block[*position..end_position]);
    *position = end_position;
    Ok(value)
}

fn get_varint(block: &[u8], position: &mut usize, end: usize) -> Result<u64> {
    if *position >= end {
        return Err(corrupt("reftable varint is truncated".to_owned()));
    }
    let mut value = u64::from(block[*position] & 0x7f);
    let mut byte = block[*position];
    *position += 1;
    while byte & 0x80 != 0 {
        value = value
            .checked_add(1)
            .and_then(|value| value.checked_mul(128))
            .ok_or_else(|| corrupt("reftable varint overflow".to_owned()))?;
        if *position >= end {
            return Err(corrupt("reftable varint is truncated".to_owned()));
        }
        byte = block[*position];
        value |= u64::from(byte & 0x7f);
        *position += 1;
    }
    Ok(value)
}

fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    let mut buffer = [0_u8; 10];
    let mut position = buffer.len() - 1;
    buffer[position] = (value & 0x7f) as u8;
    while {
        value >>= 7;
        value != 0
    } {
        value -= 1;
        position -= 1;
        buffer[position] = 0x80 | (value & 0x7f) as u8;
    }
    out.extend_from_slice(&buffer[position..]);
}

fn inflate(input: &[u8], expected: usize) -> Result<(Vec<u8>, usize)> {
    let mut output = Vec::with_capacity(expected.min(64 * 1024));
    let mut decompress = Decompress::new(true);
    let mut chunk = [0_u8; 16 * 1024];
    loop {
        let in_before = usize::try_from(decompress.total_in())
            .map_err(|_| corrupt("reftable log input size overflow".to_owned()))?;
        let out_before = decompress.total_out();
        let remaining = expected
            .checked_sub(output.len())
            .ok_or_else(|| corrupt("reftable log block inflated past its header".to_owned()))?;
        let dst_len = remaining.min(chunk.len());
        let status = decompress
            .decompress(
                &input[in_before..],
                &mut chunk[..dst_len],
                FlushDecompress::None,
            )
            .map_err(|error| corrupt(format!("reftable log zlib error: {error}")))?;
        let produced = usize::try_from(decompress.total_out() - out_before)
            .map_err(|_| corrupt("reftable log output size overflow".to_owned()))?;
        output.extend_from_slice(&chunk[..produced]);
        if status == Status::StreamEnd {
            let consumed = usize::try_from(decompress.total_in())
                .map_err(|_| corrupt("reftable log input size overflow".to_owned()))?;
            if output.len() != expected {
                return Err(corrupt(
                    "reftable log block inflated size does not match its header".to_owned(),
                ));
            }
            return Ok((output, consumed));
        }
        let in_after = usize::try_from(decompress.total_in())
            .map_err(|_| corrupt("reftable log input size overflow".to_owned()))?;
        if produced == 0 && in_after == in_before {
            return Err(corrupt(
                "reftable log block inflated size does not match its header".to_owned(),
            ));
        }
    }
}

fn encode_header(table: &TableData, format: ObjectFormat) -> Vec<u8> {
    let version = match format {
        ObjectFormat::Sha1 => 1,
        ObjectFormat::Sha256 => 2,
    };
    let mut header = Vec::with_capacity(if version == 1 { HEADER_V1 } else { HEADER_V2 });
    header.extend_from_slice(MAGIC);
    header.push(version);
    put_be24(&mut header, 0);
    put_be64(&mut header, table.min_update_index);
    put_be64(&mut header, table.max_update_index);
    if version == 2 {
        header.extend_from_slice(b"s256");
    }
    header
}

fn encode_ref_section(
    out: &mut Vec<u8>,
    header: &[u8],
    refs: &[RefEntry],
    table: &TableData,
) -> Result<Vec<BlockMeta>> {
    let mut blocks = Vec::new();
    let mut block_start = out.len();
    let mut writer = BlockWriter::new(
        BLOCK_REF,
        header.len(),
        Some(header),
        DEFAULT_BLOCK_SIZE,
        true,
    );
    for entry in refs {
        validate_ref_value(entry.value.as_ref(), table.format)?;
        let delta = entry
            .update_index
            .checked_sub(table.min_update_index)
            .ok_or_else(|| {
                Error::UnsupportedRepository(
                    "reftable ref update index precedes the table minimum".to_owned(),
                )
            })?;
        if entry.update_index > table.max_update_index {
            return Err(Error::UnsupportedRepository(
                "reftable ref update index exceeds the table maximum".to_owned(),
            ));
        }
        let mut value = Vec::new();
        put_varint(&mut value, delta);
        let value_type = match &entry.value {
            None => 0,
            Some(RefValue::Oid { oid, peeled: None }) => {
                value.extend_from_slice(oid.as_slice());
                1
            }
            Some(RefValue::Oid {
                oid,
                peeled: Some(peeled),
            }) => {
                value.extend_from_slice(oid.as_slice());
                value.extend_from_slice(peeled.as_slice());
                2
            }
            Some(RefValue::Symref(target)) => {
                put_varint(&mut value, target.len() as u64);
                value.extend_from_slice(target.as_slice());
                3
            }
        };
        if !writer.add(entry.name.as_slice(), value_type, &value) {
            if writer.entries == 0 {
                return Err(Error::UnsupportedRepository(
                    "reftable ref record is too large for a block".to_owned(),
                ));
            }
            let (block, last_key) = writer.finish();
            blocks.push((last_key, u64::try_from(block_start).unwrap_or(u64::MAX)));
            out.extend_from_slice(&block);
            block_start = out.len();
            writer = BlockWriter::new(BLOCK_REF, 0, None, DEFAULT_BLOCK_SIZE, true);
            if !writer.add(entry.name.as_slice(), value_type, &value) {
                return Err(Error::UnsupportedRepository(
                    "reftable ref record is too large for a block".to_owned(),
                ));
            }
        }
    }
    if writer.entries > 0 {
        let (block, last_key) = writer.finish();
        blocks.push((last_key, u64::try_from(block_start).unwrap_or(u64::MAX)));
        out.extend_from_slice(&block);
    }
    Ok(blocks)
}

fn encode_log_section(
    out: &mut Vec<u8>,
    header: &[u8],
    logs: &[LogRecord],
) -> Result<(u64, Vec<BlockMeta>)> {
    let first = u64::try_from(out.len()).unwrap_or(u64::MAX);
    let mut header_off = if out.is_empty() { header.len() } else { 0 };
    let mut blocks = Vec::new();
    let mut block_start = out.len();
    let mut writer = BlockWriter::new(
        BLOCK_LOG,
        header_off,
        if header_off == 0 { None } else { Some(header) },
        LOG_BLOCK_SIZE,
        true,
    );
    for log in logs {
        let (value_type, key, value) = encode_log(log);
        if !writer.add(&key, value_type, &value) {
            if writer.entries == 0 {
                return Err(Error::UnsupportedRepository(
                    "reftable log record is too large for a block".to_owned(),
                ));
            }
            let (block, last_key) = writer.finish();
            blocks.push((last_key, u64::try_from(block_start).unwrap_or(u64::MAX)));
            append_log_block(out, &block, header_off)?;
            header_off = 0;
            block_start = out.len();
            writer = BlockWriter::new(BLOCK_LOG, 0, None, LOG_BLOCK_SIZE, true);
            if !writer.add(&key, value_type, &value) {
                return Err(Error::UnsupportedRepository(
                    "reftable log record is too large for a block".to_owned(),
                ));
            }
        }
    }
    if writer.entries > 0 {
        let (block, last_key) = writer.finish();
        blocks.push((last_key, u64::try_from(block_start).unwrap_or(u64::MAX)));
        append_log_block(out, &block, header_off)?;
    }
    Ok((first, blocks))
}

fn append_log_block(out: &mut Vec<u8>, block: &[u8], header_off: usize) -> Result<()> {
    out.extend_from_slice(&block[..header_off + 4]);
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::best());
    encoder.write_all(&block[header_off + 4..])?;
    out.extend_from_slice(&encoder.finish()?);
    Ok(())
}

fn encode_log(log: &LogRecord) -> (u8, Vec<u8>, Vec<u8>) {
    let mut key = log.refname.as_slice().to_vec();
    key.push(0);
    key.extend_from_slice(&(!log.update_index).to_be_bytes());
    let mut value = Vec::new();
    let value_type = match &log.value {
        LogValue::Deletion => 0,
        LogValue::Update {
            old_oid,
            new_oid,
            name,
            email,
            time,
            tz_offset,
            message,
        } => {
            value.extend_from_slice(old_oid.as_slice());
            value.extend_from_slice(new_oid.as_slice());
            put_string(&mut value, name);
            put_string(&mut value, email);
            put_varint(&mut value, *time);
            value.extend_from_slice(&tz_offset.to_be_bytes());
            put_string(&mut value, message);
            1
        }
    };
    (value_type, key, value)
}

fn put_string(out: &mut Vec<u8>, value: &BString) {
    put_varint(out, value.len() as u64);
    out.extend_from_slice(value.as_slice());
}

fn invalid_ref_name(name: &[u8]) -> bool {
    name.is_empty() || name.contains(&0)
}

fn validate_ref_value(value: Option<&RefValue>, format: ObjectFormat) -> Result<()> {
    match value {
        None => Ok(()),
        Some(RefValue::Symref(target)) => {
            if invalid_ref_name(target) {
                return Err(Error::UnsupportedRepository(
                    "invalid reftable symref target".to_owned(),
                ));
            }
            Ok(())
        }
        Some(RefValue::Oid { oid, peeled }) => {
            if oid.format() != format || peeled.is_some_and(|peeled| peeled.format() != format) {
                return Err(Error::UnsupportedRepository(
                    "reftable object id format does not match the table".to_owned(),
                ));
            }
            Ok(())
        }
    }
}

fn encode_index_section(out: &mut Vec<u8>, mut records: Vec<BlockMeta>) -> Result<u64> {
    let mut block_limit = DEFAULT_BLOCK_SIZE;
    loop {
        let level_start = u64::try_from(out.len()).unwrap_or(u64::MAX);
        let mut produced = Vec::new();
        let mut block_start = out.len();
        let mut writer = BlockWriter::new(BLOCK_INDEX, 0, None, block_limit, true);
        for (key, offset) in &records {
            let mut value = Vec::new();
            put_varint(&mut value, *offset);
            if !writer.add(key, 0, &value) {
                if writer.entries == 0 {
                    return Err(Error::UnsupportedRepository(
                        "reftable index record is too large for a block".to_owned(),
                    ));
                }
                let (block, last_key) = writer.finish();
                produced.push((last_key, u64::try_from(block_start).unwrap_or(u64::MAX)));
                out.extend_from_slice(&block);
                block_start = out.len();
                writer = BlockWriter::new(BLOCK_INDEX, 0, None, block_limit, true);
                if !writer.add(key, 0, &value) {
                    return Err(Error::UnsupportedRepository(
                        "reftable index record is too large for a block".to_owned(),
                    ));
                }
            }
        }
        if writer.entries > 0 {
            let (block, last_key) = writer.finish();
            produced.push((last_key, u64::try_from(block_start).unwrap_or(u64::MAX)));
            out.extend_from_slice(&block);
        }
        if produced.len() <= 1 {
            return Ok(level_start);
        }
        if produced.len() >= records.len() {
            // Two large keys could not share `block_limit`; rewind this level and widen the block.
            out.truncate(usize::try_from(level_start).unwrap_or(out.len()));
            if block_limit >= MAX_BLOCK_LEN {
                return Err(Error::UnsupportedRepository(
                    "reftable index records exceed maximum block size".to_owned(),
                ));
            }
            block_limit = block_limit.saturating_mul(2).min(MAX_BLOCK_LEN);
            continue;
        }
        records = produced;
    }
}

struct BlockWriter {
    buffer: Vec<u8>,
    header_off: usize,
    restarts: Vec<usize>,
    last_key: Vec<u8>,
    entries: usize,
    limit: usize,
    allow_oversize_record: bool,
}

impl BlockWriter {
    fn new(
        block_type: u8,
        header_off: usize,
        header: Option<&[u8]>,
        limit: usize,
        allow_oversize_record: bool,
    ) -> Self {
        let mut buffer = Vec::with_capacity(limit.min(DEFAULT_BLOCK_SIZE));
        if header_off > 0 {
            if let Some(header) = header {
                buffer.extend_from_slice(header);
            } else {
                buffer.resize(header_off, 0);
            }
        }
        buffer.push(block_type);
        buffer.extend_from_slice(&[0, 0, 0]);
        Self {
            buffer,
            header_off,
            restarts: Vec::new(),
            last_key: Vec::new(),
            entries: 0,
            limit,
            allow_oversize_record,
        }
    }

    fn add(&mut self, key: &[u8], value_type: u8, value: &[u8]) -> bool {
        let restart = self.entries.is_multiple_of(RESTART_INTERVAL);
        let previous: &[u8] = if restart { &[] } else { &self.last_key };
        let prefix = common_prefix(previous, key);
        let suffix = &key[prefix..];
        let is_restart = prefix == 0;
        let mut record = Vec::with_capacity(key.len() + value.len() + 4);
        put_varint(&mut record, prefix as u64);
        put_varint(
            &mut record,
            ((suffix.len() as u64) << 3) | u64::from(value_type),
        );
        record.extend_from_slice(suffix);
        record.extend_from_slice(value);
        let next_restarts = self.restarts.len() + usize::from(is_restart);
        let needed = 2 + 3 * next_restarts + record.len();
        let total = self.buffer.len().saturating_add(needed);
        if total > MAX_BLOCK_LEN || next_restarts > usize::from(u16::MAX) {
            return false;
        }
        if needed > self.limit.saturating_sub(self.buffer.len())
            && !(self.allow_oversize_record && self.entries == 0)
        {
            return false;
        }
        let start = self.buffer.len();
        self.buffer.extend_from_slice(&record);
        if is_restart {
            self.restarts.push(start);
        }
        self.last_key = key.to_vec();
        self.entries += 1;
        true
    }

    fn finish(mut self) -> (Vec<u8>, Vec<u8>) {
        for restart in &self.restarts {
            put_be24(&mut self.buffer, *restart as u64);
        }
        put_be16(
            &mut self.buffer,
            u16::try_from(self.restarts.len()).unwrap_or(u16::MAX),
        );
        let length = self.buffer.len();
        let offset = self.header_off + 1;
        self.buffer[offset] = u8::try_from((length >> 16) & 0xff).unwrap_or(0);
        self.buffer[offset + 1] = u8::try_from((length >> 8) & 0xff).unwrap_or(0);
        self.buffer[offset + 2] = u8::try_from(length & 0xff).unwrap_or(0);
        (self.buffer, self.last_key)
    }
}

fn common_prefix(left: &[u8], right: &[u8]) -> usize {
    left.iter()
        .zip(right.iter())
        .take_while(|(left, right)| left == right)
        .count()
}

fn read_be16(bytes: &[u8], offset: usize) -> Result<u16> {
    let end = offset
        .checked_add(2)
        .ok_or_else(|| corrupt("reftable offset overflow".to_owned()))?;
    let slice = bytes
        .get(offset..end)
        .ok_or_else(|| corrupt("reftable read is truncated".to_owned()))?;
    Ok(u16::from_be_bytes([slice[0], slice[1]]))
}

fn read_be24(bytes: &[u8], offset: usize) -> Result<usize> {
    let end = offset
        .checked_add(3)
        .ok_or_else(|| corrupt("reftable offset overflow".to_owned()))?;
    let slice = bytes
        .get(offset..end)
        .ok_or_else(|| corrupt("reftable read is truncated".to_owned()))?;
    Ok((usize::from(slice[0]) << 16) | (usize::from(slice[1]) << 8) | usize::from(slice[2]))
}

fn read_be32(bytes: &[u8], offset: usize) -> Result<u32> {
    let end = offset
        .checked_add(4)
        .ok_or_else(|| corrupt("reftable offset overflow".to_owned()))?;
    let slice = bytes
        .get(offset..end)
        .ok_or_else(|| corrupt("reftable read is truncated".to_owned()))?;
    Ok(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_be64(bytes: &[u8], offset: usize) -> Result<u64> {
    let end = offset
        .checked_add(8)
        .ok_or_else(|| corrupt("reftable offset overflow".to_owned()))?;
    let slice = bytes
        .get(offset..end)
        .ok_or_else(|| corrupt("reftable read is truncated".to_owned()))?;
    let mut value = [0_u8; 8];
    value.copy_from_slice(slice);
    Ok(u64::from_be_bytes(value))
}

fn put_be16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn put_be24(out: &mut Vec<u8>, value: u64) {
    out.push(((value >> 16) & 0xff) as u8);
    out.push(((value >> 8) & 0xff) as u8);
    out.push((value & 0xff) as u8);
}

fn put_be32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn put_be64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffff_u32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn corrupt(message: impl std::fmt::Display) -> Error {
    Error::CorruptObject(format!("reftable: {message}"))
}

#[cfg(test)]
mod tests {
    use super::{crc32, get_varint, put_varint};

    #[test]
    fn crc_matches_zlib() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    }

    #[test]
    fn varints_round_trip() {
        for value in [
            0,
            1,
            0x7f,
            0x80,
            0x1234,
            0xffff_ffff,
            u64::MAX,
            0x1234_5678_9abc_def0,
        ] {
            let mut bytes = Vec::new();
            put_varint(&mut bytes, value);
            let mut position = 0;
            assert_eq!(
                get_varint(&bytes, &mut position, bytes.len()).unwrap(),
                value
            );
            assert_eq!(position, bytes.len());
        }
    }

    #[test]
    fn oversize_ref_and_multi_block_large_keys_round_trip() {
        use super::{RefEntry, RefValue, TableData, decode_table, encode_table};
        use crate::object::ObjectFormat;
        use bstr::BString;

        let table = TableData {
            format: ObjectFormat::Sha1,
            min_update_index: 1,
            max_update_index: 2,
            refs: vec![
                RefEntry {
                    name: BString::from(format!("refs/heads/{}", "a".repeat(2500))),
                    value: Some(RefValue::Symref(BString::from("refs/heads/main"))),
                    update_index: 1,
                },
                RefEntry {
                    name: BString::from(format!("refs/heads/{}", "b".repeat(5000))),
                    value: Some(RefValue::Symref(BString::from("refs/heads/main"))),
                    update_index: 2,
                },
            ],
            logs: Vec::new(),
        };
        let encoded = encode_table(&table).unwrap();
        let decoded = decode_table(&encoded).unwrap();
        assert_eq!(decoded, table);
    }
}
