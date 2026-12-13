//! Pure binary codecs for `PendingRecord`, `DelegatedRecord`, `PseudoState`, and `MutationPlan`.

use alloc::vec::Vec;
use core::mem::size_of;

use super::framing::{
    add_sizes, check_count, checked_field, read_bytes, read_count, read_fixed, read_fixed_bytes,
    read_u64, take_byte, take_exact, write_bytes, write_count, MAX_OPERATION_BYTES, MAX_VIEW_BYTES,
};
use super::{Digest32, KernelFileKind, KernelObjectFormat, KernelOid, DIGEST_LEN};
use crate::error::{k_corrupt, KernelError, KernelResult};
use crate::journal_fsm::PendingPhase;

pub const PLAN_MAGIC: &[u8] = b"git2-plan\0\x03";
pub const PLAN_MAGIC_V2: &[u8] = b"git2-plan\0\x04";
pub const PENDING_MAGIC: &[u8] = b"git2-pending\0\x01";
pub const PENDING_MAGIC_V2: &[u8] = b"git2-pending\0\x02";
pub const DELEGATED_MAGIC_V6: &[u8] = b"git2-delegated\0\x06";
pub const PSEUDO_MAGIC: &[u8] = b"git2-pseudo\0\x01";

pub const MAX_PSEUDO_FILES: usize = 16;
pub const MAX_CREATED_PATHS: usize = 16;
pub const MAX_WORKTREE_ADMINS: usize = 64;

/// Lock ownership metadata persisted inside a `PendingRecord`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelLockOwner {
    pub action_index: usize,
    pub dev: u64,
    pub ino: u64,
    pub lock_rel_path: Vec<u8>,
    pub stage_name: Vec<u8>,
}

/// Pure `PendingRecord` (v1/v2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelPendingRecord {
    pub tx_id: Digest32,
    pub parent: Digest32,
    pub before_view: Digest32,
    pub target_view: Digest32,
    pub plan_id: Digest32,
    pub timestamp_seconds: i64,
    pub command: Vec<u8>,
    pub phase: PendingPhase,
    pub next_action: usize,
    pub lock_owner: Option<KernelLockOwner>,
    pub object_format: KernelObjectFormat,
}

/// One Git-dir pseudo-file snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelPseudoFile {
    pub name: Vec<u8>,
    pub bytes: Option<Vec<u8>>,
}

/// Pure `PseudoState` snapshot (`git2-pseudo\0\x01`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelPseudoState {
    pub files: Vec<KernelPseudoFile>,
}

/// Kind of path created by a delegated command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum KernelCreatedKind {
    Worktree = 1,
    SubmoduleWorktree = 2,
}

impl KernelCreatedKind {
    #[must_use]
    pub const fn code(self) -> u8 {
        self as u8
    }

    /// Decode a persisted created-path kind byte.
    ///
    /// # Errors
    ///
    /// Returns [`KernelError::Corrupt`] for unknown codes.
    pub fn from_code(code: u8) -> KernelResult<Self> {
        match code {
            1 => Ok(Self::Worktree),
            2 => Ok(Self::SubmoduleWorktree),
            _ => Err(k_corrupt!("unknown delegated created-path kind {code}")),
        }
    }
}

/// One created path tracked by a `DelegatedRecord`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelCreatedPath {
    pub path: Vec<u8>,
    pub absolute: bool,
    pub kind: KernelCreatedKind,
    pub expected_head: Option<Vec<u8>>,
}

/// Pure `DelegatedRecord` (`git2-delegated\0\x06`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelDelegatedRecord {
    pub tx_id: Digest32,
    pub parent: Digest32,
    pub before_view: Digest32,
    pub timestamp_seconds: i64,
    pub command: Vec<u8>,
    pub allow_conflict_rollback: bool,
    pub pseudo_state: KernelPseudoState,
    pub created_paths: Vec<KernelCreatedPath>,
    pub existing_worktree_admins: Vec<Vec<u8>>,
    pub object_format: KernelObjectFormat,
}

/// Expected or target worktree entry state in a `MutationPlan`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KernelEntryState {
    pub kind: KernelFileKind,
    pub content: Digest32,
    pub mode: Option<u32>,
}

/// Constrained mutation plan action vocabulary (tags 1–15).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KernelAction {
    RehydrateObject {
        oid: KernelOid,
        content: Digest32,
    },
    WriteWorktreeEntry {
        path: Vec<u8>,
        expected_before: Option<KernelEntryState>,
        target: KernelEntryState,
    },
    RemoveWorktreeEntry {
        path: Vec<u8>,
        expected_before: KernelEntryState,
    },
    EnsureDir {
        path: Vec<u8>,
        mode: Option<u32>,
    },
    RemoveEmptyDir {
        path: Vec<u8>,
        mode: Option<u32>,
    },
    WriteIndex {
        expected_before: Option<Digest32>,
        target: Digest32,
    },
    RemoveIndex {
        expected_before: Digest32,
    },
    WriteRef {
        name: Vec<u8>,
        expected_before: Option<Vec<u8>>,
        target: Vec<u8>,
    },
    RemoveRef {
        name: Vec<u8>,
        expected_before: Vec<u8>,
    },
    WritePackedRefs {
        expected_before: Option<Vec<u8>>,
        target: Option<Vec<u8>>,
    },
    WriteHead {
        expected_before: Vec<u8>,
        target: Vec<u8>,
    },
    AppendReflog {
        path: Vec<u8>,
        line: Vec<u8>,
        move_from: Option<Vec<u8>>,
    },
    RemoveReflog {
        path: Vec<u8>,
    },
    WriteShallow {
        expected_before: Option<Vec<u8>>,
        target: Option<Vec<u8>>,
    },
    WritePseudoFile {
        path: Vec<u8>,
        expected_before: Option<Vec<u8>>,
        target: Option<Vec<u8>>,
    },
}

