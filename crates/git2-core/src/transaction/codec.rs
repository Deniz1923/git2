//! Pure transaction plan, pending-record, and delegated-record binary codecs and types.
//!
//! This module performs no filesystem or OS calls; it defines the constrained
//! action vocabulary, 4-phase state machine types, and bounded record codecs.

use std::fmt::Write as _;

use bstr::BString;

use crate::object::{GitOid, ObjectFormat};
use crate::recovery::{
    ContentId, DIGEST_LEN, FileKind, MAX_OPERATION_BYTES, MAX_VIEW_BYTES, Operation, OperationKind,
    add_sizes, check_count, checked_field, read_bytes, read_content_id, read_count, read_fixed,
    read_fixed_bytes, read_u64, take_byte, take_exact, write_bytes, write_count,
};
use crate::{Error, Result};

const PLAN_MAGIC: &[u8] = b"git2-plan\0\x03";
/// Versioned plan header for SHA-256 repositories; an object-format byte follows.
const PLAN_MAGIC_V2: &[u8] = b"git2-plan\0\x04";
const PENDING_MAGIC: &[u8] = b"git2-pending\0\x01";
const PENDING_MAGIC_V2: &[u8] = b"git2-pending\0\x02";
/// Current delegated record: an object-format byte follows, then body and pseudo-state section.
pub(super) const DELEGATED_MAGIC_V6: &[u8] = b"git2-delegated\0\x06";
/// Upper bound on named Git-dir files captured in one delegated record.
pub(super) const MAX_PSEUDO_FILES: usize = 16;
/// Upper bound on paths a delegated command may create and rollback may remove.
pub(super) const MAX_CREATED_PATHS: usize = 16;
/// Upper bound on linked-worktree admin ids recorded before a delegated command.
pub(crate) const MAX_WORKTREE_ADMINS: usize = 64;

/// Expected or target state of one captured worktree entry.
///
/// `mode` is an optional publish hint with the exact Unix permission bits. It is not part of
/// entry identity: recovery views capture kind and content only, so equality deliberately
/// ignores it.
#[derive(Debug, Clone, Copy)]
pub struct EntryState {
    pub kind: FileKind,
    pub content: ContentId,
    pub mode: Option<u32>,
}

impl PartialEq for EntryState {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind && self.content == other.content
    }
}

impl Eq for EntryState {}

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
        /// Exact permission bits for a directory this transaction creates.
        mode: Option<u32>,
    },
    RemoveEmptyDir {
        path: BString,
        /// Exact permission bits to restore if this removal is rolled back.
        mode: Option<u32>,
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
    /// Replace or remove `.git/shallow` atomically with byte CAS verification.
    WriteShallow {
        expected_before: Option<BString>,
        target: Option<BString>,
    },
    /// Replace or remove an allowlisted `.git/` pseudo-state file atomically with byte CAS verification.
    WritePseudoFile {
        path: BString,
        expected_before: Option<BString>,
        target: Option<BString>,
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
    Shallow,
    PseudoFile,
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
        ChangeScope::Shallow => "shallow",
        ChangeScope::PseudoFile => "pseudo-file",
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

    pub(crate) fn require_source(self, head: ContentId, view: ContentId) -> Result<Self> {
        if self.expected_head != head || self.before_view != view {
            return Err(crate::consistency::retry_error());
        }
        Ok(self)
    }

    /// Derive semantic preview changes from an ordered list of primitive actions.
    #[must_use]
    #[allow(clippy::too_many_lines)]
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
                Action::WriteShallow {
                    expected_before,
                    target,
                } => Some(Change {
                    scope: ChangeScope::Shallow,
                    kind: match (expected_before.is_some(), target.is_some()) {
                        (false, true) => ChangeKind::Add,
                        (true, false) => ChangeKind::Remove,
                        _ => ChangeKind::Replace,
                    },
                    path: BString::from("shallow"),
                }),
                Action::WritePseudoFile {
                    path,
                    expected_before,
                    target,
                } => Some(Change {
                    scope: ChangeScope::PseudoFile,
                    kind: match (expected_before.is_some(), target.is_some()) {
                        (false, true) => ChangeKind::Add,
                        (true, false) => ChangeKind::Remove,
                        _ => ChangeKind::Replace,
                    },
                    path: path.clone(),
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
        /// Live view persisted before a delegated rollback removed anything.
        rescue_view: Option<ContentId>,
    },
    Finalized {
        operation_id: ContentId,
        after_view: ContentId,
    },
}

/// Deterministic failure-injection hooks used by crash-recovery tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failpoint {
    /// A restore target is selected, before planning from the live repository.
    BeforeRestorePlan,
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
pub(crate) struct LockOwner {
    pub(crate) action_index: usize,
    pub(crate) dev: u64,
    pub(crate) ino: u64,
    pub(crate) lock_rel_path: BString,
    pub(crate) stage_name: BString,
}

/// One named Git-dir file captured before a delegated command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PseudoFile {
    pub(crate) name: BString,
    pub(crate) bytes: Option<BString>,
}

/// Exact pre-command bytes of bounded Git-dir files that recovery views do not capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PseudoState {
    pub(crate) files: Vec<PseudoFile>,
}

