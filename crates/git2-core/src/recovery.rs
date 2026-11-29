//! Versioned, owner-private, content-addressed storage for recovery views.
//!
//! The database under `.git/git2` is format `3\n`: a private `format` marker, a
//! versioned `policy` record, an advisory `lock`, immutable zlib-compressed
//! SHA-256 content under `cas` plus immutable records under `operations` and
//! `views`, a reserved `pending` directory for the future journal, and one
//! atomically replaced `HEAD` pointer. Every filesystem access is
//! descriptor-relative and never follows symlinks, and effective ownership and
//! permission bits are verified along the way. Legacy format 1 and format 2
//! databases are refused byte-for-byte untouched rather than migrated or
//! reinterpreted.

use std::fmt;
use std::fs::File;
use std::io::{self, Read, Take, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use bstr::BString;
use flate2::{Compression, Decompress, FlushDecompress, Status, write::ZlibEncoder};
use sha2::{Digest as _, Sha256};

use crate::object::{GitOid, ObjectFormat};
use crate::statcache::{MAX_STAT_CACHE_BYTES, StatCache};
use crate::{Error, Result};

pub(crate) mod disk;

use self::disk::Directory;

/// The on-disk format marker this version writes and reads.
const FORMAT: &[u8] = b"3\n";
/// The operation record header, unchanged from format 1.
const OPERATION_MAGIC: &[u8] = b"git2-operation\0\x01";
/// The view record header introduced with format 2 (SHA-1 repositories).
const VIEW_MAGIC: &[u8] = b"git2-view\0\x02";
/// The versioned view header for SHA-256 repositories: a format byte follows.
const VIEW_MAGIC_V3: &[u8] = b"git2-view\0\x03";
/// The versioned capture-policy record header.
const POLICY_MAGIC: &[u8] = b"git2-policy\0\x01";
/// Optional additive pointer to the oldest operation retained by `git2 gc`.
///
/// Format 3 readers that do not know about this file keep working on stores
/// where no collection has happened; horizon-aware readers stop their parent
/// walk at the named operation instead of following a pruned parent.
const HORIZON_RECORD: &str = "horizon";
pub(crate) const DIGEST_LEN: usize = 32;
const DIGEST_HEX_LEN: usize = DIGEST_LEN * 2;
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";
/// Shortest abbreviated recovery ID accepted by prefix resolution.
pub const MIN_PREFIX_HEX_LEN: usize = 8;
/// Length used when abbreviating IDs for human-readable output.
pub const SHORT_PREFIX_HEX_LEN: usize = 12;
const SHA1_OID_LEN: usize = 20;
/// Safety cap on any declared record count.
const MAX_RECORDS: usize = 10_000_000;
/// Largest single byte field inside a view record.
pub(crate) const MAX_FIELD_BYTES: usize = 16 * 1024 * 1024;
/// Largest whole view record.
pub(crate) const MAX_VIEW_BYTES: usize = 64 * 1024 * 1024;
/// Largest whole operation record; control records use the same limit.
pub(crate) const MAX_OPERATION_BYTES: usize = 1024 * 1024;
/// Largest single content-addressed payload.
pub(crate) const MAX_CAS_BYTES: usize = 1024 * 1024 * 1024;
/// Framing overhead allowed on disk for zlib-compressed CAS records.
const CAS_ZLIB_OVERHEAD: usize = 1024 * 1024;
/// Chunk size used by the streaming CAS encoder and decoder.
const CAS_STREAM_CHUNK: usize = 64 * 1024;
/// Smallest possible encoded reference entry: two empty length prefixes.
const REFERENCE_ENTRY_BYTES: usize = size_of::<u64>() * 2;
/// Smallest possible encoded file entry: empty path, kind byte, digest.
const FILE_ENTRY_BYTES: usize = size_of::<u64>() + 1 + DIGEST_LEN;
/// One encoded retained-object map entry: raw object id plus raw content id.
const RETAINED_OBJECT_BYTES: usize = SHA1_OID_LEN + DIGEST_LEN;

/// A SHA-256 identifier for bytes held by the recovery store.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContentId([u8; DIGEST_LEN]);

impl ContentId {
    /// Hash bytes into a recovery-store identifier.
    #[must_use]
    pub fn for_bytes(bytes: &[u8]) -> Self {
        let digest = Sha256::digest(bytes);
        let mut output = [0_u8; DIGEST_LEN];
        output.copy_from_slice(&digest);
        Self(output)
    }

    /// Parse a full 64-character hexadecimal identifier.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptRecovery`] if the input has the wrong length or is not hexadecimal.
    pub fn from_hex(hex: &[u8]) -> Result<Self> {
        if hex.len() != DIGEST_HEX_LEN {
            return Err(Error::CorruptRecovery(format!(
                "expected {DIGEST_HEX_LEN} hexadecimal characters, got {}",
                hex.len()
            )));
        }
        let mut bytes = [0_u8; DIGEST_LEN];
        for (index, pair) in hex.as_chunks::<2>().0.iter().enumerate() {
            bytes[index] = (decode_nibble(pair[0])? << 4) | decode_nibble(pair[1])?;
        }
        Ok(Self(bytes))
    }

    /// Format the identifier as lowercase hexadecimal.
    #[must_use]
    pub fn to_hex(self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut output = String::with_capacity(DIGEST_HEX_LEN);
        for byte in self.0 {
            output.push(char::from(HEX[usize::from(byte >> 4)]));
            output.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
        output
    }

    pub(crate) const fn as_bytes(&self) -> &[u8; DIGEST_LEN] {
        &self.0
    }

    /// Build an identifier from an already computed SHA-256 digest.
    pub(crate) const fn from_digest(bytes: [u8; DIGEST_LEN]) -> Self {
        Self(bytes)
    }
}

impl fmt::Debug for ContentId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("ContentId")
            .field(&self.to_hex())
            .finish()
    }
}

impl fmt::Display for ContentId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.to_hex())
    }
}

impl FromStr for ContentId {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        Self::from_hex(value.as_bytes())
    }
}

fn decode_nibble(byte: u8) -> Result<u8> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(Error::CorruptRecovery(format!(
            "invalid hexadecimal byte 0x{byte:02x}"
        ))),
    }
}

/// Which immutable record namespace an abbreviated identifier names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordKind {
    /// An operation record under `.git/git2/operations/`.
    Operation,
    /// A view record under `.git/git2/views/`.
    View,
}

impl RecordKind {
    const fn directory(self) -> &'static str {
        match self {
            Self::Operation => "operations",
            Self::View => "views",
        }
    }
}

impl fmt::Display for RecordKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Operation => formatter.write_str("operation"),
            Self::View => formatter.write_str("view"),
        }
    }
}

/// A validated abbreviated recovery identifier of 8 to 64 hexadecimal characters.
///
/// Lowercase is canonical; uppercase input is accepted and normalized so that a full
/// 64-character ID behaves exactly as it did before abbreviations were supported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdPrefix(String);

impl IdPrefix {
    /// Validate an abbreviated operation or view ID.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptRecovery`] if the input is shorter than
    /// [`MIN_PREFIX_HEX_LEN`], longer than 64 characters, or not hexadecimal.
    pub fn parse(text: &[u8]) -> Result<Self> {
        if text.len() < MIN_PREFIX_HEX_LEN || text.len() > DIGEST_HEX_LEN {
            return Err(Error::CorruptRecovery(format!(
                "recovery ID prefix must be between {MIN_PREFIX_HEX_LEN} and {DIGEST_HEX_LEN} hexadecimal characters, got {}",
                text.len()
            )));
        }
        let mut hex = String::with_capacity(text.len());
        for &byte in text {
            let nibble = decode_nibble(byte).map_err(|_| {
                Error::CorruptRecovery(format!(
                    "recovery ID prefix contains non-hexadecimal byte 0x{byte:02x}"
                ))
            })?;
            hex.push(char::from(HEX_DIGITS[usize::from(nibble)]));
        }
        Ok(Self(hex))
    }

    /// Return the normalized lowercase hexadecimal prefix.
    #[must_use]
    pub fn as_hex(&self) -> &str {
        &self.0
    }

    /// Report whether this is a complete 64-character identifier.
    #[must_use]
    pub fn is_full(&self) -> bool {
        self.0.len() == DIGEST_HEX_LEN
    }
}

/// Resolve a validated prefix against an explicit list of candidate IDs.
///
/// Full 64-character identifiers are returned directly without consulting `candidates`.
///
/// # Errors
///
/// Returns [`Error::UnsupportedRepository`] when no candidate matches the prefix or
/// when more than one candidate matches, and [`Error::CorruptRecovery`] if a full
/// identifier is malformed.
pub fn resolve_from_candidates(
    kind: RecordKind,
    prefix: &IdPrefix,
    candidates: impl IntoIterator<Item = ContentId>,
) -> Result<ContentId> {
    let hex = prefix.as_hex();
    if prefix.is_full() {
        return ContentId::from_hex(hex.as_bytes());
    }
    let matches: Vec<ContentId> = candidates
        .into_iter()
        .filter(|candidate| candidate.to_hex().starts_with(hex))
        .collect();
    match matches.as_slice() {
        [] => Err(Error::UnsupportedRepository(format!(
            "unknown {kind} ID prefix {hex}; no stored record matches"
        ))),
        [id] => Ok(*id),
        many => Err(Error::UnsupportedRepository(format!(
            "ambiguous {kind} ID prefix {hex} matches {} records; use more characters",
            many.len()
        ))),
    }
}

