//! Pure binary codecs, identifiers, and bounds for the format-4 recovery store.
//!
//! This module contains no filesystem or OS calls; it holds the content-addressed
//! types, prefix resolution, and bounded encode/decode logic shared across the
//! recovery store and transaction journal.

use std::fmt;
use std::str::FromStr;

use bstr::BString;
use sha2::{Digest as _, Sha256};

use crate::object::{GitOid, ObjectFormat};
use crate::{Error, Result};

/// The operation record header, unchanged from format 1.
pub(super) const OPERATION_MAGIC: &[u8] = b"git2-operation\0\x01";
/// The versioned operation record header carrying an optional label message.
pub(super) const OPERATION_MAGIC_V2: &[u8] = b"git2-operation\0\x02";
/// Maximum byte length of an explicit operation label message.
pub const MAX_OPERATION_MESSAGE_BYTES: usize = 64 * 1024;
/// The view record header introduced with format 2 (SHA-1 repositories).
pub(super) const VIEW_MAGIC: &[u8] = b"git2-view\0\x02";
/// The versioned view header for SHA-256 repositories: a format byte follows.
pub(super) const VIEW_MAGIC_V3: &[u8] = b"git2-view\0\x03";
/// The versioned view header that also records which reference backend the view came from.
pub(super) const VIEW_MAGIC_V4: &[u8] = b"git2-view\0\x04";
/// The versioned view header that records shallow boundary graft OIDs.
pub(super) const VIEW_MAGIC_V5: &[u8] = b"git2-view\0\x05";
/// The versioned view header that records multi-stage conflict pseudo-files (and optional shallow OIDs).
pub(super) const VIEW_MAGIC_V6: &[u8] = b"git2-view\0\x06";
/// Smallest possible encoded conflict pseudo-file entry: empty path plus digest.
const CONFLICT_PSEUDO_ENTRY_BYTES: usize = size_of::<u64>() + DIGEST_LEN;

/// The on-disk reference backend a repository uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefStorage {
    /// Loose reference files and `packed-refs`.
    Files,
    /// Git's `reftable/` stack.
    Reftable,
}

impl RefStorage {
    pub(super) const fn code(self) -> u8 {
        match self {
            Self::Files => 0,
            Self::Reftable => 1,
        }
    }

    pub(super) fn from_code(code: u8) -> Result<Self> {
        match code {
            0 => Ok(Self::Files),
            1 => Ok(Self::Reftable),
            other => Err(Error::CorruptRecovery(format!(
                "invalid view reference-storage code {other}"
            ))),
        }
    }
}
/// The versioned capture-policy record header.
pub(super) const POLICY_MAGIC: &[u8] = b"git2-policy\0\x01";
pub(crate) const DIGEST_LEN: usize = 32;
pub(super) const DIGEST_HEX_LEN: usize = DIGEST_LEN * 2;
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";
/// Shortest abbreviated recovery ID accepted by prefix resolution.
pub const MIN_PREFIX_HEX_LEN: usize = 8;
/// Length used when abbreviating IDs for human-readable output.
pub const SHORT_PREFIX_HEX_LEN: usize = 12;
pub(super) const SHA1_OID_LEN: usize = 20;
/// Safety cap on any declared record count.
pub(super) const MAX_RECORDS: usize = 10_000_000;
/// Largest single byte field inside a view record.
pub(crate) const MAX_FIELD_BYTES: usize = 16 * 1024 * 1024;
/// Largest whole view record.
pub(crate) const MAX_VIEW_BYTES: usize = 64 * 1024 * 1024;
/// Largest whole operation record; control records use the same limit.
pub(crate) const MAX_OPERATION_BYTES: usize = 1024 * 1024;
/// Largest single content-addressed payload.
pub(crate) const MAX_CAS_BYTES: usize = 1024 * 1024 * 1024;
/// Smallest possible encoded reference entry: two empty length prefixes.
const REFERENCE_ENTRY_BYTES: usize = size_of::<u64>() * 2;
/// Smallest possible encoded file entry: empty path, kind byte, digest.
const FILE_ENTRY_BYTES: usize = size_of::<u64>() + 1 + DIGEST_LEN;
/// One encoded retained-object map entry: raw object id plus raw content id.
pub(super) const RETAINED_OBJECT_BYTES: usize = SHA1_OID_LEN + DIGEST_LEN;

