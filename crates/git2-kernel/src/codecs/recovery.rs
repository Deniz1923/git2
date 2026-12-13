//! Pure binary codecs for `CapturePolicy`, `Operation` (v1–v2), and `View` (v2–v6).

use alloc::vec::Vec;
use core::mem::size_of;

use super::framing::{
    add_sizes, check_count, checked_field, read_bytes, read_count, read_fixed, read_fixed_bytes,
    take_byte, take_exact, take_required, write_bytes, write_count, MAX_OPERATION_BYTES,
    MAX_VIEW_BYTES,
};
use super::{
    Digest32, KernelFileKind, KernelObjectFormat, KernelOid, KernelRefStorage, DIGEST_LEN,
    SHA1_OID_LEN,
};
use crate::error::{k_corrupt, k_unsupported, KernelError, KernelResult};
use crate::path_guard::validate_conflict_pseudo_path;

/// Versioned capture-policy record header.
pub const POLICY_MAGIC: &[u8] = b"git2-policy\0\x01";
/// Maximum byte length of an explicit operation label message.
pub const MAX_OPERATION_MESSAGE_BYTES: usize = 64 * 1024;
/// Operation record header (v1, no message).
pub const OPERATION_MAGIC: &[u8] = b"git2-operation\0\x01";
/// Operation record header (v2, carries label message).
pub const OPERATION_MAGIC_V2: &[u8] = b"git2-operation\0\x02";
/// View record headers (v2–v6).
pub const VIEW_MAGIC: &[u8] = b"git2-view\0\x02";
pub const VIEW_MAGIC_V3: &[u8] = b"git2-view\0\x03";
pub const VIEW_MAGIC_V4: &[u8] = b"git2-view\0\x04";
pub const VIEW_MAGIC_V5: &[u8] = b"git2-view\0\x05";
pub const VIEW_MAGIC_V6: &[u8] = b"git2-view\0\x06";

/// Smallest possible encoded reference entry: two empty length prefixes.
const REFERENCE_ENTRY_BYTES: usize = size_of::<u64>() * 2;
/// Smallest possible encoded file entry: empty path, kind byte, digest.
const FILE_ENTRY_BYTES: usize = size_of::<u64>() + 1 + DIGEST_LEN;
/// Base retained-object entry size for SHA-1.
const RETAINED_OBJECT_BYTES: usize = SHA1_OID_LEN + DIGEST_LEN;
/// Smallest possible encoded conflict pseudo-file entry: empty path plus digest.
const CONFLICT_PSEUDO_ENTRY_BYTES: usize = size_of::<u64>() + DIGEST_LEN;

/// Fixed implementation cap for `CapturePolicy`: 1 GiB.
pub const MAX_POLICY_FILE_BYTES: u64 = 1024 * 1024 * 1024;
/// Default `CapturePolicy` eligible-file cap: 100 MiB.
pub const DEFAULT_POLICY_FILE_BYTES: u64 = 100 * 1024 * 1024;

/// Pure capture policy record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KernelCapturePolicy {
    pub max_file_bytes: u64,
}

impl KernelCapturePolicy {
    /// Validate that `max_file_bytes <= MAX_POLICY_FILE_BYTES`.
    ///
    /// # Errors
    ///
    /// Returns [`KernelError::Unsupported`] if the limit exceeds 1 GiB.
    pub fn validate(self) -> KernelResult<Self> {
        if self.max_file_bytes > MAX_POLICY_FILE_BYTES {
            return Err(k_unsupported!(
                "the eligible-file limit {} exceeds the 1 GiB implementation cap",
                self.max_file_bytes
            ));
        }
        Ok(self)
    }
}

/// Encode the versioned, owner-private policy record.
#[must_use]
pub fn encode_policy(policy: KernelCapturePolicy) -> Vec<u8> {
    let mut record = Vec::with_capacity(POLICY_MAGIC.len() + size_of::<u64>());
    record.extend_from_slice(POLICY_MAGIC);
    record.extend_from_slice(&policy.max_file_bytes.to_le_bytes());
    record
}