/// The filesystem representation of a captured path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Regular,
    Executable,
    Symlink,
}

impl FileKind {
    pub(crate) const fn code(self) -> u8 {
        match self {
            Self::Regular => 1,
            Self::Executable => 2,
            Self::Symlink => 3,
        }
    }

    pub(crate) fn from_code(code: u8) -> Result<Self> {
        match code {
            1 => Ok(Self::Regular),
            2 => Ok(Self::Executable),
            3 => Ok(Self::Symlink),
            _ => Err(Error::CorruptRecovery(format!(
                "unknown captured file kind {code}"
            ))),
        }
    }
}

/// A working-copy entry in a recovery view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRecord {
    pub path: BString,
    pub kind: FileKind,
    pub content: ContentId,
}

/// One entry of a view's reserved object map.
///
/// The map records which Git objects a checkpoint retains, mapping each
/// object id to the content record holding its bytes. It is strictly sorted and
/// free of duplicates. Earlier capture-only format 2 views may have empty maps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetainedObject {
    /// The retained Git object id.
    pub oid: GitOid,
    /// The content record retaining that object's bytes.
    pub content: ContentId,
}

/// A captured supported local repository view for inspection and recovery.
///
/// Experimental pre-release state: keep an external backup of valuable repositories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    /// Raw `.git/HEAD` bytes.
    pub head: BString,
    /// Raw logical reference files, sorted by repository-relative byte path.
    pub refs: Vec<(BString, BString)>,
    /// The raw index stored in the CAS, or no index if one did not exist.
    pub index: Option<ContentId>,
    /// Present tracked and non-ignored untracked worktree entries.
    pub files: Vec<FileRecord>,
    /// The reserved v2 object map, strictly sorted by Git object id.
    pub retained_objects: Vec<RetainedObject>,
    /// Git object format this view was captured from; selects the record version and oid width.
    pub object_format: ObjectFormat,
}

/// Read a view header and return its object format and remaining body bytes.
///
/// Format 2 records are SHA-1 only and carry no format byte. Format 3 records carry an explicit
/// object-format byte so a SHA-1 record can never be reinterpreted as a SHA-256 view (or vice
/// versa). Unknown versions are refused.
fn read_view_header(bytes: &[u8]) -> Result<(ObjectFormat, &[u8])> {
    let mut input = bytes;
    let magic = take_exact(&mut input, 11)
        .ok_or_else(|| Error::CorruptRecovery("view header is truncated".to_owned()))?;
    if magic == VIEW_MAGIC {
        return Ok((ObjectFormat::Sha1, input));
    }
    if magic != VIEW_MAGIC_V3 {
        return Err(Error::CorruptRecovery("invalid view header".to_owned()));
    }
    let format = ObjectFormat::from_code(take_byte(&mut input)?)?;
    if format != ObjectFormat::Sha256 {
        return Err(Error::CorruptRecovery(format!(
            "view header declares {format} with an incompatible record version"
        )));
    }
    Ok((format, input))
}

impl View {
    /// Encode this view in its versioned binary format.
    ///
    /// The exact encoded size is preflighted with checked arithmetic before any
    /// allocation, so a view beyond the record, field, or map-ordering bounds is
    /// refused without touching storage.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptRecovery`] if any field or the whole record exceeds the
    /// encoded-size bounds, or if the retained-object map is not strictly sorted.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let size = self.encoded_size()?;
        let mut output = Vec::with_capacity(size);
        match self.object_format {
            ObjectFormat::Sha1 => output.extend_from_slice(VIEW_MAGIC),
            ObjectFormat::Sha256 => {
                output.extend_from_slice(VIEW_MAGIC_V3);
                output.push(self.object_format.code());
            }
        }
        write_bytes(&mut output, self.head.as_ref());
        write_count(&mut output, self.refs.len());
        for (name, value) in &self.refs {
            write_bytes(&mut output, name.as_ref());
            write_bytes(&mut output, value.as_ref());
        }
        match self.index {
            Some(id) => {
                output.push(1);
                output.extend_from_slice(&id.0);
            }
            None => output.push(0),
        }
        write_count(&mut output, self.files.len());
        for file in &self.files {
            write_bytes(&mut output, file.path.as_ref());
            output.push(file.kind.code());
            output.extend_from_slice(&file.content.0);
        }
        write_count(&mut output, self.retained_objects.len());
        for retained in &self.retained_objects {
            output.extend_from_slice(retained.oid.as_slice());
            output.extend_from_slice(&retained.content.0);
        }
        debug_assert_eq!(output.len(), size);
        Ok(output)
    }

    /// Decode and validate a v2 binary view.
    ///
    /// Decoding refuses records beyond the whole-view limit, unknown variants,
    /// truncated fields, counts whose minimum encoding cannot fit in the remaining
    /// bytes, retained-object maps that do not strictly increase, and trailing bytes.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptRecovery`] if the record is oversized, truncated, or malformed.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_VIEW_BYTES {
            return Err(Error::CorruptRecovery(format!(
                "view record of {} bytes exceeds the {MAX_VIEW_BYTES} byte limit",
                bytes.len()
            )));
        }
        let (format, mut input) = read_view_header(bytes)?;
        Self::decode_body(&mut input, format)
    }

    /// Decode a view and refuse a record whose object format differs from `expected`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptRecovery`] for malformed records or a cross-format mismatch.
    pub fn decode_for(bytes: &[u8], expected: ObjectFormat) -> Result<Self> {
        let (format, _) = read_view_header(bytes)?;
        if format != expected {
            return Err(Error::CorruptRecovery(format!(
                "view uses the {format} object format but the repository uses {expected}"
            )));
        }
        Self::decode(bytes)
    }

    fn decode_body(input: &mut &[u8], format: ObjectFormat) -> Result<Self> {
        let head = read_bytes(input)?;
        let reference_count = read_count(input)?;
        check_count(
            reference_count,
            REFERENCE_ENTRY_BYTES,
            input.len(),
            "reference",
        )?;
        let mut refs = Vec::with_capacity(reference_count);
        for _ in 0..reference_count {
            refs.push((read_bytes(input)?, read_bytes(input)?));
        }
        let index = match take_byte(input)? {
            0 => None,
            1 => Some(read_content_id(input, "index digest")?),
            marker => {
                return Err(Error::CorruptRecovery(format!(
                    "invalid index marker {marker}"
                )));
            }
        };
        let file_count = read_count(input)?;
        check_count(file_count, FILE_ENTRY_BYTES, input.len(), "file")?;
        let mut files = Vec::with_capacity(file_count);
        for _ in 0..file_count {
            let path = read_bytes(input)?;
            let kind = FileKind::from_code(take_byte(input)?)?;
            let content = read_content_id(input, "file digest")?;
            files.push(FileRecord {
                path,
                kind,
                content,
            });
        }
        let retained_count = read_count(input)?;
        check_count(
            retained_count,
            RETAINED_OBJECT_BYTES + (format.raw_len() - SHA1_OID_LEN),
            input.len(),
            "retained object",
        )?;
        let mut retained_objects = Vec::with_capacity(retained_count);
        let mut previous: Option<GitOid> = None;
        for _ in 0..retained_count {
            let retained_len = format.raw_len();
            let oid = GitOid::from_raw(
                read_fixed_bytes(input, retained_len, "retained object id")?,
                format,
            )?;
            if previous.is_some_and(|value| value >= oid) {
                return Err(Error::CorruptRecovery(
                    "the retained-object map must strictly increase by object id".to_owned(),
                ));
            }
            previous = Some(oid);
            let content = read_content_id(input, "retained content")?;
            retained_objects.push(RetainedObject { oid, content });
        }
        if !input.is_empty() {
            return Err(Error::CorruptRecovery("view has trailing bytes".to_owned()));
        }
        Ok(Self {
            head,
            refs,
            index,
            files,
            retained_objects,
            object_format: format,
        })
    }

    /// Compute the exact encoded size, checking every bound first.
    fn encoded_size(&self) -> Result<usize> {
        for adjacent in self.retained_objects.windows(2) {
            if adjacent[0].oid >= adjacent[1].oid {
                return Err(Error::CorruptRecovery(
                    "the retained-object map must strictly increase by object id".to_owned(),
                ));
            }
        }
        check_view_size_for(
            self.head.len(),
            &self.refs,
            self.index.is_some(),
            self.files.iter().map(|file| file.path.len()),
            self.retained_objects.len(),
            self.object_format,
        )
    }
}

/// Check view bounds with an explicit Git object format.
pub(crate) fn check_view_size_for(
    head_len: usize,
    refs: &[(BString, BString)],
    has_index: bool,
    path_lengths: impl Iterator<Item = usize>,
    retained_count: usize,
    format: ObjectFormat,
) -> Result<usize> {
    let retained_bytes = SHA1_OID_LEN + DIGEST_LEN + (format.raw_len() - SHA1_OID_LEN);
    // SHA-256 views use the v3 header, which carries one extra object-format byte.
    let header_len = VIEW_MAGIC.len() + usize::from(format == ObjectFormat::Sha256);
    check_view_size_impl(
        head_len,
        refs,
        has_index,
        path_lengths,
        retained_count,
        retained_bytes,
        header_len,
    )
}

