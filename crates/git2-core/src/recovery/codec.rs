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

#[cfg(test)]
pub(super) use git2_kernel::codecs::SHA1_OID_LEN;
#[cfg(test)]
pub(super) use git2_kernel::codecs::framing::MAX_RECORDS;
pub use git2_kernel::codecs::recovery::MAX_OPERATION_MESSAGE_BYTES;
pub(super) use git2_kernel::codecs::recovery::POLICY_MAGIC;
#[cfg(test)]
pub(super) use git2_kernel::codecs::recovery::{OPERATION_MAGIC, VIEW_MAGIC};

/// The on-disk reference backend a repository uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefStorage {
    /// Loose reference files and `packed-refs`.
    Files,
    /// Git's `reftable/` stack.
    Reftable,
}

pub(crate) const DIGEST_LEN: usize = git2_kernel::codecs::DIGEST_LEN;
pub(super) const DIGEST_HEX_LEN: usize = DIGEST_LEN * 2;
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";
/// Shortest abbreviated recovery ID accepted by prefix resolution.
pub const MIN_PREFIX_HEX_LEN: usize = git2_kernel::path_guard::MIN_PREFIX_HEX_LEN;
/// Length used when abbreviating IDs for human-readable output.
pub const SHORT_PREFIX_HEX_LEN: usize = 12;
/// Largest single byte field inside a view record.
pub(crate) const MAX_FIELD_BYTES: usize = git2_kernel::codecs::framing::MAX_FIELD_BYTES;
/// Largest whole view record.
pub(crate) const MAX_VIEW_BYTES: usize = git2_kernel::codecs::framing::MAX_VIEW_BYTES;
/// Largest whole operation record; control records use the same limit.
pub(crate) const MAX_OPERATION_BYTES: usize = git2_kernel::codecs::framing::MAX_OPERATION_BYTES;
/// Largest single content-addressed payload.
pub(crate) const MAX_CAS_BYTES: usize = git2_kernel::codecs::framing::MAX_CAS_BYTES;
/// One encoded retained-object map entry: raw object id plus raw content id.
#[cfg(test)]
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
    Ok(git2_kernel::path_guard::validate_conflict_pseudo_path(
        path,
    )?)
}

fn to_kernel_format(format: ObjectFormat) -> git2_kernel::codecs::KernelObjectFormat {
    match format {
        ObjectFormat::Sha1 => git2_kernel::codecs::KernelObjectFormat::Sha1,
        ObjectFormat::Sha256 => git2_kernel::codecs::KernelObjectFormat::Sha256,
    }
}

fn from_kernel_format(format: git2_kernel::codecs::KernelObjectFormat) -> ObjectFormat {
    match format {
        git2_kernel::codecs::KernelObjectFormat::Sha1 => ObjectFormat::Sha1,
        git2_kernel::codecs::KernelObjectFormat::Sha256 => ObjectFormat::Sha256,
    }
}

fn to_kernel_ref_storage(storage: RefStorage) -> git2_kernel::codecs::KernelRefStorage {
    match storage {
        RefStorage::Files => git2_kernel::codecs::KernelRefStorage::Files,
        RefStorage::Reftable => git2_kernel::codecs::KernelRefStorage::Reftable,
    }
}

fn from_kernel_ref_storage(storage: git2_kernel::codecs::KernelRefStorage) -> RefStorage {
    match storage {
        git2_kernel::codecs::KernelRefStorage::Files => RefStorage::Files,
        git2_kernel::codecs::KernelRefStorage::Reftable => RefStorage::Reftable,
    }
}

fn to_kernel_file_kind(kind: FileKind) -> git2_kernel::codecs::KernelFileKind {
    match kind {
        FileKind::Regular => git2_kernel::codecs::KernelFileKind::Regular,
        FileKind::Executable => git2_kernel::codecs::KernelFileKind::Executable,
        FileKind::Symlink => git2_kernel::codecs::KernelFileKind::Symlink,
    }
}

fn from_kernel_file_kind(kind: git2_kernel::codecs::KernelFileKind) -> FileKind {
    match kind {
        git2_kernel::codecs::KernelFileKind::Regular => FileKind::Regular,
        git2_kernel::codecs::KernelFileKind::Executable => FileKind::Executable,
        git2_kernel::codecs::KernelFileKind::Symlink => FileKind::Symlink,
    }
}