/// Decode and validate a persisted policy record.
///
/// # Errors
///
/// Returns [`KernelError::Corrupt`] on bad length, bad magic, or limit exceeding 1 GiB.
pub fn decode_policy(record: &[u8]) -> KernelResult<KernelCapturePolicy> {
    let expected = POLICY_MAGIC.len() + size_of::<u64>();
    if record.len() != expected {
        return Err(k_corrupt!(
            "the policy record has {} bytes, expected {expected}",
            record.len()
        ));
    }
    if !super::framing::magic_eq(&record[..POLICY_MAGIC.len()], POLICY_MAGIC) {
        return Err(KernelError::Corrupt(
            "the policy record has an invalid header".into(),
        ));
    }
    let mut limit = [0_u8; size_of::<u64>()];
    limit.copy_from_slice(&record[POLICY_MAGIC.len()..]);
    let policy = KernelCapturePolicy {
        max_file_bytes: u64::from_le_bytes(limit),
    };
    if policy.max_file_bytes > MAX_POLICY_FILE_BYTES {
        return Err(k_corrupt!(
            "the persisted eligible-file limit {} exceeds the {MAX_POLICY_FILE_BYTES} byte bound",
            policy.max_file_bytes
        ));
    }
    Ok(policy)
}

/// Validate an explicit operation label message.
///
/// # Errors
///
/// Returns [`KernelError::Unsupported`] if empty/whitespace-only, contains NUL, or exceeds 64 KiB.
pub fn validate_operation_message(bytes: &[u8]) -> KernelResult<()> {
    if bytes.is_empty() || bytes.iter().all(u8::is_ascii_whitespace) {
        return Err(KernelError::Unsupported(
            "checkpoint message must not be empty or whitespace only".into(),
        ));
    }
    if super::framing::contains_byte(bytes, 0) {
        return Err(KernelError::Unsupported(
            "checkpoint message must not contain NUL bytes".into(),
        ));
    }
    if bytes.len() > MAX_OPERATION_MESSAGE_BYTES {
        return Err(k_unsupported!(
            "checkpoint message of {} bytes exceeds the {MAX_OPERATION_MESSAGE_BYTES} byte limit",
            bytes.len()
        ));
    }
    Ok(())
}

/// Pure operation kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KernelOperationKind {
    Adopt,
    ExternalGit,
    Git2(Vec<u8>),
    Watch,
}

/// Pure operation record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelOperation {
    pub parent: Option<Digest32>,
    pub before: Digest32,
    pub after: Digest32,
    pub kind: KernelOperationKind,
    pub timestamp_seconds: i64,
    pub message: Option<Vec<u8>>,
}

impl KernelOperation {
    /// Encode this operation in canonical binary form (`v1` without message, `v2` with message).
    ///
    /// # Errors
    ///
    /// Returns [`KernelError::Corrupt`] if message validation fails or encoded size exceeds bounds.
    pub fn encode(&self) -> KernelResult<Vec<u8>> {
        let command: Option<&[u8]> = match &self.kind {
            KernelOperationKind::Git2(command) => Some(command.as_slice()),
            KernelOperationKind::Adopt
            | KernelOperationKind::ExternalGit
            | KernelOperationKind::Watch => None,
        };
        let magic = if let Some(message) = &self.message {
            validate_operation_message(message).map_err(|error| match error {
                KernelError::Unsupported(msg) | KernelError::Corrupt(msg) => {
                    KernelError::Corrupt(msg)
                }
            })?;
            OPERATION_MAGIC_V2
        } else {
            OPERATION_MAGIC
        };
        let mut total = magic.len() + 1 + DIGEST_LEN * 2 + size_of::<i64>() + 1;
        if self.parent.is_some() {
            total = add_sizes(total, DIGEST_LEN)?;
        }
        if let Some(command) = command {
            total = add_sizes(total, add_sizes(size_of::<u64>(), command.len())?)?;
        }
        if let Some(message) = &self.message {
            total = add_sizes(total, add_sizes(size_of::<u64>(), message.len())?)?;
        }
        if total > MAX_OPERATION_BYTES {
            return Err(k_corrupt!(
                "the encoded operation is {total} bytes, above the {MAX_OPERATION_BYTES} byte record limit"
            ));
        }
        let mut output = Vec::with_capacity(total);
        output.extend_from_slice(magic);
        match self.parent {
            Some(parent) => {
                output.push(1);
                output.extend_from_slice(&parent);
            }
            None => output.push(0),
        }
        output.extend_from_slice(&self.before);
        output.extend_from_slice(&self.after);
        output.extend_from_slice(&self.timestamp_seconds.to_le_bytes());
        match &self.kind {
            KernelOperationKind::Adopt => output.push(1),
            KernelOperationKind::ExternalGit => output.push(2),
            KernelOperationKind::Git2(command) => {
                output.push(3);
                write_bytes(&mut output, command);
            }
            KernelOperationKind::Watch => output.push(4),
        }
        if let Some(message) = &self.message {
            write_bytes(&mut output, message);
        }
        debug_assert_eq!(output.len(), total);
        Ok(output)
    }