/// Check view bounds even before content IDs have been computed.
pub(crate) fn check_view_size(
    head_len: usize,
    refs: &[(BString, BString)],
    has_index: bool,
    path_lengths: impl Iterator<Item = usize>,
    retained_count: usize,
) -> Result<usize> {
    check_view_size_impl(
        head_len,
        refs,
        has_index,
        path_lengths,
        retained_count,
        RETAINED_OBJECT_BYTES,
        VIEW_MAGIC.len(),
    )
}

fn check_view_size_impl(
    head_len: usize,
    refs: &[(BString, BString)],
    has_index: bool,
    path_lengths: impl Iterator<Item = usize>,
    retained_count: usize,
    retained_bytes: usize,
    header_len: usize,
) -> Result<usize> {
    let mut total = header_len + 4 * size_of::<u64>() + 1;
    if has_index {
        total += DIGEST_LEN;
    }
    total = add_sizes(total, checked_field(head_len, "view HEAD")?)?;
    for (name, value) in refs {
        total = add_sizes(total, REFERENCE_ENTRY_BYTES)?;
        total = add_sizes(total, checked_field(name.len(), "reference name")?)?;
        total = add_sizes(total, checked_field(value.len(), "reference value")?)?;
    }
    for length in path_lengths {
        total = add_sizes(total, FILE_ENTRY_BYTES)?;
        total = add_sizes(total, checked_field(length, "file path")?)?;
    }
    total = add_sizes(
        total,
        retained_count.checked_mul(retained_bytes).ok_or_else(|| {
            Error::CorruptRecovery("the retained-object map exceeds the encodable size".to_owned())
        })?,
    )?;
    if total > MAX_VIEW_BYTES {
        return Err(Error::CorruptRecovery(format!(
            "the encoded view is {total} bytes, above the {MAX_VIEW_BYTES} byte record limit"
        )));
    }
    Ok(total)
}

/// Why a recovery view was recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OperationKind {
    Adopt,
    ExternalGit,
    Git2(BString),
}

/// An immutable transition between two recovery views.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Operation {
    pub parent: Option<ContentId>,
    pub before: ContentId,
    pub after: ContentId,
    pub kind: OperationKind,
    pub timestamp_seconds: i64,
}

impl Operation {
    /// Encode this operation in the stable v1 binary format.
    ///
    /// The exact encoded size is preflighted with checked arithmetic before any
    /// allocation, so an operation beyond the whole-record limit is refused without
    /// touching storage.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptRecovery`] if the encoded record would exceed the
    /// whole-operation limit.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let command: Option<&[u8]> = match &self.kind {
            OperationKind::Git2(command) => Some(command.as_ref()),
            OperationKind::Adopt | OperationKind::ExternalGit => None,
        };
        let mut total = OPERATION_MAGIC.len() + 1 + DIGEST_LEN * 2 + size_of::<i64>() + 1;
        if self.parent.is_some() {
            total += DIGEST_LEN;
        }
        if let Some(command) = command {
            total = add_sizes(total, add_sizes(size_of::<u64>(), command.len())?)?;
        }
        if total > MAX_OPERATION_BYTES {
            return Err(Error::CorruptRecovery(format!(
                "the encoded operation is {total} bytes, above the {MAX_OPERATION_BYTES} byte record limit"
            )));
        }
        let mut output = Vec::with_capacity(total);
        output.extend_from_slice(OPERATION_MAGIC);
        match self.parent {
            Some(parent) => {
                output.push(1);
                output.extend_from_slice(&parent.0);
            }
            None => output.push(0),
        }
        output.extend_from_slice(&self.before.0);
        output.extend_from_slice(&self.after.0);
        output.extend_from_slice(&self.timestamp_seconds.to_le_bytes());
        match &self.kind {
            OperationKind::Adopt => output.push(1),
            OperationKind::ExternalGit => output.push(2),
            OperationKind::Git2(command) => {
                output.push(3);
                write_bytes(&mut output, command.as_ref());
            }
        }
        debug_assert_eq!(output.len(), total);
        Ok(output)
    }

    /// Decode and validate an operation record.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptRecovery`] if the record is oversized, truncated, or malformed.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_OPERATION_BYTES {
            return Err(Error::CorruptRecovery(format!(
                "operation record of {} bytes exceeds the {MAX_OPERATION_BYTES} byte limit",
                bytes.len()
            )));
        }
        let mut input = bytes;
        take_exact(&mut input, OPERATION_MAGIC.len())
            .filter(|magic| *magic == OPERATION_MAGIC)
            .ok_or_else(|| Error::CorruptRecovery("invalid operation header".to_owned()))?;
        let parent = match take_byte(&mut input)? {
            0 => None,
            1 => Some(read_content_id(&mut input, "parent operation")?),
            marker => {
                return Err(Error::CorruptRecovery(format!(
                    "invalid parent marker {marker}"
                )));
            }
        };
        let before = read_content_id(&mut input, "before view")?;
        let after = read_content_id(&mut input, "after view")?;
        let timestamp_bytes = take_required(&mut input, size_of::<i64>(), "operation timestamp")?;
        let mut timestamp = [0_u8; size_of::<i64>()];
        timestamp.copy_from_slice(timestamp_bytes);
        let timestamp_seconds = i64::from_le_bytes(timestamp);
        let kind = match take_byte(&mut input)? {
            1 => OperationKind::Adopt,
            2 => OperationKind::ExternalGit,
            3 => OperationKind::Git2(read_bytes(&mut input)?),
            code => {
                return Err(Error::CorruptRecovery(format!(
                    "unknown operation kind {code}"
                )));
            }
        };
        if !input.is_empty() {
            return Err(Error::CorruptRecovery(
                "operation has trailing bytes".to_owned(),
            ));
        }
        Ok(Self {
            parent,
            before,
            after,
            kind,
            timestamp_seconds,
        })
    }
}

/// Safety limits that govern capturing eligible worktree files.
///
/// The limit is authoritative for later imports too: it is persisted in the
/// private policy record when the store is created, and imports always reuse the
/// persisted value rather than accepting a new one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapturePolicy {
    /// Refuse to capture any eligible file larger than this many bytes.
    pub max_file_bytes: u64,
}

impl CapturePolicy {
    /// The default eligible-file limit: 100 MiB.
    const DEFAULT_MAX_FILE_BYTES: u64 = 100 * 1024 * 1024;
    /// The fixed implementation cap: no configuration may exceed 1 GiB.
    const MAX_FILE_BYTES: u64 = 1024 * 1024 * 1024;

    /// Validate that this policy is within the implementation bounds.
    ///
    /// A zero limit is allowed (it refuses every non-empty eligible file), while
    /// limits above 1 GiB are refused before any Git state is touched.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnsupportedRepository`] if the limit exceeds 1 GiB.
    pub fn validate(self) -> Result<Self> {
        if self.max_file_bytes > Self::MAX_FILE_BYTES {
            return Err(Error::UnsupportedRepository(format!(
                "the eligible-file limit {} exceeds the 1 GiB implementation cap",
                self.max_file_bytes
            )));
        }
        Ok(self)
    }
}

impl Default for CapturePolicy {
    fn default() -> Self {
        Self {
            max_file_bytes: Self::DEFAULT_MAX_FILE_BYTES,
        }
    }
}

/// The private recovery database rooted at `.git/git2`.
#[derive(Debug, Clone)]
pub struct RecoveryStore {
    root: PathBuf,
    directory: Directory,
    /// When known, the owning repository's object format; views of another format are refused.
    expected_format: Option<ObjectFormat>,
}

/// An exclusive advisory lock for one recovery database.
pub struct RecoveryLock {
    file: File,
}

impl Drop for RecoveryLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

