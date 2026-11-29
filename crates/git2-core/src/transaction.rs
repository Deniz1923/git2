//! Constrained 4-phase mutation transaction journal and crash recovery.
//!
//! Every mutating `git2` operation records a durable pre-operation view and an
//! immutable action plan under `.git/git2/pending/` before touching ordinary Git
//! state. Metadata locks are staged inside `pending/` first and hard-linked
//! without replacement so recovery can prove ownership by `(st_dev, st_ino)` and
//! never modifies an unknown lock.

use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs;
use std::io::Read as _;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use bstr::{BString, ByteSlice};
use rustix::fs::{AtFlags, fsync, renameat, unlinkat};
use rustix::io::Errno;

use crate::consistency;
use crate::object::{GitOid, ObjectFormat, ObjectHasher};
use crate::paths::{CheckedRoot, PathEntryKind, checked_split};
use crate::recovery::{
    CapturePolicy, ContentId, DIGEST_LEN, FileKind, MAX_CAS_BYTES, MAX_OPERATION_BYTES,
    MAX_VIEW_BYTES, Operation, OperationKind, RecoveryLock, RecoveryStore, add_sizes, check_count,
    checked_field, read_bytes, read_content_id, read_count, read_fixed, read_fixed_bytes, read_u64,
    take_byte, take_exact, write_bytes, write_count,
};
use crate::repository::{
    GitLayout, LocalRepository, current_timestamp_seconds, decode_index, known_cas_for_view,
    validate_index,
};
use crate::retention::MAX_OBJECT_BYTES;
use crate::store::{BoundedReader, ObjectStore};
use crate::{Error, Result};

const PLAN_MAGIC: &[u8] = b"git2-plan\0\x01";
/// Versioned plan header for SHA-256 repositories; an object-format byte follows.
const PLAN_MAGIC_V2: &[u8] = b"git2-plan\0\x02";
const PENDING_MAGIC: &[u8] = b"git2-pending\0\x01";
const PENDING_MAGIC_V2: &[u8] = b"git2-pending\0\x02";
const DELEGATED_MAGIC: &[u8] = b"git2-delegated\0\x01";
/// SHA-1 delegated record with a pseudo-ref section (the only version we write for SHA-1).
const DELEGATED_MAGIC_V2: &[u8] = b"git2-delegated\0\x02";
/// SHA-256 delegated record: an object-format byte follows, then body and pseudo-ref section.
const DELEGATED_MAGIC_V3: &[u8] = b"git2-delegated\0\x03";
const ACTIVE_RECORD: &str = "active";
const DELEGATED_RECORD: &str = "delegated";
const PLAN_RECORD: &str = "plan";

/// A validated sidecar and repository anchor that does not require a valid index or complete worktree.
#[derive(Debug, Clone)]
pub struct RecoveryRepository {
    git_dir: PathBuf,
    common_dir: PathBuf,
    workdir: PathBuf,
    store: RecoveryStore,
}

impl RecoveryRepository {
    /// Open an adopted repository by walking upward from `path` to its worktree metadata.
    ///
    /// Unlike [`LocalRepository::discover`], this succeeds even if an interrupted mutation left
    /// the index or working tree incomplete. Both a `.git` directory and a `gitdir:` file (linked
    /// worktrees and `--separate-git-dir`) are supported; the recovery sidecar is per worktree.
    ///
    /// # Errors
    ///
    /// Returns an error if no supported Git metadata is found or the private recovery store is
    /// absent, unsafe, legacy, or corrupt.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let start = fs::canonicalize(path.as_ref())?;
        for candidate_workdir in start.ancestors() {
            let Some(layout) = GitLayout::discover_from_workdir(candidate_workdir)? else {
                continue;
            };
            let store = RecoveryStore::open(layout.git_dir())?;
            return Ok(Self {
                git_dir: layout.git_dir().to_path_buf(),
                common_dir: layout.common_dir().to_path_buf(),
                workdir: candidate_workdir.to_path_buf(),
                store,
            });
        }
        Err(Error::UnsupportedRepository(
            "could not find a supported Git repository".to_owned(),
        ))
    }

    /// Return this worktree's Git directory (`$GIT_DIR`).
    #[must_use]
    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// Return the object format recorded by the selected recovery view.
    ///
    /// # Errors
    ///
    /// Returns an error if the selected operation or its view is unavailable or corrupt.
    pub fn object_format(&self) -> Result<ObjectFormat> {
        let operation = self.store.read_operation(self.store.head()?)?;
        Ok(self.store.read_view(operation.after)?.object_format)
    }

    /// Return the shared Git common directory (`$GIT_COMMON_DIR`).
    #[must_use]
    pub fn common_dir(&self) -> &Path {
        &self.common_dir
    }

    /// Return this worktree's directory layout.
    #[must_use]
    pub(crate) fn layout(&self) -> GitLayout {
        GitLayout::new(self.git_dir.clone(), self.common_dir.clone())
    }

    /// Open a checked Git-metadata root that resolves shared paths in the common directory.
    pub(crate) fn meta_root(&self) -> Result<CheckedRoot> {
        self.layout().meta_root()
    }

    /// Return the working-tree root directory.
    #[must_use]
    pub fn workdir(&self) -> &Path {
        &self.workdir
    }

    /// Return the open private recovery store.
    #[must_use]
    pub fn store(&self) -> &RecoveryStore {
        &self.store
    }
}

/// Expected or target state of one captured worktree entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryState {
    pub kind: FileKind,
    pub content: ContentId,
}

/// One primitive checked action in the constrained mutation plan vocabulary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    RehydrateObject {
        oid: GitOid,
        content: ContentId,
    },
    WriteWorktreeEntry {
        path: BString,
        expected_before: Option<EntryState>,
        target: EntryState,
    },
    RemoveWorktreeEntry {
        path: BString,
        expected_before: EntryState,
    },
    EnsureDir {
        path: BString,
    },
    RemoveEmptyDir {
        path: BString,
    },
    WriteIndex {
        expected_before: Option<ContentId>,
        target: ContentId,
    },
    RemoveIndex {
        expected_before: ContentId,
    },
    WriteRef {
        name: BString,
        expected_before: Option<BString>,
        target: BString,
    },
    RemoveRef {
        name: BString,
        expected_before: BString,
    },
    WritePackedRefs {
        expected_before: Option<BString>,
        target: Option<BString>,
    },
    WriteHead {
        expected_before: BString,
        target: BString,
    },
    /// Append an exact Git reflog line, optionally moving an existing log first.
    AppendReflog {
        path: BString,
        line: BString,
        move_from: Option<BString>,
    },
    /// Remove a deleted branch's reflog file (idempotent).
    RemoveReflog {
        path: BString,
    },
}

/// Target scope of a single planned change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ChangeScope {
    Object,
    Worktree,
    Directory,
    Index,
    Ref,
    PackedRefs,
    Head,
}

/// Effect kind of a single planned change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ChangeKind {
    Rehydrate,
    Add,
    Replace,
    Remove,
}

/// Human- and script-readable preview item for a planned mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub scope: ChangeScope,
    pub kind: ChangeKind,
    pub path: BString,
}

/// Escape raw path bytes into a single-line printable ASCII string.
#[must_use]
pub fn escape_path_bytes(bytes: &[u8]) -> String {
    let needs_quotes = bytes
        .iter()
        .any(|&b| b < 0x20 || b == 0x7f || b >= 0x80 || b == b'\\' || b == b'"');
    if !needs_quotes && let Ok(valid) = std::str::from_utf8(bytes) {
        return valid.to_owned();
    }
    let mut out = String::with_capacity(bytes.len() + 2);
    out.push('"');
    for &byte in bytes {
        match byte {
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            b'\\' => out.push_str("\\\\"),
            b'"' => out.push_str("\\\""),
            0x20..=0x7e => out.push(char::from(byte)),
            other => {
                let _ = write!(out, "\\x{other:02x}");
            }
        }
    }
    out.push('"');
    out
}

/// Format a [`Change`] into one single-line byte-safe preview line.
#[must_use]
pub fn format_change_line(change: &Change) -> String {
    let kind = match change.kind {
        ChangeKind::Rehydrate => "rehydrate",
        ChangeKind::Add => "add",
        ChangeKind::Replace => "replace",
        ChangeKind::Remove => "remove",
    };
    let scope = match change.scope {
        ChangeScope::Object => "object",
        ChangeScope::Worktree => "worktree",
        ChangeScope::Directory => "dir",
        ChangeScope::Index => "index",
        ChangeScope::Ref => "ref",
        ChangeScope::PackedRefs => "packed-refs",
        ChangeScope::Head => "head",
    };
    format!(
        "{kind} {scope} {}",
        escape_path_bytes(change.path.as_slice())
    )
}

/// A self-contained mutation plan bound to observed recovery and live-repository views.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutationPlan {
    pub expected_head: ContentId,
    pub before_view: ContentId,
    pub target_view: ContentId,
    pub command: BString,
    pub actions: Vec<Action>,
    pub changes: Vec<Change>,
}

impl MutationPlan {
    /// Return the planned human/script preview items for this mutation plan.
    #[must_use]
    pub fn changes(&self) -> &[Change] {
        &self.changes
    }

    /// Derive semantic preview changes from an ordered list of primitive actions.
    #[must_use]
    pub fn changes_for_actions(actions: &[Action]) -> Vec<Change> {
        actions
            .iter()
            .filter_map(|action| match action {
                Action::RehydrateObject { oid, .. } => Some(Change {
                    scope: ChangeScope::Object,
                    kind: ChangeKind::Rehydrate,
                    path: BString::from(oid.to_string()),
                }),
                Action::WriteWorktreeEntry {
                    path,
                    expected_before,
                    ..
                } => Some(Change {
                    scope: ChangeScope::Worktree,
                    kind: if expected_before.is_some() {
                        ChangeKind::Replace
                    } else {
                        ChangeKind::Add
                    },
                    path: path.clone(),
                }),
                Action::RemoveWorktreeEntry { path, .. } => Some(Change {
                    scope: ChangeScope::Worktree,
                    kind: ChangeKind::Remove,
                    path: path.clone(),
                }),
                Action::EnsureDir { .. }
                | Action::RemoveEmptyDir { .. }
                | Action::AppendReflog { .. }
                | Action::RemoveReflog { .. } => None,
                Action::WriteIndex {
                    expected_before, ..
                } => Some(Change {
                    scope: ChangeScope::Index,
                    kind: if expected_before.is_some() {
                        ChangeKind::Replace
                    } else {
                        ChangeKind::Add
                    },
                    path: BString::from("index"),
                }),
                Action::RemoveIndex { .. } => Some(Change {
                    scope: ChangeScope::Index,
                    kind: ChangeKind::Remove,
                    path: BString::from("index"),
                }),
                Action::WriteRef {
                    name,
                    expected_before,
                    ..
                } => Some(Change {
                    scope: ChangeScope::Ref,
                    kind: if expected_before.is_some() {
                        ChangeKind::Replace
                    } else {
                        ChangeKind::Add
                    },
                    path: name.clone(),
                }),
                Action::RemoveRef { name, .. } => Some(Change {
                    scope: ChangeScope::Ref,
                    kind: ChangeKind::Remove,
                    path: name.clone(),
                }),
                Action::WritePackedRefs {
                    expected_before,
                    target,
                } => Some(Change {
                    scope: ChangeScope::PackedRefs,
                    kind: match (expected_before.is_some(), target.is_some()) {
                        (false, true) => ChangeKind::Add,
                        (true, false) => ChangeKind::Remove,
                        _ => ChangeKind::Replace,
                    },
                    path: BString::from("packed-refs"),
                }),
                Action::WriteHead { .. } => Some(Change {
                    scope: ChangeScope::Head,
                    kind: ChangeKind::Replace,
                    path: BString::from("HEAD"),
                }),
            })
            .collect()
    }
}

/// The persisted phases of a pending transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingPhase {
    Prepared = 1,
    Applying = 2,
    Finalizing = 3,
    Committed = 4,
    Delegated = 5,
}

impl PendingPhase {
    const fn code(self) -> u8 {
        self as u8
    }

    fn from_code(code: u8) -> Result<Self> {
        match code {
            1 => Ok(Self::Prepared),
            2 => Ok(Self::Applying),
            3 => Ok(Self::Finalizing),
            4 => Ok(Self::Committed),
            5 => Ok(Self::Delegated),
            _ => Err(Error::CorruptRecovery(format!(
                "unknown pending transaction phase {code}"
            ))),
        }
    }
}

/// Read-only diagnostic summary of a pending transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSummary {
    pub tx_id: ContentId,
    pub parent: ContentId,
    pub before_view: ContentId,
    pub target_view: ContentId,
    pub plan_id: ContentId,
    pub command: BString,
    pub phase: PendingPhase,
    pub next_action: usize,
    pub total_actions: usize,
    pub operation_id: ContentId,
    pub conflict_state: bool,
}

/// Result of reconciling or rolling back a pending transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryOutcome {
    Clean,
    Aborted {
        before_view: ContentId,
    },
    RolledBack {
        before_view: ContentId,
    },
    Finalized {
        operation_id: ContentId,
        after_view: ContentId,
    },
}

/// Deterministic failure-injection hooks used by crash-recovery tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failpoint {
    BeforePendingWrite,
    AfterPrepare,
    BeforeLockPublish(usize),
    AfterLockPublish(usize),
    BeforeAction(usize),
    AfterAction(usize),
    BeforeFinalize,
    AfterOperationWrite,
    AfterHeadSelection,
    BeforePendingCleanup,
    RecoverAfterOperationWrite,
    RecoverAfterHeadSelection,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LockOwner {
    action_index: usize,
    dev: u64,
    ino: u64,
    lock_rel_path: BString,
    stage_name: BString,
}

/// Exact pre-command bytes of Git pseudo-refs that recovery views do not capture.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PseudoRefs {
    orig_head: Option<BString>,
    fetch_head: Option<BString>,
}

fn write_record_header(out: &mut Vec<u8>, v1: &[u8], v2: &[u8], format: ObjectFormat) {
    if format == ObjectFormat::Sha1 {
        out.extend_from_slice(v1);
    } else {
        out.extend_from_slice(v2);
        out.push(format.code());
    }
}

fn read_record_header(input: &mut &[u8], v1: &[u8], v2: &[u8], noun: &str) -> Result<ObjectFormat> {
    let header_len = v1.len();
    let header = take_exact(input, header_len)
        .ok_or_else(|| Error::CorruptRecovery(format!("{noun} header is truncated")))?;
    if header == v1 {
        return Ok(ObjectFormat::Sha1);
    }
    if header != v2 {
        return Err(Error::CorruptRecovery(format!("invalid {noun} header")));
    }
    let format = ObjectFormat::from_code(take_byte(input)?)?;
    if format != ObjectFormat::Sha256 {
        return Err(Error::CorruptRecovery(format!(
            "{noun} declares {format} with an incompatible record version"
        )));
    }
    Ok(format)
}