    /// Decode and validate a v1 or v2 operation record.
    ///
    /// # Errors
    ///
    /// Returns [`KernelError::Corrupt`] on bad magic, invalid markers, bad message, truncation,
    /// or trailing bytes.
    pub fn decode(bytes: &[u8]) -> KernelResult<Self> {
        if bytes.len() > MAX_OPERATION_BYTES {
            return Err(k_corrupt!(
                "operation record of {} bytes exceeds the {MAX_OPERATION_BYTES} byte limit",
                bytes.len()
            ));
        }
        let mut input = bytes;
        let magic = take_exact(&mut input, OPERATION_MAGIC.len())
            .ok_or_else(|| KernelError::Corrupt("invalid operation header".into()))?;
        let has_message = if super::framing::magic_eq(magic, OPERATION_MAGIC) {
            false
        } else if super::framing::magic_eq(magic, OPERATION_MAGIC_V2) {
            true
        } else {
            return Err(KernelError::Corrupt("invalid operation header".into()));
        };
        let parent = match take_byte(&mut input)? {
            0 => None,
            1 => Some(read_fixed::<DIGEST_LEN>(&mut input, "parent operation")?),
            marker => {
                return Err(k_corrupt!("invalid parent marker {marker}"));
            }
        };
        let before = read_fixed::<DIGEST_LEN>(&mut input, "before view")?;
        let after = read_fixed::<DIGEST_LEN>(&mut input, "after view")?;
        let timestamp_bytes = take_required(&mut input, size_of::<i64>(), "operation timestamp")?;
        let mut timestamp = [0_u8; size_of::<i64>()];
        timestamp.copy_from_slice(timestamp_bytes);
        let timestamp_seconds = i64::from_le_bytes(timestamp);
        let kind = match take_byte(&mut input)? {
            1 => KernelOperationKind::Adopt,
            2 => KernelOperationKind::ExternalGit,
            3 => KernelOperationKind::Git2(read_bytes(&mut input)?),
            4 => KernelOperationKind::Watch,
            code => {
                return Err(k_corrupt!("unknown operation kind {code}"));
            }
        };
        let message = if has_message {
            let msg = read_bytes(&mut input)?;
            validate_operation_message(&msg).map_err(|error| match error {
                KernelError::Unsupported(text) | KernelError::Corrupt(text) => {
                    KernelError::Corrupt(text)
                }
            })?;
            Some(msg)
        } else {
            None
        };
        if !input.is_empty() {
            return Err(KernelError::Corrupt("operation has trailing bytes".into()));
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

/// Pure file record inside a view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelFileRecord {
    pub path: Vec<u8>,
    pub kind: KernelFileKind,
    pub content: Digest32,
}

/// Pure retained Git object entry inside a view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KernelRetainedObject {
    pub oid: KernelOid,
    pub content: Digest32,
}

/// Pure versioned recovery view record (v2–v6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelView {
    pub head: Vec<u8>,
    pub refs: Vec<(Vec<u8>, Vec<u8>)>,
    pub index: Option<Digest32>,
    pub files: Vec<KernelFileRecord>,
    pub retained_objects: Vec<KernelRetainedObject>,
    pub object_format: KernelObjectFormat,
    pub ref_storage: KernelRefStorage,
    pub shallow_oids: Vec<KernelOid>,
    pub conflict_pseudo: Vec<(Vec<u8>, Digest32)>,
}