impl RecoveryStore {
    /// Create a brand-new format 3 recovery database under `git_dir`.
    ///
    /// Creation is exclusive: any pre-existing `git2` entry is refused without
    /// modifying a byte, and a legacy format 1 or 2 store earns the same
    /// preservation advice that opening reports.
    ///
    /// # Errors
    ///
    /// Returns an error if the policy exceeds the implementation bounds, a store
    /// already exists, or the private layout cannot be created durably.
    pub fn initialize(git_dir: impl AsRef<Path>, policy: CapturePolicy) -> Result<Self> {
        let policy = policy.validate()?;
        let handle = Directory::open_git_dir(git_dir.as_ref())?;
        let directory = match handle.create_child("git2", true) {
            Ok(directory) => directory,
            Err(Error::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists => {
                // Diagnose the existing store so legacy formats stay actionable.
                return match Self::open(git_dir.as_ref()) {
                    Ok(_) => Err(Error::UnsupportedRepository(
                        "this repository already has a git2 recovery store".to_owned(),
                    )),
                    Err(error) => Err(error),
                };
            }
            Err(error) => return Err(error),
        };
        for namespace in ["cas", "operations", "pending", "views"] {
            directory.create_child(namespace, true)?;
        }
        directory.write_immutable("policy", &policy_record(policy))?;
        directory.write_immutable("format", FORMAT)?;
        Ok(Self {
            root: git_dir.as_ref().join("git2"),
            directory,
            expected_format: None,
        })
    }

    /// Report whether a recovery store entry exists under `git_dir`, without following it.
    ///
    /// # Errors
    ///
    /// Returns an error if the Git directory cannot be inspected.
    pub fn exists(git_dir: impl AsRef<Path>) -> Result<bool> {
        Directory::open_git_dir(git_dir.as_ref())?.exists("git2")
    }

    /// Open an existing format 3 recovery database.
    ///
    /// Opening first reads only the format marker with relaxed permission checks,
    /// so a legacy format 1 or 2 store earns format-specific preservation advice
    /// even when its old directories and files carry ordinary 0755/0644 modes. For
    /// format 3, open validates the store and its top-level entries. Fanout
    /// directories and records are checked when accessed.
    ///
    /// # Errors
    ///
    /// Returns an error if the database is absent, unsafe, or malformed.
    pub fn open(git_dir: impl AsRef<Path>) -> Result<Self> {
        let handle = Directory::open_git_dir(git_dir.as_ref())?;
        let directory = handle.open_child("git2", false)?;
        let actual = required_entry(
            directory.read_with_permissions("format", 32, false),
            "format",
        )?;
        if actual == b"1\n" || actual == b"2\n" {
            let legacy = if actual == b"1\n" { '1' } else { '2' };
            return Err(Error::UnsupportedRepository(format!(
                "git2 recovery format {legacy} is not supported; the store was left untouched. \
                 Archive the entire .git/git2 directory separately before adopting again"
            )));
        }
        if actual != FORMAT {
            return Err(Error::UnsupportedRepository(format!(
                "unsupported git2 recovery format {:?}; the store was left untouched",
                BString::from(actual)
            )));
        }
        directory.require_private()?;
        let format = required_entry(directory.read("format", FORMAT.len()), "format")?;
        if format != FORMAT {
            return Err(Error::CorruptRecovery(
                "the recovery format marker changed while opening".to_owned(),
            ));
        }
        for namespace in ["cas", "operations", "pending", "views"] {
            required_entry(directory.open_child(namespace, true), namespace)?;
        }
        let store = Self {
            root: git_dir.as_ref().join("git2"),
            directory,
            expected_format: None,
        };
        store.policy()?;
        Ok(store)
    }

    /// Return the root of the private database.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Return the persisted capture policy.
    ///
    /// # Errors
    ///
    /// Returns an error if the policy record is unreadable or malformed.
    pub fn policy(&self) -> Result<CapturePolicy> {
        let bytes = required_entry(
            self.directory
                .read("policy", POLICY_MAGIC.len() + size_of::<u64>()),
            "policy",
        )?;
        parse_policy(&bytes)
    }

    /// Acquire the database's exclusive advisory lock.
    ///
    /// # Errors
    ///
    /// Returns an error immediately if another git2 process holds the lock.
    pub fn try_lock(&self) -> Result<RecoveryLock> {
        let file = self.directory.open_lock()?;
        file.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => io::Error::new(
                io::ErrorKind::WouldBlock,
                "recovery lock is held by another git2 process",
            ),
            std::fs::TryLockError::Error(cause) => cause,
        })?;
        Ok(RecoveryLock { file })
    }

    /// Store content once and return its identifier.
    ///
    /// # Errors
    ///
    /// Returns an error if the content exceeds the store's payload limit or cannot
    /// be compressed or persisted without replacing existing bytes.
    pub fn put_content(&self, bytes: &[u8]) -> Result<ContentId> {
        if bytes.len() > MAX_CAS_BYTES {
            return Err(Error::CorruptRecovery(format!(
                "content of {} bytes exceeds the {MAX_CAS_BYTES} byte store limit",
                bytes.len()
            )));
        }
        let id = ContentId::for_bytes(bytes);
        let dir = self.fanout_directory("cas", id, true)?;
        let name = record_name(id);
        if dir.exists(&name)? {
            let existing = read_cas_entry(&dir, &name, id, bytes.len())?;
            if existing != bytes {
                return Err(Error::CorruptRecovery(format!(
                    "immutable record {name} has unexpected content"
                )));
            }
            return Ok(id);
        }

        let compressed = compress_cas(bytes)?;
        if !dir.publish_new(&name, &compressed)? {
            let existing = read_cas_entry(&dir, &name, id, bytes.len())?;
            if existing != bytes {
                return Err(Error::CorruptRecovery(format!(
                    "immutable record {name} has unexpected content"
                )));
            }
            dir.sync()?;
        }
        Ok(id)
    }

    /// Read content and verify that it still matches its identifier.
    ///
    /// # Errors
    ///
    /// Returns an error if the content is absent, unsafe, unreadable, or corrupt.
    pub fn read_content(&self, id: ContentId) -> Result<Vec<u8>> {
        self.read_content_bounded(id, MAX_CAS_BYTES)
    }

    pub(crate) fn read_content_bounded(&self, id: ContentId, limit: usize) -> Result<Vec<u8>> {
        let dir = self.fanout_directory("cas", id, false)?;
        read_cas_entry(&dir, &record_name(id), id, limit)
    }

    /// Report whether a CAS record exists on disk without decompressing its payload.
    pub(crate) fn has_content(&self, id: ContentId) -> Result<bool> {
        let hex = id.to_hex();
        let cas = self.directory.open_child("cas", true)?;
        let dir = match cas.open_child(&hex[..2], true) {
            Ok(dir) => dir,
            Err(Error::Io(cause)) if cause.kind() == io::ErrorKind::NotFound => {
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        dir.exists(&hex[2..])
    }

    /// Read the rebuildable stat cache, ignoring any corrupt or unknown-version record.
    pub(crate) fn read_stat_cache(&self) -> Option<StatCache> {
        match self.directory.read("statcache", MAX_STAT_CACHE_BYTES) {
            Ok(bytes) => StatCache::decode(&bytes).ok(),
            Err(Error::Io(cause)) if cause.kind() == io::ErrorKind::NotFound => None,
            // Derived data: a cache that cannot be read is simply rebuilt.
            Err(_) => None,
        }
    }

    /// Atomically replace the rebuildable stat cache.
    ///
    /// # Errors
    ///
    /// Returns an error if the cache cannot be encoded or published durably.
    pub(crate) fn write_stat_cache(&self, cache: &StatCache) -> Result<()> {
        let bytes = cache.encode();
        self.directory.write_pointer("statcache", &bytes)
    }

    /// Persist an immutable view and return its identifier.
    ///
    /// # Errors
    ///
    /// Returns an error if the view cannot be encoded within record bounds or
    /// cannot be persisted without replacing existing bytes.
    pub fn put_view(&self, view: &View) -> Result<ContentId> {
        let bytes = view.encode()?;
        let id = ContentId::for_bytes(&bytes);
        self.fanout_directory("views", id, true)?
            .write_immutable(&record_name(id), &bytes)?;
        Ok(id)
    }

    /// Read and validate an immutable view.
    ///
    /// # Errors
    ///
    /// Returns an error if the view is absent, unsafe, corrupt, or cannot be decoded.
    pub fn read_view(&self, id: ContentId) -> Result<View> {
        let bytes = self
            .fanout_directory("views", id, false)?
            .read(&record_name(id), MAX_VIEW_BYTES)?;
        verify_id(id, &bytes, "view")?;
        match self.expected_format {
            Some(format) => View::decode_for(&bytes, format),
            None => View::decode(&bytes),
        }
    }

    /// Persist an immutable operation and return its identifier.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation cannot be encoded within record bounds or
    /// cannot be persisted without replacing existing bytes.
    pub fn put_operation(&self, operation: &Operation) -> Result<ContentId> {
        let bytes = operation.encode()?;
        let id = ContentId::for_bytes(&bytes);
        self.fanout_directory("operations", id, true)?
            .write_immutable(&record_name(id), &bytes)?;
        Ok(id)
    }

    /// Read and validate an immutable operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation is absent, unsafe, corrupt, or cannot be decoded.
    pub fn read_operation(&self, id: ContentId) -> Result<Operation> {
        let bytes = self
            .fanout_directory("operations", id, false)?
            .read(&record_name(id), MAX_OPERATION_BYTES)?;
        verify_id(id, &bytes, "operation")?;
        Operation::decode(&bytes)
    }

    /// Atomically publish an operation as the selected HEAD.
    ///
    /// The selected operation, its immediate parent, and its before/after views
    /// must exist and pass decoding and digest checks.
    ///
    /// # Errors
    ///
    /// Returns an error if any of those records are missing or corrupt, or the
    /// pointer cannot be replaced.
    pub fn set_head(&self, id: ContentId) -> Result<()> {
        let operation = self.read_operation(id)?;
        if let Some(parent) = operation.parent {
            self.read_operation(parent)?;
        }
        self.read_view(operation.before)?;
        if operation.after != operation.before {
            self.read_view(operation.after)?;
        }
        let mut value = id.to_hex().into_bytes();
        value.push(b'\n');
        self.directory.write_pointer("HEAD", &value)
    }

    /// Bind this store to a repository object format so cross-format records are refused.
    #[must_use]
    pub fn with_format(mut self, format: ObjectFormat) -> Self {
        self.expected_format = Some(format);
        self
    }

    /// Return the object format this store is bound to, when known.
    #[must_use]
    pub fn format(&self) -> Option<ObjectFormat> {
        self.expected_format
    }

    /// Read the currently selected operation identifier.
    ///
    /// # Errors
    ///
    /// Returns an error if the pointer is absent or malformed.
    pub fn head(&self) -> Result<ContentId> {
        let value = required_entry(self.directory.read("HEAD", DIGEST_HEX_LEN + 1), "HEAD")?;
        let hex = value
            .strip_suffix(b"\n")
            .ok_or_else(|| Error::CorruptRecovery("git2 HEAD has no newline".to_owned()))?;
        ContentId::from_hex(hex)
    }

    /// Resolve the view selected by the current operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the HEAD operation is absent or corrupt.
    pub fn current_view(&self) -> Result<ContentId> {
        self.read_operation(self.head()?)
            .map(|operation| operation.after)
    }

    /// Resolve an abbreviated operation or view ID against records stored on disk.
    ///
    /// Only the single two-character fanout directory named by the prefix is
    /// inspected. Ambiguous prefixes are refused with the number of matching
    /// records; full 64-character identifiers keep their existing behavior.
    ///
    /// # Errors
    ///
    /// Returns an error if the fanout directory cannot be inspected, or if the
    /// prefix matches zero or more than one stored record.
    pub fn resolve_prefix(&self, kind: RecordKind, prefix: &IdPrefix) -> Result<ContentId> {
        if prefix.is_full() {
            return ContentId::from_hex(prefix.as_hex().as_bytes());
        }
        let hex = prefix.as_hex();
        let parent = self.directory.open_child(kind.directory(), true)?;
        let fanout = &hex[..2];
        let dir = match parent.open_child(fanout, true) {
            Ok(dir) => dir,
            Err(Error::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                return resolve_from_candidates(kind, prefix, std::iter::empty());
            }
            Err(error) => return Err(error),
        };
        let suffix = &hex[2..];
        let mut candidates = Vec::new();
        for (name, _) in dir.entries()? {
            if name.len() != DIGEST_HEX_LEN - 2 || !name.starts_with(suffix) {
                continue;
            }
            let mut full = String::with_capacity(DIGEST_HEX_LEN);
            full.push_str(fanout);
            full.push_str(&name);
            if let Ok(id) = ContentId::from_hex(full.as_bytes()) {
                candidates.push(id);
            }
        }
        resolve_from_candidates(kind, prefix, candidates)
    }

    /// Read the optional collection horizon, the oldest operation still retained.
    ///
    /// A store that has never been collected returns `None`. A malformed horizon
    /// is treated as corruption rather than silently ignored.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptRecovery`] if the record exists but is malformed,
    /// or an I/O error if the store cannot be inspected.
    pub fn horizon(&self) -> Result<Option<ContentId>> {
        let bytes = match self.directory.read(HORIZON_RECORD, DIGEST_HEX_LEN + 1) {
            Ok(bytes) => bytes,
            Err(Error::Io(error)) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let hex = bytes
            .strip_suffix(b"\n")
            .ok_or_else(|| Error::CorruptRecovery("git2 horizon has no newline".to_owned()))?;
        ContentId::from_hex(hex).map(Some)
    }

    /// Publish a collection horizon with the same durability as `HEAD`.
    ///
    /// # Errors
    ///
    /// Returns an error if the pointer cannot be written durably.
    pub(crate) fn write_horizon(&self, id: ContentId) -> Result<()> {
        let mut value = id.to_hex().into_bytes();
        value.push(b'\n');
        self.directory.write_pointer(HORIZON_RECORD, &value)
    }

    /// Walk from `HEAD` back to the root, stopping at the collection horizon.
    ///
    /// The result is ordered newest first. When a horizon exists the named
    /// operation is included but its parent is never read, because a successful
    /// collection may have pruned that parent.
    ///
    /// # Errors
    ///
    /// Returns an error if `HEAD`, a kept operation, or the horizon is missing or corrupt.
    pub fn chain(&self) -> Result<Vec<ContentId>> {
        let horizon = self.horizon()?;
        let mut chain = Vec::new();
        let mut cursor = Some(self.head()?);
        while let Some(id) = cursor {
            let operation = self.read_operation(id)?;
            chain.push(id);
            if horizon == Some(id) {
                break;
            }
            cursor = operation.parent;
        }
        Ok(chain)
    }

    /// Report whether the `pending` directory contains any entry at all.
    ///
    /// Garbage collection refuses debris as well as active transactions: an
    /// interrupted writer may still need any record in that directory.
    ///
    /// # Errors
    ///
    /// Returns an error if the directory cannot be inspected.
    pub fn pending_is_empty(&self) -> Result<bool> {
        Ok(self
            .directory
            .open_child("pending", true)?
            .entries()?
            .is_empty())
    }

    /// Open a top-level namespace directory for read-only scanning.
    pub(crate) fn namespace_dir(&self, name: &str) -> Result<Directory> {
        self.directory.open_child(name, true)
    }

    /// Return a handle to the store root for read-only scanning.
    pub(crate) fn root_dir(&self) -> Directory {
        self.directory.clone()
    }

    /// Report whether an active or delegated pending transaction record exists.
    ///
    /// # Errors
    ///
    /// Returns an error if the `pending` directory or entry cannot be inspected.
    pub fn has_pending(&self) -> Result<bool> {
        let dir = self.pending_dir()?;
        Ok(dir.exists("active")? || dir.exists("delegated")?)
    }

    pub(crate) fn pending_dir(&self) -> Result<Directory> {
        self.directory.open_child("pending", true)
    }

    /// Open the fanout directory that holds one record, creating it if requested.
    fn fanout_directory(&self, namespace: &str, id: ContentId, create: bool) -> Result<Directory> {
        let hex = id.to_hex();
        let parent = self.directory.open_child(namespace, true)?;
        if create {
            parent.create_child(&hex[..2], false)
        } else {
            parent.open_child(&hex[..2], true)
        }
    }

    /// Stream bytes from `reader` into the content-addressed store.
    ///
    /// Bytes are hashed with SHA-256 and compressed with zlib while being written to a
    /// create-only temporary file in the CAS directory. The record is published under the
    /// computed identifier using the same no-replace discipline as [`Self::put_content`].
    /// If the identifier already exists, the existing record is compared with the streamed
    /// bytes by decompressing both incrementally, without loading either into memory.
    ///
    /// The `limit` caps uncompressed bytes during streaming: a source that grows past it is
    /// refused and any temporary file is removed.
    ///
    /// # Errors
    ///
    /// Returns an error if the stream exceeds `limit`, the source cannot be read, the
    /// compressed record cannot be written or synced, or an existing record differs.
    pub fn put_content_from_reader<R: Read>(
        &self,
        mut reader: R,
        limit: usize,
    ) -> Result<ContentId> {
        let limit = limit.min(MAX_CAS_BYTES);
        let cas = self.directory.open_child("cas", true)?;
        let mut temp = cas.create_temp()?;
        let result = (|| -> Result<ContentId> {
            let mut hasher = Sha256::new();
            {
                // Compression level affects only the encoding, not the RFC 1950 format
                // or the content id; a fast level keeps large streaming captures cheap.
                let mut encoder = ZlibEncoder::new(temp.file(), Compression::fast());
                let mut chunk = vec![0_u8; CAS_STREAM_CHUNK];
                let mut total = 0_usize;
                loop {
                    let read = reader.read(&mut chunk)?;
                    if read == 0 {
                        break;
                    }
                    total = total.checked_add(read).ok_or_else(|| {
                        Error::UnsupportedRepository("streamed content is too large".to_owned())
                    })?;
                    if total > limit {
                        return Err(Error::UnsupportedRepository(format!(
                            "streamed content exceeds the {limit} byte limit"
                        )));
                    }
                    hasher.update(&chunk[..read]);
                    encoder.write_all(&chunk[..read])?;
                }
                encoder.finish()?;
            }
            temp.sync()?;
            let digest = hasher.finalize();
            let mut bytes = [0_u8; DIGEST_LEN];
            bytes.copy_from_slice(&digest);
            let id = ContentId(bytes);
            let dir = self.fanout_directory("cas", id, true)?;
            let name = record_name(id);
            if dir.exists(&name)? {
                verify_cas_equal(&dir, &name, &cas, temp.name(), limit, id)?;
                return Ok(id);
            }
            if cas.link_temp_new(temp.name(), dir.as_fd(), &name)? {
                dir.sync()?;
            } else {
                verify_cas_equal(&dir, &name, &cas, temp.name(), limit, id)?;
            }
            Ok(id)
        })();
        if result.is_err() {
            let _ = temp.remove();
        } else {
            temp.remove()?;
        }
        result
    }

    /// Stream CAS content to `writer`, verifying bounds and the content identifier.
    ///
    /// Decompression is incremental and enforces the compressed-size bound, the
    /// uncompressed `limit`, zlib stream end, absence of trailing bytes, Adler-32, and a
    /// final SHA-256 check against `id`. The writer only receives bytes from a verified
    /// record; when used with a staged worktree file, callers publish after this returns.
    ///
    /// # Errors
    ///
    /// Returns an error if the record is absent, unsafe, over a limit, truncated, has
    /// trailing bytes, fails decompression, or does not match `id`.
    pub fn read_content_to_writer<W: Write>(
        &self,
        id: ContentId,
        writer: W,
        limit: usize,
    ) -> Result<u64> {
        self.content_reader(id, limit)?.copy_to(writer)
    }

    /// Verify a CAS record by streaming it without retaining its bytes.
    pub(crate) fn verify_content_bounded(&self, id: ContentId, limit: usize) -> Result<u64> {
        self.content_reader(id, limit)?.copy_to(io::sink())
    }

    /// Open a bounded streaming reader over a CAS record.
    pub(crate) fn content_reader(
        &self,
        id: ContentId,
        limit: usize,
    ) -> Result<CasReader<Take<File>>> {
        let limit = limit.min(MAX_CAS_BYTES);
        let dir = self.fanout_directory("cas", id, false)?;
        let file = dir.open_regular_read(&record_name(id))?;
        let compressed_len = file.metadata()?.len();
        let compressed_limit = (limit as u64).saturating_add(CAS_ZLIB_OVERHEAD as u64);
        if compressed_len > compressed_limit {
            return Err(stream_record_too_large(id, compressed_limit));
        }
        Ok(CasReader::new(
            file.take(compressed_len),
            limit,
            compressed_len,
            id,
        ))
    }
}

/// An incremental zlib decoder for one CAS record.
///
/// The decoder verifies the compressed-size bound, uncompressed limit, stream end,
/// trailing bytes, and the SHA-256 content id while handing decompressed chunks to a
/// caller. It implements [`Read`] so it can be fed to streaming consumers such as Git
/// loose-object rehydration.
pub(crate) struct CasReader<R> {
    source: R,
    decoder: Decompress,
    input: Vec<u8>,
    in_pos: usize,
    in_len: usize,
    output: Vec<u8>,
    out_pos: usize,
    out_len: usize,
    eof: bool,
    ended: bool,
    verified: bool,
    limit: usize,
    total_out: u64,
    compressed_len: u64,
    id: ContentId,
    hasher: Option<Sha256>,
}

impl<R: Read> CasReader<R> {
    fn new(source: R, limit: usize, compressed_len: u64, id: ContentId) -> Self {
        Self {
            source,
            decoder: Decompress::new(true),
            input: vec![0_u8; CAS_STREAM_CHUNK],
            in_pos: 0,
            in_len: 0,
            output: vec![0_u8; CAS_STREAM_CHUNK],
            out_pos: 0,
            out_len: 0,
            eof: false,
            ended: false,
            verified: false,
            limit,
            total_out: 0,
            compressed_len,
            id,
            hasher: Some(Sha256::new()),
        }
    }

    /// Produce the next decompressed chunk, returning `0` at a verified stream end.
    fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.out_pos == self.out_len {
            if self.ended {
                return Ok(0);
            }
            loop {
                if self.in_pos == self.in_len && !self.eof {
                    self.in_len = self.source.read(&mut self.input)?;
                    self.in_pos = 0;
                    if self.in_len == 0 {
                        self.eof = true;
                    }
                }
                let before_in = self.decoder.total_in();
                let before_out = self.decoder.total_out();
                let status = self
                    .decoder
                    .decompress(
                        &self.input[self.in_pos..self.in_len],
                        &mut self.output,
                        FlushDecompress::None,
                    )
                    .map_err(|error| {
                        Error::CorruptRecovery(format!(
                            "corrupt compressed CAS content {}: {error}",
                            self.id
                        ))
                    })?;
                let consumed =
                    usize::try_from(self.decoder.total_in() - before_in).unwrap_or(usize::MAX);
                let produced =
                    usize::try_from(self.decoder.total_out() - before_out).unwrap_or(usize::MAX);
                self.in_pos += consumed;
                self.out_pos = 0;
                self.out_len = produced;
                self.total_out = self
                    .total_out
                    .checked_add(produced as u64)
                    .ok_or_else(|| self.limit_error())?;
                if self.total_out > self.limit as u64 {
                    return Err(self.limit_error());
                }
                if produced > 0 {
                    self.hasher
                        .as_mut()
                        .expect("hasher is taken only at stream end")
                        .update(&self.output[..produced]);
                }
                match status {
                    Status::StreamEnd => {
                        if self.decoder.total_in() != self.compressed_len {
                            return Err(Error::CorruptRecovery(format!(
                                "compressed CAS content {} has trailing bytes",
                                self.id
                            )));
                        }
                        let digest = self
                            .hasher
                            .take()
                            .expect("hasher is taken only once")
                            .finalize();
                        if digest.as_slice() != self.id.as_bytes() {
                            return Err(Error::CorruptRecovery(format!(
                                "recovery content {} has the wrong digest",
                                self.id
                            )));
                        }
                        self.verified = true;
                        self.ended = true;
                    }
                    Status::Ok | Status::BufError => {
                        if produced == 0 && consumed == 0 && self.eof {
                            return Err(Error::CorruptRecovery(format!(
                                "truncated compressed CAS content {}",
                                self.id
                            )));
                        }
                    }
                }
                if produced > 0 || self.ended {
                    break;
                }
            }
        }
        let count = buf.len().min(self.out_len - self.out_pos);
        buf[..count].copy_from_slice(&self.output[self.out_pos..self.out_pos + count]);
        self.out_pos += count;
        Ok(count)
    }

    fn limit_error(&self) -> Error {
        Error::CorruptRecovery(format!(
            "recovery content {} exceeds the {} byte limit",
            self.id, self.limit
        ))
    }

    /// Copy the verified, decompressed stream to `writer` and return its length.
    fn copy_to<W: Write>(mut self, mut writer: W) -> Result<u64> {
        let mut chunk = vec![0_u8; CAS_STREAM_CHUNK];
        loop {
            let read = self.read_chunk(&mut chunk)?;
            if read == 0 {
                break;
            }
            writer.write_all(&chunk[..read])?;
        }
        if !self.verified {
            return Err(Error::CorruptRecovery(format!(
                "truncated compressed CAS content {}",
                self.id
            )));
        }
        Ok(self.total_out)
    }
}

impl<R: Read> Read for CasReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read_chunk(buf).map_err(|error| match error {
            Error::Io(cause) => cause,
            other => io::Error::new(io::ErrorKind::InvalidData, other.to_string()),
        })
    }
}