const PSEUDO_MAGIC: &[u8] = b"git2-pseudo\0\x01";

/// A worktree path that a delegated command is about to create.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CreatedKind {
    /// A linked worktree created by `worktree add`; `path` is absolute.
    Worktree = 1,
    /// A submodule worktree created by `submodule add`; `path` is worktree-relative.
    SubmoduleWorktree = 2,
}

impl CreatedKind {
    fn code(self) -> u8 {
        self as u8
    }

    fn from_code(code: u8) -> Result<Self> {
        match code {
            1 => Ok(Self::Worktree),
            2 => Ok(Self::SubmoduleWorktree),
            _ => Err(Error::CorruptRecovery(format!(
                "unknown delegated created-path kind {code}"
            ))),
        }
    }
}

/// One path that did not exist before the delegated command and may be removed by rollback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CreatedPath {
    pub(crate) path: BString,
    pub(crate) absolute: bool,
    pub(crate) kind: CreatedKind,
    /// Exact `HEAD` bytes the command's new worktree should hold, when they can be predicted.
    ///
    /// This distinguishes a worktree this command created from one the user created at the same
    /// path after the crash. `None` means the command left no predictable head (for example an
    /// unborn `--orphan` checkout).
    pub(crate) expected_head: Option<BString>,
}

fn validate_created_path(created: &CreatedPath) -> Result<()> {
    let bytes = created.path.as_slice();
    if bytes.is_empty() || bytes.contains(&0) {
        return Err(Error::CorruptRecovery(
            "delegated created path is empty or contains NUL".to_owned(),
        ));
    }
    match created.kind {
        CreatedKind::Worktree if !created.absolute => {
            return Err(Error::CorruptRecovery(
                "delegated linked-worktree path must be absolute".to_owned(),
            ));
        }
        CreatedKind::SubmoduleWorktree if created.absolute => {
            return Err(Error::CorruptRecovery(
                "delegated submodule path must be worktree-relative".to_owned(),
            ));
        }
        _ => {}
    }
    let components = if created.absolute {
        if !bytes.starts_with(b"/") {
            return Err(Error::CorruptRecovery(
                "delegated absolute created path has no root".to_owned(),
            ));
        }
        &bytes[1..]
    } else {
        if bytes.starts_with(b"/") {
            return Err(Error::CorruptRecovery(
                "delegated relative created path starts with `/`".to_owned(),
            ));
        }
        bytes
    };
    for component in components.split(|byte| *byte == b'/') {
        if component.is_empty() || component == b"." || component == b".." {
            return Err(Error::CorruptRecovery(format!(
                "invalid delegated created path {:?}",
                BString::from(bytes)
            )));
        }
    }
    Ok(())
}