fn to_kernel_oid(oid: GitOid) -> Result<git2_kernel::codecs::KernelOid> {
    Ok(git2_kernel::codecs::KernelOid::from_raw(
        oid.as_slice(),
        to_kernel_format(oid.format()),
    )?)
}

fn from_kernel_oid(oid: git2_kernel::codecs::KernelOid) -> Result<GitOid> {
    GitOid::from_raw(oid.as_slice(), from_kernel_format(oid.format))
}

impl View {
    /// Return `true` when this view captures conflict/sequencer pseudo-state (`git2-view\0\x06`).
    #[must_use]
    pub fn has_conflicts(&self) -> bool {
        !self.conflict_pseudo.is_empty()
    }

    /// Encode this view in its versioned binary format via `git2-kernel`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptRecovery`] if any field or the whole record exceeds the
    /// encoded-size bounds, or if the shallow, conflict-pseudo, or retained-object lists
    /// are not strictly sorted.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut shallow_oids = Vec::with_capacity(self.shallow_oids.len());
        for &oid in &self.shallow_oids {
            shallow_oids.push(to_kernel_oid(oid)?);
        }
        let mut retained_objects = Vec::with_capacity(self.retained_objects.len());
        for r in &self.retained_objects {
            retained_objects.push(git2_kernel::codecs::recovery::KernelRetainedObject {
                oid: to_kernel_oid(r.oid)?,
                content: r.content.0,
            });
        }
        let kv = git2_kernel::codecs::recovery::KernelView {
            head: self.head.as_slice().to_vec(),
            refs: self
                .refs
                .iter()
                .map(|(n, v)| (n.as_slice().to_vec(), v.as_slice().to_vec()))
                .collect(),
            index: self.index.map(|id| id.0),
            files: self
                .files
                .iter()
                .map(|f| git2_kernel::codecs::recovery::KernelFileRecord {
                    path: f.path.as_slice().to_vec(),
                    kind: to_kernel_file_kind(f.kind),
                    content: f.content.0,
                })
                .collect(),
            retained_objects,
            object_format: to_kernel_format(self.object_format),
            ref_storage: to_kernel_ref_storage(self.ref_storage),
            shallow_oids,
            conflict_pseudo: self
                .conflict_pseudo
                .iter()
                .map(|(p, c)| (p.as_slice().to_vec(), c.0))
                .collect(),
        };
        Ok(kv.encode()?)
    }

    /// Decode and validate a v2–v6 binary view via `git2-kernel`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptRecovery`] if the record is oversized, truncated, or malformed.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let kv = git2_kernel::codecs::recovery::KernelView::decode(bytes)?;
        let mut shallow_oids = Vec::with_capacity(kv.shallow_oids.len());
        for oid in kv.shallow_oids {
            shallow_oids.push(from_kernel_oid(oid)?);
        }
        let mut retained_objects = Vec::with_capacity(kv.retained_objects.len());
        for r in kv.retained_objects {
            retained_objects.push(RetainedObject {
                oid: from_kernel_oid(r.oid)?,
                content: ContentId(r.content),
            });
        }
        Ok(Self {
            head: BString::from(kv.head),
            refs: kv
                .refs
                .into_iter()
                .map(|(n, v)| (BString::from(n), BString::from(v)))
                .collect(),
            index: kv.index.map(ContentId),
            files: kv
                .files
                .into_iter()
                .map(|f| FileRecord {
                    path: BString::from(f.path),
                    kind: from_kernel_file_kind(f.kind),
                    content: ContentId(f.content),
                })
                .collect(),
            retained_objects,
            object_format: from_kernel_format(kv.object_format),
            ref_storage: from_kernel_ref_storage(kv.ref_storage),
            shallow_oids,
            conflict_pseudo: kv
                .conflict_pseudo
                .into_iter()
                .map(|(p, c)| (BString::from(p), ContentId(c)))
                .collect(),
        })
    }

    /// Decode a view and refuse a record whose object format differs from `expected`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptRecovery`] for malformed records or a cross-format mismatch.
    pub fn decode_for(bytes: &[u8], expected: ObjectFormat) -> Result<Self> {
        let (kformat, _, _, _) = git2_kernel::codecs::recovery::read_view_header(bytes)?;
        let format = from_kernel_format(kformat);
        if format != expected {
            return Err(Error::CorruptRecovery(format!(
                "view uses the {format} object format but the repository uses {expected}"
            )));
        }
        Self::decode(bytes)
    }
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
    let conflict_lens: Vec<usize> = conflict_pseudo.iter().map(|(p, _)| p.len()).collect();
    Ok(git2_kernel::codecs::recovery::check_view_encoded_size(
        head_len,
        refs.iter().map(|(n, v)| (n.len(), v.len())),
        has_index,
        path_lengths,
        retained_count,
        to_kernel_format(format),
        to_kernel_ref_storage(ref_storage),
        shallow_count,
        &conflict_lens,
    )?)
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
    Ok(git2_kernel::codecs::recovery::validate_operation_message(
        bytes,
    )?)
}