fn stream_record_too_large(id: ContentId, limit: u64) -> Error {
    Error::CorruptRecovery(format!(
        "recovery record {id} exceeds the {limit} byte limit"
    ))
}

/// Compare two compressed CAS records by streaming their decompressed bytes in lockstep.
fn verify_cas_equal(
    existing: &Directory,
    name: &str,
    temp: &Directory,
    temp_name: &str,
    limit: usize,
    id: ContentId,
) -> Result<()> {
    let existing_file = existing.open_regular_read(name)?;
    let temp_file = temp.open_regular_read(temp_name)?;
    let existing_len = existing_file.metadata()?.len();
    let temp_len = temp_file.metadata()?.len();
    let compressed_limit = (limit as u64).saturating_add(CAS_ZLIB_OVERHEAD as u64);
    if existing_len > compressed_limit || temp_len > compressed_limit {
        return Err(stream_record_too_large(id, compressed_limit));
    }
    let mut left = CasReader::new(existing_file.take(existing_len), limit, existing_len, id);
    let mut right = CasReader::new(temp_file.take(temp_len), limit, temp_len, id);
    let mut left_buf = vec![0_u8; CAS_STREAM_CHUNK];
    let mut right_buf = vec![0_u8; CAS_STREAM_CHUNK];
    loop {
        // One decoder call can produce a different number of bytes for the same
        // content depending on the compression level used on disk, so fill each
        // comparison buffer to capacity before comparing fixed-size windows.
        let left_read = fill_chunk(&mut left, &mut left_buf)?;
        let right_read = fill_chunk(&mut right, &mut right_buf)?;
        if left_read != right_read || left_buf[..left_read] != right_buf[..right_read] {
            return Err(Error::CorruptRecovery(format!(
                "immutable record {name} has unexpected content"
            )));
        }
        if left_read == 0 {
            return Ok(());
        }
    }
}