fn write_record_header(out: &mut Vec<u8>, v1: &[u8], v2: &[u8], format: KernelObjectFormat) {
    if format == KernelObjectFormat::Sha1 {
        out.extend_from_slice(v1);
    } else {
        out.extend_from_slice(v2);
        out.push(format.code());
    }
}

fn read_record_header(
    input: &mut &[u8],
    v1: &[u8],
    v2: &[u8],
    noun: &str,
) -> KernelResult<KernelObjectFormat> {
    let header =
        take_exact(input, v1.len()).ok_or_else(|| k_corrupt!("{noun} header is truncated"))?;
    if super::framing::magic_eq(header, v1) {
        return Ok(KernelObjectFormat::Sha1);
    }
    if !super::framing::magic_eq(header, v2) {
        return Err(k_corrupt!("invalid {noun} header"));
    }
    let format = KernelObjectFormat::from_code(take_byte(input)?)?;
    if format != KernelObjectFormat::Sha256 {
        return Err(k_corrupt!(
            "{noun} declares sha1 with an incompatible record version"
        ));
    }
    Ok(format)
}

pub(crate) fn read_delegated_header(input: &mut &[u8]) -> KernelResult<KernelObjectFormat> {
    const NOUN: &str = "delegated pending record";
    let magic = take_exact(input, DELEGATED_MAGIC_V6.len())
        .ok_or_else(|| k_corrupt!("{NOUN} header is truncated"))?;
    if !super::framing::magic_eq(magic, DELEGATED_MAGIC_V6) {
        return Err(k_corrupt!(
            "unsupported {NOUN} version; only git2-delegated\\0\\x06 is accepted"
        ));
    }
    KernelObjectFormat::from_code(take_byte(input)?)
}

pub(crate) fn read_plan_header(input: &mut &[u8]) -> KernelResult<KernelObjectFormat> {
    read_record_header(input, PLAN_MAGIC, PLAN_MAGIC_V2, "plan record")
}

/// Validate a delegated pseudo-state filename against Git-dir escape.
///
/// # Errors
///
/// Returns [`KernelError::Corrupt`] if empty, `.`, `..`, or contains `/`, `\`, or `\0`.
pub fn validate_pseudo_file_name(name: &[u8]) -> KernelResult<()> {
    if name.is_empty()
        || name == b"."
        || name == b".."
        || super::framing::contains_byte(name, b'/')
        || super::framing::contains_byte(name, b'\\')
        || super::framing::contains_byte(name, 0)
    {
        return Err(k_corrupt!(
            "invalid delegated pseudo-state file name {:?}",
            alloc::string::String::from_utf8_lossy(name)
        ));
    }
    Ok(())
}

/// Validate a linked-worktree admin ID against escape from `<common>/worktrees`.
///
/// # Errors
///
/// Returns [`KernelError::Corrupt`] if empty, `.`, `..`, or contains `/`, `\`, or `\0`.
pub fn validate_worktree_admin_id(id: &[u8]) -> KernelResult<()> {
    if id.is_empty()
        || id == b"."
        || id == b".."
        || super::framing::contains_byte(id, b'/')
        || super::framing::contains_byte(id, b'\\')
        || super::framing::contains_byte(id, 0)
    {
        return Err(k_corrupt!(
            "invalid delegated worktree admin id {:?}",
            alloc::string::String::from_utf8_lossy(id)
        ));
    }
    Ok(())
}

/// Validate a created path recorded before a delegated command.
///
/// # Errors
///
/// Returns [`KernelError::Corrupt`] if empty, contains `\0`, mismatches absolute/relative rules,
/// or has empty/`.`/`..` components.
pub fn validate_created_path(created: &KernelCreatedPath) -> KernelResult<()> {
    let bytes = created.path.as_slice();
    if bytes.is_empty() || super::framing::contains_byte(bytes, 0) {
        return Err(KernelError::Corrupt(
            "delegated created path is empty or contains NUL".into(),
        ));
    }
    match created.kind {
        KernelCreatedKind::Worktree if !created.absolute => {
            return Err(KernelError::Corrupt(
                "delegated linked-worktree path must be absolute".into(),
            ));
        }
        KernelCreatedKind::SubmoduleWorktree if created.absolute => {
            return Err(KernelError::Corrupt(
                "delegated submodule path must be worktree-relative".into(),
            ));
        }
        _ => {}
    }
    let components = if created.absolute {
        if !bytes.starts_with(b"/") {
            return Err(KernelError::Corrupt(
                "delegated absolute created path has no root".into(),
            ));
        }
        &bytes[1..]
    } else {
        if bytes.starts_with(b"/") {
            return Err(KernelError::Corrupt(
                "delegated relative created path starts with `/`".into(),
            ));
        }
        bytes
    };
    for component in components.split(|byte| *byte == b'/') {
        if component.is_empty() || component == b"." || component == b".." {
            return Err(k_corrupt!(
                "invalid delegated created path {:?}",
                alloc::string::String::from_utf8_lossy(bytes)
            ));
        }
    }
    Ok(())
}