impl PseudoState {
    /// Encode the snapshot kept alongside an operation for `undo`/`redo`.
    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        if self.files.len() > MAX_PSEUDO_FILES {
            return Err(Error::CorruptRecovery(format!(
                "pseudo-state snapshot captures {} files, above the {MAX_PSEUDO_FILES} file limit",
                self.files.len()
            )));
        }
        let mut out = Vec::new();
        out.extend_from_slice(PSEUDO_MAGIC);
        write_count(&mut out, self.files.len());
        for file in &self.files {
            validate_pseudo_file_name(file.name.as_ref())?;
            write_bytes(&mut out, file.name.as_ref());
            encode_opt_bytes(&mut out, file.bytes.as_ref());
        }
        Ok(out)
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_OPERATION_BYTES {
            return Err(Error::CorruptRecovery(format!(
                "pseudo-state snapshot of {} bytes exceeds the {MAX_OPERATION_BYTES} byte limit",
                bytes.len()
            )));
        }
        let mut input = bytes;
        if take_exact(&mut input, PSEUDO_MAGIC.len()) != Some(PSEUDO_MAGIC) {
            return Err(Error::CorruptRecovery(
                "invalid pseudo-state snapshot header".to_owned(),
            ));
        }
        let count = read_count(&mut input)?;
        if count > MAX_PSEUDO_FILES {
            return Err(Error::CorruptRecovery(format!(
                "pseudo-state snapshot captures {count} files, above the {MAX_PSEUDO_FILES} file limit"
            )));
        }
        check_count(
            count,
            size_of::<u64>() + 1,
            input.len(),
            "pseudo-state file",
        )?;
        let mut files = Vec::new();
        for _ in 0..count {
            let name = read_bytes(&mut input)?;
            validate_pseudo_file_name(name.as_ref())?;
            let bytes = decode_opt_bytes(&mut input, "pseudo-state bytes")?;
            files.push(PseudoFile { name, bytes });
        }
        if !input.is_empty() {
            return Err(Error::CorruptRecovery(
                "trailing bytes after pseudo-state snapshot".to_owned(),
            ));
        }
        Ok(Self { files })
    }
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

/// Read the delegated record header.
///
/// Only `git2-delegated\0\x06` followed by an object-format byte is accepted. Older versions
/// have no compatible admin-provenance section and are refused rather than reinterpreted.
///
/// # Errors
///
/// Returns [`Error::CorruptRecovery`] for a truncated or old header or an unknown format code.
fn read_delegated_header(input: &mut &[u8]) -> Result<ObjectFormat> {
    const NOUN: &str = "delegated pending record";
    let magic = take_exact(input, DELEGATED_MAGIC_V6.len())
        .ok_or_else(|| Error::CorruptRecovery(format!("{NOUN} header is truncated")))?;
    if magic != DELEGATED_MAGIC_V6 {
        return Err(Error::CorruptRecovery(format!(
            "unsupported {NOUN} version; only git2-delegated\\0\\x06 is accepted"
        )));
    }
    ObjectFormat::from_code(take_byte(input)?)
}

/// Refuse a linked-worktree admin id that could escape `<common>/worktrees`.
fn validate_worktree_admin_id(id: &[u8]) -> Result<()> {
    if id.is_empty()
        || id == b"."
        || id == b".."
        || id.contains(&b'/')
        || id.contains(&b'\\')
        || id.contains(&0)
    {
        return Err(Error::CorruptRecovery(format!(
            "invalid delegated worktree admin id {:?}",
            BString::from(id)
        )));
    }
    Ok(())
}

/// Refuse a pseudo-state file name that could escape the Git directory.
fn validate_pseudo_file_name(name: &[u8]) -> Result<()> {
    if name.is_empty()
        || name == b"."
        || name == b".."
        || name.contains(&b'/')
        || name.contains(&b'\\')
        || name.contains(&0)
    {
        return Err(Error::CorruptRecovery(format!(
            "invalid delegated pseudo-state file name {:?}",
            BString::from(name)
        )));
    }
    Ok(())
}