/// Fill `buf` from `reader` across as many decoder steps as needed, or until stream end.
fn fill_chunk<R: Read>(reader: &mut CasReader<R>, buf: &mut [u8]) -> Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let read = reader.read_chunk(&mut buf[filled..])?;
        if read == 0 {
            break;
        }
        filled += read;
    }
    Ok(filled)
}

fn compress_cas(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(bytes)?;
    Ok(encoder.finish()?)
}

fn decompress_cas(compressed: &[u8], limit: usize, id: ContentId) -> Result<Vec<u8>> {
    let mut decoder = Decompress::new(true);
    let mut output = Vec::new();
    let mut chunk = [0_u8; 16 * 1024];
    loop {
        let consumed = usize::try_from(decoder.total_in()).unwrap_or(usize::MAX);
        let input = compressed.get(consumed..).unwrap_or(&[]);
        let before_in = decoder.total_in();
        let before_out = decoder.total_out();
        let status = decoder
            .decompress(input, &mut chunk, FlushDecompress::None)
            .map_err(|error| {
                Error::CorruptRecovery(format!("corrupt compressed CAS content {id}: {error}"))
            })?;
        let produced = usize::try_from(decoder.total_out() - before_out).unwrap_or(usize::MAX);
        let new_len = output.len().checked_add(produced).ok_or_else(|| {
            Error::CorruptRecovery(format!(
                "recovery content {id} exceeds the {limit} byte limit"
            ))
        })?;
        if new_len > limit {
            return Err(Error::CorruptRecovery(format!(
                "recovery content {id} exceeds the {limit} byte limit"
            )));
        }
        output.extend_from_slice(&chunk[..produced]);
        match status {
            Status::StreamEnd => {
                if decoder.total_in() != compressed.len() as u64 {
                    return Err(Error::CorruptRecovery(format!(
                        "compressed CAS content {id} has trailing bytes"
                    )));
                }
                return Ok(output);
            }
            Status::Ok | Status::BufError => {
                if decoder.total_in() == before_in && produced == 0 {
                    return Err(Error::CorruptRecovery(format!(
                        "truncated compressed CAS content {id}"
                    )));
                }
            }
        }
    }
}