impl KernelPseudoState {
    /// Encode a `git2-pseudo\0\x01` snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`KernelError::Corrupt`] if file count or filenames violate bounds.
    pub fn encode(&self) -> KernelResult<Vec<u8>> {
        if self.files.len() > MAX_PSEUDO_FILES {
            return Err(k_corrupt!(
                "pseudo-state snapshot captures {} files, above the {MAX_PSEUDO_FILES} file limit",
                self.files.len()
            ));
        }
        let mut total = add_sizes(PSEUDO_MAGIC.len(), size_of::<u64>())?;
        for file in &self.files {
            validate_pseudo_file_name(&file.name)?;
            total = add_sizes(total, size_of::<u64>())?;
            total = add_sizes(total, checked_field(file.name.len(), "pseudo-state name")?)?;
            total = add_sizes(total, 1)?;
            if let Some(bytes) = &file.bytes {
                total = add_sizes(total, size_of::<u64>())?;
                total = add_sizes(total, checked_field(bytes.len(), "pseudo-state bytes")?)?;
            }
        }
        if total > MAX_OPERATION_BYTES {
            return Err(k_corrupt!(
                "pseudo-state snapshot of {total} bytes exceeds the {MAX_OPERATION_BYTES} byte limit"
            ));
        }
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(PSEUDO_MAGIC);
        write_count(&mut out, self.files.len());
        for file in &self.files {
            write_bytes(&mut out, &file.name);
            encode_opt_bytes(&mut out, file.bytes.as_deref());
        }
        debug_assert_eq!(out.len(), total);
        Ok(out)
    }

    /// Decode and validate a `git2-pseudo\0\x01` snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`KernelError::Corrupt`] on bad magic, invalid names, bounds overflow, truncation,
    /// or trailing bytes.
    pub fn decode(bytes: &[u8]) -> KernelResult<Self> {
        if bytes.len() > MAX_OPERATION_BYTES {
            return Err(k_corrupt!(
                "pseudo-state snapshot of {} bytes exceeds the {MAX_OPERATION_BYTES} byte limit",
                bytes.len()
            ));
        }
        let mut input = bytes;
        let magic = take_exact(&mut input, PSEUDO_MAGIC.len())
            .ok_or_else(|| KernelError::Corrupt("invalid pseudo-state snapshot header".into()))?;
        if !super::framing::magic_eq(magic, PSEUDO_MAGIC) {
            return Err(KernelError::Corrupt(
                "invalid pseudo-state snapshot header".into(),
            ));
        }
        let count = read_count(&mut input)?;
        if count > MAX_PSEUDO_FILES {
            return Err(k_corrupt!(
                "pseudo-state snapshot captures {count} files, above the {MAX_PSEUDO_FILES} file limit"
            ));
        }
        check_count(
            count,
            size_of::<u64>() + 1,
            input.len(),
            "pseudo-state file",
        )?;
        let mut files = super::framing::vec_with_cap(count);
        for _ in 0..count {
            let name = read_bytes(&mut input)?;
            validate_pseudo_file_name(&name)?;
            let bytes = decode_opt_bytes(&mut input, "pseudo-state bytes")?;
            files.push(KernelPseudoFile { name, bytes });
        }
        if !input.is_empty() {
            return Err(KernelError::Corrupt(
                "trailing bytes after pseudo-state snapshot".into(),
            ));
        }
        Ok(Self { files })
    }
}

impl KernelPendingRecord {
    /// Encode a v1/v2 pending transaction record.
    ///
    /// # Errors
    ///
    /// Returns [`KernelError::Corrupt`] if fields or total size exceed bounds.
    pub fn encode(&self) -> KernelResult<Vec<u8>> {
        let mut total = PENDING_MAGIC.len()
            + DIGEST_LEN * 5
            + usize::from(self.object_format == KernelObjectFormat::Sha256)
            + size_of::<i64>()
            + size_of::<u64>()
            + checked_field(self.command.len(), "pending command")?
            + 1
            + size_of::<u64>()
            + 1;
        if let Some(owner) = &self.lock_owner {
            total = add_sizes(total, size_of::<u64>() * 3)?;
            total = add_sizes(total, size_of::<u64>())?;
            total = add_sizes(
                total,
                checked_field(owner.lock_rel_path.len(), "lock path")?,
            )?;
            total = add_sizes(total, size_of::<u64>())?;
            total = add_sizes(total, checked_field(owner.stage_name.len(), "stage name")?)?;
        }
        if total > MAX_OPERATION_BYTES {
            return Err(k_corrupt!(
                "pending record is {total} bytes, above the {MAX_OPERATION_BYTES} byte limit"
            ));
        }
        let mut out = Vec::with_capacity(total);
        write_record_header(
            &mut out,
            PENDING_MAGIC,
            PENDING_MAGIC_V2,
            self.object_format,
        );
        out.extend_from_slice(&self.tx_id);
        out.extend_from_slice(&self.parent);
        out.extend_from_slice(&self.before_view);
        out.extend_from_slice(&self.target_view);
        out.extend_from_slice(&self.plan_id);
        out.extend_from_slice(&self.timestamp_seconds.to_le_bytes());
        write_bytes(&mut out, &self.command);
        out.push(self.phase.code());
        write_count(&mut out, self.next_action);
        match &self.lock_owner {
            Some(owner) => {
                out.push(1);
                write_count(&mut out, owner.action_index);
                out.extend_from_slice(&owner.dev.to_le_bytes());
                out.extend_from_slice(&owner.ino.to_le_bytes());
                write_bytes(&mut out, &owner.lock_rel_path);
                write_bytes(&mut out, &owner.stage_name);
            }
            None => out.push(0),
        }
        debug_assert_eq!(out.len(), total);
        Ok(out)
    }