/// Classified view header version family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewHeaderKind {
    Legacy,
    Shallow,
    Conflict,
}

/// Parse a v2–v6 view header and return `(format, ref_storage, header_kind, body)`.
///
/// # Errors
///
/// Returns [`KernelError::Corrupt`] on invalid magic or non-canonical version/format combination.
pub fn read_view_header(
    bytes: &[u8],
) -> KernelResult<(KernelObjectFormat, KernelRefStorage, ViewHeaderKind, &[u8])> {
    let mut input = bytes;
    let magic = take_exact(&mut input, VIEW_MAGIC.len())
        .ok_or_else(|| KernelError::Corrupt("invalid view header".into()))?;
    if super::framing::magic_eq(magic, VIEW_MAGIC) {
        return Ok((
            KernelObjectFormat::Sha1,
            KernelRefStorage::Files,
            ViewHeaderKind::Legacy,
            input,
        ));
    }
    if super::framing::magic_eq(magic, VIEW_MAGIC_V4) {
        let format = KernelObjectFormat::from_code(take_byte(&mut input)?)?;
        let storage = KernelRefStorage::from_code(take_byte(&mut input)?)?;
        if storage != KernelRefStorage::Reftable {
            return Err(KernelError::Corrupt(
                "non-canonical v4 view header does not declare reftable storage".into(),
            ));
        }
        return Ok((format, storage, ViewHeaderKind::Legacy, input));
    }
    if super::framing::magic_eq(magic, VIEW_MAGIC_V5) {
        let format = KernelObjectFormat::from_code(take_byte(&mut input)?)?;
        let storage = KernelRefStorage::from_code(take_byte(&mut input)?)?;
        return Ok((format, storage, ViewHeaderKind::Shallow, input));
    }
    if super::framing::magic_eq(magic, VIEW_MAGIC_V6) {
        let format = KernelObjectFormat::from_code(take_byte(&mut input)?)?;
        let storage = KernelRefStorage::from_code(take_byte(&mut input)?)?;
        return Ok((format, storage, ViewHeaderKind::Conflict, input));
    }
    if !super::framing::magic_eq(magic, VIEW_MAGIC_V3) {
        return Err(KernelError::Corrupt("invalid view header".into()));
    }
    let format = KernelObjectFormat::from_code(take_byte(&mut input)?)?;
    if format != KernelObjectFormat::Sha256 {
        return Err(KernelError::Corrupt(
            "view header declares sha1 with an incompatible record version".into(),
        ));
    }
    Ok((
        format,
        KernelRefStorage::Files,
        ViewHeaderKind::Legacy,
        input,
    ))
}