fn read_cas_entry(dir: &Directory, name: &str, id: ContentId, limit: usize) -> Result<Vec<u8>> {
    let limit = limit.min(MAX_CAS_BYTES);
    let compressed_limit = limit.saturating_add(CAS_ZLIB_OVERHEAD);
    let compressed = dir.read(name, compressed_limit)?;
    let bytes = decompress_cas(&compressed, limit, id)?;
    verify_id(id, &bytes, "content")?;
    Ok(bytes)
}

fn required_entry<T>(entry: Result<T>, name: &str) -> Result<T> {
    entry.map_err(|error| match error {
        Error::Io(cause) if cause.kind() == io::ErrorKind::NotFound => Error::CorruptRecovery(
            format!("incomplete .git/git2 store: missing {name}. Archive the entire directory separately before adopting again"),
        ),
        error => error,
    })
}

/// The record's file name inside its fanout directory.
fn record_name(id: ContentId) -> String {
    id.to_hex()[2..].to_owned()
}

/// Encode the versioned, owner-private policy record.
fn policy_record(policy: CapturePolicy) -> Vec<u8> {
    let mut record = Vec::with_capacity(POLICY_MAGIC.len() + size_of::<u64>());
    record.extend_from_slice(POLICY_MAGIC);
    record.extend_from_slice(&policy.max_file_bytes.to_le_bytes());
    record
}

/// Decode and sanity-check the persisted policy record.
fn parse_policy(record: &[u8]) -> Result<CapturePolicy> {
    let expected = POLICY_MAGIC.len() + size_of::<u64>();
    if record.len() != expected {
        return Err(Error::CorruptRecovery(format!(
            "the policy record has {} bytes, expected {expected}",
            record.len()
        )));
    }
    if record[..POLICY_MAGIC.len()] != *POLICY_MAGIC {
        return Err(Error::CorruptRecovery(
            "the policy record has an invalid header".to_owned(),
        ));
    }
    let mut limit = [0_u8; size_of::<u64>()];
    limit.copy_from_slice(&record[POLICY_MAGIC.len()..]);
    let policy = CapturePolicy {
        max_file_bytes: u64::from_le_bytes(limit),
    };
    if policy.max_file_bytes > CapturePolicy::MAX_FILE_BYTES {
        return Err(Error::CorruptRecovery(format!(
            "the persisted eligible-file limit {} exceeds the {} byte bound",
            policy.max_file_bytes,
            CapturePolicy::MAX_FILE_BYTES
        )));
    }
    Ok(policy)
}

/// Add two encoded sizes, refusing the impossible overflow before allocation.
pub(crate) fn add_sizes(total: usize, addend: usize) -> Result<usize> {
    total
        .checked_add(addend)
        .ok_or_else(|| Error::CorruptRecovery("the encoded record size overflows".to_owned()))
}

/// Return one view field's length, refusing fields beyond the per-field cap.
pub(crate) fn checked_field(len: usize, noun: &str) -> Result<usize> {
    if len > MAX_FIELD_BYTES {
        return Err(Error::CorruptRecovery(format!(
            "the {noun} field is {len} bytes, above the {MAX_FIELD_BYTES} byte field limit"
        )));
    }
    Ok(len)
}

/// Refuse a declared count whose minimum encoding cannot fit in the remaining bytes.
pub(crate) fn check_count(
    count: usize,
    entry_bytes: usize,
    remaining: usize,
    noun: &str,
) -> Result<()> {
    let required = count.checked_mul(entry_bytes).ok_or_else(|| {
        Error::CorruptRecovery(format!("the {noun} count overflows the record size"))
    })?;
    if required > remaining {
        return Err(Error::CorruptRecovery(format!(
            "the {noun} count {count} needs {required} bytes but only {remaining} remain"
        )));
    }
    Ok(())
}

fn verify_id(expected: ContentId, bytes: &[u8], noun: &str) -> Result<()> {
    let actual = ContentId::for_bytes(bytes);
    if actual != expected {
        return Err(Error::CorruptRecovery(format!(
            "{noun} names {expected} but hashes to {actual}"
        )));
    }
    Ok(())
}

pub(crate) fn write_count(output: &mut Vec<u8>, count: usize) {
    output.extend_from_slice(&(count as u64).to_le_bytes());
}

pub(crate) fn write_bytes(output: &mut Vec<u8>, bytes: &[u8]) {
    output.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    output.extend_from_slice(bytes);
}

pub(crate) fn read_count(input: &mut &[u8]) -> Result<usize> {
    let count = read_u64(input)?;
    let count = usize::try_from(count).map_err(|_| {
        Error::CorruptRecovery("record count does not fit this platform".to_owned())
    })?;
    if count > MAX_RECORDS {
        return Err(Error::CorruptRecovery(format!(
            "record count {count} exceeds safety limit"
        )));
    }
    Ok(count)
}

pub(crate) fn read_bytes(input: &mut &[u8]) -> Result<BString> {
    let length = read_u64(input)?;
    let length = usize::try_from(length).map_err(|_| {
        Error::CorruptRecovery("field length does not fit this platform".to_owned())
    })?;
    if length > MAX_FIELD_BYTES {
        return Err(Error::CorruptRecovery(format!(
            "field length {length} exceeds safety limit"
        )));
    }
    Ok(BString::from(
        take_required(input, length, "byte field")?.to_vec(),
    ))
}

pub(crate) fn read_u64(input: &mut &[u8]) -> Result<u64> {
    let bytes = take_required(input, size_of::<u64>(), "integer")?;
    let mut value = [0_u8; size_of::<u64>()];
    value.copy_from_slice(bytes);
    Ok(u64::from_le_bytes(value))
}

pub(crate) fn read_content_id(input: &mut &[u8], noun: &str) -> Result<ContentId> {
    Ok(ContentId(read_fixed::<DIGEST_LEN>(input, noun)?))
}

pub(crate) fn read_fixed_bytes<'a>(
    input: &mut &'a [u8],
    length: usize,
    noun: &str,
) -> Result<&'a [u8]> {
    take_required(input, length, noun)
}

pub(crate) fn read_fixed<const N: usize>(input: &mut &[u8], noun: &str) -> Result<[u8; N]> {
    let mut bytes = [0_u8; N];
    bytes.copy_from_slice(take_required(input, N, noun)?);
    Ok(bytes)
}

pub(crate) fn take_byte(input: &mut &[u8]) -> Result<u8> {
    Ok(take_required(input, 1, "marker")?[0])
}

pub(crate) fn take_required<'a>(
    input: &mut &'a [u8],
    length: usize,
    noun: &str,
) -> Result<&'a [u8]> {
    take_exact(input, length).ok_or_else(|| Error::CorruptRecovery(format!("truncated {noun}")))
}