    /// Decode and validate a v1/v2 pending transaction record.
    ///
    /// # Errors
    ///
    /// Returns [`KernelError::Corrupt`] on bad header, unknown phase, truncation, or trailing bytes.
    pub fn decode(bytes: &[u8]) -> KernelResult<Self> {
        if bytes.len() > MAX_OPERATION_BYTES {
            return Err(k_corrupt!(
                "pending record of {} bytes exceeds the {MAX_OPERATION_BYTES} byte limit",
                bytes.len()
            ));
        }
        let mut input = bytes;
        let object_format = read_record_header(
            &mut input,
            PENDING_MAGIC,
            PENDING_MAGIC_V2,
            "pending record",
        )?;
        let tx_id = read_fixed::<DIGEST_LEN>(&mut input, "transaction id")?;
        let parent = read_fixed::<DIGEST_LEN>(&mut input, "parent operation")?;
        let before_view = read_fixed::<DIGEST_LEN>(&mut input, "before view")?;
        let target_view = read_fixed::<DIGEST_LEN>(&mut input, "target view")?;
        let plan_id = read_fixed::<DIGEST_LEN>(&mut input, "plan id")?;
        let ts_bytes = read_fixed::<8>(&mut input, "pending timestamp")?;
        let timestamp_seconds = i64::from_le_bytes(ts_bytes);
        let command = read_bytes(&mut input)?;
        let phase = PendingPhase::from_code(take_byte(&mut input)?)?;
        let next_action = read_count(&mut input)?;
        let lock_owner = match take_byte(&mut input)? {
            0 => None,
            1 => {
                let action_index = read_count(&mut input)?;
                let dev = read_u64(&mut input)?;
                let ino = read_u64(&mut input)?;
                let lock_rel_path = read_bytes(&mut input)?;
                let stage_name = read_bytes(&mut input)?;
                Some(KernelLockOwner {
                    action_index,
                    dev,
                    ino,
                    lock_rel_path,
                    stage_name,
                })
            }
            marker => {
                return Err(k_corrupt!("invalid pending lock-owner marker {marker}"));
            }
        };
        if !input.is_empty() {
            return Err(KernelError::Corrupt(
                "pending record has trailing bytes".into(),
            ));
        }
        Ok(Self {
            tx_id,
            parent,
            before_view,
            target_view,
            plan_id,
            timestamp_seconds,
            command,
            phase,
            next_action,
            lock_owner,
            object_format,
        })
    }
}

impl KernelDelegatedRecord {
    /// Encode a v6 delegated pending record.
    ///
    /// # Errors
    ///
    /// Returns [`KernelError::Corrupt`] if any count, path, admin ID, or total size violates bounds.
    #[allow(clippy::too_many_lines)]
    pub fn encode(&self) -> KernelResult<Vec<u8>> {
        let mut total = DELEGATED_MAGIC_V6.len()
            + 1
            + DIGEST_LEN * 3
            + size_of::<i64>()
            + size_of::<u64>()
            + checked_field(self.command.len(), "delegated command")?
            + 1
            + 1
            + size_of::<u64>()
            + size_of::<u64>()
            + size_of::<u64>();
        if self.pseudo_state.files.len() > MAX_PSEUDO_FILES {
            return Err(k_corrupt!(
                "delegated pending record captures {} pseudo-state files, above the {MAX_PSEUDO_FILES} file limit",
                self.pseudo_state.files.len()
            ));
        }
        for file in &self.pseudo_state.files {
            validate_pseudo_file_name(&file.name)?;
            total = add_sizes(total, size_of::<u64>())?;
            total = add_sizes(
                total,
                checked_field(file.name.len(), "delegated pseudo-state name")?,
            )?;
            total = add_sizes(total, 1)?;
            if let Some(bytes) = &file.bytes {
                total = add_sizes(total, size_of::<u64>())?;
                total = add_sizes(
                    total,
                    checked_field(bytes.len(), "delegated pseudo-state bytes")?,
                )?;
            }
        }
        if self.created_paths.len() > MAX_CREATED_PATHS {
            return Err(k_corrupt!(
                "delegated pending record captures {} created paths, above the {MAX_CREATED_PATHS} path limit",
                self.created_paths.len()
            ));
        }
        for created in &self.created_paths {
            validate_created_path(created)?;
            total = add_sizes(total, size_of::<u64>())?;
            total = add_sizes(
                total,
                checked_field(created.path.len(), "delegated created path")?,
            )?;
            total = add_sizes(total, 3)?;
            if let Some(head) = &created.expected_head {
                total = add_sizes(total, size_of::<u64>())?;
                total = add_sizes(
                    total,
                    checked_field(head.len(), "delegated created-path head")?,
                )?;
            }
        }
        if self.existing_worktree_admins.len() > MAX_WORKTREE_ADMINS {
            return Err(k_corrupt!(
                "delegated pending record captures {} worktree admin ids, above the {MAX_WORKTREE_ADMINS} id limit",
                self.existing_worktree_admins.len()
            ));
        }
        for admin in &self.existing_worktree_admins {
            validate_worktree_admin_id(admin)?;
            total = add_sizes(total, size_of::<u64>())?;
            total = add_sizes(
                total,
                checked_field(admin.len(), "delegated worktree admin id")?,
            )?;
        }
        if total > MAX_OPERATION_BYTES {
            return Err(k_corrupt!(
                "delegated pending record is {total} bytes, above the {MAX_OPERATION_BYTES} byte limit"
            ));
        }
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(DELEGATED_MAGIC_V6);
        out.push(self.object_format.code());
        out.extend_from_slice(&self.tx_id);
        out.extend_from_slice(&self.parent);
        out.extend_from_slice(&self.before_view);
        out.extend_from_slice(&self.timestamp_seconds.to_le_bytes());
        write_bytes(&mut out, &self.command);
        out.push(u8::from(self.allow_conflict_rollback));
        out.push(1);
        write_count(&mut out, self.pseudo_state.files.len());
        for file in &self.pseudo_state.files {
            write_bytes(&mut out, &file.name);
            encode_opt_bytes(&mut out, file.bytes.as_deref());
        }
        write_count(&mut out, self.created_paths.len());
        for created in &self.created_paths {
            write_bytes(&mut out, &created.path);
            out.push(u8::from(created.absolute));
            out.push(created.kind.code());
            encode_opt_bytes(&mut out, created.expected_head.as_deref());
        }
        write_count(&mut out, self.existing_worktree_admins.len());
        for admin in &self.existing_worktree_admins {
            write_bytes(&mut out, admin);
        }
        debug_assert_eq!(out.len(), total);
        Ok(out)
    }

