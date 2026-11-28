//! Git-compatible reflog writes for native ref mutations.
//!
//! Reflogs live below `.git/logs/` and are deliberately outside recovery views: they are
//! append-only history, so `git2 undo` appends new entries rather than rewinding them. Every
//! write is expressed as a primitive [`Action`] inside the existing 4-phase pending journal so
//! a crash during the append is reconciled idempotently. The reusable entry point is
//! [`append_action_for_ref`], which resolves `core.logAllRefUpdates`, the committer identity,
//! and the exact Git line format for `(ref name, old, new, message)`.

use std::ffi::OsStr;
use std::fs::File;
use std::io::Write as _;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt;

use bstr::{BString, ByteSlice};
use gix::date::Time;
use rustix::fs::{Mode, OFlags, fsync, openat, renameat};

use crate::commit;
use crate::object::{Commit, GitOid};
use crate::paths::{CheckedRoot, PathEntryKind};
use crate::refs;
use crate::repository::LocalRepository;
use crate::reset::trim_newline;
use crate::transaction::Action;
use crate::{Error, Result};

/// Maximum bytes read from one existing reflog file during an append.
const MAX_REFLOG_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum bytes in one generated reflog line.
const MAX_REFLOG_LINE_BYTES: usize = 64 * 1024;
/// A partial line must contain at least both object IDs and their separator to be completed.
const MIN_PARTIAL_LINE_PREFIX: usize = 81;

/// Number of operation/View ID hex characters included in `git2:` reflog messages.
pub const REFLOG_ID_HEX_LEN: usize = 12;

/// `core.logAllRefUpdates` policy for a non-bare repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReflogPolicy {
    /// Log `HEAD`, `refs/heads/*`, `refs/remotes/*`, and `refs/notes/*`; append to other
    /// existing logs only (Git's default for non-bare repositories).
    True,
    /// Log every ref, including tags, and `HEAD`.
    Always,
    /// Only append to logs that already exist.
    False,
}

impl ReflogPolicy {
    /// Read `core.logAllRefUpdates` from the repository configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if the Git configuration cannot be read.
    pub fn from_repo(repo: &LocalRepository) -> Result<Self> {
        let config = repo.inner.config_snapshot();
        if config
            .string("core.logAllRefUpdates")
            .is_some_and(|value| value.eq_ignore_ascii_case(b"always"))
        {
            return Ok(Self::Always);
        }
        match config.boolean("core.logAllRefUpdates") {
            Some(false) => Ok(Self::False),
            None | Some(true) => Ok(Self::True),
        }
    }

    fn allows(self, ref_name: &[u8], log_exists: bool) -> bool {
        if log_exists {
            return true;
        }
        match self {
            Self::Always => true,
            Self::True => {
                ref_name == b"HEAD"
                    || ref_name.starts_with(b"refs/heads/")
                    || ref_name.starts_with(b"refs/remotes/")
                    || ref_name.starts_with(b"refs/notes/")
            }
            Self::False => false,
        }
    }
}

/// Return the first line of a commit message, as Git does for reflog messages.
#[must_use]
pub fn subject(message: &[u8]) -> BString {
    let end = message
        .iter()
        .position(|&byte| byte == b'\n')
        .unwrap_or(message.len());
    BString::from(trim_newline(&message[..end]))
}

/// The all-zero SHA-1 object ID used by Git for a created ref.
#[must_use]
pub fn zero_oid() -> GitOid {
    GitOid::from_bytes([0; 20])
}