impl Operation {
    /// Encode this operation in its versioned binary format (`v1` without a message, `v2` with one)
    /// via `git2-kernel`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptRecovery`] if the encoded record would exceed the
    /// whole-operation limit or if an attached message is invalid.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let kind = match &self.kind {
            OperationKind::Adopt => git2_kernel::codecs::recovery::KernelOperationKind::Adopt,
            OperationKind::ExternalGit => {
                git2_kernel::codecs::recovery::KernelOperationKind::ExternalGit
            }
            OperationKind::Git2(cmd) => {
                git2_kernel::codecs::recovery::KernelOperationKind::Git2(cmd.as_slice().to_vec())
            }
            OperationKind::Watch => git2_kernel::codecs::recovery::KernelOperationKind::Watch,
        };
        let kop = git2_kernel::codecs::recovery::KernelOperation {
            parent: self.parent.map(|id| id.0),
            before: self.before.0,
            after: self.after.0,
            kind,
            timestamp_seconds: self.timestamp_seconds,
            message: self.message.as_ref().map(|m| m.as_slice().to_vec()),
        };
        Ok(kop.encode()?)
    }

    /// Decode and validate a v1 or v2 operation record via `git2-kernel`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptRecovery`] if the record is oversized, truncated, or malformed.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let kop = git2_kernel::codecs::recovery::KernelOperation::decode(bytes)?;
        let kind = match kop.kind {
            git2_kernel::codecs::recovery::KernelOperationKind::Adopt => OperationKind::Adopt,
            git2_kernel::codecs::recovery::KernelOperationKind::ExternalGit => {
                OperationKind::ExternalGit
            }
            git2_kernel::codecs::recovery::KernelOperationKind::Git2(cmd) => {
                OperationKind::Git2(BString::from(cmd))
            }
            git2_kernel::codecs::recovery::KernelOperationKind::Watch => OperationKind::Watch,
        };
        Ok(Self {
            parent: kop.parent.map(ContentId),
            before: ContentId(kop.before),
            after: ContentId(kop.after),
            kind,
            timestamp_seconds: kop.timestamp_seconds,
            message: kop.message.map(BString::from),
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
    const DEFAULT_MAX_FILE_BYTES: u64 = git2_kernel::codecs::recovery::DEFAULT_POLICY_FILE_BYTES;
    /// The fixed implementation cap: no configuration may exceed 1 GiB.
    #[cfg(test)]
    pub(super) const MAX_FILE_BYTES: u64 = git2_kernel::codecs::recovery::MAX_POLICY_FILE_BYTES;

    /// Validate that this policy is within the implementation bounds via `git2-kernel`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnsupportedRepository`] if the limit exceeds 1 GiB.
    pub fn validate(self) -> Result<Self> {
        let _ = git2_kernel::codecs::recovery::KernelCapturePolicy {
            max_file_bytes: self.max_file_bytes,
        }
        .validate()?;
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

/// Encode the versioned, owner-private policy record via `git2-kernel`.
pub(super) fn policy_record(policy: CapturePolicy) -> Vec<u8> {
    git2_kernel::codecs::recovery::encode_policy(
        git2_kernel::codecs::recovery::KernelCapturePolicy {
            max_file_bytes: policy.max_file_bytes,
        },
    )
}

/// Decode and sanity-check the persisted policy record via `git2-kernel`.
pub(super) fn parse_policy(record: &[u8]) -> Result<CapturePolicy> {
    let p = git2_kernel::codecs::recovery::decode_policy(record)?;
    Ok(CapturePolicy {
        max_file_bytes: p.max_file_bytes,
    })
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

pub(crate) fn take_byte(input: &mut &[u8]) -> Result<u8> {
    Ok(git2_kernel::codecs::framing::take_byte(input)?)
}

pub(crate) fn take_exact<'a>(input: &mut &'a [u8], length: usize) -> Option<&'a [u8]> {
    git2_kernel::codecs::framing::take_exact(input, length)
}