    /// Decode and validate a v6 delegated pending record.
    ///
    /// # Errors
    ///
    /// Returns [`KernelError::Corrupt`] on bad header, invalid flags/paths/counts, truncation,
    /// or trailing bytes.
    #[allow(clippy::too_many_lines)]
    pub fn decode(bytes: &[u8]) -> KernelResult<Self> {
        if bytes.len() > MAX_OPERATION_BYTES {
            return Err(k_corrupt!(
                "delegated pending record of {} bytes exceeds the {MAX_OPERATION_BYTES} byte limit",
                bytes.len()
            ));
        }
        let mut input = bytes;
        let object_format = read_delegated_header(&mut input)?;
        let tx_id = read_fixed::<DIGEST_LEN>(&mut input, "delegated transaction id")?;
        let parent = read_fixed::<DIGEST_LEN>(&mut input, "delegated parent operation")?;
        let before_view = read_fixed::<DIGEST_LEN>(&mut input, "delegated before view")?;
        let ts_bytes = read_fixed::<8>(&mut input, "delegated timestamp")?;
        let timestamp_seconds = i64::from_le_bytes(ts_bytes);
        let command = read_bytes(&mut input)?;
        let allow_conflict_rollback = match take_byte(&mut input)? {
            0 => false,
            1 => true,
            marker => {
                return Err(k_corrupt!("invalid delegated conflict marker {marker}"));
            }
        };
        match take_byte(&mut input)? {
            0 => {
                return Err(KernelError::Corrupt(
                    "delegated pending record has no pseudo-state section".into(),
                ));
            }
            1 => {}
            marker => {
                return Err(k_corrupt!("invalid delegated pseudo-state marker {marker}"));
            }
        }
        let count = read_count(&mut input)?;
        if count > MAX_PSEUDO_FILES {
            return Err(k_corrupt!(
                "delegated pending record captures {count} pseudo-state files, above the {MAX_PSEUDO_FILES} file limit"
            ));
        }
        check_count(
            count,
            size_of::<u64>() + 1,
            input.len(),
            "pseudo-state file",
        )?;
        let mut files = super::framing::vec_with_cap(count);
        for _ in 0..count {
            let name = read_bytes(&mut input)?;
            validate_pseudo_file_name(&name)?;
            let bytes = decode_opt_bytes(&mut input, "delegated pseudo-state bytes")?;
            files.push(KernelPseudoFile { name, bytes });
        }
        let created_count = read_count(&mut input)?;
        if created_count > MAX_CREATED_PATHS {
            return Err(k_corrupt!(
                "delegated pending record captures {created_count} created paths, above the {MAX_CREATED_PATHS} path limit"
            ));
        }
        check_count(
            created_count,
            size_of::<u64>() + 2,
            input.len(),
            "created path",
        )?;
        let mut created_paths = super::framing::vec_with_cap(created_count);
        for _ in 0..created_count {
            let path = read_bytes(&mut input)?;
            let absolute = match take_byte(&mut input)? {
                0 => false,
                1 => true,
                marker => {
                    return Err(k_corrupt!(
                        "invalid delegated created-path absolute marker {marker}"
                    ));
                }
            };
            let kind = KernelCreatedKind::from_code(take_byte(&mut input)?)?;
            let expected_head = decode_opt_bytes(&mut input, "delegated created-path head")?;
            let created = KernelCreatedPath {
                path,
                absolute,
                kind,
                expected_head,
            };
            validate_created_path(&created)?;
            created_paths.push(created);
        }
        let admin_count = read_count(&mut input)?;
        if admin_count > MAX_WORKTREE_ADMINS {
            return Err(k_corrupt!(
                "delegated pending record captures {admin_count} worktree admin ids, above the {MAX_WORKTREE_ADMINS} id limit"
            ));
        }
        check_count(
            admin_count,
            size_of::<u64>(),
            input.len(),
            "worktree admin id",
        )?;
        let mut existing_worktree_admins = super::framing::vec_with_cap(admin_count);
        for _ in 0..admin_count {
            let admin = read_bytes(&mut input)?;
            validate_worktree_admin_id(&admin)?;
            existing_worktree_admins.push(admin);
        }
        if !input.is_empty() {
            return Err(KernelError::Corrupt(
                "trailing bytes after delegated pending record".into(),
            ));
        }
        Ok(Self {
            tx_id,
            parent,
            before_view,
            timestamp_seconds,
            command,
            allow_conflict_rollback,
            pseudo_state: KernelPseudoState { files },
            created_paths,
            existing_worktree_admins,
            object_format,
        })
    }
}