/// Resolve the committer identity used for a reflog line.
///
/// Commit and amend mutations pass the already-resolved signature from
/// `commit::resolve_signature`. Other mutations use the same resolver with the
/// current time; when no identity is configured, a stable `git2 <git2@localhost>` fallback is
/// used so that ref mutations remain possible (ordinary Git also synthesizes an identity).
///
/// # Errors
///
/// Returns an error if the Git configuration cannot be read.
pub fn committer(repo: &LocalRepository) -> Result<crate::object::Signature> {
    match commit::resolve_signature(
        repo,
        "committer",
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
        "GIT_COMMITTER_DATE",
        Time::now_local_or_utc(),
    ) {
        Ok(signature) => Ok(signature),
        Err(Error::UnsupportedRepository(_)) => {
            let now = Time::now_local_or_utc();
            let offset_minutes = i16::try_from(now.offset / 60).unwrap_or(0);
            Ok(crate::object::Signature {
                name: BString::from("git2"),
                email: BString::from("git2@localhost"),
                timestamp: now.seconds,
                timezone_offset_minutes: offset_minutes,
            })
        }
        Err(error) => Err(error),
    }
}

/// Resolve the object ID that `HEAD` currently names in `view`, or zero when unborn.
///
/// # Errors
///
/// Returns an error if `HEAD` or a symbolic target ref is malformed.
pub fn head_oid(view: &crate::recovery::View) -> Result<GitOid> {
    let trimmed = trim_newline(view.head.as_slice());
    if trimmed.starts_with(b"ref: ") {
        let Some(leaf) = refs::view_head_target_ref(view)? else {
            return Ok(zero_oid());
        };
        return Ok(refs::lookup_ref_in_view(view, leaf.as_slice())?
            .resolved_oid
            .unwrap_or_else(zero_oid));
    }
    if trimmed.is_empty() {
        Ok(zero_oid())
    } else {
        Ok(GitOid::from_hex(trimmed).unwrap_or_else(|_| zero_oid()))
    }
}

fn log_path_for_ref(ref_name: &[u8]) -> Result<BString> {
    let mut path = BString::from(b"logs/".to_vec());
    path.extend_from_slice(ref_name);
    crate::paths::checked_split(path.as_slice())?;
    if ref_name == b"HEAD" || ref_name.starts_with(b"refs/") {
        Ok(path)
    } else {
        Err(Error::UnsupportedRepository(format!(
            "ref {:?} cannot have a reflog",
            BString::from(ref_name)
        )))
    }
}

/// Read the reflog line for one ref update, without checking policy or touching the disk.
///
/// # Errors
///
/// Returns an error if `message` contains a newline or NUL, or the line is over 64 KiB.
pub fn format_line(
    old: GitOid,
    new: GitOid,
    committer: &crate::object::Signature,
    message: &[u8],
) -> Result<BString> {
    if message.is_empty()
        || message
            .iter()
            .any(|&byte| matches!(byte, b'\n' | b'\r' | 0))
        || message.len() > MAX_REFLOG_LINE_BYTES
    {
        return Err(Error::UnsupportedRepository(
            "reflog message must be a non-empty single line without NUL bytes".to_owned(),
        ));
    }
    let mut line = BString::from(Vec::with_capacity(message.len() + 128));
    line.extend_from_slice(old.to_hex().as_bytes());
    line.push(b' ');
    line.extend_from_slice(new.to_hex().as_bytes());
    line.push(b' ');
    line.extend_from_slice(&committer.serialize());
    line.push(b'\t');
    line.extend_from_slice(message);
    line.push(b'\n');
    if line.len() > MAX_REFLOG_LINE_BYTES {
        return Err(Error::UnsupportedRepository(
            "reflog line exceeds the 64 KiB limit".to_owned(),
        ));
    }
    Ok(line)
}

