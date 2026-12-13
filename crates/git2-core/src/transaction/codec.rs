//! Pure transaction plan, pending-record, and delegated-record binary codecs and types.
//!
//! This module performs no filesystem or OS calls; it defines the constrained
//! action vocabulary, 4-phase state machine types, and bounded record codecs.

use std::fmt::Write as _;

use bstr::BString;

use crate::object::{GitOid, ObjectFormat};
use crate::recovery::{ContentId, FileKind, Operation, OperationKind};
use crate::{Error, Result};

#[cfg(test)]
pub(super) use git2_kernel::codecs::transaction::{
    DELEGATED_MAGIC_V6, MAX_CREATED_PATHS, MAX_PSEUDO_FILES,
};
/// Upper bound on linked-worktree admin ids recorded before a delegated command.
pub(crate) const MAX_WORKTREE_ADMINS: usize = git2_kernel::codecs::transaction::MAX_WORKTREE_ADMINS;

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

/// The persisted phases of a pending transaction (re-exported from `git2-kernel`).
pub use git2_kernel::journal_fsm::PendingPhase;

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

/// A worktree path that a delegated command is about to create.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CreatedKind {
    /// A linked worktree created by `worktree add`; `path` is absolute.
    Worktree = 1,
    /// A submodule worktree created by `submodule add`; `path` is worktree-relative.
    SubmoduleWorktree = 2,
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

fn tx_to_kernel_format(format: ObjectFormat) -> git2_kernel::codecs::KernelObjectFormat {
    match format {
        ObjectFormat::Sha1 => git2_kernel::codecs::KernelObjectFormat::Sha1,
        ObjectFormat::Sha256 => git2_kernel::codecs::KernelObjectFormat::Sha256,
    }
}

fn tx_from_kernel_format(format: git2_kernel::codecs::KernelObjectFormat) -> ObjectFormat {
    match format {
        git2_kernel::codecs::KernelObjectFormat::Sha1 => ObjectFormat::Sha1,
        git2_kernel::codecs::KernelObjectFormat::Sha256 => ObjectFormat::Sha256,
    }
}

fn tx_to_kernel_file_kind(kind: FileKind) -> git2_kernel::codecs::KernelFileKind {
    match kind {
        FileKind::Regular => git2_kernel::codecs::KernelFileKind::Regular,
        FileKind::Executable => git2_kernel::codecs::KernelFileKind::Executable,
        FileKind::Symlink => git2_kernel::codecs::KernelFileKind::Symlink,
    }
}

fn tx_from_kernel_file_kind(kind: git2_kernel::codecs::KernelFileKind) -> FileKind {
    match kind {
        git2_kernel::codecs::KernelFileKind::Regular => FileKind::Regular,
        git2_kernel::codecs::KernelFileKind::Executable => FileKind::Executable,
        git2_kernel::codecs::KernelFileKind::Symlink => FileKind::Symlink,
    }
}

fn tx_to_kernel_created_kind(
    kind: CreatedKind,
) -> git2_kernel::codecs::transaction::KernelCreatedKind {
    match kind {
        CreatedKind::Worktree => git2_kernel::codecs::transaction::KernelCreatedKind::Worktree,
        CreatedKind::SubmoduleWorktree => {
            git2_kernel::codecs::transaction::KernelCreatedKind::SubmoduleWorktree
        }
    }
}

fn tx_from_kernel_created_kind(
    kind: git2_kernel::codecs::transaction::KernelCreatedKind,
) -> CreatedKind {
    match kind {
        git2_kernel::codecs::transaction::KernelCreatedKind::Worktree => CreatedKind::Worktree,
        git2_kernel::codecs::transaction::KernelCreatedKind::SubmoduleWorktree => {
            CreatedKind::SubmoduleWorktree
        }
    }
}

fn to_kernel_pseudo(ps: &PseudoState) -> git2_kernel::codecs::transaction::KernelPseudoState {
    git2_kernel::codecs::transaction::KernelPseudoState {
        files: ps
            .files
            .iter()
            .map(|f| git2_kernel::codecs::transaction::KernelPseudoFile {
                name: f.name.as_slice().to_vec(),
                bytes: f.bytes.as_ref().map(|b| b.as_slice().to_vec()),
            })
            .collect(),
    }
}