/// Encode a `MutationPlan` action list (tags 1–15) in canonical v1/v2 format.
///
/// # Errors
///
/// Returns [`KernelError::Corrupt`] if any field, mode, OID format, or total size exceeds bounds.
pub fn encode_plan(actions: &[KernelAction], format: KernelObjectFormat) -> KernelResult<Vec<u8>> {
    let mut total =
        PLAN_MAGIC.len() + size_of::<u64>() + usize::from(format == KernelObjectFormat::Sha256);
    for action in actions {
        total = add_sizes(total, encoded_action_size(action, format)?)?;
    }
    if total > MAX_VIEW_BYTES {
        return Err(k_corrupt!(
            "the encoded plan is {total} bytes, above the {MAX_VIEW_BYTES} byte limit"
        ));
    }
    let mut out = Vec::with_capacity(total);
    write_record_header(&mut out, PLAN_MAGIC, PLAN_MAGIC_V2, format);
    write_count(&mut out, actions.len());
    for action in actions {
        encode_action(&mut out, action, format);
    }
    debug_assert_eq!(out.len(), total);
    Ok(out)
}

/// Decode and validate a v1/v2 `MutationPlan` action list.
///
/// # Errors
///
/// Returns [`KernelError::Corrupt`] on bad header, unknown action tag, bad mode bits,
/// truncation, or trailing bytes.
pub fn decode_plan(bytes: &[u8]) -> KernelResult<Vec<KernelAction>> {
    if bytes.len() > MAX_VIEW_BYTES {
        return Err(k_corrupt!(
            "plan record of {} bytes exceeds the {MAX_VIEW_BYTES} byte limit",
            bytes.len()
        ));
    }
    let mut input = bytes;
    let format = read_plan_header(&mut input)?;
    let count = read_count(&mut input)?;
    check_count(count, 2, input.len(), "plan action")?;
    let mut actions = super::framing::vec_with_cap(count);
    for _ in 0..count {
        actions.push(decode_action(&mut input, format)?);
    }
    if !input.is_empty() {
        return Err(KernelError::Corrupt(
            "plan record has trailing bytes".into(),
        ));
    }
    Ok(actions)
}