fn log_exists(root: &CheckedRoot, path: &[u8]) -> Result<bool> {
    let kind = match root.entry_kind(path) {
        Ok(kind) => kind,
        Err(Error::Io(error))
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    if matches!(kind, None | Some(PathEntryKind::Directory)) {
        return Ok(false);
    }
    match root.read_file_raw(path, MAX_REFLOG_BYTES) {
        Ok(bytes) => Ok(bytes.is_some()),
        // A file occupying a parent component means there is no log at this path.
        Err(Error::Io(error))
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

/// Build the append action for a single reflog, honoring `core.logAllRefUpdates`.
///
/// This is the reusable core API for native mutations (a later `stash` implementation can
/// use it for `logs/refs/stash`). It returns `None` when the configured policy does not
/// require the log and none exists yet.
///
/// # Errors
///
/// Returns an error for an unsupported ref name, a malformed message, or an unreadable log.
pub fn append_action_for_ref(
    repo: &LocalRepository,
    ref_name: &[u8],
    old: GitOid,
    new: GitOid,
    message: &[u8],
    committer: &crate::object::Signature,
) -> Result<Option<Action>> {
    let path = log_path_for_ref(ref_name)?;
    let root = CheckedRoot::open(repo.git_dir())?;
    let exists = log_exists(&root, path.as_slice())?;
    if !ReflogPolicy::from_repo(repo)?.allows(ref_name, exists) {
        return Ok(None);
    }
    let line = format_line(old, new, committer, message)?;
    Ok(Some(Action::AppendReflog {
        path,
        line,
        move_from: None,
    }))
}

/// Build the reflog actions for a commit or amend on the checked-out branch or detached `HEAD`.
///
/// # Errors
///
/// Returns an error if the ref name, identity, or reflog line is invalid, or a log is unreadable.
pub fn commit_actions(
    repo: &LocalRepository,
    head_ref: Option<&[u8]>,
    old: GitOid,
    new: GitOid,
    message: &[u8],
    committer: &crate::object::Signature,
) -> Result<Vec<Action>> {
    if let Some(branch) = head_ref {
        ref_update_actions(repo, branch, Some(branch), old, new, message, committer)
    } else {
        Ok(
            append_action_for_ref(repo, b"HEAD", old, new, message, committer)?
                .into_iter()
                .collect(),
        )
    }
}

/// Build reflog actions for a branch update, including `logs/HEAD` when `HEAD` points at it.
///
/// # Errors
///
/// Returns an error if the ref name, identity, or reflog line is invalid, or a log is unreadable.
pub fn ref_update_actions(
    repo: &LocalRepository,
    ref_name: &[u8],
    head_ref: Option<&[u8]>,
    old: GitOid,
    new: GitOid,
    message: &[u8],
    committer: &crate::object::Signature,
) -> Result<Vec<Action>> {
    let mut actions = Vec::new();
    if let Some(action) = append_action_for_ref(repo, ref_name, old, new, message, committer)? {
        actions.push(action);
    }
    if ref_name != b"HEAD"
        && head_ref == Some(ref_name)
        && let Some(action) = append_action_for_ref(repo, b"HEAD", old, new, message, committer)?
    {
        actions.push(action);
    }
    Ok(actions)
}

/// Build reflog actions for `reset`: `logs/HEAD` always receives an entry, while the branch
/// log receives one only when its object ID actually moves (matching Git).
///
/// # Errors
///
/// Returns an error if the ref name, identity, or reflog line is invalid, or a log is unreadable.
pub fn reset_actions(
    repo: &LocalRepository,
    head_ref: Option<&[u8]>,
    old: GitOid,
    new: GitOid,
    message: &[u8],
    committer: &crate::object::Signature,
) -> Result<Vec<Action>> {
    let mut actions = Vec::new();
    if let Some(action) = append_action_for_ref(repo, b"HEAD", old, new, message, committer)? {
        actions.push(action);
    }
    if old != new
        && let Some(branch) = head_ref
        && let Some(action) = append_action_for_ref(repo, branch, old, new, message, committer)?
    {
        actions.push(action);
    }
    Ok(actions)
}

/// Build the reflog action for a branch rename: move the existing log file and append Git's
/// `Branch: renamed ...` line to the destination, even when no source log existed.
///
/// # Errors
///
/// Returns an error if either ref name or the reflog line is invalid, or a log is unreadable.
pub fn rename_actions(
    repo: &LocalRepository,
    old_ref: &[u8],
    new_ref: &[u8],
    oid: GitOid,
    committer: &crate::object::Signature,
) -> Result<Vec<Action>> {
    let old_path = log_path_for_ref(old_ref)?;
    let new_path = log_path_for_ref(new_ref)?;
    let root = CheckedRoot::open(repo.git_dir())?;
    let source_exists = log_exists(&root, old_path.as_slice())?;
    let destination_exists = log_exists(&root, new_path.as_slice())?;
    if !ReflogPolicy::from_repo(repo)?.allows(new_ref, source_exists || destination_exists) {
        return Ok(Vec::new());
    }
    let mut message = BString::from(b"Branch: renamed ".to_vec());
    message.extend_from_slice(old_ref);
    message.push(b' ');
    message.extend_from_slice(new_ref);
    Ok(vec![Action::AppendReflog {
        path: new_path,
        line: format_line(oid, oid, committer, message.as_slice())?,
        move_from: source_exists.then_some(old_path),
    }])
}

/// Build the action that removes a deleted branch's reflog file (a no-op if it is absent).
///
/// # Errors
///
/// Returns an error if the ref name is unsupported.
pub fn remove_action_for_ref(repo: &LocalRepository, ref_name: &[u8]) -> Result<Option<Action>> {
    let path = log_path_for_ref(ref_name)?;
    let root = CheckedRoot::open(repo.git_dir())?;
    if !log_exists(&root, path.as_slice())? {
        return Ok(None);
    }
    Ok(Some(Action::RemoveReflog { path }))
}

/// Format Git's `tag: tagging ...` reflog message for a tag pointing at `oid`.
///
/// # Errors
///
/// Returns an error if a required object is missing or corrupt.
pub(crate) fn tag_message(
    reader: &mut crate::store::BoundedReader,
    oid: GitOid,
) -> Result<BString> {
    let short = oid.to_hex();
    let short = &short[..7];
    let Ok(commit_oid) = refs::peel_to_commit(reader, oid) else {
        return Ok(BString::from(format!("tag: tagging {short}")));
    };
    let object = reader.read(commit_oid)?;
    let commit = Commit::parse(&object.data)?;
    let subject = refs::commit_subject(reader, commit_oid)?;
    let date = format_utc_date(commit.committer.timestamp);
    let mut message = BString::from(format!("tag: tagging {short} ("));
    message.extend_from_slice(subject.as_slice());
    message.extend_from_slice(format!(", {date})").as_bytes());
    Ok(message)
}

fn format_utc_date(timestamp: i64) -> String {
    let (year, month, day) = civil_from_days(timestamp.div_euclid(86_400));
    format!("{year:04}-{month:02}-{day:02}")
}

// Howard Hinnant's days-from-civil inverse, valid for the full i64 day range.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    (year + i64::from(month <= 2), month, day)
}

/// Validate a planned reflog action before any mutation is attempted.
///
/// # Errors
///
/// Returns an error if the path or line is malformed or oversized.
pub(crate) fn validate_action(path: &[u8], line: &[u8], move_from: Option<&[u8]>) -> Result<()> {
    validate_path(path)?;
    if let Some(from) = move_from {
        validate_path(from)?;
    }
    if line.is_empty()
        || line.len() > MAX_REFLOG_LINE_BYTES
        || !line.ends_with(b"\n")
        || line[..line.len() - 1]
            .iter()
            .any(|&byte| matches!(byte, b'\n' | b'\r' | 0))
    {
        return Err(Error::CorruptRecovery(
            "invalid reflog line in mutation plan".to_owned(),
        ));
    }
    Ok(())
}

/// Validate that `path` names a supported reflog file.
///
/// # Errors
///
/// Returns an error if the path is malformed, unsafe, or outside `logs/`.
pub(crate) fn validate_path(path: &[u8]) -> Result<()> {
    let name = ref_name_from_log_path(path)?;
    let _ = log_path_for_ref(name)?;
    Ok(())
}

fn ref_name_from_log_path(path: &[u8]) -> Result<&[u8]> {
    path.strip_prefix(b"logs/").ok_or_else(|| {
        Error::CorruptRecovery(format!("invalid reflog path {:?}", BString::from(path)))
    })
}

/// Append one line to a reflog, optionally moving an existing log first.
///
/// Replay is idempotent: a log that already ends with the exact line is left untouched, and a
/// partially written line is completed rather than duplicated. Both the log file and its
/// parent directory are synced.
///
/// # Errors
///
/// Returns an error if a path is unsafe, a foreign symlink blocks the write, or I/O fails.
pub(crate) fn apply_append(
    root: &CheckedRoot,
    path: &[u8],
    line: &[u8],
    move_from: Option<&[u8]>,
) -> Result<()> {
    // Git keeps the old reflog file in place when a D/F rename would need to turn its path
    // into a directory (for example `topic` -> `topic/sub`), and appends there instead.
    let target = move_from
        .filter(|source| is_df_conflict(source, path))
        .unwrap_or(path);
    if let Some(source) = move_from
        && !is_df_conflict(source, path)
    {
        move_log(root, source, path)?;
    }
    let existing = root
        .read_file_raw(target, MAX_REFLOG_BYTES)?
        .unwrap_or_default();
    if existing.ends_with(line) {
        return Ok(());
    }
    let suffix = partial_suffix(&existing, line).unwrap_or(line);
    let (parent, leaf) = root.open_parent_dir(target, true)?;
    let fd = openat(
        parent.as_fd(),
        OsStr::from_bytes(&leaf),
        OFlags::WRONLY | OFlags::CREATE | OFlags::APPEND | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(std::io::Error::from)?;
    let mut file = File::from(fd);
    file.write_all(suffix)?;
    file.sync_all()?;
    drop(file);
    fsync(parent.as_fd()).map_err(std::io::Error::from)?;
    Ok(())
}

fn is_df_conflict(source: &[u8], destination: &[u8]) -> bool {
    destination.len() > source.len()
        && destination.starts_with(source)
        && destination[source.len()] == b'/'
}

fn move_log(root: &CheckedRoot, source: &[u8], destination: &[u8]) -> Result<()> {
    let source_bytes = root.read_file_raw(source, MAX_REFLOG_BYTES)?;
    let destination_bytes = root.read_file_raw(destination, MAX_REFLOG_BYTES)?;
    if source_bytes.is_none() || destination_bytes.is_some() {
        return Ok(());
    }
    let (source_parent, source_leaf) = root.open_parent_dir(source, false)?;
    let (destination_parent, destination_leaf) = root.open_parent_dir(destination, true)?;
    renameat(
        source_parent.as_fd(),
        OsStr::from_bytes(&source_leaf),
        destination_parent.as_fd(),
        OsStr::from_bytes(&destination_leaf),
    )
    .map_err(std::io::Error::from)?;
    fsync(source_parent.as_fd()).map_err(std::io::Error::from)?;
    fsync(destination_parent.as_fd()).map_err(std::io::Error::from)?;
    Ok(())
}

fn partial_suffix<'a>(existing: &[u8], line: &'a [u8]) -> Option<&'a [u8]> {
    let max = line.len().saturating_sub(1).min(existing.len());
    (MIN_PARTIAL_LINE_PREFIX..=max)
        .rev()
        .find(|&length| existing.ends_with(&line[..length]) && !line[..length].ends_with(b"\n"))
        .map(|length| &line[length..])
}

/// Remove a reflog file idempotently.
///
/// # Errors
///
/// Returns an error if the path is unsafe or I/O fails.
pub(crate) fn apply_remove(root: &CheckedRoot, path: &[u8]) -> Result<()> {
    root.remove_entry(path)?;
    prune_empty_log_dirs(root, path)
}

fn prune_empty_log_dirs(root: &CheckedRoot, path: &[u8]) -> Result<()> {
    let mut current = path;
    while let Some(end) = current.rfind_byte(b'/') {
        current = &current[..end];
        if matches!(
            current,
            b"logs"
                | b"logs/refs"
                | b"logs/refs/heads"
                | b"logs/refs/tags"
                | b"logs/refs/remotes"
                | b"logs/refs/notes"
        ) {
            break;
        }
        match root.remove_empty_dir(current) {
            Ok(()) => {}
            Err(Error::Io(error))
                if error.kind() == std::io::ErrorKind::DirectoryNotEmpty
                    || error.kind() == std::io::ErrorKind::NotFound =>
            {
                break;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}