/// Preflight encoded view size bounds using checked arithmetic.
///
/// # Errors
///
/// Returns [`KernelError::Corrupt`] if any field or the total record exceeds bounds.
#[allow(clippy::too_many_arguments)]
pub fn check_view_encoded_size(
    head_len: usize,
    ref_lengths: impl Iterator<Item = (usize, usize)>,
    has_index: bool,
    path_lengths: impl Iterator<Item = usize>,
    retained_count: usize,
    format: KernelObjectFormat,
    ref_storage: KernelRefStorage,
    shallow_count: usize,
    conflict_path_lengths: &[usize],
) -> KernelResult<usize> {
    let retained_bytes = SHA1_OID_LEN + DIGEST_LEN + (format.raw_len() - SHA1_OID_LEN);
    let header_len = if !conflict_path_lengths.is_empty() {
        let shallow_bytes = shallow_count
            .checked_mul(format.raw_len())
            .and_then(|bytes| bytes.checked_add(size_of::<u64>()))
            .ok_or_else(|| {
                KernelError::Corrupt("shallow object list exceeds the encodable size".into())
            })?;
        let mut pseudo_bytes = size_of::<u64>();
        for &path_len in conflict_path_lengths {
            pseudo_bytes = add_sizes(pseudo_bytes, CONFLICT_PSEUDO_ENTRY_BYTES)?;
            pseudo_bytes = add_sizes(
                pseudo_bytes,
                checked_field(path_len, "conflict pseudo-file path")?,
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
                KernelError::Corrupt("shallow object list exceeds the encodable size".into())
            })?;
        add_sizes(VIEW_MAGIC.len() + 2, shallow_bytes)?
    } else {
        match ref_storage {
            KernelRefStorage::Files => {
                VIEW_MAGIC.len() + usize::from(format == KernelObjectFormat::Sha256)
            }
            KernelRefStorage::Reftable => VIEW_MAGIC.len() + 2,
        }
    };

    let mut total = add_sizes(header_len, 4 * size_of::<u64>() + 1)?;
    if has_index {
        total = add_sizes(total, DIGEST_LEN)?;
    }
    total = add_sizes(total, checked_field(head_len, "view HEAD")?)?;
    for (name_len, value_len) in ref_lengths {
        total = add_sizes(total, REFERENCE_ENTRY_BYTES)?;
        total = add_sizes(total, checked_field(name_len, "reference name")?)?;
        total = add_sizes(total, checked_field(value_len, "reference value")?)?;
    }
    for length in path_lengths {
        total = add_sizes(total, FILE_ENTRY_BYTES)?;
        total = add_sizes(total, checked_field(length, "file path")?)?;
    }
    total = add_sizes(
        total,
        retained_count.checked_mul(retained_bytes).ok_or_else(|| {
            KernelError::Corrupt("the retained-object map exceeds the encodable size".into())
        })?,
    )?;
    if total > MAX_VIEW_BYTES {
        return Err(k_corrupt!(
            "the encoded view is {total} bytes, above the {MAX_VIEW_BYTES} byte record limit"
        ));
    }
    Ok(total)
}