fn validate_optional_mode(mode: Option<u32>) -> KernelResult<()> {
    if let Some(bits) = mode {
        if bits & !0o7777 != 0 {
            return Err(k_corrupt!("invalid entry permission bits {bits:#o}"));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn encoded_action_size(action: &KernelAction, format: KernelObjectFormat) -> KernelResult<usize> {
    let mut size = 1_usize;
    match action {
        KernelAction::RehydrateObject { oid, .. } => {
            if oid.format != format {
                return Err(KernelError::Corrupt(
                    "rehydrate object id format differs from plan format".into(),
                ));
            }
            size = add_sizes(size, format.raw_len() + DIGEST_LEN)?;
        }
        KernelAction::WriteWorktreeEntry {
            path,
            expected_before,
            target,
        } => {
            if let Some(before) = expected_before {
                validate_optional_mode(before.mode)?;
            }
            validate_optional_mode(target.mode)?;
            size = add_sizes(size, size_of::<u64>())?;
            size = add_sizes(size, checked_field(path.len(), "action path")?)?;
            size = add_sizes(
                size,
                1 + if expected_before.is_some() {
                    1 + DIGEST_LEN + 4
                } else {
                    0
                },
            )?;
            size = add_sizes(size, 1 + DIGEST_LEN + 4)?;
        }
        KernelAction::RemoveWorktreeEntry {
            path,
            expected_before,
        } => {
            validate_optional_mode(expected_before.mode)?;
            size = add_sizes(size, size_of::<u64>())?;
            size = add_sizes(size, checked_field(path.len(), "action path")?)?;
            size = add_sizes(size, 1 + DIGEST_LEN + 4)?;
        }
        KernelAction::EnsureDir { path, mode } | KernelAction::RemoveEmptyDir { path, mode } => {
            validate_optional_mode(*mode)?;
            size = add_sizes(size, size_of::<u64>())?;
            size = add_sizes(size, checked_field(path.len(), "action dir")?)?;
            size = add_sizes(size, 4)?;
        }
        KernelAction::WriteIndex {
            expected_before, ..
        } => {
            size = add_sizes(
                size,
                1 + if expected_before.is_some() {
                    DIGEST_LEN
                } else {
                    0
                },
            )?;
            size = add_sizes(size, DIGEST_LEN)?;
        }
        KernelAction::RemoveIndex { .. } => {
            size = add_sizes(size, DIGEST_LEN)?;
        }
        KernelAction::WriteRef {
            name,
            expected_before,
            target,
        } => {
            size = add_sizes(size, size_of::<u64>())?;
            size = add_sizes(size, checked_field(name.len(), "ref name")?)?;
            size = add_sizes(size, 1)?;
            if let Some(before) = expected_before {
                size = add_sizes(size, size_of::<u64>())?;
                size = add_sizes(size, checked_field(before.len(), "expected ref")?)?;
            }
            size = add_sizes(size, size_of::<u64>())?;
            size = add_sizes(size, checked_field(target.len(), "target ref")?)?;
        }
        KernelAction::RemoveRef {
            name,
            expected_before,
        } => {
            size = add_sizes(size, size_of::<u64>())?;
            size = add_sizes(size, checked_field(name.len(), "ref name")?)?;
            size = add_sizes(size, size_of::<u64>())?;
            size = add_sizes(size, checked_field(expected_before.len(), "expected ref")?)?;
        }
        KernelAction::WritePackedRefs {
            expected_before,
            target,
        } => {
            size = add_sizes(size, 2)?;
            if let Some(before) = expected_before {
                size = add_sizes(size, size_of::<u64>())?;
                size = add_sizes(size, checked_field(before.len(), "expected packed-refs")?)?;
            }
            if let Some(after) = target {
                size = add_sizes(size, size_of::<u64>())?;
                size = add_sizes(size, checked_field(after.len(), "target packed-refs")?)?;
            }
        }
        KernelAction::WriteHead {
            expected_before,
            target,
        } => {
            size = add_sizes(size, size_of::<u64>() * 2)?;
            size = add_sizes(size, checked_field(expected_before.len(), "expected HEAD")?)?;
            size = add_sizes(size, checked_field(target.len(), "target HEAD")?)?;
        }
        KernelAction::AppendReflog {
            path,
            line,
            move_from,
        } => {
            size = add_sizes(size, size_of::<u64>() * 2)?;
            size = add_sizes(size, checked_field(path.len(), "reflog path")?)?;
            size = add_sizes(size, checked_field(line.len(), "reflog line")?)?;
            size = add_sizes(size, 1)?;
            if let Some(from) = move_from {
                size = add_sizes(size, size_of::<u64>())?;
                size = add_sizes(size, checked_field(from.len(), "reflog move source")?)?;
            }
        }
        KernelAction::RemoveReflog { path } => {
            size = add_sizes(size, size_of::<u64>())?;
            size = add_sizes(size, checked_field(path.len(), "reflog path")?)?;
        }
        KernelAction::WriteShallow {
            expected_before,
            target,
        } => {
            size = add_sizes(size, 2)?;
            if let Some(before) = expected_before {
                size = add_sizes(size, size_of::<u64>())?;
                size = add_sizes(size, checked_field(before.len(), "expected shallow")?)?;
            }
            if let Some(after) = target {
                size = add_sizes(size, size_of::<u64>())?;
                size = add_sizes(size, checked_field(after.len(), "target shallow")?)?;
            }
        }
        KernelAction::WritePseudoFile {
            path,
            expected_before,
            target,
        } => {
            size = add_sizes(size, size_of::<u64>())?;
            size = add_sizes(size, checked_field(path.len(), "pseudo-file path")?)?;
            size = add_sizes(size, 2)?;
            if let Some(before) = expected_before {
                size = add_sizes(size, size_of::<u64>())?;
                size = add_sizes(size, checked_field(before.len(), "expected pseudo-file")?)?;
            }
            if let Some(after) = target {
                size = add_sizes(size, size_of::<u64>())?;
                size = add_sizes(size, checked_field(after.len(), "target pseudo-file")?)?;
            }
        }
    }
    Ok(size)
}

#[allow(clippy::too_many_lines)]
fn encode_action(out: &mut Vec<u8>, action: &KernelAction, format: KernelObjectFormat) {
    match action {
        KernelAction::RehydrateObject { oid, content } => {
            out.push(1);
            debug_assert_eq!(oid.format, format);
            out.extend_from_slice(oid.as_slice());
            out.extend_from_slice(content);
        }
        KernelAction::WriteWorktreeEntry {
            path,
            expected_before,
            target,
        } => {
            out.push(2);
            write_bytes(out, path);
            match expected_before {
                Some(state) => {
                    out.push(1);
                    encode_entry_state(out, *state);
                }
                None => out.push(0),
            }
            encode_entry_state(out, *target);
        }
        KernelAction::RemoveWorktreeEntry {
            path,
            expected_before,
        } => {
            out.push(3);
            write_bytes(out, path);
            encode_entry_state(out, *expected_before);
        }
        KernelAction::EnsureDir { path, mode } => {
            out.push(4);
            write_bytes(out, path);
            encode_optional_mode(out, *mode);
        }
        KernelAction::RemoveEmptyDir { path, mode } => {
            out.push(5);
            write_bytes(out, path);
            encode_optional_mode(out, *mode);
        }
        KernelAction::WriteIndex {
            expected_before,
            target,
        } => {
            out.push(6);
            match expected_before {
                Some(id) => {
                    out.push(1);
                    out.extend_from_slice(id);
                }
                None => out.push(0),
            }
            out.extend_from_slice(target);
        }
        KernelAction::RemoveIndex { expected_before } => {
            out.push(7);
            out.extend_from_slice(expected_before);
        }
        KernelAction::WriteRef {
            name,
            expected_before,
            target,
        } => {
            out.push(8);
            write_bytes(out, name);
            encode_opt_bytes(out, expected_before.as_deref());
            write_bytes(out, target);
        }
        KernelAction::RemoveRef {
            name,
            expected_before,
        } => {
            out.push(9);
            write_bytes(out, name);
            write_bytes(out, expected_before);
        }
        KernelAction::WritePackedRefs {
            expected_before,
            target,
        } => {
            out.push(10);
            encode_opt_bytes(out, expected_before.as_deref());
            encode_opt_bytes(out, target.as_deref());
        }
        KernelAction::WriteHead {
            expected_before,
            target,
        } => {
            out.push(11);
            write_bytes(out, expected_before);
            write_bytes(out, target);
        }
        KernelAction::AppendReflog {
            path,
            line,
            move_from,
        } => {
            out.push(12);
            write_bytes(out, path);
            write_bytes(out, line);
            encode_opt_bytes(out, move_from.as_deref());
        }
        KernelAction::RemoveReflog { path } => {
            out.push(13);
            write_bytes(out, path);
        }
        KernelAction::WriteShallow {
            expected_before,
            target,
        } => {
            out.push(14);
            encode_opt_bytes(out, expected_before.as_deref());
            encode_opt_bytes(out, target.as_deref());
        }
        KernelAction::WritePseudoFile {
            path,
            expected_before,
            target,
        } => {
            out.push(15);
            write_bytes(out, path);
            encode_opt_bytes(out, expected_before.as_deref());
            encode_opt_bytes(out, target.as_deref());
        }
    }
}

fn encode_entry_state(out: &mut Vec<u8>, state: KernelEntryState) {
    out.push(state.kind.code());
    out.extend_from_slice(&state.content);
    encode_optional_mode(out, state.mode);
}

fn encode_optional_mode(out: &mut Vec<u8>, mode: Option<u32>) {
    out.extend_from_slice(&mode.unwrap_or(u32::MAX).to_le_bytes());
}

fn encode_opt_bytes(out: &mut Vec<u8>, value: Option<&[u8]>) {
    match value {
        Some(bytes) => {
            out.push(1);
            write_bytes(out, bytes);
        }
        None => out.push(0),
    }
}

fn decode_action(input: &mut &[u8], format: KernelObjectFormat) -> KernelResult<KernelAction> {
    match take_byte(input)? {
        1 => Ok(KernelAction::RehydrateObject {
            oid: KernelOid::from_raw(
                read_fixed_bytes(input, format.raw_len(), "rehydrate oid")?,
                format,
            )?,
            content: read_fixed::<DIGEST_LEN>(input, "rehydrate content")?,
        }),
        2 => {
            let path = read_bytes(input)?;
            let expected_before = match take_byte(input)? {
                0 => None,
                1 => Some(decode_entry_state(input)?),
                marker => {
                    return Err(k_corrupt!("invalid expected-before marker {marker}"));
                }
            };
            let target = decode_entry_state(input)?;
            Ok(KernelAction::WriteWorktreeEntry {
                path,
                expected_before,
                target,
            })
        }
        3 => Ok(KernelAction::RemoveWorktreeEntry {
            path: read_bytes(input)?,
            expected_before: decode_entry_state(input)?,
        }),
        4 => Ok(KernelAction::EnsureDir {
            path: read_bytes(input)?,
            mode: decode_optional_mode(input)?,
        }),
        5 => Ok(KernelAction::RemoveEmptyDir {
            path: read_bytes(input)?,
            mode: decode_optional_mode(input)?,
        }),
        6 => {
            let expected_before = match take_byte(input)? {
                0 => None,
                1 => Some(read_fixed::<DIGEST_LEN>(input, "expected index")?),
                marker => {
                    return Err(k_corrupt!("invalid expected-index marker {marker}"));
                }
            };
            let target = read_fixed::<DIGEST_LEN>(input, "target index")?;
            Ok(KernelAction::WriteIndex {
                expected_before,
                target,
            })
        }
        7 => Ok(KernelAction::RemoveIndex {
            expected_before: read_fixed::<DIGEST_LEN>(input, "expected index")?,
        }),
        8 => Ok(KernelAction::WriteRef {
            name: read_bytes(input)?,
            expected_before: decode_opt_bytes(input, "expected ref")?,
            target: read_bytes(input)?,
        }),
        9 => Ok(KernelAction::RemoveRef {
            name: read_bytes(input)?,
            expected_before: read_bytes(input)?,
        }),
        10 => Ok(KernelAction::WritePackedRefs {
            expected_before: decode_opt_bytes(input, "expected packed-refs")?,
            target: decode_opt_bytes(input, "target packed-refs")?,
        }),
        11 => Ok(KernelAction::WriteHead {
            expected_before: read_bytes(input)?,
            target: read_bytes(input)?,
        }),
        12 => Ok(KernelAction::AppendReflog {
            path: read_bytes(input)?,
            line: read_bytes(input)?,
            move_from: decode_opt_bytes(input, "reflog move source")?,
        }),
        13 => Ok(KernelAction::RemoveReflog {
            path: read_bytes(input)?,
        }),
        14 => Ok(KernelAction::WriteShallow {
            expected_before: decode_opt_bytes(input, "expected shallow")?,
            target: decode_opt_bytes(input, "target shallow")?,
        }),
        15 => Ok(KernelAction::WritePseudoFile {
            path: read_bytes(input)?,
            expected_before: decode_opt_bytes(input, "expected pseudo-file")?,
            target: decode_opt_bytes(input, "target pseudo-file")?,
        }),
        code => Err(k_corrupt!("unknown transaction action code {code}")),
    }
}

fn decode_entry_state(input: &mut &[u8]) -> KernelResult<KernelEntryState> {
    let kind = KernelFileKind::from_code(take_byte(input)?)?;
    let content = read_fixed::<DIGEST_LEN>(input, "entry content")?;
    Ok(KernelEntryState {
        kind,
        content,
        mode: decode_optional_mode(input)?,
    })
}

fn decode_optional_mode(input: &mut &[u8]) -> KernelResult<Option<u32>> {
    let mode = u32::from_le_bytes(read_fixed::<4>(input, "entry mode")?);
    if mode == u32::MAX {
        return Ok(None);
    }
    if mode & !0o7777 != 0 {
        return Err(k_corrupt!("invalid entry permission bits {mode:#o}"));
    }
    Ok(Some(mode))
}

fn decode_opt_bytes(input: &mut &[u8], noun: &str) -> KernelResult<Option<Vec<u8>>> {
    match take_byte(input)? {
        0 => Ok(None),
        1 => Ok(Some(read_bytes(input)?)),
        marker => Err(k_corrupt!("invalid {noun} marker {marker}")),
    }
}