pub(crate) fn take_exact<'a>(input: &mut &'a [u8], length: usize) -> Option<&'a [u8]> {
    let (head, tail) = input.split_at_checked(length)?;
    *input = tail;
    Some(head)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_view(content: ContentId) -> View {
        View {
            head: BString::from(b"ref: refs/heads/main\n".to_vec()),
            refs: vec![(
                BString::from(b"refs/heads/main".to_vec()),
                BString::from(b"0000000000000000000000000000000000000000\n".to_vec()),
            )],
            index: Some(content),
            files: vec![FileRecord {
                path: BString::from(vec![b'n', 0xff]),
                kind: FileKind::Executable,
                content,
            }],
            retained_objects: Vec::new(),
            object_format: ObjectFormat::Sha1,
        }
    }

    #[test]
    fn view_round_trips_non_utf8_paths() {
        let view = sample_view(ContentId::for_bytes(b"content"));
        assert_eq!(View::decode(&view.encode().unwrap()).unwrap(), view);
    }

    #[test]
    fn content_and_views_are_deduplicated_and_verified() {
        let directory = tempfile::tempdir().unwrap();
        let store = RecoveryStore::initialize(directory.path(), CapturePolicy::default()).unwrap();
        assert_eq!(store.policy().unwrap(), CapturePolicy::default());
        let content = store.put_content(b"same bytes").unwrap();
        assert_eq!(store.put_content(b"same bytes").unwrap(), content);
        assert_eq!(store.read_content(content).unwrap(), b"same bytes");

        let view = sample_view(content);
        let id = store.put_view(&view).unwrap();
        assert_eq!(store.put_view(&view).unwrap(), id);
        assert_eq!(store.read_view(id).unwrap(), view);

        let operation = Operation {
            parent: None,
            before: id,
            after: id,
            kind: OperationKind::Adopt,
            timestamp_seconds: 123,
        };
        let operation_id = store.put_operation(&operation).unwrap();
        assert_eq!(store.read_operation(operation_id).unwrap(), operation);
        store.set_head(operation_id).unwrap();
        assert_eq!(store.head().unwrap(), operation_id);
        assert_eq!(store.current_view().unwrap(), id);
    }

    #[test]
    fn malformed_views_are_rejected() {
        let view = sample_view(ContentId::for_bytes(b"content"));
        let mut encoded = view.encode().unwrap();
        encoded.pop();
        assert!(matches!(
            View::decode(&encoded),
            Err(Error::CorruptRecovery(_))
        ));
    }

    #[test]
    fn view_truncations_are_refused() {
        let view = sample_view(ContentId::for_bytes(b"content"));
        let encoded = view.encode().unwrap();
        for end in 0..encoded.len() {
            assert!(
                View::decode(&encoded[..end]).is_err(),
                "truncation at {end}"
            );
        }
        assert_eq!(View::decode(&encoded).unwrap(), view);
    }

    #[test]
    fn advisory_lock_excludes_a_second_writer() {
        let directory = tempfile::tempdir().unwrap();
        let store = RecoveryStore::initialize(directory.path(), CapturePolicy::default()).unwrap();
        let first = store.try_lock().unwrap();
        assert!(store.try_lock().is_err());
        drop(first);
        assert!(store.try_lock().is_ok());
    }

    #[test]
    fn retained_objects_round_trip_and_reject_disorder() {
        let mut view = sample_view(ContentId::for_bytes(b"content"));
        view.retained_objects = vec![
            RetainedObject {
                oid: GitOid::from_bytes([0x11; SHA1_OID_LEN]),
                content: ContentId::for_bytes(b"first"),
            },
            RetainedObject {
                oid: GitOid::from_bytes([0x22; SHA1_OID_LEN]),
                content: ContentId::for_bytes(b"second"),
            },
        ];
        assert_eq!(View::decode(&view.encode().unwrap()).unwrap(), view);

        let mut descending = view.clone();
        descending.retained_objects.reverse();
        assert!(descending.encode().is_err());

        let mut encoded = view.encode().unwrap();
        let first_oid = encoded.len() - RETAINED_OBJECT_BYTES * 2;
        encoded[first_oid] = 0xff;
        assert!(View::decode(&encoded).is_err());
    }

    #[test]
    fn view_counts_are_bounded_by_remaining_bytes() {
        let mut claimed = VIEW_MAGIC.to_vec();
        claimed.extend_from_slice(&0_u64.to_le_bytes());
        claimed.extend_from_slice(&(MAX_RECORDS as u64).to_le_bytes());
        assert!(View::decode(&claimed).is_err());

        let mut oversize = sample_view(ContentId::for_bytes(b"content"));
        oversize.head = vec![0; MAX_FIELD_BYTES + 1].into();
        assert!(oversize.encode().is_err());
    }

    #[test]
    fn operations_are_bounded_and_reject_unknown_kinds() {
        let id = ContentId::for_bytes(b"view");
        let operation = Operation {
            parent: None,
            before: id,
            after: id,
            kind: OperationKind::Git2(vec![b'x'; MAX_OPERATION_BYTES].into()),
            timestamp_seconds: 0,
        };
        assert!(operation.encode().is_err());

        let mut huge = vec![0; MAX_OPERATION_BYTES + 1];
        huge[..OPERATION_MAGIC.len()].copy_from_slice(OPERATION_MAGIC);
        assert!(Operation::decode(&huge).is_err());

        let adopt = Operation {
            parent: None,
            before: id,
            after: id,
            kind: OperationKind::Adopt,
            timestamp_seconds: 0,
        };
        let mut unknown = adopt.encode().unwrap();
        let kind_byte = unknown.len() - 1;
        unknown[kind_byte] = 7;
        assert!(Operation::decode(&unknown).is_err());
    }

    #[test]
    fn policy_records_round_trip_within_bounds() {
        let record = policy_record(CapturePolicy::default());
        assert_eq!(parse_policy(&record).unwrap(), CapturePolicy::default());

        let mut tampered = record;
        *tampered.last_mut().unwrap() = 1;
        assert!(parse_policy(&tampered).is_err());

        assert!(CapturePolicy { max_file_bytes: 0 }.validate().is_ok());
        assert!(
            CapturePolicy {
                max_file_bytes: CapturePolicy::MAX_FILE_BYTES
            }
            .validate()
            .is_ok()
        );
        assert!(
            CapturePolicy {
                max_file_bytes: CapturePolicy::MAX_FILE_BYTES + 1
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn initialize_is_exclusive_and_preserves_legacy_stores() {
        for (marker, expected) in [(b"1\n".as_slice(), '1'), (b"2\n".as_slice(), '2')] {
            let git_dir = tempfile::tempdir().unwrap();
            let root = git_dir.path().join("git2");
            std::fs::create_dir(&root).unwrap();
            std::fs::write(root.join("format"), marker).unwrap();
            assert!(RecoveryStore::initialize(git_dir.path(), CapturePolicy::default()).is_err());
            assert!(matches!(
                RecoveryStore::open(git_dir.path()),
                Err(Error::UnsupportedRepository(message)) if message.contains(expected)
            ));
            assert_eq!(std::fs::read(root.join("format")).unwrap(), marker);
            assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        }
    }

    #[test]
    fn cas_bounded_read_rejects_decompression_over_limit() {
        let git_dir = tempfile::tempdir().unwrap();
        let store = RecoveryStore::initialize(git_dir.path(), CapturePolicy::default()).unwrap();
        let payload = vec![0_u8; 16_384];
        let id = store.put_content(&payload).unwrap();
        assert!(matches!(
            store.read_content_bounded(id, 1024),
            Err(Error::CorruptRecovery(_))
        ));
        assert_eq!(store.read_content_bounded(id, 16_384).unwrap(), payload);
    }

    #[test]
    fn initialize_refuses_oversize_policy_before_touching_disk() {
        let git_dir = tempfile::tempdir().unwrap();
        assert!(
            RecoveryStore::initialize(
                git_dir.path(),
                CapturePolicy {
                    max_file_bytes: CapturePolicy::MAX_FILE_BYTES + 1
                },
            )
            .is_err()
        );
        assert!(!git_dir.path().join("git2").exists());
    }

    #[test]
    fn exists_reports_store_presence_without_creating_it() {
        let git_dir = tempfile::tempdir().unwrap();
        assert!(!RecoveryStore::exists(git_dir.path()).unwrap());
        RecoveryStore::initialize(git_dir.path(), CapturePolicy::default()).unwrap();
        assert!(RecoveryStore::exists(git_dir.path()).unwrap());
        assert_eq!(
            std::fs::read_dir(git_dir.path().join("git2"))
                .unwrap()
                .count(),
            6
        );
    }

    #[test]
    fn horizon_stops_the_chain_before_a_pruned_parent() {
        let git_dir = tempfile::tempdir().unwrap();
        let store = RecoveryStore::initialize(git_dir.path(), CapturePolicy::default()).unwrap();
        let view = store
            .put_view(&sample_view(ContentId::for_bytes(b"content")))
            .unwrap();
        let root = store
            .put_operation(&Operation {
                parent: None,
                before: view,
                after: view,
                kind: OperationKind::Adopt,
                timestamp_seconds: 1,
            })
            .unwrap();
        let child = store
            .put_operation(&Operation {
                parent: Some(root),
                before: view,
                after: view,
                kind: OperationKind::Git2(BString::from(b"add".to_vec())),
                timestamp_seconds: 2,
            })
            .unwrap();
        store.set_head(child).unwrap();
        assert_eq!(store.chain().unwrap(), vec![child, root]);
        store.write_horizon(child).unwrap();
        assert_eq!(store.horizon().unwrap(), Some(child));
        assert_eq!(store.chain().unwrap(), vec![child]);
        // Simulate a successful collection of the parent.
        let hex = root.to_hex();
        let parent_path = git_dir
            .path()
            .join("git2/operations")
            .join(&hex[..2])
            .join(&hex[2..]);
        std::fs::remove_file(parent_path).unwrap();
        assert_eq!(store.chain().unwrap(), vec![child]);
        assert!(store.read_operation(root).is_err());
    }

    #[test]
    fn set_head_requires_the_referenced_views() {
        let git_dir = tempfile::tempdir().unwrap();
        let store = RecoveryStore::initialize(git_dir.path(), CapturePolicy::default()).unwrap();
        let missing = ContentId::for_bytes(b"missing view");
        let operation_id = store
            .put_operation(&Operation {
                parent: None,
                before: missing,
                after: missing,
                kind: OperationKind::Adopt,
                timestamp_seconds: 0,
            })
            .unwrap();
        assert!(store.set_head(operation_id).is_err());
        assert!(store.head().is_err());
    }
}