fn from_kernel_pseudo(ps: git2_kernel::codecs::transaction::KernelPseudoState) -> PseudoState {
    PseudoState {
        files: ps
            .files
            .into_iter()
            .map(|f| PseudoFile {
                name: BString::from(f.name),
                bytes: f.bytes.map(BString::from),
            })
            .collect(),
    }
}

impl PseudoState {
    /// Encode the snapshot kept alongside an operation for `undo`/`redo` via `git2-kernel`.
    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        Ok(to_kernel_pseudo(self).encode()?)
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        Ok(from_kernel_pseudo(
            git2_kernel::codecs::transaction::KernelPseudoState::decode(bytes)?,
        ))
    }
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

    pub(crate) fn encode(&self) -> Result<Vec<u8>> {
        let kd = git2_kernel::codecs::transaction::KernelDelegatedRecord {
            tx_id: *self.tx_id.as_bytes(),
            parent: *self.parent.as_bytes(),
            before_view: *self.before_view.as_bytes(),
            timestamp_seconds: self.timestamp_seconds,
            command: self.command.as_slice().to_vec(),
            allow_conflict_rollback: self.allow_conflict_rollback,
            pseudo_state: to_kernel_pseudo(&self.pseudo_state),
            created_paths: self
                .created_paths
                .iter()
                .map(|c| git2_kernel::codecs::transaction::KernelCreatedPath {
                    path: c.path.as_slice().to_vec(),
                    absolute: c.absolute,
                    kind: tx_to_kernel_created_kind(c.kind),
                    expected_head: c.expected_head.as_ref().map(|h| h.as_slice().to_vec()),
                })
                .collect(),
            existing_worktree_admins: self
                .existing_worktree_admins
                .iter()
                .map(|a| a.as_slice().to_vec())
                .collect(),
            object_format: tx_to_kernel_format(self.object_format),
        };
        Ok(kd.encode()?)
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        let kd = git2_kernel::codecs::transaction::KernelDelegatedRecord::decode(bytes)?;
        Ok(Self {
            tx_id: ContentId::from_digest(kd.tx_id),
            parent: ContentId::from_digest(kd.parent),
            before_view: ContentId::from_digest(kd.before_view),
            timestamp_seconds: kd.timestamp_seconds,
            command: BString::from(kd.command),
            allow_conflict_rollback: kd.allow_conflict_rollback,
            pseudo_state: from_kernel_pseudo(kd.pseudo_state),
            created_paths: kd
                .created_paths
                .into_iter()
                .map(|c| CreatedPath {
                    path: BString::from(c.path),
                    absolute: c.absolute,
                    kind: tx_from_kernel_created_kind(c.kind),
                    expected_head: c.expected_head.map(BString::from),
                })
                .collect(),
            existing_worktree_admins: kd
                .existing_worktree_admins
                .into_iter()
                .map(BString::from)
                .collect(),
            object_format: tx_from_kernel_format(kd.object_format),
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
        let kr = git2_kernel::codecs::transaction::KernelPendingRecord {
            tx_id: *self.tx_id.as_bytes(),
            parent: *self.parent.as_bytes(),
            before_view: *self.before_view.as_bytes(),
            target_view: *self.target_view.as_bytes(),
            plan_id: *self.plan_id.as_bytes(),
            timestamp_seconds: self.timestamp_seconds,
            command: self.command.as_slice().to_vec(),
            phase: self.phase,
            next_action: self.next_action,
            lock_owner: self.lock_owner.as_ref().map(|o| {
                git2_kernel::codecs::transaction::KernelLockOwner {
                    action_index: o.action_index,
                    dev: o.dev,
                    ino: o.ino,
                    lock_rel_path: o.lock_rel_path.as_slice().to_vec(),
                    stage_name: o.stage_name.as_slice().to_vec(),
                }
            }),
            object_format: tx_to_kernel_format(self.object_format),
        };
        Ok(kr.encode()?)
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        let kr = git2_kernel::codecs::transaction::KernelPendingRecord::decode(bytes)?;
        Ok(Self {
            tx_id: ContentId::from_digest(kr.tx_id),
            parent: ContentId::from_digest(kr.parent),
            before_view: ContentId::from_digest(kr.before_view),
            target_view: ContentId::from_digest(kr.target_view),
            plan_id: ContentId::from_digest(kr.plan_id),
            timestamp_seconds: kr.timestamp_seconds,
            command: BString::from(kr.command),
            phase: kr.phase,
            next_action: kr.next_action,
            lock_owner: kr.lock_owner.map(|o| LockOwner {
                action_index: o.action_index,
                dev: o.dev,
                ino: o.ino,
                lock_rel_path: BString::from(o.lock_rel_path),
                stage_name: BString::from(o.stage_name),
            }),
            object_format: tx_from_kernel_format(kr.object_format),
        })
    }
}

fn to_kernel_entry_state(s: EntryState) -> git2_kernel::codecs::transaction::KernelEntryState {
    git2_kernel::codecs::transaction::KernelEntryState {
        kind: tx_to_kernel_file_kind(s.kind),
        content: *s.content.as_bytes(),
        mode: s.mode,
    }
}

fn from_kernel_entry_state(s: git2_kernel::codecs::transaction::KernelEntryState) -> EntryState {
    EntryState {
        kind: tx_from_kernel_file_kind(s.kind),
        content: ContentId::from_digest(s.content),
        mode: s.mode,
    }
}

#[allow(clippy::too_many_lines)]
pub(super) fn encode_plan(actions: &[Action], format: ObjectFormat) -> Result<Vec<u8>> {
    use git2_kernel::codecs::transaction::KernelAction;
    let kformat = tx_to_kernel_format(format);
    let mut kactions = Vec::with_capacity(actions.len());
    for action in actions {
        let ka = match action {
            Action::RehydrateObject { oid, content } => KernelAction::RehydrateObject {
                oid: git2_kernel::codecs::KernelOid::from_raw(
                    oid.as_slice(),
                    tx_to_kernel_format(oid.format()),
                )?,
                content: *content.as_bytes(),
            },
            Action::WriteWorktreeEntry {
                path,
                expected_before,
                target,
            } => KernelAction::WriteWorktreeEntry {
                path: path.as_slice().to_vec(),
                expected_before: expected_before.map(to_kernel_entry_state),
                target: to_kernel_entry_state(*target),
            },
            Action::RemoveWorktreeEntry {
                path,
                expected_before,
            } => KernelAction::RemoveWorktreeEntry {
                path: path.as_slice().to_vec(),
                expected_before: to_kernel_entry_state(*expected_before),
            },
            Action::EnsureDir { path, mode } => KernelAction::EnsureDir {
                path: path.as_slice().to_vec(),
                mode: *mode,
            },
            Action::RemoveEmptyDir { path, mode } => KernelAction::RemoveEmptyDir {
                path: path.as_slice().to_vec(),
                mode: *mode,
            },
            Action::WriteIndex {
                expected_before,
                target,
            } => KernelAction::WriteIndex {
                expected_before: expected_before.map(|id| *id.as_bytes()),
                target: *target.as_bytes(),
            },
            Action::RemoveIndex { expected_before } => KernelAction::RemoveIndex {
                expected_before: *expected_before.as_bytes(),
            },
            Action::WriteRef {
                name,
                expected_before,
                target,
            } => KernelAction::WriteRef {
                name: name.as_slice().to_vec(),
                expected_before: expected_before.as_ref().map(|b| b.as_slice().to_vec()),
                target: target.as_slice().to_vec(),
            },
            Action::RemoveRef {
                name,
                expected_before,
            } => KernelAction::RemoveRef {
                name: name.as_slice().to_vec(),
                expected_before: expected_before.as_slice().to_vec(),
            },
            Action::WritePackedRefs {
                expected_before,
                target,
            } => KernelAction::WritePackedRefs {
                expected_before: expected_before.as_ref().map(|b| b.as_slice().to_vec()),
                target: target.as_ref().map(|b| b.as_slice().to_vec()),
            },
            Action::WriteHead {
                expected_before,
                target,
            } => KernelAction::WriteHead {
                expected_before: expected_before.as_slice().to_vec(),
                target: target.as_slice().to_vec(),
            },
            Action::AppendReflog {
                path,
                line,
                move_from,
            } => KernelAction::AppendReflog {
                path: path.as_slice().to_vec(),
                line: line.as_slice().to_vec(),
                move_from: move_from.as_ref().map(|b| b.as_slice().to_vec()),
            },
            Action::RemoveReflog { path } => KernelAction::RemoveReflog {
                path: path.as_slice().to_vec(),
            },
            Action::WriteShallow {
                expected_before,
                target,
            } => KernelAction::WriteShallow {
                expected_before: expected_before.as_ref().map(|b| b.as_slice().to_vec()),
                target: target.as_ref().map(|b| b.as_slice().to_vec()),
            },
            Action::WritePseudoFile {
                path,
                expected_before,
                target,
            } => KernelAction::WritePseudoFile {
                path: path.as_slice().to_vec(),
                expected_before: expected_before.as_ref().map(|b| b.as_slice().to_vec()),
                target: target.as_ref().map(|b| b.as_slice().to_vec()),
            },
        };
        kactions.push(ka);
    }
    Ok(git2_kernel::codecs::transaction::encode_plan(
        &kactions, kformat,
    )?)
}

#[allow(clippy::too_many_lines)]
pub(crate) fn decode_plan(bytes: &[u8]) -> Result<Vec<Action>> {
    use git2_kernel::codecs::transaction::KernelAction;
    let kactions = git2_kernel::codecs::transaction::decode_plan(bytes)?;
    let mut actions = Vec::with_capacity(kactions.len());
    for ka in kactions {
        let action = match ka {
            KernelAction::RehydrateObject { oid, content } => Action::RehydrateObject {
                oid: GitOid::from_raw(oid.as_slice(), tx_from_kernel_format(oid.format))?,
                content: ContentId::from_digest(content),
            },
            KernelAction::WriteWorktreeEntry {
                path,
                expected_before,
                target,
            } => Action::WriteWorktreeEntry {
                path: BString::from(path),
                expected_before: expected_before.map(from_kernel_entry_state),
                target: from_kernel_entry_state(target),
            },
            KernelAction::RemoveWorktreeEntry {
                path,
                expected_before,
            } => Action::RemoveWorktreeEntry {
                path: BString::from(path),
                expected_before: from_kernel_entry_state(expected_before),
            },
            KernelAction::EnsureDir { path, mode } => Action::EnsureDir {
                path: BString::from(path),
                mode,
            },
            KernelAction::RemoveEmptyDir { path, mode } => Action::RemoveEmptyDir {
                path: BString::from(path),
                mode,
            },
            KernelAction::WriteIndex {
                expected_before,
                target,
            } => Action::WriteIndex {
                expected_before: expected_before.map(ContentId::from_digest),
                target: ContentId::from_digest(target),
            },
            KernelAction::RemoveIndex { expected_before } => Action::RemoveIndex {
                expected_before: ContentId::from_digest(expected_before),
            },
            KernelAction::WriteRef {
                name,
                expected_before,
                target,
            } => Action::WriteRef {
                name: BString::from(name),
                expected_before: expected_before.map(BString::from),
                target: BString::from(target),
            },
            KernelAction::RemoveRef {
                name,
                expected_before,
            } => Action::RemoveRef {
                name: BString::from(name),
                expected_before: BString::from(expected_before),
            },
            KernelAction::WritePackedRefs {
                expected_before,
                target,
            } => Action::WritePackedRefs {
                expected_before: expected_before.map(BString::from),
                target: target.map(BString::from),
            },
            KernelAction::WriteHead {
                expected_before,
                target,
            } => Action::WriteHead {
                expected_before: BString::from(expected_before),
                target: BString::from(target),
            },
            KernelAction::AppendReflog {
                path,
                line,
                move_from,
            } => Action::AppendReflog {
                path: BString::from(path),
                line: BString::from(line),
                move_from: move_from.map(BString::from),
            },
            KernelAction::RemoveReflog { path } => Action::RemoveReflog {
                path: BString::from(path),
            },
            KernelAction::WriteShallow {
                expected_before,
                target,
            } => Action::WriteShallow {
                expected_before: expected_before.map(BString::from),
                target: target.map(BString::from),
            },
            KernelAction::WritePseudoFile {
                path,
                expected_before,
                target,
            } => Action::WritePseudoFile {
                path: BString::from(path),
                expected_before: expected_before.map(BString::from),
                target: target.map(BString::from),
            },
        };
        actions.push(action);
    }
    Ok(actions)
}