/// Report whether a recorded command's first word is `kind`.
///
/// A conflicted `pull` stops inside the merge or rebase selected on its command line, so only the
/// matching continuation owns its record.
pub(crate) fn command_matches_kind(command: &[u8], kind: &[u8]) -> bool {
    let mut words = command.split(|byte| *byte == b' ');
    let word = words.next().unwrap_or(command);
    if kind.is_empty() {
        return false;
    }
    if word == kind {
        return true;
    }
    if word != b"pull" {
        return false;
    }
    match kind {
        b"rebase" => words.any(|token| token == b"--rebase" || token.starts_with(b"--rebase=")),
        b"merge" => words.any(|token| token == b"--no-rebase"),
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DelegatedRecord {
    pub(crate) tx_id: ContentId,
    pub(crate) parent: ContentId,
    pub(crate) before_view: ContentId,
    pub(crate) timestamp_seconds: i64,
    pub(crate) command: BString,
    pub(crate) allow_conflict_rollback: bool,
    pub(crate) pseudo_state: PseudoState,
    /// Paths this command was about to create, recorded before Git ran.
    pub(crate) created_paths: Vec<CreatedPath>,
    /// Linked-worktree admin ids that already existed before `worktree add` ran.
    pub(crate) existing_worktree_admins: Vec<BString>,
    pub(crate) object_format: ObjectFormat,
}

impl DelegatedRecord {
    /// Refuse a record whose object format does not match the repository reading it.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptRecovery`] when the formats differ.
    pub(crate) fn ensure_format(&self, expected: ObjectFormat) -> Result<()> {
        if self.object_format != expected {
            return Err(Error::CorruptRecovery(format!(
                "delegated pending record uses {} but the repository uses {expected}",
                self.object_format
            )));
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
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
            return Err(Error::CorruptRecovery(format!(
                "delegated pending record captures {} pseudo-state files, above the {MAX_PSEUDO_FILES} file limit",
                self.pseudo_state.files.len()
            )));
        }
        for file in &self.pseudo_state.files {
            validate_pseudo_file_name(file.name.as_ref())?;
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
            return Err(Error::CorruptRecovery(format!(
                "delegated pending record captures {} created paths, above the {MAX_CREATED_PATHS} path limit",
                self.created_paths.len()
            )));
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
            return Err(Error::CorruptRecovery(format!(
                "delegated pending record captures {} worktree admin ids, above the {MAX_WORKTREE_ADMINS} id limit",
                self.existing_worktree_admins.len()
            )));
        }
        for admin in &self.existing_worktree_admins {
            validate_worktree_admin_id(admin.as_slice())?;
            total = add_sizes(total, size_of::<u64>())?;
            total = add_sizes(
                total,
                checked_field(admin.len(), "delegated worktree admin id")?,
            )?;
        }
        if total > MAX_OPERATION_BYTES {
            return Err(Error::CorruptRecovery(format!(
                "delegated pending record is {total} bytes, above the {MAX_OPERATION_BYTES} byte limit"
            )));
        }
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(DELEGATED_MAGIC_V6);
        out.push(self.object_format.code());
        out.extend_from_slice(self.tx_id.as_bytes());
        out.extend_from_slice(self.parent.as_bytes());
        out.extend_from_slice(self.before_view.as_bytes());
        out.extend_from_slice(&self.timestamp_seconds.to_le_bytes());
        write_bytes(&mut out, self.command.as_ref());
        out.push(u8::from(self.allow_conflict_rollback));
        out.push(1);
        write_count(&mut out, self.pseudo_state.files.len());
        for file in &self.pseudo_state.files {
            write_bytes(&mut out, file.name.as_ref());
            encode_opt_bytes(&mut out, file.bytes.as_ref());
        }
        write_count(&mut out, self.created_paths.len());
        for created in &self.created_paths {
            write_bytes(&mut out, created.path.as_ref());
            out.push(u8::from(created.absolute));
            out.push(created.kind.code());
            encode_opt_bytes(&mut out, created.expected_head.as_ref());
        }
        write_count(&mut out, self.existing_worktree_admins.len());
        for admin in &self.existing_worktree_admins {
            write_bytes(&mut out, admin.as_ref());
        }
        debug_assert_eq!(out.len(), total);
        Ok(out)
    }

    #[allow(clippy::too_many_lines)]
    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_OPERATION_BYTES {
            return Err(Error::CorruptRecovery(format!(
                "delegated pending record of {} bytes exceeds the {MAX_OPERATION_BYTES} byte limit",
                bytes.len()
            )));
        }
        let mut input = bytes;
        let object_format = read_delegated_header(&mut input)?;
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
        match take_byte(&mut input)? {
            0 => {
                return Err(Error::CorruptRecovery(
                    "delegated pending record has no pseudo-state section".to_owned(),
                ));
            }
            1 => {}
            marker => {
                return Err(Error::CorruptRecovery(format!(
                    "invalid delegated pseudo-state marker {marker}"
                )));
            }
        }
        let count = read_count(&mut input)?;
        if count > MAX_PSEUDO_FILES {
            return Err(Error::CorruptRecovery(format!(
                "delegated pending record captures {count} pseudo-state files, above the {MAX_PSEUDO_FILES} file limit"
            )));
        }
        check_count(
            count,
            size_of::<u64>() + 1,
            input.len(),
            "pseudo-state file",
        )?;
        let mut files = Vec::new();
        for _ in 0..count {
            let name = read_bytes(&mut input)?;
            validate_pseudo_file_name(name.as_ref())?;
            let bytes = decode_opt_bytes(&mut input, "delegated pseudo-state bytes")?;
            files.push(PseudoFile { name, bytes });
        }
        let created_count = read_count(&mut input)?;
        if created_count > MAX_CREATED_PATHS {
            return Err(Error::CorruptRecovery(format!(
                "delegated pending record captures {created_count} created paths, above the {MAX_CREATED_PATHS} path limit"
            )));
        }
        check_count(
            created_count,
            size_of::<u64>() + 2,
            input.len(),
            "created path",
        )?;
        let mut created_paths = Vec::new();
        for _ in 0..created_count {
            let path = read_bytes(&mut input)?;
            let absolute = match take_byte(&mut input)? {
                0 => false,
                1 => true,
                marker => {
                    return Err(Error::CorruptRecovery(format!(
                        "invalid delegated created-path absolute marker {marker}"
                    )));
                }
            };
            let kind = CreatedKind::from_code(take_byte(&mut input)?)?;
            let expected_head = decode_opt_bytes(&mut input, "delegated created-path head")?;
            let created = CreatedPath {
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
            return Err(Error::CorruptRecovery(format!(
                "delegated pending record captures {admin_count} worktree admin ids, above the {MAX_WORKTREE_ADMINS} id limit"
            )));
        }
        check_count(
            admin_count,
            size_of::<u64>(),
            input.len(),
            "worktree admin id",
        )?;
        let mut existing_worktree_admins = Vec::with_capacity(admin_count);
        for _ in 0..admin_count {
            let admin = read_bytes(&mut input)?;
            validate_worktree_admin_id(admin.as_slice())?;
            existing_worktree_admins.push(admin);
        }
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
            pseudo_state: PseudoState { files },
            created_paths,
            existing_worktree_admins,
            object_format,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingRecord {
    pub(crate) tx_id: ContentId,
    pub(crate) parent: ContentId,
    pub(crate) before_view: ContentId,
    pub(crate) target_view: ContentId,
    pub(crate) plan_id: ContentId,
    pub(crate) timestamp_seconds: i64,
    pub(crate) command: BString,
    pub(crate) phase: PendingPhase,
    pub(crate) next_action: usize,
    pub(crate) lock_owner: Option<LockOwner>,
    pub(crate) object_format: ObjectFormat,
}

impl PendingRecord {
    pub(super) fn operation(&self) -> Operation {
        Operation {
            parent: Some(self.parent),
            before: self.before_view,
            after: self.target_view,
            kind: OperationKind::Git2(self.command.clone()),
            timestamp_seconds: self.timestamp_seconds,
            message: None,
        }
    }

    pub(super) fn operation_id(&self) -> Result<ContentId> {
        Ok(ContentId::for_bytes(&self.operation().encode()?))
    }

    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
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

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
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

pub(super) fn encode_plan(actions: &[Action], format: ObjectFormat) -> Result<Vec<u8>> {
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
                    1 + DIGEST_LEN + 4
                } else {
                    0
                },
            )?;
            size = add_sizes(size, 1 + DIGEST_LEN + 4)?;
        }
        Action::RemoveWorktreeEntry { path, .. } => {
            size = add_sizes(size, size_of::<u64>())?;
            size = add_sizes(size, checked_field(path.len(), "action path")?)?;
            size = add_sizes(size, 1 + DIGEST_LEN + 4)?;
        }
        Action::EnsureDir { path, .. } | Action::RemoveEmptyDir { path, .. } => {
            size = add_sizes(size, size_of::<u64>())?;
            size = add_sizes(size, checked_field(path.len(), "action dir")?)?;
            size = add_sizes(size, 4)?;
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
        Action::WriteShallow {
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
        Action::WritePseudoFile {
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
                    encode_entry_state(out, *state);
                }
                None => out.push(0),
            }
            encode_entry_state(out, *target);
        }
        Action::RemoveWorktreeEntry {
            path,
            expected_before,
        } => {
            out.push(3);
            write_bytes(out, path.as_ref());
            encode_entry_state(out, *expected_before);
        }
        Action::EnsureDir { path, mode } => {
            out.push(4);
            write_bytes(out, path.as_ref());
            encode_optional_mode(out, *mode);
        }
        Action::RemoveEmptyDir { path, mode } => {
            out.push(5);
            write_bytes(out, path.as_ref());
            encode_optional_mode(out, *mode);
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
        Action::WriteShallow {
            expected_before,
            target,
        } => {
            out.push(14);
            encode_opt_bytes(out, expected_before.as_ref());
            encode_opt_bytes(out, target.as_ref());
        }
        Action::WritePseudoFile {
            path,
            expected_before,
            target,
        } => {
            out.push(15);
            write_bytes(out, path.as_ref());
            encode_opt_bytes(out, expected_before.as_ref());
            encode_opt_bytes(out, target.as_ref());
        }
    }
}

fn encode_entry_state(out: &mut Vec<u8>, state: EntryState) {
    out.push(state.kind.code());
    out.extend_from_slice(state.content.as_bytes());
    encode_optional_mode(out, state.mode);
}

fn encode_optional_mode(out: &mut Vec<u8>, mode: Option<u32>) {
    out.extend_from_slice(&mode.unwrap_or(u32::MAX).to_le_bytes());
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

pub(crate) fn decode_plan(bytes: &[u8]) -> Result<Vec<Action>> {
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
            mode: decode_optional_mode(input)?,
        }),
        5 => Ok(Action::RemoveEmptyDir {
            path: read_bytes(input)?,
            mode: decode_optional_mode(input)?,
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
        14 => Ok(Action::WriteShallow {
            expected_before: decode_opt_bytes(input, "expected shallow")?,
            target: decode_opt_bytes(input, "target shallow")?,
        }),
        15 => Ok(Action::WritePseudoFile {
            path: read_bytes(input)?,
            expected_before: decode_opt_bytes(input, "expected pseudo-file")?,
            target: decode_opt_bytes(input, "target pseudo-file")?,
        }),
        code => Err(Error::CorruptRecovery(format!(
            "unknown transaction action code {code}"
        ))),
    }
}

fn decode_entry_state(input: &mut &[u8]) -> Result<EntryState> {
    let kind = FileKind::from_code(take_byte(input)?)?;
    let content = read_content_id(input, "entry content")?;
    Ok(EntryState {
        kind,
        content,
        mode: decode_optional_mode(input)?,
    })
}

fn decode_optional_mode(input: &mut &[u8]) -> Result<Option<u32>> {
    let mode = u32::from_le_bytes(read_fixed::<4>(input, "entry mode")?);
    if mode == u32::MAX {
        return Ok(None);
    }
    if mode & !0o7777 != 0 {
        return Err(Error::CorruptRecovery(format!(
            "invalid entry permission bits {mode:#o}"
        )));
    }
    Ok(Some(mode))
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