/// A SHA-256 identifier for bytes held by the recovery store.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContentId(pub(super) [u8; DIGEST_LEN]);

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
    pub(super) const fn directory(self) -> &'static str {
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
    /// Reference backend the view was captured from; restoring across backends is refused.
    pub ref_storage: RefStorage,
    /// Strictly ascending shallow graft commit IDs from `<common_dir>/shallow` (empty if unshallow).
    pub shallow_oids: Vec<GitOid>,
    /// Strictly ascending allowlisted conflict pseudo-files (`MERGE_HEAD`, `MERGE_MSG`,
    /// `CHERRY_PICK_HEAD`, `REVERT_HEAD`, `rebase-merge/*`, `rebase-apply/*`, `sequencer/*`).
    /// Non-empty lists emit `git2-view\0\x06`.
    pub conflict_pseudo: Vec<(BString, ContentId)>,
}

/// Validate that `path` names an allowlisted conflict pseudo-file inside a worktree's Git dir.
///
/// # Errors
///
/// Returns [`Error::CorruptRecovery`] if `path` escapes `.git/` or is outside the allowlist.
pub(crate) fn validate_conflict_pseudo_path(path: &[u8]) -> Result<()> {
    if path.is_empty()
        || path.starts_with(b"/")
        || path.ends_with(b"/")
        || path.ends_with(b".lock")
        || path.contains(&0)
    {
        return Err(Error::CorruptRecovery(format!(
            "invalid conflict pseudo-file path {:?}",
            BString::from(path)
        )));
    }
    let parts: Vec<&[u8]> = path.split(|&b| b == b'/').collect();
    for &part in &parts {
        if part.is_empty() || part == b"." || part == b".." || part.eq_ignore_ascii_case(b".git") {
            return Err(Error::CorruptRecovery(format!(
                "unsafe conflict pseudo-file path {:?}",
                BString::from(path)
            )));
        }
    }
    let allowed = match parts.as_slice() {
        [single] => matches!(
            *single,
            b"MERGE_HEAD"
                | b"MERGE_MSG"
                | b"MERGE_MODE"
                | b"AUTO_MERGE"
                | b"SQUASH_MSG"
                | b"CHERRY_PICK_HEAD"
                | b"REVERT_HEAD"
        ),
        [dir, ..] => *dir == b"rebase-apply" || *dir == b"rebase-merge" || *dir == b"sequencer",
        [] => false,
    };
    if !allowed {
        return Err(Error::CorruptRecovery(format!(
            "conflict pseudo-file path {:?} is outside allowlist",
            BString::from(path)
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewHeaderKind {
    Legacy,
    Shallow,
    Conflict,
}

/// Read a view header and return its object format, reference storage, header kind,
/// and remaining body bytes.
fn read_view_header(bytes: &[u8]) -> Result<(ObjectFormat, RefStorage, ViewHeaderKind, &[u8])> {
    let mut input = bytes;
    let magic = take_exact(&mut input, 11)
        .ok_or_else(|| Error::CorruptRecovery("view header is truncated".to_owned()))?;
    if magic == VIEW_MAGIC {
        return Ok((
            ObjectFormat::Sha1,
            RefStorage::Files,
            ViewHeaderKind::Legacy,
            input,
        ));
    }
    if magic == VIEW_MAGIC_V4 {
        let format = ObjectFormat::from_code(take_byte(&mut input)?)?;
        let storage = RefStorage::from_code(take_byte(&mut input)?)?;
        if storage != RefStorage::Reftable {
            return Err(Error::CorruptRecovery(
                "non-canonical view header: files-backed views use versions 2 and 3".to_owned(),
            ));
        }
        return Ok((format, storage, ViewHeaderKind::Legacy, input));
    }
    if magic == VIEW_MAGIC_V5 {
        let format = ObjectFormat::from_code(take_byte(&mut input)?)?;
        let storage = RefStorage::from_code(take_byte(&mut input)?)?;
        return Ok((format, storage, ViewHeaderKind::Shallow, input));
    }
    if magic == VIEW_MAGIC_V6 {
        let format = ObjectFormat::from_code(take_byte(&mut input)?)?;
        let storage = RefStorage::from_code(take_byte(&mut input)?)?;
        return Ok((format, storage, ViewHeaderKind::Conflict, input));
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
    Ok((format, RefStorage::Files, ViewHeaderKind::Legacy, input))
}

impl View {
    /// Return `true` when this view captures conflict/sequencer pseudo-state (`git2-view\0\x06`).
    #[must_use]
    pub fn has_conflicts(&self) -> bool {
        !self.conflict_pseudo.is_empty()
    }

    /// Encode this view in its versioned binary format.
    ///
    /// The exact encoded size is preflighted with checked arithmetic before any
    /// allocation, so a view beyond the record, field, or map-ordering bounds is
    /// refused without touching storage.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptRecovery`] if any field or the whole record exceeds the
    /// encoded-size bounds, or if the shallow, conflict-pseudo, or retained-object lists
    /// are not strictly sorted.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let size = self.encoded_size()?;
        let mut output = Vec::with_capacity(size);
        if !self.conflict_pseudo.is_empty() {
            output.extend_from_slice(VIEW_MAGIC_V6);
            output.push(self.object_format.code());
            output.push(self.ref_storage.code());
            write_count(&mut output, self.shallow_oids.len());
            for oid in &self.shallow_oids {
                if oid.format() != self.object_format {
                    return Err(Error::CorruptRecovery(format!(
                        "shallow object id {oid} format differs from view format {}",
                        self.object_format
                    )));
                }
                output.extend_from_slice(oid.as_slice());
            }
            write_count(&mut output, self.conflict_pseudo.len());
            for (path, content) in &self.conflict_pseudo {
                write_bytes(&mut output, path.as_ref());
                output.extend_from_slice(&content.0);
            }
        } else if self.shallow_oids.is_empty() {
            match (self.ref_storage, self.object_format) {
                (RefStorage::Files, ObjectFormat::Sha1) => output.extend_from_slice(VIEW_MAGIC),
                (RefStorage::Files, ObjectFormat::Sha256) => {
                    output.extend_from_slice(VIEW_MAGIC_V3);
                    output.push(self.object_format.code());
                }
                (RefStorage::Reftable, format) => {
                    output.extend_from_slice(VIEW_MAGIC_V4);
                    output.push(format.code());
                    output.push(self.ref_storage.code());
                }
            }
        } else {
            output.extend_from_slice(VIEW_MAGIC_V5);
            output.push(self.object_format.code());
            output.push(self.ref_storage.code());
            write_count(&mut output, self.shallow_oids.len());
            for oid in &self.shallow_oids {
                if oid.format() != self.object_format {
                    return Err(Error::CorruptRecovery(format!(
                        "shallow object id {oid} format differs from view format {}",
                        self.object_format
                    )));
                }
                output.extend_from_slice(oid.as_slice());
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
        let (format, storage, header_kind, mut input) = read_view_header(bytes)?;
        Self::decode_body(&mut input, format, storage, header_kind)
    }

    /// Decode a view and refuse a record whose object format differs from `expected`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptRecovery`] for malformed records or a cross-format mismatch.
    pub fn decode_for(bytes: &[u8], expected: ObjectFormat) -> Result<Self> {
        let (format, _, _, _) = read_view_header(bytes)?;
        if format != expected {
            return Err(Error::CorruptRecovery(format!(
                "view uses the {format} object format but the repository uses {expected}"
            )));
        }
        Self::decode(bytes)
    }

    fn decode_body(
        input: &mut &[u8],
        format: ObjectFormat,
        ref_storage: RefStorage,
        header_kind: ViewHeaderKind,
    ) -> Result<Self> {
        let (shallow_oids, conflict_pseudo) = match header_kind {
            ViewHeaderKind::Legacy => (Vec::new(), Vec::new()),
            ViewHeaderKind::Shallow => (decode_shallow_oids(input, format, false)?, Vec::new()),
            ViewHeaderKind::Conflict => (
                decode_shallow_oids(input, format, true)?,
                decode_conflict_pseudo(input)?,
            ),
        };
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
            ref_storage,
            shallow_oids,
            conflict_pseudo,
        })
    }

    /// Compute the exact encoded size, checking every bound first.
    fn encoded_size(&self) -> Result<usize> {
        for adjacent in self.shallow_oids.windows(2) {
            if adjacent[0] >= adjacent[1] {
                return Err(Error::CorruptRecovery(
                    "shallow object ids must strictly increase".to_owned(),
                ));
            }
        }
        for oid in &self.shallow_oids {
            if oid.is_zero() || oid.format() != self.object_format {
                return Err(Error::CorruptRecovery(
                    "shallow object id is invalid for view format".to_owned(),
                ));
            }
        }
        for adjacent in self.conflict_pseudo.windows(2) {
            if adjacent[0].0 >= adjacent[1].0 {
                return Err(Error::CorruptRecovery(
                    "conflict pseudo-file paths must strictly increase".to_owned(),
                ));
            }
        }
        for (path, _) in &self.conflict_pseudo {
            validate_conflict_pseudo_path(path.as_slice())?;
        }
        for adjacent in self.retained_objects.windows(2) {
            if adjacent[0].oid >= adjacent[1].oid {
                return Err(Error::CorruptRecovery(
                    "the retained-object map must strictly increase by object id".to_owned(),
                ));
            }
        }
        check_view_size_for_conflict(
            self.head.len(),
            &self.refs,
            self.index.is_some(),
            self.files.iter().map(|file| file.path.len()),
            self.retained_objects.len(),
            self.object_format,
            self.ref_storage,
            self.shallow_oids.len(),
            &self.conflict_pseudo,
        )
    }
}

fn decode_shallow_oids(
    input: &mut &[u8],
    format: ObjectFormat,
    allow_empty: bool,
) -> Result<Vec<GitOid>> {
    let shallow_count = read_count(input)?;
    if !allow_empty && shallow_count == 0 {
        return Err(Error::CorruptRecovery(
            "non-canonical v5 view has zero shallow OIDs".to_owned(),
        ));
    }
    check_count(shallow_count, format.raw_len(), input.len(), "shallow OID")?;
    let mut oids = Vec::with_capacity(shallow_count);
    let mut previous: Option<GitOid> = None;
    for _ in 0..shallow_count {
        let oid = GitOid::from_raw(
            read_fixed_bytes(input, format.raw_len(), "shallow object id")?,
            format,
        )?;
        if oid.is_zero() {
            return Err(Error::CorruptRecovery(
                "shallow object id cannot be zero".to_owned(),
            ));
        }
        if previous.is_some_and(|value| value >= oid) {
            return Err(Error::CorruptRecovery(
                "shallow object ids must strictly increase".to_owned(),
            ));
        }
        previous = Some(oid);
        oids.push(oid);
    }
    Ok(oids)
}

fn decode_conflict_pseudo(input: &mut &[u8]) -> Result<Vec<(BString, ContentId)>> {
    let count = read_count(input)?;
    if count == 0 {
        return Err(Error::CorruptRecovery(
            "non-canonical v6 view has zero conflict pseudo-files".to_owned(),
        ));
    }
    check_count(
        count,
        CONFLICT_PSEUDO_ENTRY_BYTES,
        input.len(),
        "conflict pseudo-file",
    )?;
    let mut entries = Vec::with_capacity(count);
    let mut previous: Option<BString> = None;
    for _ in 0..count {
        let path = read_bytes(input)?;
        validate_conflict_pseudo_path(path.as_slice())?;
        if previous.as_ref().is_some_and(|prev| *prev >= path) {
            return Err(Error::CorruptRecovery(
                "conflict pseudo-file paths must strictly increase".to_owned(),
            ));
        }
        previous = Some(path.clone());
        let content = read_content_id(input, "conflict pseudo-file digest")?;
        entries.push((path, content));
    }
    Ok(entries)
}

/// Check view bounds including optional shallow graft OIDs.
#[allow(clippy::too_many_arguments)]
pub(crate) fn check_view_size_for_shallow(
    head_len: usize,
    refs: &[(BString, BString)],
    has_index: bool,
    path_lengths: impl Iterator<Item = usize>,
    retained_count: usize,
    format: ObjectFormat,
    ref_storage: RefStorage,
    shallow_count: usize,
) -> Result<usize> {
    check_view_size_for_conflict(
        head_len,
        refs,
        has_index,
        path_lengths,
        retained_count,
        format,
        ref_storage,
        shallow_count,
        &[],
    )
}

/// Check view bounds including optional shallow graft OIDs and v6 conflict pseudo-files.
#[allow(clippy::too_many_arguments)]
pub(crate) fn check_view_size_for_conflict(
    head_len: usize,
    refs: &[(BString, BString)],
    has_index: bool,
    path_lengths: impl Iterator<Item = usize>,
    retained_count: usize,
    format: ObjectFormat,
    ref_storage: RefStorage,
    shallow_count: usize,
    conflict_pseudo: &[(BString, ContentId)],
) -> Result<usize> {
    let retained_bytes = SHA1_OID_LEN + DIGEST_LEN + (format.raw_len() - SHA1_OID_LEN);
    let header_len = if !conflict_pseudo.is_empty() {
        let shallow_bytes = shallow_count
            .checked_mul(format.raw_len())
            .and_then(|bytes| bytes.checked_add(size_of::<u64>()))
            .ok_or_else(|| {
                Error::CorruptRecovery("shallow object list exceeds the encodable size".to_owned())
            })?;
        let mut pseudo_bytes = size_of::<u64>();
        for (path, _) in conflict_pseudo {
            pseudo_bytes = add_sizes(pseudo_bytes, CONFLICT_PSEUDO_ENTRY_BYTES)?;
            pseudo_bytes = add_sizes(
                pseudo_bytes,
                checked_field(path.len(), "conflict pseudo-file path")?,
            )?;
        }
        add_sizes(
            VIEW_MAGIC.len() + 2,
            add_sizes(shallow_bytes, pseudo_bytes)?,
        )?
    } else if shallow_count > 0 {
        let shallow_bytes = shallow_count
            .checked_mul(format.raw_len())
            .and_then(|bytes| bytes.checked_add(size_of::<u64>()))
            .ok_or_else(|| {
                Error::CorruptRecovery("shallow object list exceeds the encodable size".to_owned())
            })?;
        VIEW_MAGIC.len() + 2 + shallow_bytes
    } else {
        match ref_storage {
            RefStorage::Files => VIEW_MAGIC.len() + usize::from(format == ObjectFormat::Sha256),
            RefStorage::Reftable => VIEW_MAGIC.len() + 2,
        }
    };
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
    Watch,
}

/// An immutable transition between two recovery views.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Operation {
    pub parent: Option<ContentId>,
    pub before: ContentId,
    pub after: ContentId,
    pub kind: OperationKind,
    pub timestamp_seconds: i64,
    /// Optional human/script label (encodes using `git2-operation\0\x02` when present).
    pub message: Option<BString>,
}

/// Validate an explicit operation label message.
///
/// Labels must be non-empty, contain non-whitespace content, contain no NUL bytes,
/// and fit within [`MAX_OPERATION_MESSAGE_BYTES`].
pub(crate) fn validate_operation_message(bytes: &[u8]) -> Result<()> {
    if bytes.is_empty() || bytes.iter().all(u8::is_ascii_whitespace) {
        return Err(Error::UnsupportedRepository(
            "checkpoint message must not be empty or whitespace only".to_owned(),
        ));
    }
    if bytes.contains(&0) {
        return Err(Error::UnsupportedRepository(
            "checkpoint message must not contain NUL bytes".to_owned(),
        ));
    }
    if bytes.len() > MAX_OPERATION_MESSAGE_BYTES {
        return Err(Error::UnsupportedRepository(format!(
            "checkpoint message of {} bytes exceeds the {MAX_OPERATION_MESSAGE_BYTES} byte limit",
            bytes.len()
        )));
    }
    Ok(())
}

impl Operation {
    /// Encode this operation in its versioned binary format (`v1` without a message, `v2` with one).
    ///
    /// The exact encoded size is preflighted with checked arithmetic before any
    /// allocation, so an operation beyond the whole-record limit is refused without
    /// touching storage.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptRecovery`] if the encoded record would exceed the
    /// whole-operation limit or if an attached message is invalid.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let command: Option<&[u8]> = match &self.kind {
            OperationKind::Git2(command) => Some(command.as_ref()),
            OperationKind::Adopt | OperationKind::ExternalGit | OperationKind::Watch => None,
        };
        let magic = if let Some(message) = &self.message {
            validate_operation_message(message.as_ref()).map_err(|error| match error {
                Error::UnsupportedRepository(msg) => Error::CorruptRecovery(msg),
                other => other,
            })?;
            OPERATION_MAGIC_V2
        } else {
            OPERATION_MAGIC
        };
        let mut total = magic.len() + 1 + DIGEST_LEN * 2 + size_of::<i64>() + 1;
        if self.parent.is_some() {
            total += DIGEST_LEN;
        }
        if let Some(command) = command {
            total = add_sizes(total, add_sizes(size_of::<u64>(), command.len())?)?;
        }
        if let Some(message) = &self.message {
            total = add_sizes(total, add_sizes(size_of::<u64>(), message.len())?)?;
        }
        if total > MAX_OPERATION_BYTES {
            return Err(Error::CorruptRecovery(format!(
                "the encoded operation is {total} bytes, above the {MAX_OPERATION_BYTES} byte record limit"
            )));
        }
        let mut output = Vec::with_capacity(total);
        output.extend_from_slice(magic);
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
            OperationKind::Watch => output.push(4),
        }
        if let Some(message) = &self.message {
            write_bytes(&mut output, message.as_ref());
        }
        debug_assert_eq!(output.len(), total);
        Ok(output)
    }

    /// Decode and validate a v1 or v2 operation record.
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
        let magic = take_exact(&mut input, OPERATION_MAGIC.len())
            .ok_or_else(|| Error::CorruptRecovery("invalid operation header".to_owned()))?;
        let has_message = if magic == OPERATION_MAGIC {
            false
        } else if magic == OPERATION_MAGIC_V2 {
            true
        } else {
            return Err(Error::CorruptRecovery(
                "invalid operation header".to_owned(),
            ));
        };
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
            4 => OperationKind::Watch,
            code => {
                return Err(Error::CorruptRecovery(format!(
                    "unknown operation kind {code}"
                )));
            }
        };
        let message = if has_message {
            let msg = read_bytes(&mut input)?;
            validate_operation_message(msg.as_ref()).map_err(|error| match error {
                Error::UnsupportedRepository(text) => Error::CorruptRecovery(text),
                other => other,
            })?;
            Some(msg)
        } else {
            None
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
            message,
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
    pub(super) const MAX_FILE_BYTES: u64 = 1024 * 1024 * 1024;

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

/// Encode the versioned, owner-private policy record.
pub(super) fn policy_record(policy: CapturePolicy) -> Vec<u8> {
    let mut record = Vec::with_capacity(POLICY_MAGIC.len() + size_of::<u64>());
    record.extend_from_slice(POLICY_MAGIC);
    record.extend_from_slice(&policy.max_file_bytes.to_le_bytes());
    record
}

/// Decode and sanity-check the persisted policy record.
pub(super) fn parse_policy(record: &[u8]) -> Result<CapturePolicy> {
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

pub(super) fn verify_id(expected: ContentId, bytes: &[u8], noun: &str) -> Result<()> {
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