/// Read a delegated record header, returning the object format and whether the record is a
/// legacy v1 record (which has no pseudo-ref section). Three layouts are accepted:
///
/// * `git2-delegated\0\x01`: legacy SHA-1, no pseudo-ref section (decode only, never written).
/// * `git2-delegated\0\x02`: SHA-1 with a pseudo-ref section.
/// * `git2-delegated\0\x03`: an object-format byte (0x02 = SHA-256), body, pseudo-ref section.
///
/// # Errors
///
/// Returns [`Error::CorruptRecovery`] for a truncated header, an unknown version, an unknown
/// format code, or a format that is incompatible with the record version.
fn read_delegated_header(input: &mut &[u8]) -> Result<(ObjectFormat, bool)> {
    const NOUN: &str = "delegated pending record";
    let magic = take_exact(input, DELEGATED_MAGIC.len())
        .ok_or_else(|| Error::CorruptRecovery(format!("{NOUN} header is truncated")))?;
    if magic == DELEGATED_MAGIC {
        return Ok((ObjectFormat::Sha1, true));
    }
    if magic == DELEGATED_MAGIC_V2 {
        return Ok((ObjectFormat::Sha1, false));
    }
    if magic == DELEGATED_MAGIC_V3 {
        let format = ObjectFormat::from_code(take_byte(input)?)?;
        if format != ObjectFormat::Sha256 {
            return Err(Error::CorruptRecovery(format!(
                "{NOUN} declares {format} with an incompatible record version"
            )));
        }
        return Ok((format, false));
    }
    Err(Error::CorruptRecovery(format!("invalid {NOUN} header")))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DelegatedRecord {
    tx_id: ContentId,
    parent: ContentId,
    before_view: ContentId,
    timestamp_seconds: i64,
    command: BString,
    allow_conflict_rollback: bool,
    /// `None` in a legacy v1 record, whose pseudo-ref state is unknown and must be left alone.
    pseudo_refs: Option<PseudoRefs>,
    object_format: ObjectFormat,
}

impl DelegatedRecord {
    /// Refuse a record whose object format does not match the repository reading it.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptRecovery`] when the formats differ.
    fn ensure_format(&self, expected: ObjectFormat) -> Result<()> {
        if self.object_format != expected {
            return Err(Error::CorruptRecovery(format!(
                "delegated pending record uses {} but the repository uses {expected}",
                self.object_format
            )));
        }
        Ok(())
    }

    fn encode(&self) -> Result<Vec<u8>> {
        let mut total = DELEGATED_MAGIC_V2.len()
            + DIGEST_LEN * 3
            + usize::from(self.object_format == ObjectFormat::Sha256)
            + size_of::<i64>()
            + size_of::<u64>()
            + checked_field(self.command.len(), "delegated command")?
            + 1
            + 1;
        if let Some(refs) = &self.pseudo_refs {
            for (bytes, noun) in [
                (refs.orig_head.as_ref(), "delegated ORIG_HEAD"),
                (refs.fetch_head.as_ref(), "delegated FETCH_HEAD"),
            ] {
                total = add_sizes(total, 1)?;
                if let Some(bytes) = bytes {
                    total = add_sizes(total, size_of::<u64>())?;
                    total = add_sizes(total, checked_field(bytes.len(), noun)?)?;
                }
            }
        }
        if total > MAX_OPERATION_BYTES {
            return Err(Error::CorruptRecovery(format!(
                "delegated pending record is {total} bytes, above the {MAX_OPERATION_BYTES} byte limit"
            )));
        }
        let mut out = Vec::with_capacity(total);
        // SHA-1 uses v2 (with pseudo-refs); SHA-256 uses v3, whose header carries the format.
        write_record_header(
            &mut out,
            DELEGATED_MAGIC_V2,
            DELEGATED_MAGIC_V3,
            self.object_format,
        );
        out.extend_from_slice(self.tx_id.as_bytes());
        out.extend_from_slice(self.parent.as_bytes());
        out.extend_from_slice(self.before_view.as_bytes());
        out.extend_from_slice(&self.timestamp_seconds.to_le_bytes());
        write_bytes(&mut out, self.command.as_ref());
        out.push(u8::from(self.allow_conflict_rollback));
        match &self.pseudo_refs {
            None => out.push(0),
            Some(refs) => {
                out.push(1);
                encode_opt_bytes(&mut out, refs.orig_head.as_ref());
                encode_opt_bytes(&mut out, refs.fetch_head.as_ref());
            }
        }
        debug_assert_eq!(out.len(), total);
        Ok(out)
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_OPERATION_BYTES {
            return Err(Error::CorruptRecovery(format!(
                "delegated pending record of {} bytes exceeds the {MAX_OPERATION_BYTES} byte limit",
                bytes.len()
            )));
        }
        let mut input = bytes;
        let (object_format, legacy) = read_delegated_header(&mut input)?;
        let tx_id = read_content_id(&mut input, "delegated transaction id")?;
        let parent = read_content_id(&mut input, "delegated parent operation")?;
        let before_view = read_content_id(&mut input, "delegated before view")?;
        let ts_bytes = read_fixed::<8>(&mut input, "delegated timestamp")?;
        let timestamp_seconds = i64::from_le_bytes(ts_bytes);
        let command = read_bytes(&mut input)?;
        let allow_conflict_rollback = match take_byte(&mut input)? {
            0 => false,
            1 => true,
            marker => {
                return Err(Error::CorruptRecovery(format!(
                    "invalid delegated conflict marker {marker}"
                )));
            }
        };
        let pseudo_refs = if legacy {
            None
        } else {
            match take_byte(&mut input)? {
                0 => None,
                1 => Some(PseudoRefs {
                    orig_head: decode_opt_bytes(&mut input, "delegated ORIG_HEAD")?,
                    fetch_head: decode_opt_bytes(&mut input, "delegated FETCH_HEAD")?,
                }),
                marker => {
                    return Err(Error::CorruptRecovery(format!(
                        "invalid delegated pseudo-ref marker {marker}"
                    )));
                }
            }
        };
        if !input.is_empty() {
            return Err(Error::CorruptRecovery(
                "trailing bytes after delegated pending record".to_owned(),
            ));
        }
        Ok(Self {
            tx_id,
            parent,
            before_view,
            timestamp_seconds,
            command,
            allow_conflict_rollback,
            pseudo_refs,
            object_format,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingRecord {
    tx_id: ContentId,
    parent: ContentId,
    before_view: ContentId,
    target_view: ContentId,
    plan_id: ContentId,
    timestamp_seconds: i64,
    command: BString,
    phase: PendingPhase,
    next_action: usize,
    lock_owner: Option<LockOwner>,
    object_format: ObjectFormat,
}

impl PendingRecord {
    fn operation(&self) -> Operation {
        Operation {
            parent: Some(self.parent),
            before: self.before_view,
            after: self.target_view,
            kind: OperationKind::Git2(self.command.clone()),
            timestamp_seconds: self.timestamp_seconds,
        }
    }

    fn operation_id(&self) -> Result<ContentId> {
        Ok(ContentId::for_bytes(&self.operation().encode()?))
    }

    fn encode(&self) -> Result<Vec<u8>> {
        let mut total = PENDING_MAGIC.len()
            + DIGEST_LEN * 5
            + usize::from(self.object_format == ObjectFormat::Sha256)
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
            return Err(Error::CorruptRecovery(format!(
                "pending record is {total} bytes, above the {MAX_OPERATION_BYTES} byte limit"
            )));
        }
        let mut out = Vec::with_capacity(total);
        write_record_header(
            &mut out,
            PENDING_MAGIC,
            PENDING_MAGIC_V2,
            self.object_format,
        );
        out.extend_from_slice(self.tx_id.as_bytes());
        out.extend_from_slice(self.parent.as_bytes());
        out.extend_from_slice(self.before_view.as_bytes());
        out.extend_from_slice(self.target_view.as_bytes());
        out.extend_from_slice(self.plan_id.as_bytes());
        out.extend_from_slice(&self.timestamp_seconds.to_le_bytes());
        write_bytes(&mut out, self.command.as_ref());
        out.push(self.phase.code());
        write_count(&mut out, self.next_action);
        match &self.lock_owner {
            Some(owner) => {
                out.push(1);
                write_count(&mut out, owner.action_index);
                out.extend_from_slice(&owner.dev.to_le_bytes());
                out.extend_from_slice(&owner.ino.to_le_bytes());
                write_bytes(&mut out, owner.lock_rel_path.as_ref());
                write_bytes(&mut out, owner.stage_name.as_ref());
            }
            None => out.push(0),
        }
        debug_assert_eq!(out.len(), total);
        Ok(out)
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_OPERATION_BYTES {
            return Err(Error::CorruptRecovery(format!(
                "pending record of {} bytes exceeds the {MAX_OPERATION_BYTES} byte limit",
                bytes.len()
            )));
        }
        let mut input = bytes;
        let object_format = read_record_header(
            &mut input,
            PENDING_MAGIC,
            PENDING_MAGIC_V2,
            "pending record",
        )?;
        let tx_id = read_content_id(&mut input, "transaction id")?;
        let parent = read_content_id(&mut input, "parent operation")?;
        let before_view = read_content_id(&mut input, "before view")?;
        let target_view = read_content_id(&mut input, "target view")?;
        let plan_id = read_content_id(&mut input, "plan id")?;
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
                Some(LockOwner {
                    action_index,
                    dev,
                    ino,
                    lock_rel_path,
                    stage_name,
                })
            }
            marker => {
                return Err(Error::CorruptRecovery(format!(
                    "invalid pending lock-owner marker {marker}"
                )));
            }
        };
        if !input.is_empty() {
            return Err(Error::CorruptRecovery(
                "pending record has trailing bytes".to_owned(),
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

fn encode_plan(actions: &[Action], format: ObjectFormat) -> Result<Vec<u8>> {
    let mut total =
        PLAN_MAGIC.len() + size_of::<u64>() + usize::from(format == ObjectFormat::Sha256);
    for action in actions {
        total = add_sizes(total, encoded_action_size(action, format)?)?;
    }
    if total > MAX_VIEW_BYTES {
        return Err(Error::CorruptRecovery(format!(
            "the encoded plan is {total} bytes, above the {MAX_VIEW_BYTES} byte limit"
        )));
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

#[allow(clippy::too_many_lines)]
fn encoded_action_size(action: &Action, format: ObjectFormat) -> Result<usize> {
    let mut size = 1_usize;
    match action {
        Action::RehydrateObject { .. } => {
            size = add_sizes(size, format.raw_len() + DIGEST_LEN)?;
        }
        Action::WriteWorktreeEntry {
            path,
            expected_before,
            ..
        } => {
            size = add_sizes(size, size_of::<u64>())?;
            size = add_sizes(size, checked_field(path.len(), "action path")?)?;
            size = add_sizes(
                size,
                1 + if expected_before.is_some() {
                    1 + DIGEST_LEN
                } else {
                    0
                },
            )?;
            size = add_sizes(size, 1 + DIGEST_LEN)?;
        }
        Action::RemoveWorktreeEntry { path, .. } => {
            size = add_sizes(size, size_of::<u64>())?;
            size = add_sizes(size, checked_field(path.len(), "action path")?)?;
            size = add_sizes(size, 1 + DIGEST_LEN)?;
        }
        Action::EnsureDir { path } | Action::RemoveEmptyDir { path } => {
            size = add_sizes(size, size_of::<u64>())?;
            size = add_sizes(size, checked_field(path.len(), "action dir")?)?;
        }
        Action::WriteIndex {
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
        Action::RemoveIndex { .. } => {
            size = add_sizes(size, DIGEST_LEN)?;
        }
        Action::WriteRef {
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
        Action::RemoveRef {
            name,
            expected_before,
        } => {
            size = add_sizes(size, size_of::<u64>())?;
            size = add_sizes(size, checked_field(name.len(), "ref name")?)?;
            size = add_sizes(size, size_of::<u64>())?;
            size = add_sizes(size, checked_field(expected_before.len(), "expected ref")?)?;
        }
        Action::WritePackedRefs {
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
        Action::WriteHead {
            expected_before,
            target,
        } => {
            size = add_sizes(size, size_of::<u64>() * 2)?;
            size = add_sizes(size, checked_field(expected_before.len(), "expected HEAD")?)?;
            size = add_sizes(size, checked_field(target.len(), "target HEAD")?)?;
        }
        Action::AppendReflog {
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
        Action::RemoveReflog { path } => {
            size = add_sizes(size, size_of::<u64>())?;
            size = add_sizes(size, checked_field(path.len(), "reflog path")?)?;
        }
    }
    Ok(size)
}

#[allow(clippy::too_many_lines)]
fn encode_action(out: &mut Vec<u8>, action: &Action, format: ObjectFormat) {
    match action {
        Action::RehydrateObject { oid, content } => {
            out.push(1);
            debug_assert_eq!(oid.format(), format);
            out.extend_from_slice(oid.as_slice());
            out.extend_from_slice(content.as_bytes());
        }
        Action::WriteWorktreeEntry {
            path,
            expected_before,
            target,
        } => {
            out.push(2);
            write_bytes(out, path.as_ref());
            match expected_before {
                Some(state) => {
                    out.push(1);
                    out.push(state.kind.code());
                    out.extend_from_slice(state.content.as_bytes());
                }
                None => out.push(0),
            }
            out.push(target.kind.code());
            out.extend_from_slice(target.content.as_bytes());
        }
        Action::RemoveWorktreeEntry {
            path,
            expected_before,
        } => {
            out.push(3);
            write_bytes(out, path.as_ref());
            out.push(expected_before.kind.code());
            out.extend_from_slice(expected_before.content.as_bytes());
        }
        Action::EnsureDir { path } => {
            out.push(4);
            write_bytes(out, path.as_ref());
        }
        Action::RemoveEmptyDir { path } => {
            out.push(5);
            write_bytes(out, path.as_ref());
        }
        Action::WriteIndex {
            expected_before,
            target,
        } => {
            out.push(6);
            match expected_before {
                Some(id) => {
                    out.push(1);
                    out.extend_from_slice(id.as_bytes());
                }
                None => out.push(0),
            }
            out.extend_from_slice(target.as_bytes());
        }
        Action::RemoveIndex { expected_before } => {
            out.push(7);
            out.extend_from_slice(expected_before.as_bytes());
        }
        Action::WriteRef {
            name,
            expected_before,
            target,
        } => {
            out.push(8);
            write_bytes(out, name.as_ref());
            encode_opt_bytes(out, expected_before.as_ref());
            write_bytes(out, target.as_ref());
        }
        Action::RemoveRef {
            name,
            expected_before,
        } => {
            out.push(9);
            write_bytes(out, name.as_ref());
            write_bytes(out, expected_before.as_ref());
        }
        Action::WritePackedRefs {
            expected_before,
            target,
        } => {
            out.push(10);
            encode_opt_bytes(out, expected_before.as_ref());
            encode_opt_bytes(out, target.as_ref());
        }
        Action::WriteHead {
            expected_before,
            target,
        } => {
            out.push(11);
            write_bytes(out, expected_before.as_ref());
            write_bytes(out, target.as_ref());
        }
        Action::AppendReflog {
            path,
            line,
            move_from,
        } => {
            out.push(12);
            write_bytes(out, path.as_ref());
            write_bytes(out, line.as_ref());
            encode_opt_bytes(out, move_from.as_ref());
        }
        Action::RemoveReflog { path } => {
            out.push(13);
            write_bytes(out, path.as_ref());
        }
    }
}

fn encode_opt_bytes(out: &mut Vec<u8>, value: Option<&BString>) {
    match value {
        Some(bytes) => {
            out.push(1);
            write_bytes(out, bytes.as_ref());
        }
        None => out.push(0),
    }
}

fn decode_plan(bytes: &[u8]) -> Result<Vec<Action>> {
    if bytes.len() > MAX_VIEW_BYTES {
        return Err(Error::CorruptRecovery(format!(
            "plan record of {} bytes exceeds the {MAX_VIEW_BYTES} byte limit",
            bytes.len()
        )));
    }
    let mut input = bytes;
    let format = read_record_header(&mut input, PLAN_MAGIC, PLAN_MAGIC_V2, "plan record")?;
    let count = read_count(&mut input)?;
    check_count(count, 2, input.len(), "plan action")?;
    let mut actions = Vec::with_capacity(count);
    for _ in 0..count {
        actions.push(decode_action(&mut input, format)?);
    }
    if !input.is_empty() {
        return Err(Error::CorruptRecovery(
            "plan record has trailing bytes".to_owned(),
        ));
    }
    Ok(actions)
}

fn decode_action(input: &mut &[u8], format: ObjectFormat) -> Result<Action> {
    match take_byte(input)? {
        1 => Ok(Action::RehydrateObject {
            oid: GitOid::from_raw(
                read_fixed_bytes(input, format.raw_len(), "rehydrate oid")?,
                format,
            )?,
            content: read_content_id(input, "rehydrate content")?,
        }),
        2 => {
            let path = read_bytes(input)?;
            let expected_before = match take_byte(input)? {
                0 => None,
                1 => Some(decode_entry_state(input)?),
                marker => {
                    return Err(Error::CorruptRecovery(format!(
                        "invalid expected-before marker {marker}"
                    )));
                }
            };
            let target = decode_entry_state(input)?;
            Ok(Action::WriteWorktreeEntry {
                path,
                expected_before,
                target,
            })
        }
        3 => Ok(Action::RemoveWorktreeEntry {
            path: read_bytes(input)?,
            expected_before: decode_entry_state(input)?,
        }),
        4 => Ok(Action::EnsureDir {
            path: read_bytes(input)?,
        }),
        5 => Ok(Action::RemoveEmptyDir {
            path: read_bytes(input)?,
        }),
        6 => {
            let expected_before = match take_byte(input)? {
                0 => None,
                1 => Some(read_content_id(input, "expected index")?),
                marker => {
                    return Err(Error::CorruptRecovery(format!(
                        "invalid expected-index marker {marker}"
                    )));
                }
            };
            let target = read_content_id(input, "target index")?;
            Ok(Action::WriteIndex {
                expected_before,
                target,
            })
        }
        7 => Ok(Action::RemoveIndex {
            expected_before: read_content_id(input, "expected index")?,
        }),
        8 => Ok(Action::WriteRef {
            name: read_bytes(input)?,
            expected_before: decode_opt_bytes(input, "expected ref")?,
            target: read_bytes(input)?,
        }),
        9 => Ok(Action::RemoveRef {
            name: read_bytes(input)?,
            expected_before: read_bytes(input)?,
        }),
        10 => Ok(Action::WritePackedRefs {
            expected_before: decode_opt_bytes(input, "expected packed-refs")?,
            target: decode_opt_bytes(input, "target packed-refs")?,
        }),
        11 => Ok(Action::WriteHead {
            expected_before: read_bytes(input)?,
            target: read_bytes(input)?,
        }),
        12 => Ok(Action::AppendReflog {
            path: read_bytes(input)?,
            line: read_bytes(input)?,
            move_from: decode_opt_bytes(input, "reflog move source")?,
        }),
        13 => Ok(Action::RemoveReflog {
            path: read_bytes(input)?,
        }),
        code => Err(Error::CorruptRecovery(format!(
            "unknown transaction action code {code}"
        ))),
    }
}

fn decode_entry_state(input: &mut &[u8]) -> Result<EntryState> {
    let kind = FileKind::from_code(take_byte(input)?)?;
    let content = read_content_id(input, "entry content")?;
    Ok(EntryState { kind, content })
}

fn decode_opt_bytes(input: &mut &[u8], noun: &str) -> Result<Option<BString>> {
    match take_byte(input)? {
        0 => Ok(None),
        1 => Ok(Some(read_bytes(input)?)),
        marker => Err(Error::CorruptRecovery(format!(
            "invalid {noun} marker {marker}"
        ))),
    }
}

/// Inspect any pending transaction without taking the lock or modifying repository state.
///
/// # Errors
///
/// Returns an error if the pending record or plan is unreadable, corrupt, or fails verification.
pub fn pending(repo: &RecoveryRepository) -> Result<Option<PendingSummary>> {
    let dir = repo.store().pending_dir()?;
    if !dir.exists(ACTIVE_RECORD)? {
        if !dir.exists(DELEGATED_RECORD)? {
            return Ok(None);
        }
        let record = DelegatedRecord::decode(&dir.read(DELEGATED_RECORD, MAX_OPERATION_BYTES)?)?;
        record.ensure_format(repo.object_format()?)?;
        let conflict_state = has_git_conflict_state(repo.git_dir())?;
        return Ok(Some(PendingSummary {
            tx_id: record.tx_id,
            parent: record.parent,
            before_view: record.before_view,
            target_view: record.before_view,
            plan_id: record.tx_id,
            command: record.command,
            phase: PendingPhase::Delegated,
            next_action: 0,
            total_actions: 0,
            operation_id: record.tx_id,
            conflict_state,
        }));
    }
    let record = PendingRecord::decode(&dir.read(ACTIVE_RECORD, MAX_OPERATION_BYTES)?)?;
    let plan_bytes = dir.read(PLAN_RECORD, MAX_VIEW_BYTES).map_err(|error| {
        if matches!(&error, Error::Io(cause) if cause.kind() == std::io::ErrorKind::NotFound) {
            Error::CorruptRecovery("pending transaction is missing its plan record".to_owned())
        } else {
            error
        }
    })?;
    if ContentId::for_bytes(&plan_bytes) != record.plan_id {
        return Err(Error::CorruptRecovery(
            "pending plan does not match the active pending transaction".to_owned(),
        ));
    }
    let actions = decode_plan(&plan_bytes)?;
    if record.next_action > actions.len() {
        return Err(Error::CorruptRecovery(
            "pending action index exceeds total plan actions".to_owned(),
        ));
    }
    let operation_id = record.operation_id()?;
    Ok(Some(PendingSummary {
        tx_id: record.tx_id,
        parent: record.parent,
        before_view: record.before_view,
        target_view: record.target_view,
        plan_id: record.plan_id,
        command: record.command,
        phase: record.phase,
        next_action: record.next_action,
        total_actions: actions.len(),
        operation_id,
        conflict_state: false,
    }))
}

/// Return the recovery views referenced by any active pending record.
///
/// Storage reporting uses this to count pending roots as reachable; garbage
/// collection refuses a non-empty `pending/` before it deletes anything.
///
/// # Errors
///
/// Returns an error if a pending record is present but unreadable or corrupt.
pub fn pending_view_ids(store: &RecoveryStore) -> Result<Vec<ContentId>> {
    let dir = store.pending_dir()?;
    if !dir.exists(ACTIVE_RECORD)? {
        if dir.exists(DELEGATED_RECORD)? {
            let record =
                DelegatedRecord::decode(&dir.read(DELEGATED_RECORD, MAX_OPERATION_BYTES)?)?;
            if let Some(format) = store.format() {
                record.ensure_format(format)?;
            }
            return Ok(vec![record.before_view]);
        }
        return Ok(Vec::new());
    }
    let record = PendingRecord::decode(&dir.read(ACTIVE_RECORD, MAX_OPERATION_BYTES)?)?;
    if record.before_view == record.target_view {
        Ok(vec![record.before_view])
    } else {
        Ok(vec![record.before_view, record.target_view])
    }
}

/// Return CAS identifiers referenced directly by an active pending plan.
///
/// Storage reporting treats these as reachable roots because a recovery may
/// still need them even when no view names them.
///
/// # Errors
///
/// Returns an error if the pending record or plan is missing or corrupt.
pub fn pending_content_ids(store: &RecoveryStore) -> Result<Vec<ContentId>> {
    let dir = store.pending_dir()?;
    if !dir.exists(ACTIVE_RECORD)? {
        return Ok(Vec::new());
    }
    let record = PendingRecord::decode(&dir.read(ACTIVE_RECORD, MAX_OPERATION_BYTES)?)?;
    let plan_bytes = dir.read(PLAN_RECORD, MAX_VIEW_BYTES).map_err(|error| {
        if matches!(&error, Error::Io(cause) if cause.kind() == std::io::ErrorKind::NotFound) {
            Error::CorruptRecovery("pending transaction is missing its plan record".to_owned())
        } else {
            error
        }
    })?;
    if ContentId::for_bytes(&plan_bytes) != record.plan_id {
        return Err(Error::CorruptRecovery(
            "pending plan does not match the active pending transaction".to_owned(),
        ));
    }
    let mut ids = Vec::new();
    for action in decode_plan(&plan_bytes)? {
        match action {
            Action::RehydrateObject { content, .. }
            | Action::RemoveIndex {
                expected_before: content,
            } => ids.push(content),
            Action::WriteIndex {
                expected_before,
                target,
            } => {
                if let Some(content) = expected_before {
                    ids.push(content);
                }
                ids.push(target);
            }
            Action::WriteWorktreeEntry {
                expected_before,
                target,
                ..
            } => {
                if let Some(state) = expected_before {
                    ids.push(state.content);
                }
                ids.push(target.content);
            }
            Action::RemoveWorktreeEntry {
                expected_before, ..
            } => ids.push(expected_before.content),
            // Reflog actions (tags 12 and 13) carry only paths, lines and
            // bytes; like the remaining actions here they name no CAS records.
            Action::AppendReflog { .. }
            | Action::RemoveReflog { .. }
            | Action::EnsureDir { .. }
            | Action::RemoveEmptyDir { .. }
            | Action::WriteRef { .. }
            | Action::RemoveRef { .. }
            | Action::WritePackedRefs { .. }
            | Action::WriteHead { .. } => {}
        }
    }
    Ok(ids)
}

/// Outcome returned by a caller-supplied delegated Git subprocess inside [`run_delegated_with_hook`].
pub(crate) enum DelegatedExit {
    Success,
    Failed(String),
}

/// Summary returned after completing a delegated transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DelegatedOutcome {
    pub(crate) operation_id: Option<ContentId>,
    pub(crate) before_view: ContentId,
    pub(crate) after_view: ContentId,
}

/// Capture the exact bytes of Git pseudo-refs that are absent from recovery views.
///
/// Both files are optional; a present-but-unsafe entry is refused before the pending record
/// exists, so no Git state has been touched when this fails.
fn capture_pseudo_refs(git_meta: &CheckedRoot) -> Result<PseudoRefs> {
    Ok(PseudoRefs {
        orig_head: git_meta
            .read_file_raw(b"ORIG_HEAD", MAX_CAS_BYTES as u64)?
            .map(BString::from),
        fetch_head: git_meta
            .read_file_raw(b"FETCH_HEAD", MAX_CAS_BYTES as u64)?
            .map(BString::from),
    })
}

/// Run a delegated external Git mutation (such as `fetch`, `pull`, `push`, or `remote remove`)
/// inside a durable `pending/delegated` record so interruption or conflicts stay recoverable.
pub(crate) fn run_delegated_with_hook(
    repo: &LocalRepository,
    command: BString,
    allow_conflict_rollback: bool,
    mut hook: impl FnMut(Failpoint) -> Result<()>,
    op: impl FnOnce() -> Result<DelegatedExit>,
) -> Result<DelegatedOutcome> {
    let store = RecoveryStore::open(repo.git_dir())?.with_format(repo.object_format());
    let lock = store.try_lock()?;
    if store.has_pending()? {
        return Err(Error::UnsupportedRepository(
            "a pending transaction exists; reconcile or inspect it with `recover` first".to_owned(),
        ));
    }

    repo.import_external_changes_locked(&store, &lock)?;
    let parent = store.head()?;
    let before_view = store.current_view()?;
    let before = store.read_view(before_view)?;
    let known_cas = known_cas_for_view(&before);
    let pseudo_refs = Some(capture_pseudo_refs(&repo.meta_root()?)?);
    let timestamp_seconds = current_timestamp_seconds();

    let mut tx_input = Vec::new();
    tx_input.extend_from_slice(parent.as_bytes());
    tx_input.extend_from_slice(before_view.as_bytes());
    tx_input.extend_from_slice(&timestamp_seconds.to_le_bytes());
    tx_input.extend_from_slice(command.as_ref());
    let tx_id = ContentId::for_bytes(&tx_input);

    let pending_dir = store.pending_dir()?;
    cleanup_orphan_pending(&store, &pending_dir)?;
    let record = DelegatedRecord {
        tx_id,
        parent,
        before_view,
        timestamp_seconds,
        command,
        allow_conflict_rollback,
        pseudo_refs,
        object_format: repo.object_format(),
    };
    hook(Failpoint::BeforePendingWrite)?;
    pending_dir.write_pointer(DELEGATED_RECORD, &record.encode()?)?;
    hook(Failpoint::AfterPrepare)?;

    match op() {
        Ok(DelegatedExit::Success) => {
            finalize_delegated_success(repo, &store, &record, &known_cas, &mut hook)
        }
        Ok(DelegatedExit::Failed(reason)) => {
            handle_delegated_failure(repo, &store, &record, &Error::UnsupportedRepository(reason))
        }
        Err(error) => handle_delegated_failure(repo, &store, &record, &error),
    }
}

fn finalize_delegated_success(
    repo: &LocalRepository,
    store: &RecoveryStore,
    record: &DelegatedRecord,
    known_cas: &std::collections::BTreeSet<ContentId>,
    hook: &mut impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegatedOutcome> {
    hook(Failpoint::BeforeFinalize)?;
    let Ok(live_repo) = LocalRepository::discover(repo.workdir()) else {
        return Err(Error::UnsupportedRepository(format!(
            "`{}` left the repository in a state git2 cannot adopt automatically; run `git2 recover --rollback` to restore the pre-operation view {}",
            String::from_utf8_lossy(record.command.as_slice()),
            record.before_view
        )));
    };
    let after_view = live_repo.capture_and_persist_view_with_known(store, known_cas)?;
    if after_view == record.before_view {
        store.pending_dir()?.remove_if_exists(DELEGATED_RECORD)?;
        return Ok(DelegatedOutcome {
            operation_id: None,
            before_view: record.before_view,
            after_view,
        });
    }
    let operation = Operation {
        parent: Some(record.parent),
        before: record.before_view,
        after: after_view,
        kind: OperationKind::Git2(record.command.clone()),
        timestamp_seconds: record.timestamp_seconds,
    };
    let operation_id = store.put_operation(&operation)?;
    hook(Failpoint::AfterOperationWrite)?;
    store.set_head(operation_id)?;
    hook(Failpoint::AfterHeadSelection)?;
    hook(Failpoint::BeforePendingCleanup)?;
    store.pending_dir()?.remove_if_exists(DELEGATED_RECORD)?;
    Ok(DelegatedOutcome {
        operation_id: Some(operation_id),
        before_view: record.before_view,
        after_view,
    })
}

fn handle_delegated_failure(
    repo: &LocalRepository,
    store: &RecoveryStore,
    record: &DelegatedRecord,
    error: &Error,
) -> Result<DelegatedOutcome> {
    let policy = store.policy()?;
    if !has_git_conflict_state(repo.git_dir())?
        && let Ok(live) = LocalRepository::discover(repo.workdir())
    {
        if live
            .compute_live_view_readonly(policy)
            .is_ok_and(|live_id| live_id == record.before_view)
        {
            store.pending_dir()?.remove_if_exists(DELEGATED_RECORD)?;
            return Err(Error::UnsupportedRepository(error.to_string()));
        }
        if !record.allow_conflict_rollback && record.command.starts_with(b"pull --ff-only") {
            let before = store.read_view(record.before_view)?;
            let known = known_cas_for_view(&before);
            let after_view = live.capture_and_persist_view_with_known(store, &known)?;
            let ext = Operation {
                parent: Some(record.parent),
                before: record.before_view,
                after: after_view,
                kind: OperationKind::ExternalGit,
                timestamp_seconds: current_timestamp_seconds(),
            };
            let ext_id = store.put_operation(&ext)?;
            store.set_head(ext_id)?;
            store.pending_dir()?.remove_if_exists(DELEGATED_RECORD)?;
            return Err(Error::UnsupportedRepository(error.to_string()));
        }
    }
    let cmd = String::from_utf8_lossy(record.command.as_slice());
    if record.allow_conflict_rollback || has_git_conflict_state(repo.git_dir())? {
        Err(Error::UnsupportedRepository(format!(
            "{error}\n`{cmd}` modified or conflicted the working tree; finish resolving in Git and run `git2 recover`, or run `git2 recover --rollback` to restore view {}",
            record.before_view
        )))
    } else {
        Err(Error::UnsupportedRepository(format!(
            "{error}\n`{cmd}` exited after partial local changes; run `git2 recover` to record them or `git2 recover --rollback` to restore view {}",
            record.before_view
        )))
    }
}

/// Outcome of resuming an existing delegated record with `git <cmd> --continue`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DelegatedContinueOutcome {
    pub(crate) command: BString,
    pub(crate) before_view: ContentId,
    pub(crate) operation_id: Option<ContentId>,
    pub(crate) after_view: ContentId,
    pub(crate) still_conflicted: bool,
}

/// Run a delegated Git `--continue` step inside the original `pending/delegated` record.
///
/// Unlike [`run_delegated_with_hook`], this reuses the durable record written by the original
/// command, so the eventual operation keeps the original `before_view` and command text. When Git
/// stops again (for example a second conflicting commit in a rebase) the pending record stays
/// active and `still_conflicted` is true.
pub(crate) fn run_delegated_continue_with_hook(
    repo: &RecoveryRepository,
    kind: &[u8],
    mut hook: impl FnMut(Failpoint) -> Result<()>,
    op: impl FnOnce() -> Result<()>,
) -> Result<DelegatedContinueOutcome> {
    let store = RecoveryStore::open(repo.git_dir())?.with_format(repo.object_format()?);
    let _lock = store.try_lock()?;
    let pending_dir = store.pending_dir()?;
    if pending_dir.exists(ACTIVE_RECORD)? {
        return Err(Error::UnsupportedRepository(
            "a native pending transaction exists; reconcile it with `git2 recover` first"
                .to_owned(),
        ));
    }
    let record =
        DelegatedRecord::decode(&pending_dir.read(DELEGATED_RECORD, MAX_OPERATION_BYTES)?)?;
    record.ensure_format(repo.object_format()?)?;
    if !command_has_kind(&record.command, kind) {
        return Err(Error::UnsupportedRepository(format!(
            "pending delegated command `{}` does not match this continue command",
            String::from_utf8_lossy(record.command.as_slice())
        )));
    }
    let current_head = store.head()?;
    if current_head != record.parent {
        return Err(Error::CorruptRecovery(format!(
            "recovery HEAD {current_head} does not match delegated pending parent {}",
            record.parent
        )));
    }
    hook(Failpoint::AfterPrepare)?;
    // `git rebase --continue` and `git cherry-pick --continue` exit non-zero when a later commit
    // stops again. That is a normal partial result, not a failed continuation: keep the original
    // record active and report the new conflicts.
    let op_result = op();
    if has_git_conflict_state(repo.git_dir())? {
        return Ok(DelegatedContinueOutcome {
            command: record.command,
            before_view: record.before_view,
            operation_id: None,
            after_view: record.before_view,
            still_conflicted: true,
        });
    }
    if let Err(error) = op_result {
        return Err(Error::UnsupportedRepository(format!(
            "{error}\n`{}` did not finish; resolve any remaining conflicts in Git and run the matching `git2 ... --continue` again, or run `git2 ... --abort` to restore view {}",
            String::from_utf8_lossy(record.command.as_slice()),
            record.before_view
        )));
    }
    match finish_delegated(repo, &store, &pending_dir, &record, &mut hook)? {
        RecoveryOutcome::Finalized {
            operation_id,
            after_view,
        } => Ok(DelegatedContinueOutcome {
            command: record.command,
            before_view: record.before_view,
            operation_id: Some(operation_id),
            after_view,
            still_conflicted: false,
        }),
        RecoveryOutcome::Aborted { before_view } | RecoveryOutcome::RolledBack { before_view } => {
            Ok(DelegatedContinueOutcome {
                command: record.command,
                before_view,
                operation_id: None,
                after_view: before_view,
                still_conflicted: false,
            })
        }
        RecoveryOutcome::Clean => Err(Error::CorruptRecovery(
            "delegated continue completed without a pending record".to_owned(),
        )),
    }
}

fn command_has_kind(command: &[u8], kind: &[u8]) -> bool {
    command == kind
        || command
            .strip_prefix(kind)
            .is_some_and(|rest| rest.first() == Some(&b' '))
}

/// Execute a validated mutation plan atomically and record one new recovery operation.
///
/// # Errors
///
/// Returns an error if another writer holds the lock, a pending transaction already exists,
/// the plan is stale, an action or foreign lock conflicts with live state, or durability fails.
pub fn run(repo: &LocalRepository, plan: &MutationPlan) -> Result<ContentId> {
    run_with_hook(repo, plan, |_| Ok(()))
}

#[doc(hidden)]
pub fn run_with_hook(
    repo: &LocalRepository,
    plan: &MutationPlan,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<ContentId> {
    let store = RecoveryStore::open(repo.git_dir())?.with_format(repo.object_format());
    let lock = store.try_lock()?;
    run_locked_with_hook(repo, &store, &lock, plan, hook)
}

pub(crate) fn run_locked_with_hook(
    repo: &LocalRepository,
    store: &RecoveryStore,
    _lock: &RecoveryLock,
    plan: &MutationPlan,
    mut hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<ContentId> {
    if store.has_pending()? {
        return Err(Error::UnsupportedRepository(
            "a pending transaction exists; reconcile it with `recover` first".to_owned(),
        ));
    }
    let observed_head = store.head()?;
    if observed_head != plan.expected_head {
        return Err(Error::UnsupportedRepository(format!(
            "stale mutation plan: expected recovery HEAD {}, found {observed_head}",
            plan.expected_head
        )));
    }

    let policy = store.policy()?;
    let target_view = store.read_view(plan.target_view)?;
    let before_view = store.read_view(plan.before_view)?;
    let mut known_cas = known_cas_for_view(&before_view);
    known_cas.extend(known_cas_for_view(&target_view));
    validate_plan_inputs(store, &plan.actions)?;
    ensure_no_other_worktree_branch(repo, &plan.actions)?;
    let plan_bytes = encode_plan(&plan.actions, repo.object_format())?;
    let plan_id = ContentId::for_bytes(&plan_bytes);

    let live_view = repo.capture_and_persist_view_with_known(store, &known_cas)?;
    if live_view != plan.before_view {
        return Err(Error::UnsupportedRepository(format!(
            "stale mutation plan: expected live view {}, found {live_view}",
            plan.before_view
        )));
    }
    let parent = publish_external_if_needed(store, observed_head, live_view)?;
    let timestamp_seconds = current_timestamp_seconds();

    let mut pending_input = Vec::new();
    pending_input.extend_from_slice(parent.as_bytes());
    pending_input.extend_from_slice(plan.before_view.as_bytes());
    pending_input.extend_from_slice(plan.target_view.as_bytes());
    pending_input.extend_from_slice(plan_id.as_bytes());
    pending_input.extend_from_slice(&timestamp_seconds.to_le_bytes());
    pending_input.extend_from_slice(plan.command.as_ref());
    let tx_id = ContentId::for_bytes(&pending_input);

    let pending_dir = store.pending_dir()?;
    cleanup_orphan_pending(store, &pending_dir)?;
    pending_dir.write_pointer(PLAN_RECORD, &plan_bytes)?;

    let mut record = PendingRecord {
        tx_id,
        parent,
        before_view: plan.before_view,
        target_view: plan.target_view,
        plan_id,
        timestamp_seconds,
        command: plan.command.clone(),
        phase: PendingPhase::Prepared,
        next_action: 0,
        lock_owner: None,
        object_format: repo.object_format(),
    };
    hook(Failpoint::BeforePendingWrite)?;
    pending_dir.write_pointer(ACTIVE_RECORD, &record.encode()?)?;
    hook(Failpoint::AfterPrepare)?;

    // Re-verify the worktree paths this plan is about to touch immediately before entering
    // `Applying`. Ref/index state is already compare-and-swapped by the primitive actions;
    // this closes the remaining window where ordinary Git could rewrite a file after the
    // pre-operation view was captured. No Git state has been touched yet, so a refusal can
    // drop the prepared record cleanly.
    if let Err(error) = consistency::verify_worktree_preconditions(
        repo.workdir(),
        &before_view,
        &plan.actions,
        policy.max_file_bytes,
    ) {
        let _ = pending_dir.remove_if_exists(ACTIVE_RECORD);
        let _ = pending_dir.remove_if_exists(PLAN_RECORD);
        return Err(error);
    }
    // A plan may affect files that are not explicit worktree actions (for example the file
    // whose bytes `add` stages), so re-capture the whole live view with the warm cache. This
    // also re-checks HEAD, refs, and index bytes one last time.
    let rechecked = repo.capture_and_persist_view_with_known(store, &known_cas)?;
    if rechecked != plan.before_view {
        let _ = pending_dir.remove_if_exists(ACTIVE_RECORD);
        let _ = pending_dir.remove_if_exists(PLAN_RECORD);
        return Err(consistency::retry_error());
    }

    let mut context = TxContext::new(&repo.layout(), repo.workdir(), store, policy, tx_id)?;
    apply_actions(&mut context, &mut record, &plan.actions, &mut hook, false)?;

    record.phase = PendingPhase::Finalizing;
    record.lock_owner = None;
    pending_dir.write_pointer(ACTIVE_RECORD, &record.encode()?)?;
    hook(Failpoint::BeforeFinalize)?;

    let actual_after = repo.capture_and_persist_view_with_known(store, &known_cas)?;
    if actual_after != plan.target_view {
        return Err(Error::CorruptRecovery(format!(
            "post-mutation state hashes to view {actual_after}, expected {}",
            plan.target_view
        )));
    }
    let operation = record.operation();
    let operation_id = store.put_operation(&operation)?;
    hook(Failpoint::AfterOperationWrite)?;
    store.set_head(operation_id)?;
    hook(Failpoint::AfterHeadSelection)?;

    record.phase = PendingPhase::Committed;
    pending_dir.write_pointer(ACTIVE_RECORD, &record.encode()?)?;
    hook(Failpoint::BeforePendingCleanup)?;
    cleanup_pending_state(&context, &plan.actions)?;
    Ok(operation_id)
}

/// Idempotently reconcile a pending transaction after interruption or crash.
///
/// # Errors
///
/// Returns an error if the lock is held, pending metadata is corrupt, an unknown lock blocks
/// progress, or live state diverged from both expected before and after outcomes.
pub fn recover(repo: &RecoveryRepository) -> Result<RecoveryOutcome> {
    recover_with_hook(repo, |_| Ok(()))
}

#[doc(hidden)]
pub fn recover_with_hook(
    repo: &RecoveryRepository,
    mut hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<RecoveryOutcome> {
    let store = repo.store();
    let _lock = store.try_lock()?;
    let pending_dir = store.pending_dir()?;
    if !pending_dir.exists(ACTIVE_RECORD)? {
        if pending_dir.exists(DELEGATED_RECORD)? {
            return recover_delegated(repo, store, &pending_dir, &mut hook);
        }
        cleanup_orphan_pending(store, &pending_dir)?;
        return Ok(RecoveryOutcome::Clean);
    }

    let (mut record, actions) = load_verified_pending(store)?;
    let policy = store.policy()?;
    let mut context = TxContext::new(&repo.layout(), repo.workdir(), store, policy, record.tx_id)?;
    let expected_op_id = record.operation_id()?;
    let current_head = store.head()?;

    if current_head == expected_op_id {
        if let Some(owner) = &record.lock_owner {
            release_owned_lock(&context, owner)?;
        }
        cleanup_pending_state(&context, &actions)?;
        return Ok(RecoveryOutcome::Finalized {
            operation_id: expected_op_id,
            after_view: record.target_view,
        });
    }
    if current_head != record.parent {
        return Err(Error::CorruptRecovery(format!(
            "recovery HEAD {current_head} matches neither pending parent {} nor expected operation {expected_op_id}",
            record.parent
        )));
    }
    if let Some(owner) = &record.lock_owner {
        verify_lock_if_present(&context.git_meta, owner)?;
    }

    if record.phase == PendingPhase::Prepared {
        let live_repo = LocalRepository::discover(repo.workdir())?;
        let actual_before = live_repo.compute_live_view_readonly(policy)?;
        if actual_before != record.before_view {
            return Err(Error::CorruptRecovery(format!(
                "prepared state hashes to view {actual_before}, expected {}",
                record.before_view
            )));
        }
        cleanup_pending_state(&context, &actions)?;
        return Ok(RecoveryOutcome::Aborted {
            before_view: record.before_view,
        });
    }

    let mut noop = |_| Ok(());
    if let Err(error) = apply_actions(&mut context, &mut record, &actions, &mut noop, true) {
        // When the very first action cannot be applied and no view state has changed, the
        // transaction never took effect. Abort cleanly instead of replaying the same failing
        // action on every recovery attempt.
        if record.next_action == 0 {
            if let Some(owner) = &record.lock_owner {
                release_owned_lock(&context, owner)?;
            }
            let live_repo = LocalRepository::discover(repo.workdir())?;
            if live_repo.compute_live_view_readonly(policy)? == record.before_view {
                cleanup_pending_state(&context, &actions)?;
                return Ok(RecoveryOutcome::Aborted {
                    before_view: record.before_view,
                });
            }
        }
        return Err(error);
    }

    record.phase = PendingPhase::Finalizing;
    record.lock_owner = None;
    pending_dir.write_pointer(ACTIVE_RECORD, &record.encode()?)?;

    let live_repo = LocalRepository::discover(repo.workdir())?;
    let actual_after = live_repo.capture_and_persist_view(store)?;
    if actual_after != record.target_view {
        return Err(Error::CorruptRecovery(format!(
            "recovered state hashes to view {actual_after}, expected {}",
            record.target_view
        )));
    }
    let operation_id = store.put_operation(&record.operation())?;
    hook(Failpoint::RecoverAfterOperationWrite)?;
    store.set_head(operation_id)?;
    hook(Failpoint::RecoverAfterHeadSelection)?;

    record.phase = PendingPhase::Committed;
    pending_dir.write_pointer(ACTIVE_RECORD, &record.encode()?)?;
    cleanup_pending_state(&context, &actions)?;
    Ok(RecoveryOutcome::Finalized {
        operation_id,
        after_view: record.target_view,
    })
}

/// Roll back an un-selected pending transaction back to its durable `before_view`.
///
/// # Errors
///
/// Returns an error if the transaction already moved recovery `HEAD`, a foreign lock exists,
/// live state diverged from both expected outcomes, or restoration fails.
pub fn rollback(repo: &RecoveryRepository) -> Result<RecoveryOutcome> {
    let store = repo.store();
    let _lock = store.try_lock()?;
    let pending_dir = store.pending_dir()?;
    if !pending_dir.exists(ACTIVE_RECORD)? {
        if pending_dir.exists(DELEGATED_RECORD)? {
            return rollback_delegated(repo, store, &pending_dir);
        }
        cleanup_orphan_pending(store, &pending_dir)?;
        return Ok(RecoveryOutcome::Clean);
    }

    let (record, actions) = load_verified_pending(store)?;
    let policy = store.policy()?;
    let context = TxContext::new(&repo.layout(), repo.workdir(), store, policy, record.tx_id)?;
    let expected_op_id = record.operation_id()?;
    let current_head = store.head()?;
    if current_head == expected_op_id {
        return Err(Error::UnsupportedRepository(
            "pending transaction already selected recovery HEAD; run `recover` instead".to_owned(),
        ));
    }
    if current_head != record.parent {
        return Err(Error::CorruptRecovery(format!(
            "recovery HEAD {current_head} does not match pending parent {}",
            record.parent
        )));
    }
    if record.phase == PendingPhase::Prepared {
        let live_repo = LocalRepository::discover(repo.workdir())?;
        let actual_before = live_repo.compute_live_view_readonly(policy)?;
        if actual_before != record.before_view {
            return Err(Error::CorruptRecovery(format!(
                "prepared state hashes to view {actual_before}, expected {}",
                record.before_view
            )));
        }
        cleanup_pending_state(&context, &actions)?;
        return Ok(RecoveryOutcome::RolledBack {
            before_view: record.before_view,
        });
    }
    if let Some(owner) = &record.lock_owner {
        release_owned_lock(&context, owner)?;
    }
    cleanup_worktree_temps(&context, &actions)?;

    if !actions.is_empty() {
        let last = record.next_action.min(actions.len() - 1);
        for (idx, action) in actions.iter().enumerate().take(last + 1).rev() {
            if !action_completed(&context, &record, idx, action)? {
                continue;
            }
            rollback_action(&context, idx, action)?;
        }
    }

    let live_repo = LocalRepository::discover(repo.workdir())?;
    let actual_before = live_repo.capture_and_persist_view(store)?;
    if actual_before != record.before_view {
        return Err(Error::CorruptRecovery(format!(
            "rolled-back state hashes to view {actual_before}, expected {}",
            record.before_view
        )));
    }
    cleanup_pending_state(&context, &actions)?;
    Ok(RecoveryOutcome::RolledBack {
        before_view: record.before_view,
    })
}

struct TxContext<'a> {
    git_dir: PathBuf,
    store: &'a RecoveryStore,
    policy: CapturePolicy,
    tx_id: ContentId,
    git_meta: CheckedRoot,
    worktree: CheckedRoot,
    objects: Option<ObjectStore>,
    reader: Option<BoundedReader>,
}

impl<'a> TxContext<'a> {
    fn new(
        layout: &GitLayout,
        workdir: &Path,
        store: &'a RecoveryStore,
        policy: CapturePolicy,
        tx_id: ContentId,
    ) -> Result<Self> {
        Ok(Self {
            git_dir: layout.git_dir().to_path_buf(),
            store,
            policy,
            tx_id,
            git_meta: layout.meta_root()?,
            worktree: CheckedRoot::open(workdir)?,
            objects: None,
            reader: None,
        })
    }

    fn object_store_and_reader(&mut self) -> Result<(&ObjectStore, &mut BoundedReader)> {
        if self.objects.is_none() {
            let objects = ObjectStore::open(&self.git_dir)?;
            let reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
            self.objects = Some(objects);
            self.reader = Some(reader);
        }
        Ok((
            self.objects.as_ref().expect("initialized above"),
            self.reader.as_mut().expect("initialized above"),
        ))
    }
}

fn publish_external_if_needed(
    store: &RecoveryStore,
    observed_head: ContentId,
    live_view: ContentId,
) -> Result<ContentId> {
    let current_view = store.current_view()?;
    if live_view == current_view {
        return Ok(observed_head);
    }
    let ext = Operation {
        parent: Some(observed_head),
        before: current_view,
        after: live_view,
        kind: OperationKind::ExternalGit,
        timestamp_seconds: current_timestamp_seconds(),
    };
    let ext_id = store.put_operation(&ext)?;
    store.set_head(ext_id)?;
    Ok(ext_id)
}

/// Refuse to move or delete a branch that `HEAD` holds in another worktree of this repository.
pub(crate) fn ensure_no_other_worktree_branch(
    repo: &LocalRepository,
    actions: &[Action],
) -> Result<()> {
    let mut targets: Vec<BString> = Vec::new();
    for action in actions {
        match action {
            Action::WriteRef { name, .. } | Action::RemoveRef { name, .. } => {
                if name.starts_with(b"refs/heads/") {
                    targets.push(name.clone());
                }
            }
            Action::WriteHead { target, .. } => {
                let trimmed = crate::reset::trim_newline(target.as_slice());
                if let Some(branch) = trimmed.strip_prefix(b"ref: ")
                    && branch.starts_with(b"refs/heads/")
                {
                    targets.push(BString::from(branch.to_vec()));
                }
            }
            Action::WritePackedRefs {
                expected_before,
                target,
            } => {
                // A packed-only branch can be deleted, renamed, or rewound without any
                // WriteRef/RemoveRef action, so diff the packed buffers as well.
                targets.extend(crate::refs::packed_refs_changed_heads(
                    expected_before.as_deref().map(std::vec::Vec::as_slice),
                    target.as_deref().map(std::vec::Vec::as_slice),
                    repo.object_format(),
                )?);
            }
            _ => {}
        }
    }
    for name in &targets {
        if repo.branch_checked_out_elsewhere(name.as_slice())? {
            return Err(Error::UnsupportedRepository(format!(
                "branch {} is checked out in another worktree",
                escape_path_bytes(name.as_slice())
            )));
        }
    }
    Ok(())
}

fn validate_plan_inputs(store: &RecoveryStore, actions: &[Action]) -> Result<()> {
    for action in actions {
        match action {
            Action::RehydrateObject { oid, content } => {
                verify_retained_object(store, *oid, *content)?;
            }
            Action::WriteWorktreeEntry { path, .. } | Action::RemoveWorktreeEntry { path, .. } => {
                // Path safety is checked here; CAS payloads are verified once before
                // the transaction is prepared (restore::verify_target_view) and again
                // incrementally by the streaming writer before publication.
                checked_split(path.as_slice())?;
            }
            Action::EnsureDir { path } | Action::RemoveEmptyDir { path } => {
                checked_split(path.as_slice())?;
            }
            Action::WriteIndex {
                expected_before,
                target,
            } => {
                if let Some(before) = expected_before {
                    store.read_content(*before)?;
                }
                store.read_content(*target)?;
            }
            Action::RemoveIndex { expected_before } => {
                store.read_content(*expected_before)?;
            }
            Action::WriteRef { name, .. } | Action::RemoveRef { name, .. } => {
                validate_ref_name(name.as_slice())?;
            }
            Action::WritePackedRefs { .. } | Action::WriteHead { .. } => {}
            Action::AppendReflog {
                path,
                line,
                move_from,
            } => crate::reflog::validate_action(
                path.as_slice(),
                line.as_slice(),
                move_from.as_ref().map(|from| from.as_slice()),
            )?,
            Action::RemoveReflog { path } => {
                crate::reflog::validate_path(path.as_slice())?;
            }
        }
    }
    Ok(())
}

/// Verify a retained Git object by hashing its canonical bytes incrementally.
fn verify_retained_object(store: &RecoveryStore, oid: GitOid, content: ContentId) -> Result<()> {
    let mut reader = store.content_reader(content, MAX_OBJECT_BYTES + 32)?;
    let mut hasher = ObjectHasher::new(oid.format());
    let mut chunk = vec![0_u8; 64 * 1024];
    loop {
        let read = reader.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        hasher.update(&chunk[..read]);
    }
    let actual = hasher.finish();
    if actual != oid {
        return Err(Error::CorruptRecovery(format!(
            "retained object {content} hashes to {actual}, expected {oid}"
        )));
    }
    Ok(())
}

fn validate_ref_name(name: &[u8]) -> Result<()> {
    checked_split(name)?;
    // The stash reflog is captured verbatim in views under this one reserved name and is
    // written to `.git/logs/refs/stash` with the same staged-lock discipline as a ref.
    if name == b"logs/refs/stash" {
        return Ok(());
    }
    if !name.starts_with(b"refs/") {
        return Err(Error::UnsupportedRepository(format!(
            "ref {:?} must start with refs/",
            BString::from(name)
        )));
    }
    gix::validate::reference::name(name.as_bstr())
        .map_err(|error| Error::UnsupportedRepository(format!("invalid ref name: {error}")))?;
    Ok(())
}

fn load_verified_pending(store: &RecoveryStore) -> Result<(PendingRecord, Vec<Action>)> {
    let dir = store.pending_dir()?;
    let record = PendingRecord::decode(&dir.read(ACTIVE_RECORD, MAX_OPERATION_BYTES)?)?;
    let plan_bytes = dir.read(PLAN_RECORD, MAX_VIEW_BYTES).map_err(|error| {
        if matches!(&error, Error::Io(cause) if cause.kind() == std::io::ErrorKind::NotFound) {
            Error::CorruptRecovery("pending transaction is missing its plan record".to_owned())
        } else {
            error
        }
    })?;
    if ContentId::for_bytes(&plan_bytes) != record.plan_id {
        return Err(Error::CorruptRecovery(
            "pending plan does not match the active pending transaction".to_owned(),
        ));
    }
    let actions = decode_plan(&plan_bytes)?;
    if record.next_action > actions.len() {
        return Err(Error::CorruptRecovery(
            "pending action index exceeds total plan actions".to_owned(),
        ));
    }
    store.read_operation(record.parent)?;
    store.read_view(record.before_view)?;
    if record.target_view != record.before_view {
        store.read_view(record.target_view)?;
    }
    Ok((record, actions))
}

fn apply_actions(
    ctx: &mut TxContext<'_>,
    record: &mut PendingRecord,
    actions: &[Action],
    hook: &mut impl FnMut(Failpoint) -> Result<()>,
    resuming: bool,
) -> Result<()> {
    let pending_dir = ctx.store.pending_dir()?;
    let start = if record
        .lock_owner
        .as_ref()
        .is_some_and(|o| o.action_index < record.next_action)
    {
        return Err(Error::CorruptRecovery(
            "pending lock owner precedes next action cursor".to_owned(),
        ));
    } else {
        record.next_action
    };

    for (idx, action) in actions.iter().enumerate().skip(start) {
        if let Some(meta) = metadata_spec(ctx.store, action)? {
            apply_locked_metadata(ctx, record, &pending_dir, idx, &meta, hook)?;
        } else {
            record.phase = PendingPhase::Applying;
            record.next_action = idx;
            record.lock_owner = None;
            pending_dir.write_pointer(ACTIVE_RECORD, &record.encode()?)?;
            hook(Failpoint::BeforeAction(idx))?;
            // Only the action the pending cursor still points at can have been attempted
            // before the crash. Later actions are fresh even during recovery, so a reflog
            // append must not skip a byte-identical line left by an earlier operation.
            apply_unlocked_action(ctx, idx, action, resuming && idx == start)?;
        }
        record.phase = PendingPhase::Applying;
        record.next_action = idx + 1;
        record.lock_owner = None;
        pending_dir.write_pointer(ACTIVE_RECORD, &record.encode()?)?;
        hook(Failpoint::AfterAction(idx))?;
    }
    Ok(())
}

struct MetadataActionSpec {
    rel_path: BString,
    lock_rel_path: BString,
    create_parents: bool,
    expected_before: Option<Vec<u8>>,
    target: Option<Vec<u8>>,
}

fn metadata_spec(store: &RecoveryStore, action: &Action) -> Result<Option<MetadataActionSpec>> {
    let spec = match action {
        Action::WriteIndex {
            expected_before,
            target,
        } => MetadataActionSpec {
            rel_path: BString::from(b"index".to_vec()),
            lock_rel_path: BString::from(b"index.lock".to_vec()),
            create_parents: false,
            expected_before: expected_before
                .map(|id| store.read_content(id))
                .transpose()?,
            target: Some(store.read_content(*target)?),
        },
        Action::RemoveIndex { expected_before } => MetadataActionSpec {
            rel_path: BString::from(b"index".to_vec()),
            lock_rel_path: BString::from(b"index.lock".to_vec()),
            create_parents: false,
            expected_before: Some(store.read_content(*expected_before)?),
            target: None,
        },
        Action::WriteRef {
            name,
            expected_before,
            target,
        } => {
            validate_ref_name(name.as_slice())?;
            let mut lock_rel = name.clone();
            lock_rel.extend_from_slice(b".lock");
            MetadataActionSpec {
                rel_path: name.clone(),
                lock_rel_path: lock_rel,
                create_parents: true,
                expected_before: expected_before.as_ref().map(|b| b.to_vec()),
                target: Some(target.to_vec()),
            }
        }
        Action::RemoveRef {
            name,
            expected_before,
        } => {
            validate_ref_name(name.as_slice())?;
            let mut lock_rel = name.clone();
            lock_rel.extend_from_slice(b".lock");
            MetadataActionSpec {
                rel_path: name.clone(),
                lock_rel_path: lock_rel,
                create_parents: false,
                expected_before: Some(expected_before.to_vec()),
                target: None,
            }
        }
        Action::WritePackedRefs {
            expected_before,
            target,
        } => MetadataActionSpec {
            rel_path: BString::from(b"packed-refs".to_vec()),
            lock_rel_path: BString::from(b"packed-refs.lock".to_vec()),
            create_parents: false,
            expected_before: expected_before.as_ref().map(|b| b.to_vec()),
            target: target.as_ref().map(|b| b.to_vec()),
        },
        Action::WriteHead {
            expected_before,
            target,
        } => MetadataActionSpec {
            rel_path: BString::from(b"HEAD".to_vec()),
            lock_rel_path: BString::from(b"HEAD.lock".to_vec()),
            create_parents: false,
            expected_before: Some(expected_before.to_vec()),
            target: Some(target.to_vec()),
        },
        _ => return Ok(None),
    };
    Ok(Some(spec))
}

fn apply_locked_metadata(
    ctx: &TxContext<'_>,
    record: &mut PendingRecord,
    pending_dir: &crate::recovery::disk::Directory,
    idx: usize,
    spec: &MetadataActionSpec,
    hook: &mut impl FnMut(Failpoint) -> Result<()>,
) -> Result<()> {
    let git_meta = &ctx.git_meta;
    let actual = git_meta.read_file_raw(spec.rel_path.as_slice(), MAX_CAS_BYTES as u64)?;
    let resumed_owner = record
        .lock_owner
        .clone()
        .filter(|owner| owner.action_index == idx);

    if let Some(owner) = resumed_owner {
        if owner.lock_rel_path != spec.lock_rel_path {
            return Err(Error::CorruptRecovery(
                "pending lock owner path disagrees with plan action".to_owned(),
            ));
        }
        let stage_name = stage_name_str(&owner.stage_name)?;
        if let Some((dev, ino)) = git_meta.stat_regular_dev_ino(owner.lock_rel_path.as_slice())? {
            if (dev, ino) != (owner.dev, owner.ino) {
                return Err(foreign_lock_error(owner.lock_rel_path.as_slice()));
            }
            if actual == spec.target {
                let (parent, lock_leaf) =
                    git_meta.open_parent_dir(owner.lock_rel_path.as_slice(), false)?;
                let _ = unlinkat(
                    parent.as_fd(),
                    OsStr::from_bytes(&lock_leaf),
                    AtFlags::empty(),
                );
                fsync(parent.as_fd()).map_err(std::io::Error::from)?;
                pending_dir.remove_if_exists(stage_name)?;
                return Ok(());
            }
            if actual != spec.expected_before {
                return Err(divergence_error(spec.rel_path.as_slice()));
            }
            commit_locked_metadata(git_meta, spec)?;
            pending_dir.remove_if_exists(stage_name)?;
            return Ok(());
        }
    }

    if actual == spec.target {
        if let Some(owner) = &record.lock_owner
            && owner.action_index == idx
        {
            pending_dir.remove_if_exists(stage_name_str(&owner.stage_name)?)?;
        }
        return Ok(());
    }
    if actual != spec.expected_before {
        return Err(divergence_error(spec.rel_path.as_slice()));
    }

    let stage_name = stage_file_name(ctx.tx_id, idx);
    let stage_bytes = spec.target.as_deref().unwrap_or(&[]);
    let (dev, ino) = pending_dir.create_stage_file(&stage_name, stage_bytes)?;
    record.phase = PendingPhase::Applying;
    record.next_action = idx;
    record.lock_owner = Some(LockOwner {
        action_index: idx,
        dev,
        ino,
        lock_rel_path: spec.lock_rel_path.clone(),
        stage_name: BString::from(stage_name.as_str()),
    });
    pending_dir.write_pointer(ACTIVE_RECORD, &record.encode()?)?;
    hook(Failpoint::BeforeLockPublish(idx))?;

    let (parent, lock_leaf) =
        git_meta.open_parent_dir(spec.lock_rel_path.as_slice(), spec.create_parents)?;
    let linked = pending_dir.link_to(&stage_name, parent.as_fd(), OsStr::from_bytes(&lock_leaf))?;
    if !linked {
        let existing = git_meta.stat_regular_dev_ino(spec.lock_rel_path.as_slice())?;
        if existing != Some((dev, ino)) {
            let _ = pending_dir.remove_if_exists(&stage_name);
            return Err(foreign_lock_error(spec.lock_rel_path.as_slice()));
        }
    }
    fsync(parent.as_fd()).map_err(std::io::Error::from)?;
    hook(Failpoint::AfterLockPublish(idx))?;

    let rechecked = git_meta.read_file_raw(spec.rel_path.as_slice(), MAX_CAS_BYTES as u64)?;
    if rechecked != spec.expected_before {
        if git_meta.stat_regular_dev_ino(spec.lock_rel_path.as_slice())? == Some((dev, ino)) {
            let _ = unlinkat(
                parent.as_fd(),
                OsStr::from_bytes(&lock_leaf),
                AtFlags::empty(),
            );
            let _ = fsync(parent.as_fd());
        }
        let _ = pending_dir.remove_if_exists(&stage_name);
        return Err(divergence_error(spec.rel_path.as_slice()));
    }

    commit_locked_metadata(git_meta, spec)?;
    pending_dir.remove_if_exists(&stage_name)?;
    Ok(())
}

fn commit_locked_metadata(git_meta: &CheckedRoot, spec: &MetadataActionSpec) -> Result<()> {
    let (parent, target_leaf) =
        git_meta.open_parent_dir(spec.rel_path.as_slice(), spec.create_parents)?;
    let (_, lock_leaf) = git_meta.open_parent_dir(spec.lock_rel_path.as_slice(), false)?;
    let target_os = OsStr::from_bytes(&target_leaf);
    let lock_os = OsStr::from_bytes(&lock_leaf);
    if spec.target.is_some() {
        renameat(parent.as_fd(), lock_os, parent.as_fd(), target_os)
            .map_err(std::io::Error::from)?;
        fsync(parent.as_fd()).map_err(std::io::Error::from)?;
    } else {
        match unlinkat(parent.as_fd(), target_os, AtFlags::empty()) {
            Ok(()) | Err(rustix::io::Errno::NOENT) => {}
            Err(error) => return Err(std::io::Error::from(error).into()),
        }
        fsync(parent.as_fd()).map_err(std::io::Error::from)?;
        match unlinkat(parent.as_fd(), lock_os, AtFlags::empty()) {
            Ok(()) | Err(rustix::io::Errno::NOENT) => {}
            Err(error) => return Err(std::io::Error::from(error).into()),
        }
        fsync(parent.as_fd()).map_err(std::io::Error::from)?;
        if spec.rel_path.starts_with(b"refs/") {
            prune_empty_ref_ancestors(git_meta, spec.rel_path.as_slice())?;
        }
    }
    Ok(())
}

fn prune_empty_ref_ancestors(git_meta: &CheckedRoot, ref_path: &[u8]) -> Result<()> {
    let mut current = ref_path;
    while let Some(slash) = current.rfind_byte(b'/') {
        current = &current[..slash];
        if current == b"refs" || current == b"refs/heads" || current == b"refs/tags" {
            break;
        }
        match git_meta.remove_empty_dir(current) {
            Ok(()) => {}
            Err(Error::Io(error))
                if error.kind() == std::io::ErrorKind::DirectoryNotEmpty
                    || error.raw_os_error() == Some(Errno::NOTEMPTY.raw_os_error())
                    || error.raw_os_error() == Some(Errno::EXIST.raw_os_error()) =>
            {
                break;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn apply_unlocked_action(
    ctx: &mut TxContext<'_>,
    idx: usize,
    action: &Action,
    replay: bool,
) -> Result<()> {
    match action {
        Action::RehydrateObject { oid, content } => {
            let store = ctx.store;
            let (objects, reader) = ctx.object_store_and_reader()?;
            match reader.read_physical(*oid) {
                Ok(_) => Ok(()),
                Err(Error::ObjectNotFound(_)) => {
                    let canonical = store.content_reader(*content, MAX_OBJECT_BYTES + 32)?;
                    objects.write_canonical_from_reader(*oid, canonical, MAX_OBJECT_BYTES + 32)
                }
                Err(error) => Err(error),
            }
        }
        Action::WriteWorktreeEntry {
            path,
            expected_before,
            target,
        } => {
            let actual =
                read_entry_state(&ctx.worktree, path.as_slice(), ctx.policy.max_file_bytes)?;
            if actual == Some(*target) {
                return Ok(());
            }
            if actual != *expected_before {
                return Err(divergence_error(path.as_slice()));
            }
            let temp_name = worktree_temp_name(ctx.tx_id, idx);
            write_entry_from_cas(
                &ctx.worktree,
                ctx.store,
                path.as_slice(),
                *target,
                &temp_name,
                usize::try_from(ctx.policy.max_file_bytes).unwrap_or(usize::MAX),
            )
        }
        Action::RemoveWorktreeEntry {
            path,
            expected_before,
        } => {
            let actual =
                read_entry_state(&ctx.worktree, path.as_slice(), ctx.policy.max_file_bytes)?;
            if actual.is_none() {
                return Ok(());
            }
            if actual != Some(*expected_before) {
                return Err(divergence_error(path.as_slice()));
            }
            ctx.worktree.remove_entry(path.as_slice())
        }
        Action::EnsureDir { path } => match ctx.worktree.entry_kind(path.as_slice())? {
            Some(PathEntryKind::Directory) => Ok(()),
            None => ctx.worktree.ensure_dir(path.as_slice()),
            Some(_) => Err(divergence_error(path.as_slice())),
        },
        Action::RemoveEmptyDir { path } => match ctx.worktree.entry_kind(path.as_slice())? {
            None => Ok(()),
            Some(PathEntryKind::Directory) => ctx.worktree.remove_empty_dir(path.as_slice()),
            Some(_) => Err(divergence_error(path.as_slice())),
        },
        Action::AppendReflog {
            path,
            line,
            move_from,
        } => crate::reflog::apply_append(
            &ctx.git_meta,
            path.as_slice(),
            line.as_slice(),
            move_from.as_ref().map(|from| from.as_slice()),
            replay,
        ),
        Action::RemoveReflog { path } => {
            crate::reflog::apply_remove(&ctx.git_meta, path.as_slice())
        }
        Action::WriteIndex { .. }
        | Action::RemoveIndex { .. }
        | Action::WriteRef { .. }
        | Action::RemoveRef { .. }
        | Action::WritePackedRefs { .. }
        | Action::WriteHead { .. } => unreachable!("handled by locked metadata path"),
    }
}

/// Decide whether the action at the pending cursor had already taken effect when the
/// transaction was interrupted. Actions before the cursor are recorded as complete; the
/// cursor action itself may have committed just before the follow-up cursor write failed.
fn action_completed(
    ctx: &TxContext<'_>,
    record: &PendingRecord,
    idx: usize,
    action: &Action,
) -> Result<bool> {
    if idx < record.next_action {
        return Ok(true);
    }
    if idx > record.next_action {
        return Ok(false);
    }
    match action {
        Action::WriteWorktreeEntry { path, target, .. } => {
            match read_entry_state(&ctx.worktree, path.as_slice(), ctx.policy.max_file_bytes) {
                Ok(actual) => Ok(actual == Some(*target)),
                // A directory or special file can never be the target regular file, so an
                // in-flight write to it did not complete and must not be replayed backwards.
                Err(Error::UnsupportedRepository(_)) => Ok(false),
                Err(error) => Err(error),
            }
        }
        Action::RemoveWorktreeEntry { path, .. } => {
            Ok(
                read_entry_state(&ctx.worktree, path.as_slice(), ctx.policy.max_file_bytes)?
                    .is_none(),
            )
        }
        Action::EnsureDir { path } => {
            Ok(ctx.worktree.entry_kind(path.as_slice())? == Some(PathEntryKind::Directory))
        }
        Action::RemoveEmptyDir { path } => Ok(ctx.worktree.entry_kind(path.as_slice())?.is_none()),
        Action::RehydrateObject { .. }
        | Action::AppendReflog { .. }
        | Action::RemoveReflog { .. } => Ok(false),
        _ => {
            let spec = metadata_spec(ctx.store, action)?.expect("metadata variant");
            if record
                .lock_owner
                .as_ref()
                .is_some_and(|owner| owner.action_index == idx)
                && ctx
                    .git_meta
                    .stat_regular_dev_ino(spec.lock_rel_path.as_slice())?
                    .is_some()
            {
                // The staged lock was published but the metadata was not renamed into place.
                return Ok(false);
            }
            let actual = ctx
                .git_meta
                .read_file_raw(spec.rel_path.as_slice(), MAX_CAS_BYTES as u64)?;
            Ok(actual.as_deref() == spec.target.as_deref())
        }
    }
}

fn rollback_action(ctx: &TxContext<'_>, idx: usize, action: &Action) -> Result<()> {
    match action {
        // Rehydrated objects and appended reflogs are append-only history: rollback never
        // rewinds them.
        Action::RehydrateObject { .. }
        | Action::AppendReflog { .. }
        | Action::RemoveReflog { .. } => Ok(()),
        Action::WriteWorktreeEntry {
            path,
            expected_before,
            target,
        } => {
            let actual =
                read_entry_state(&ctx.worktree, path.as_slice(), ctx.policy.max_file_bytes)?;
            if actual == *expected_before {
                return Ok(());
            }
            if actual != Some(*target) {
                return Err(divergence_error(path.as_slice()));
            }
            match expected_before {
                Some(before) => {
                    let temp_name = worktree_temp_name(ctx.tx_id, idx);
                    write_entry_from_cas(
                        &ctx.worktree,
                        ctx.store,
                        path.as_slice(),
                        *before,
                        &temp_name,
                        usize::try_from(ctx.policy.max_file_bytes).unwrap_or(usize::MAX),
                    )
                }
                None => ctx.worktree.remove_entry(path.as_slice()),
            }
        }
        Action::RemoveWorktreeEntry {
            path,
            expected_before,
        } => {
            let actual =
                read_entry_state(&ctx.worktree, path.as_slice(), ctx.policy.max_file_bytes)?;
            if actual == Some(*expected_before) {
                return Ok(());
            }
            if actual.is_some() {
                return Err(divergence_error(path.as_slice()));
            }
            let temp_name = worktree_temp_name(ctx.tx_id, idx);
            write_entry_from_cas(
                &ctx.worktree,
                ctx.store,
                path.as_slice(),
                *expected_before,
                &temp_name,
                usize::try_from(ctx.policy.max_file_bytes).unwrap_or(usize::MAX),
            )
        }
        Action::EnsureDir { path } => match ctx.worktree.entry_kind(path.as_slice())? {
            None => Ok(()),
            Some(PathEntryKind::Directory) => ctx.worktree.remove_empty_dir(path.as_slice()),
            Some(_) => Err(divergence_error(path.as_slice())),
        },
        Action::RemoveEmptyDir { path } => match ctx.worktree.entry_kind(path.as_slice())? {
            Some(PathEntryKind::Directory) => Ok(()),
            None => ctx.worktree.ensure_dir(path.as_slice()),
            Some(_) => Err(divergence_error(path.as_slice())),
        },
        _ => {
            let mut spec = metadata_spec(ctx.store, action)?.expect("metadata variant");
            spec.create_parents = spec.create_parents
                || (spec.expected_before.is_some() && spec.rel_path.starts_with(b"refs/"));
            let reversed = MetadataActionSpec {
                rel_path: spec.rel_path,
                lock_rel_path: spec.lock_rel_path,
                create_parents: spec.create_parents,
                expected_before: spec.target,
                target: spec.expected_before,
            };
            rollback_locked_metadata(ctx, idx, &reversed)
        }
    }
}

fn rollback_locked_metadata(
    ctx: &TxContext<'_>,
    idx: usize,
    spec: &MetadataActionSpec,
) -> Result<()> {
    let git_meta = &ctx.git_meta;
    let actual = git_meta.read_file_raw(spec.rel_path.as_slice(), MAX_CAS_BYTES as u64)?;
    if actual == spec.target {
        return Ok(());
    }
    if actual != spec.expected_before {
        return Err(divergence_error(spec.rel_path.as_slice()));
    }
    let pending_dir = ctx.store.pending_dir()?;
    let stage_name = stage_file_name(ctx.tx_id, idx);
    let stage_bytes = spec.target.as_deref().unwrap_or(&[]);
    let (dev, ino) = pending_dir.create_stage_file(&stage_name, stage_bytes)?;
    let (parent, lock_leaf) =
        git_meta.open_parent_dir(spec.lock_rel_path.as_slice(), spec.create_parents)?;
    let linked = pending_dir.link_to(&stage_name, parent.as_fd(), OsStr::from_bytes(&lock_leaf))?;
    if !linked {
        let existing = git_meta.stat_regular_dev_ino(spec.lock_rel_path.as_slice())?;
        if existing != Some((dev, ino)) {
            let _ = pending_dir.remove_if_exists(&stage_name);
            return Err(foreign_lock_error(spec.lock_rel_path.as_slice()));
        }
    }
    fsync(parent.as_fd()).map_err(std::io::Error::from)?;
    commit_locked_metadata(git_meta, spec)?;
    pending_dir.remove_if_exists(&stage_name)?;
    Ok(())
}

fn read_entry_state(root: &CheckedRoot, path: &[u8], limit: u64) -> Result<Option<EntryState>> {
    Ok(root
        .hash_entry(path, limit)?
        .map(|(kind, content)| EntryState { kind, content }))
}

/// Restore one worktree entry from the CAS without buffering its content in memory.
fn write_entry_from_cas(
    worktree: &CheckedRoot,
    store: &RecoveryStore,
    path: &[u8],
    target: EntryState,
    temp_name: &str,
    limit: usize,
) -> Result<()> {
    if target.kind == FileKind::Symlink {
        // Symlink targets are small, bounded records and stay in memory.
        let bytes = store.read_content_bounded(target.content, limit)?;
        return worktree.write_entry_atomic(path, target.kind, &bytes, temp_name);
    }
    worktree.write_regular_with(
        path,
        target.kind == FileKind::Executable,
        temp_name,
        |file| {
            store
                .read_content_to_writer(target.content, file, limit)
                .map(|_| ())
        },
    )
}

fn verify_lock_if_present(git_meta: &CheckedRoot, owner: &LockOwner) -> Result<()> {
    if let Some((dev, ino)) = git_meta.stat_regular_dev_ino(owner.lock_rel_path.as_slice())?
        && (dev, ino) != (owner.dev, owner.ino)
    {
        return Err(foreign_lock_error(owner.lock_rel_path.as_slice()));
    }
    Ok(())
}

fn release_owned_lock(ctx: &TxContext<'_>, owner: &LockOwner) -> Result<()> {
    let git_meta = &ctx.git_meta;
    if let Some((dev, ino)) = git_meta.stat_regular_dev_ino(owner.lock_rel_path.as_slice())? {
        if (dev, ino) != (owner.dev, owner.ino) {
            return Err(foreign_lock_error(owner.lock_rel_path.as_slice()));
        }
        let (parent, lock_leaf) =
            git_meta.open_parent_dir(owner.lock_rel_path.as_slice(), false)?;
        match unlinkat(
            parent.as_fd(),
            OsStr::from_bytes(&lock_leaf),
            AtFlags::empty(),
        ) {
            Ok(()) | Err(rustix::io::Errno::NOENT) => {}
            Err(error) => return Err(std::io::Error::from(error).into()),
        }
        fsync(parent.as_fd()).map_err(std::io::Error::from)?;
    }
    ctx.store
        .pending_dir()?
        .remove_if_exists(stage_name_str(&owner.stage_name)?)?;
    Ok(())
}

fn stage_name_str(name: &BString) -> Result<&str> {
    std::str::from_utf8(name.as_slice())
        .map_err(|_| Error::CorruptRecovery("pending stage filename is not UTF-8".to_owned()))
}

fn cleanup_worktree_temps(ctx: &TxContext<'_>, actions: &[Action]) -> Result<()> {
    for (idx, action) in actions.iter().enumerate() {
        if let Action::WriteWorktreeEntry { path, .. } = action {
            ctx.worktree
                .cleanup_temp(path.as_slice(), &worktree_temp_name(ctx.tx_id, idx))?;
        }
    }
    Ok(())
}

fn cleanup_pending_state(ctx: &TxContext<'_>, actions: &[Action]) -> Result<()> {
    cleanup_worktree_temps(ctx, actions)?;
    let pending_dir = ctx.store.pending_dir()?;
    pending_dir.remove_if_exists(ACTIVE_RECORD)?;
    cleanup_orphan_pending(ctx.store, &pending_dir)?;
    Ok(())
}

fn cleanup_orphan_pending(
    store: &RecoveryStore,
    pending_dir: &crate::recovery::disk::Directory,
) -> Result<()> {
    pending_dir.remove_if_exists(PLAN_RECORD)?;
    let pending_path = store.root().join("pending");
    for entry in fs::read_dir(&pending_path)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("stage_") {
            pending_dir.remove_if_exists(&name)?;
        }
    }
    Ok(())
}

fn stage_file_name(tx_id: ContentId, idx: usize) -> String {
    let hex = tx_id.to_hex();
    format!("stage_{}_{idx}", &hex[..16])
}

fn worktree_temp_name(tx_id: ContentId, idx: usize) -> String {
    let hex = tx_id.to_hex();
    format!(".git2-tmp-{}-{idx}", &hex[..16])
}

fn foreign_lock_error(path: &[u8]) -> Error {
    Error::UnsupportedRepository(format!(
        "refusing unknown Git lock {:?}",
        BString::from(path)
    ))
}

fn divergence_error(path: &[u8]) -> Error {
    Error::UnsupportedRepository(format!(
        "repository state diverged at {:?}",
        BString::from(path)
    ))
}

// Files removed by `git merge --abort` / `git rebase --abort` (verified against Git 2.56).
// ORIG_HEAD and FETCH_HEAD are deliberately absent: their pre-command bytes are restored from
// the delegated record instead. Nothing below `rr-cache/` is ever removed: rerere preimages are
// user data that ordinary Git keeps across an abort.
const TRANSIENT_GIT_FILES: [&[u8]; 11] = [
    b"MERGE_HEAD",
    b"MERGE_MSG",
    b"MERGE_MODE",
    b"AUTO_MERGE",
    b"CHERRY_PICK_HEAD",
    b"REVERT_HEAD",
    b"BISECT_LOG",
    b"REBASE_HEAD",
    b"MERGE_AUTOSTASH",
    b"SQUASH_MSG",
    b"MERGE_RR",
];

const CONFLICT_GIT_FILES: [&[u8]; 3] = [b"MERGE_HEAD", b"CHERRY_PICK_HEAD", b"REVERT_HEAD"];

const TRANSIENT_GIT_DIRS: [&[u8]; 3] = [b"rebase-merge", b"rebase-apply", b"sequencer"];

/// Report whether `.git/` currently holds in-progress merge/rebase state or unmerged index stages.
pub(crate) fn has_git_conflict_state(git_dir: &Path) -> Result<bool> {
    let git_meta = CheckedRoot::open(git_dir)?;
    for rel in CONFLICT_GIT_FILES {
        if git_meta.entry_kind(rel)?.is_some() {
            return Ok(true);
        }
    }
    for rel in TRANSIENT_GIT_DIRS {
        if git_meta.entry_kind(rel)?.is_some() {
            return Ok(true);
        }
    }
    if let Some(index_bytes) = git_meta.read_file_raw(b"index", MAX_CAS_BYTES as u64)? {
        match decode_index(&index_bytes) {
            Ok(index) => {
                if index.entries().iter().any(|entry| entry.stage_raw() != 0) {
                    return Ok(true);
                }
            }
            Err(_) => return Ok(true),
        }
    }
    Ok(false)
}

fn recover_delegated(
    repo: &RecoveryRepository,
    store: &RecoveryStore,
    pending_dir: &crate::recovery::disk::Directory,
    hook: &mut impl FnMut(Failpoint) -> Result<()>,
) -> Result<RecoveryOutcome> {
    let record =
        DelegatedRecord::decode(&pending_dir.read(DELEGATED_RECORD, MAX_OPERATION_BYTES)?)?;
    record.ensure_format(repo.object_format()?)?;
    let current_head = store.head()?;
    if current_head != record.parent {
        let head_op = store.read_operation(current_head)?;
        if head_op.parent == Some(record.parent)
            && head_op.before == record.before_view
            && head_op.timestamp_seconds == record.timestamp_seconds
            && matches!(&head_op.kind, OperationKind::Git2(cmd) if cmd == &record.command)
        {
            pending_dir.remove_if_exists(DELEGATED_RECORD)?;
            return Ok(RecoveryOutcome::Finalized {
                operation_id: current_head,
                after_view: head_op.after,
            });
        }
        return Err(Error::CorruptRecovery(format!(
            "recovery HEAD {current_head} matches neither delegated parent {} nor its operation",
            record.parent
        )));
    }
    finish_delegated(repo, store, pending_dir, &record, hook)
}

/// Finalize a delegated record whose Git work is complete and whose conflicts are resolved.
///
/// Shared by `git2 recover` and by `--continue` for delegated history commands so both strip
/// `REUC`, capture one after-view, and append one undoable operation with the original before-view.
fn finish_delegated(
    repo: &RecoveryRepository,
    store: &RecoveryStore,
    pending_dir: &crate::recovery::disk::Directory,
    record: &DelegatedRecord,
    hook: &mut impl FnMut(Failpoint) -> Result<()>,
) -> Result<RecoveryOutcome> {
    if has_git_conflict_state(repo.git_dir())? {
        return Err(Error::UnsupportedRepository(format!(
            "repository has unresolved merge/rebase conflicts from `{}`; resolve them in Git and re-run `git2 recover`, or abort and restore view {} with `git2 recover --rollback`",
            String::from_utf8_lossy(record.command.as_slice()),
            record.before_view
        )));
    }
    strip_reuc_extension_if_present(repo.git_dir(), record.tx_id)?;
    let live_repo = LocalRepository::discover(repo.workdir())?;
    let before = store.read_view(record.before_view)?;
    let known = known_cas_for_view(&before);
    let after_view = live_repo.capture_and_persist_view_with_known(store, &known)?;
    if after_view == record.before_view {
        pending_dir.remove_if_exists(DELEGATED_RECORD)?;
        return Ok(RecoveryOutcome::Aborted {
            before_view: record.before_view,
        });
    }
    let operation = Operation {
        parent: Some(record.parent),
        before: record.before_view,
        after: after_view,
        kind: OperationKind::Git2(record.command.clone()),
        timestamp_seconds: record.timestamp_seconds,
    };
    let operation_id = store.put_operation(&operation)?;
    hook(Failpoint::RecoverAfterOperationWrite)?;
    store.set_head(operation_id)?;
    hook(Failpoint::RecoverAfterHeadSelection)?;
    pending_dir.remove_if_exists(DELEGATED_RECORD)?;
    Ok(RecoveryOutcome::Finalized {
        operation_id,
        after_view,
    })
}

fn rollback_delegated(
    repo: &RecoveryRepository,
    store: &RecoveryStore,
    pending_dir: &crate::recovery::disk::Directory,
) -> Result<RecoveryOutcome> {
    let record =
        DelegatedRecord::decode(&pending_dir.read(DELEGATED_RECORD, MAX_OPERATION_BYTES)?)?;
    record.ensure_format(repo.object_format()?)?;
    let current_head = store.head()?;
    if current_head != record.parent {
        return Err(Error::CorruptRecovery(format!(
            "recovery HEAD {current_head} does not match delegated pending parent {}",
            record.parent
        )));
    }
    let policy = store.policy()?;
    let before_view = store.read_view(record.before_view)?;
    crate::restore::verify_target_view(store, &before_view, policy)?;

    ensure_no_git_lock_files(&repo.layout())?;

    let git_meta = repo.meta_root()?;
    // Every check that can reject the rollback runs before Git state is touched. In particular a
    // REUC extension left by `git add` after a conflict must be normalized back to the captured
    // index *before* MERGE_HEAD/rebase state disappears, otherwise a refusal here would strand
    // the repo with a pending record and no way to finish the operation in Git.
    if index_needs_restore(&git_meta)? {
        restore_index_from_view(&git_meta, store, &before_view, record.tx_id)?;
    }
    clean_git_in_progress_state(&git_meta)?;
    restore_pseudo_refs(&git_meta, &record)?;

    let live_repo = LocalRepository::discover(repo.workdir())?;
    let plan = crate::restore::plan_with_store(
        &live_repo,
        store,
        record.before_view,
        BString::from("recover --rollback"),
        None,
    )?;
    crate::restore::ensure_no_foreign_locks(&repo.meta_root()?, &plan.actions)?;

    let mut context = TxContext::new(&repo.layout(), repo.workdir(), store, policy, record.tx_id)?;
    for (idx, action) in plan.actions.iter().enumerate() {
        match metadata_spec(store, action)? {
            Some(spec) => rollback_locked_metadata(&context, idx, &spec)?,
            None => apply_unlocked_action(&mut context, idx, action, false)?,
        }
    }
    cleanup_worktree_temps(&context, &plan.actions)?;

    let actual_before = live_repo.capture_and_persist_view(store)?;
    if actual_before != record.before_view {
        return Err(Error::CorruptRecovery(format!(
            "rolled-back state hashes to view {actual_before}, expected {}",
            record.before_view
        )));
    }
    pending_dir.remove_if_exists(DELEGATED_RECORD)?;
    Ok(RecoveryOutcome::RolledBack {
        before_view: record.before_view,
    })
}

fn ensure_no_git_lock_files(layout: &GitLayout) -> Result<()> {
    let checks: [&[u8]; 3] = [b"index.lock", b"HEAD.lock", b"packed-refs.lock"];
    let git_meta = layout.meta_root()?;
    for name in checks {
        if git_meta.entry_kind(name)?.is_some() {
            return Err(foreign_lock_error(name));
        }
    }
    ensure_no_git_lock_files_in(&git_meta, b"refs")?;
    if layout.is_linked() {
        let common = CheckedRoot::open(layout.common_dir())?;
        ensure_no_git_lock_files_in(&common, b"refs")?;
    }
    Ok(())
}

fn ensure_no_git_lock_files_in(git_meta: &CheckedRoot, prefix: &[u8]) -> Result<()> {
    let checks: [&[u8]; 3] = [b"index.lock", b"HEAD.lock", b"packed-refs.lock"];
    if prefix.is_empty() {
        for name in checks {
            if git_meta.entry_kind(name)?.is_some() {
                return Err(foreign_lock_error(name));
            }
        }
        return ensure_no_git_lock_files_in(git_meta, b"refs");
    }
    for (name, kind) in git_meta.list_dir_entries(prefix)? {
        let mut child = prefix.to_vec();
        child.push(b'/');
        child.extend_from_slice(name.as_slice());
        if kind == PathEntryKind::Directory {
            ensure_no_git_lock_files_in(git_meta, &child)?;
        } else if name.ends_with(b".lock") {
            return Err(foreign_lock_error(&child));
        }
    }
    Ok(())
}

fn clean_git_in_progress_state(git_meta: &CheckedRoot) -> Result<()> {
    for rel in TRANSIENT_GIT_FILES {
        if git_meta.entry_kind(rel)?.is_some() {
            git_meta.remove_entry(rel)?;
        }
    }
    for rel in TRANSIENT_GIT_DIRS {
        if let Some(kind) = git_meta.entry_kind(rel)? {
            if kind == PathEntryKind::Directory {
                remove_checked_dir_recursive(git_meta, rel)?;
            } else {
                git_meta.remove_entry(rel)?;
            }
        }
    }
    Ok(())
}

fn remove_checked_dir_recursive(root: &CheckedRoot, dir_rel: &[u8]) -> Result<()> {
    for (name, kind) in root.list_dir_entries(dir_rel)? {
        let mut child = dir_rel.to_vec();
        child.push(b'/');
        child.extend_from_slice(name.as_slice());
        if kind == PathEntryKind::Directory {
            remove_checked_dir_recursive(root, &child)?;
        } else {
            root.remove_entry(&child)?;
        }
    }
    root.remove_empty_dir(dir_rel)
}

/// Return true when the live index cannot be captured: it is undecodable, has unsupported
/// semantics, or still carries a resolve-undo (REUC) extension from a staged conflict resolution.
fn index_needs_restore(git_meta: &CheckedRoot) -> Result<bool> {
    let Some(bytes) = git_meta.read_file_raw(b"index", MAX_CAS_BYTES as u64)? else {
        return Ok(false);
    };
    let Ok(index) = decode_index(&bytes) else {
        return Ok(true);
    };
    Ok(validate_index(&index).is_err() || index.resolve_undo().is_some())
}

/// Replace an uncapturable index with the exact raw index bytes from the durable before view.
fn restore_index_from_view(
    git_meta: &CheckedRoot,
    store: &RecoveryStore,
    before_view: &crate::recovery::View,
    tx_id: ContentId,
) -> Result<()> {
    match before_view.index {
        Some(index_id) => {
            let bytes = store.read_content_bounded(index_id, MAX_CAS_BYTES)?;
            let temp = worktree_temp_name(tx_id, usize::MAX);
            git_meta.write_entry_atomic(b"index", FileKind::Regular, &bytes, &temp)?;
        }
        None => {
            git_meta.remove_entry(b"index")?;
        }
    }
    Ok(())
}

/// Restore the pseudo-refs that Git may have overwritten or created during the delegated command.
///
/// A legacy record has no captured bytes, so its pseudo-refs are left untouched: guessing an
/// absent state there could delete a file that existed before the command.
fn restore_pseudo_refs(git_meta: &CheckedRoot, record: &DelegatedRecord) -> Result<()> {
    let Some(refs) = &record.pseudo_refs else {
        return Ok(());
    };
    for (path, expected, idx) in [
        (b"ORIG_HEAD".as_slice(), &refs.orig_head, usize::MAX - 1),
        (b"FETCH_HEAD".as_slice(), &refs.fetch_head, usize::MAX - 2),
    ] {
        match expected {
            Some(bytes) => {
                if git_meta
                    .read_file_raw(path, MAX_CAS_BYTES as u64)?
                    .as_deref()
                    == Some(bytes.as_slice())
                {
                    continue;
                }
                let temp = worktree_temp_name(record.tx_id, idx);
                git_meta.write_entry_atomic(path, FileKind::Regular, bytes.as_slice(), &temp)?;
            }
            None => {
                if git_meta.entry_kind(path)?.is_some() {
                    git_meta.remove_entry(path)?;
                }
            }
        }
    }
    Ok(())
}

fn strip_reuc_extension_if_present(git_dir: &Path, tx_id: ContentId) -> Result<()> {
    let git_meta = CheckedRoot::open(git_dir)?;
    let Some(bytes) = git_meta.read_file_raw(b"index", MAX_CAS_BYTES as u64)? else {
        return Ok(());
    };
    let mut index = decode_index(&bytes)?;
    validate_index(&index)?;
    if index.resolve_undo().is_none() {
        return Ok(());
    }
    if git_meta.entry_kind(b"index.lock")?.is_some() {
        return Err(foreign_lock_error(b"index.lock"));
    }
    let clean_bytes = crate::reset::serialize_index(&mut index, ObjectFormat::Sha1)?;
    let temp = worktree_temp_name(tx_id, usize::MAX);
    git_meta.write_entry_atomic(b"index", FileKind::Regular, &clean_bytes, &temp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_plan_without_reflog_actions_still_decodes() {
        let actions = vec![
            Action::WriteRef {
                name: BString::from(b"refs/heads/main".to_vec()),
                expected_before: None,
                target: BString::from(b"1111111111111111111111111111111111111111\n".to_vec()),
            },
            Action::WriteHead {
                expected_before: BString::from(b"ref: refs/heads/main\n".to_vec()),
                target: BString::from(b"ref: refs/heads/main\n".to_vec()),
            },
        ];
        let encoded = encode_plan(&actions, ObjectFormat::Sha1).unwrap();
        assert_eq!(decode_plan(&encoded).unwrap(), actions);
    }

    #[test]
    fn pending_and_plan_records_round_trip_and_reject_corruption() {
        let actions = vec![
            Action::RehydrateObject {
                oid: GitOid::from_bytes([0x11; 20]),
                content: ContentId::for_bytes(b"obj"),
            },
            Action::WriteWorktreeEntry {
                path: BString::from(b"dir/file\xff".to_vec()),
                expected_before: None,
                target: EntryState {
                    kind: FileKind::Executable,
                    content: ContentId::for_bytes(b"exec"),
                },
            },
            Action::RemoveWorktreeEntry {
                path: BString::from(b"old".to_vec()),
                expected_before: EntryState {
                    kind: FileKind::Regular,
                    content: ContentId::for_bytes(b"old"),
                },
            },
            Action::EnsureDir {
                path: BString::from(b"dir".to_vec()),
            },
            Action::RemoveEmptyDir {
                path: BString::from(b"gone".to_vec()),
            },
            Action::WriteIndex {
                expected_before: Some(ContentId::for_bytes(b"idx1")),
                target: ContentId::for_bytes(b"idx2"),
            },
            Action::RemoveIndex {
                expected_before: ContentId::for_bytes(b"idx2"),
            },
            Action::WriteRef {
                name: BString::from(b"refs/heads/main".to_vec()),
                expected_before: None,
                target: BString::from(b"0000000000000000000000000000000000000000\n".to_vec()),
            },
            Action::RemoveRef {
                name: BString::from(b"refs/heads/tmp".to_vec()),
                expected_before: BString::from(
                    b"0000000000000000000000000000000000000000\n".to_vec(),
                ),
            },
            Action::WritePackedRefs {
                expected_before: None,
                target: Some(BString::from(b"# pack-refs\n".to_vec())),
            },
            Action::WriteHead {
                expected_before: BString::from(b"ref: refs/heads/main\n".to_vec()),
                target: BString::from(b"ref: refs/heads/other\n".to_vec()),
            },
            Action::AppendReflog {
                path: BString::from(b"logs/HEAD".to_vec()),
                line: BString::from(
                    b"0000000000000000000000000000000000000000 1111111111111111111111111111111111111111 Test <t@e> 1 +0000\tcommit: hi\n"
                        .to_vec(),
                ),
                move_from: Some(BString::from(b"logs/refs/heads/old".to_vec())),
            },
            Action::RemoveReflog {
                path: BString::from(b"logs/refs/heads/gone".to_vec()),
            },
        ];
        let encoded_plan = encode_plan(&actions, ObjectFormat::Sha1).unwrap();
        assert_eq!(decode_plan(&encoded_plan).unwrap(), actions);
        for end in 0..encoded_plan.len() {
            assert!(decode_plan(&encoded_plan[..end]).is_err());
        }
        let mut trailing_plan = encoded_plan.clone();
        trailing_plan.push(0);
        assert!(decode_plan(&trailing_plan).is_err());

        let record = PendingRecord {
            tx_id: ContentId::for_bytes(b"tx"),
            parent: ContentId::for_bytes(b"parent"),
            before_view: ContentId::for_bytes(b"before"),
            target_view: ContentId::for_bytes(b"after"),
            plan_id: ContentId::for_bytes(&encoded_plan),
            timestamp_seconds: -42,
            command: BString::from("synthetic"),
            phase: PendingPhase::Applying,
            next_action: 5,
            lock_owner: Some(LockOwner {
                action_index: 5,
                dev: 7,
                ino: 99,
                lock_rel_path: BString::from("index.lock"),
                stage_name: BString::from("stage_deadbeef_5"),
            }),
            object_format: ObjectFormat::Sha1,
        };
        let encoded_record = record.encode().unwrap();
        assert_eq!(PendingRecord::decode(&encoded_record).unwrap(), record);
        for end in 0..encoded_record.len() {
            assert!(PendingRecord::decode(&encoded_record[..end]).is_err());
        }
        let mut trailing_record = encoded_record;
        trailing_record.push(0);
        assert!(PendingRecord::decode(&trailing_record).is_err());
    }

    fn sample_delegated(format: ObjectFormat, pseudo_refs: Option<PseudoRefs>) -> DelegatedRecord {
        DelegatedRecord {
            tx_id: ContentId::for_bytes(b"delegated-tx"),
            parent: ContentId::for_bytes(b"parent"),
            before_view: ContentId::for_bytes(b"before"),
            timestamp_seconds: 12345,
            command: BString::from("pull --merge origin"),
            allow_conflict_rollback: true,
            pseudo_refs,
            object_format: format,
        }
    }

    #[test]
    fn delegated_record_round_trips_and_rejects_corruption() {
        let pseudo_refs = Some(PseudoRefs {
            orig_head: Some(BString::from(b"old\xff-orig\n".to_vec())),
            fetch_head: None,
        });
        for (format, magic) in [
            (ObjectFormat::Sha1, DELEGATED_MAGIC_V2),
            (ObjectFormat::Sha256, DELEGATED_MAGIC_V3),
        ] {
            let delegated = sample_delegated(format, pseudo_refs.clone());
            let encoded = delegated.encode().unwrap();
            assert!(encoded.starts_with(magic));
            if format == ObjectFormat::Sha256 {
                assert_eq!(encoded[magic.len()], format.code());
            }
            let decoded = DelegatedRecord::decode(&encoded).unwrap();
            assert_eq!(decoded, delegated);
            assert_eq!(decoded.object_format, format);
            assert!(decoded.ensure_format(format).is_ok());
            let other = match format {
                ObjectFormat::Sha1 => ObjectFormat::Sha256,
                ObjectFormat::Sha256 => ObjectFormat::Sha1,
            };
            assert!(decoded.ensure_format(other).is_err());
            for end in 0..encoded.len() {
                assert!(DelegatedRecord::decode(&encoded[..end]).is_err());
            }
            let mut trailing = encoded;
            trailing.push(0);
            assert!(DelegatedRecord::decode(&trailing).is_err());
        }
    }

    #[test]
    fn delegated_record_refuses_unknown_versions_and_incompatible_formats() {
        let sha1 = sample_delegated(ObjectFormat::Sha1, None).encode().unwrap();
        let mut unknown_version = sha1.clone();
        unknown_version[DELEGATED_MAGIC.len() - 1] = 0x09;
        assert!(DelegatedRecord::decode(&unknown_version).is_err());

        let mut sha256 = sample_delegated(ObjectFormat::Sha256, None)
            .encode()
            .unwrap();
        // v3 declares SHA-256 only; a SHA-1 format byte is incompatible with that version.
        sha256[DELEGATED_MAGIC.len()] = ObjectFormat::Sha1.code();
        assert!(DelegatedRecord::decode(&sha256).is_err());
        sha256[DELEGATED_MAGIC.len()] = 0x7f;
        assert!(DelegatedRecord::decode(&sha256).is_err());
    }

    #[test]
    fn legacy_delegated_record_without_pseudo_refs_still_decodes() {
        let mut bytes = DELEGATED_MAGIC.to_vec();
        bytes.extend_from_slice(ContentId::for_bytes(b"tx").as_bytes());
        bytes.extend_from_slice(ContentId::for_bytes(b"parent").as_bytes());
        bytes.extend_from_slice(ContentId::for_bytes(b"before").as_bytes());
        bytes.extend_from_slice(&7_i64.to_le_bytes());
        write_bytes(&mut bytes, b"merge topic");
        bytes.push(1);
        let decoded = DelegatedRecord::decode(&bytes).unwrap();
        assert_eq!(decoded.command, BString::from("merge topic"));
        assert_eq!(decoded.pseudo_refs, None);
        assert_eq!(decoded.object_format, ObjectFormat::Sha1);
        assert!(decoded.ensure_format(ObjectFormat::Sha1).is_ok());
        assert!(decoded.ensure_format(ObjectFormat::Sha256).is_err());
        let mut trailing = bytes;
        trailing.push(0);
        assert!(DelegatedRecord::decode(&trailing).is_err());
    }
}