impl KernelView {
    /// Encode this view in its canonical v2–v6 binary format.
    ///
    /// # Errors
    ///
    /// Returns [`KernelError::Corrupt`] if bounds or strict ordering invariants are violated.
    pub fn encode(&self) -> KernelResult<Vec<u8>> {
        let size = self.encoded_size()?;
        let mut output = Vec::with_capacity(size);
        if !self.conflict_pseudo.is_empty() {
            output.extend_from_slice(VIEW_MAGIC_V6);
            output.push(self.object_format.code());
            output.push(self.ref_storage.code());
            write_count(&mut output, self.shallow_oids.len());
            for oid in &self.shallow_oids {
                if oid.format != self.object_format {
                    return Err(KernelError::Corrupt(
                        "shallow object id format differs from view format".into(),
                    ));
                }
                output.extend_from_slice(oid.as_slice());
            }
            write_count(&mut output, self.conflict_pseudo.len());
            for (path, content) in &self.conflict_pseudo {
                write_bytes(&mut output, path);
                output.extend_from_slice(content);
            }
        } else if self.shallow_oids.is_empty() {
            match (self.ref_storage, self.object_format) {
                (KernelRefStorage::Files, KernelObjectFormat::Sha1) => {
                    output.extend_from_slice(VIEW_MAGIC);
                }
                (KernelRefStorage::Files, KernelObjectFormat::Sha256) => {
                    output.extend_from_slice(VIEW_MAGIC_V3);
                    output.push(self.object_format.code());
                }
                (KernelRefStorage::Reftable, format) => {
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
                if oid.format != self.object_format {
                    return Err(KernelError::Corrupt(
                        "shallow object id format differs from view format".into(),
                    ));
                }
                output.extend_from_slice(oid.as_slice());
            }
        }
        write_bytes(&mut output, &self.head);
        write_count(&mut output, self.refs.len());
        for (name, value) in &self.refs {
            write_bytes(&mut output, name);
            write_bytes(&mut output, value);
        }
        match self.index {
            Some(id) => {
                output.push(1);
                output.extend_from_slice(&id);
            }
            None => output.push(0),
        }
        write_count(&mut output, self.files.len());
        for file in &self.files {
            write_bytes(&mut output, &file.path);
            output.push(file.kind.code());
            output.extend_from_slice(&file.content);
        }
        write_count(&mut output, self.retained_objects.len());
        for retained in &self.retained_objects {
            if retained.oid.format != self.object_format {
                return Err(KernelError::Corrupt(
                    "retained object id format differs from view format".into(),
                ));
            }
            output.extend_from_slice(retained.oid.as_slice());
            output.extend_from_slice(&retained.content);
        }
        debug_assert_eq!(output.len(), size);
        Ok(output)
    }

    /// Decode and validate a v2–v6 binary view record.
    ///
    /// # Errors
    ///
    /// Returns [`KernelError::Corrupt`] on invalid header, truncation, unsorted arrays,
    /// out-of-bounds counts, or trailing bytes.
    pub fn decode(bytes: &[u8]) -> KernelResult<Self> {
        if bytes.len() > MAX_VIEW_BYTES {
            return Err(k_corrupt!(
                "view record of {} bytes exceeds the {MAX_VIEW_BYTES} byte limit",
                bytes.len()
            ));
        }
        let (format, ref_storage, header_kind, mut input) = read_view_header(bytes)?;
        let (shallow_oids, conflict_pseudo) = match header_kind {
            ViewHeaderKind::Legacy => (Vec::new(), Vec::new()),
            ViewHeaderKind::Shallow => {
                (decode_shallow_oids(&mut input, format, false)?, Vec::new())
            }
            ViewHeaderKind::Conflict => (
                decode_shallow_oids(&mut input, format, true)?,
                decode_conflict_pseudo(&mut input)?,
            ),
        };
        let head = read_bytes(&mut input)?;
        let reference_count = read_count(&mut input)?;
        check_count(
            reference_count,
            REFERENCE_ENTRY_BYTES,
            input.len(),
            "reference",
        )?;
        let mut refs = super::framing::vec_with_cap(reference_count);
        for _ in 0..reference_count {
            refs.push((read_bytes(&mut input)?, read_bytes(&mut input)?));
        }
        let index = match take_byte(&mut input)? {
            0 => None,
            1 => Some(read_fixed::<DIGEST_LEN>(&mut input, "index digest")?),
            marker => {
                return Err(k_corrupt!("invalid index marker {marker}"));
            }
        };
        let file_count = read_count(&mut input)?;
        check_count(file_count, FILE_ENTRY_BYTES, input.len(), "file")?;
        let mut files = super::framing::vec_with_cap(file_count);
        for _ in 0..file_count {
            let path = read_bytes(&mut input)?;
            let kind = KernelFileKind::from_code(take_byte(&mut input)?)?;
            let content = read_fixed::<DIGEST_LEN>(&mut input, "file digest")?;
            files.push(KernelFileRecord {
                path,
                kind,
                content,
            });
        }
        let retained_count = read_count(&mut input)?;
        check_count(
            retained_count,
            RETAINED_OBJECT_BYTES + (format.raw_len() - SHA1_OID_LEN),
            input.len(),
            "retained object",
        )?;
        let mut retained_objects = super::framing::vec_with_cap(retained_count);
        let mut previous: Option<KernelOid> = None;
        for _ in 0..retained_count {
            let oid = KernelOid::from_raw(
                read_fixed_bytes(&mut input, format.raw_len(), "retained object id")?,
                format,
            )?;
            if previous.is_some_and(|value| value >= oid) {
                return Err(KernelError::Corrupt(
                    "the retained-object map must strictly increase by object id".into(),
                ));
            }
            previous = Some(oid);
            let content = read_fixed::<DIGEST_LEN>(&mut input, "retained content")?;
            retained_objects.push(KernelRetainedObject { oid, content });
        }
        if !input.is_empty() {
            return Err(KernelError::Corrupt("view has trailing bytes".into()));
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

    fn encoded_size(&self) -> KernelResult<usize> {
        for adjacent in self.shallow_oids.windows(2) {
            if adjacent[0] >= adjacent[1] {
                return Err(KernelError::Corrupt(
                    "shallow object ids must strictly increase".into(),
                ));
            }
        }
        for oid in &self.shallow_oids {
            if oid.is_zero() || oid.format != self.object_format {
                return Err(KernelError::Corrupt(
                    "shallow object id is invalid for view format".into(),
                ));
            }
        }
        for adjacent in self.conflict_pseudo.windows(2) {
            if adjacent[0].0 >= adjacent[1].0 {
                return Err(KernelError::Corrupt(
                    "conflict pseudo-file paths must strictly increase".into(),
                ));
            }
        }
        let mut conflict_lens = Vec::with_capacity(self.conflict_pseudo.len());
        for (path, _) in &self.conflict_pseudo {
            validate_conflict_pseudo_path(path)?;
            conflict_lens.push(path.len());
        }
        for adjacent in self.retained_objects.windows(2) {
            if adjacent[0].oid >= adjacent[1].oid {
                return Err(KernelError::Corrupt(
                    "the retained-object map must strictly increase by object id".into(),
                ));
            }
        }
        for retained in &self.retained_objects {
            if retained.oid.format != self.object_format {
                return Err(KernelError::Corrupt(
                    "retained object id format differs from view format".into(),
                ));
            }
        }
        check_view_encoded_size(
            self.head.len(),
            self.refs.iter().map(|(n, v)| (n.len(), v.len())),
            self.index.is_some(),
            self.files.iter().map(|f| f.path.len()),
            self.retained_objects.len(),
            self.object_format,
            self.ref_storage,
            self.shallow_oids.len(),
            &conflict_lens,
        )
    }
}

fn decode_shallow_oids(
    input: &mut &[u8],
    format: KernelObjectFormat,
    allow_empty: bool,
) -> KernelResult<Vec<KernelOid>> {
    let shallow_count = read_count(input)?;
    if !allow_empty && shallow_count == 0 {
        return Err(KernelError::Corrupt(
            "non-canonical v5 view has zero shallow OIDs".into(),
        ));
    }
    check_count(shallow_count, format.raw_len(), input.len(), "shallow OID")?;
    let mut oids = super::framing::vec_with_cap(shallow_count);
    let mut previous: Option<KernelOid> = None;
    for _ in 0..shallow_count {
        let oid = KernelOid::from_raw(
            read_fixed_bytes(input, format.raw_len(), "shallow object id")?,
            format,
        )?;
        if oid.is_zero() {
            return Err(KernelError::Corrupt(
                "shallow object id cannot be zero".into(),
            ));
        }
        if previous.is_some_and(|value| value >= oid) {
            return Err(KernelError::Corrupt(
                "shallow object ids must strictly increase".into(),
            ));
        }
        previous = Some(oid);
        oids.push(oid);
    }
    Ok(oids)
}

fn decode_conflict_pseudo(input: &mut &[u8]) -> KernelResult<Vec<(Vec<u8>, Digest32)>> {
    let count = read_count(input)?;
    if count == 0 {
        return Err(KernelError::Corrupt(
            "non-canonical v6 view has zero conflict pseudo-files".into(),
        ));
    }
    check_count(
        count,
        CONFLICT_PSEUDO_ENTRY_BYTES,
        input.len(),
        "conflict pseudo-file",
    )?;
    let mut entries = super::framing::vec_with_cap(count);
    let mut previous: Option<Vec<u8>> = None;
    for _ in 0..count {
        let path = read_bytes(input)?;
        validate_conflict_pseudo_path(&path)?;
        if previous.as_ref().is_some_and(|prev| *prev >= path) {
            return Err(KernelError::Corrupt(
                "conflict pseudo-file paths must strictly increase".into(),
            ));
        }
        let content = read_fixed::<DIGEST_LEN>(input, "conflict pseudo-file digest")?;
        previous = Some(path.clone());
        entries.push((path, content));
    }
    Ok(entries)
}
