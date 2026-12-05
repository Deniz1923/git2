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
use crate::object::{Commit, GitOid, ObjectFormat};
use crate::paths::CheckedRoot;
use crate::refs;
use crate::repository::LocalRepository;
use crate::reset::trim_newline;
use crate::transaction::Action;
use crate::{Error, Result};

/// Maximum bytes read from one existing reflog file during an append.
pub(crate) const MAX_REFLOG_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum bytes in one generated reflog line.
const MAX_REFLOG_LINE_BYTES: usize = 64 * 1024;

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

/// One parsed reflog entry, independent of the reference backend.
///
/// Files-backend reflogs and reftable logs are both exposed in Git's textual reflog line
/// format, so [`read_reflog`] parses the same bytes for either backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReflogEntry {
    /// The ref value before this entry.
    pub old_oid: GitOid,
    /// The ref value after this entry.
    pub new_oid: GitOid,
    /// Reflog identity name.
    pub name: BString,
    /// Reflog identity email.
    pub email: BString,
    /// Reflog timestamp in Unix seconds.
    pub timestamp: i64,
    /// Timezone offset east of UTC in minutes.
    pub timezone_offset_minutes: i16,
    /// Reflog message without its trailing newline.
    pub message: BString,
}

/// Read one ref's reflog from the active reference backend, newest entry first.
///
/// `refname` must be `HEAD` or a full `refs/...` name. Missing logs return `Ok(None)`.
///
/// # Errors
///
/// Returns an error for an unsafe ref name, an unreadable log, or a malformed line.
pub fn read_reflog(repo: &LocalRepository, refname: &[u8]) -> Result<Option<Vec<ReflogEntry>>> {
    if refname != b"HEAD"
        && (!refname.starts_with(b"refs/")
            || refname
                .split(|&byte| byte == b'/')
                .any(|part| part.is_empty() || part == b"." || part == b".."))
    {
        return Err(Error::UnsupportedRepository(format!(
            "invalid reflog ref name {:?}",
            BString::from(refname)
        )));
    }
    let mut path = b"logs/".to_vec();
    path.extend_from_slice(refname);
    let Some(bytes) = repo.logical_metadata(&path)? else {
        return Ok(None);
    };
    parse_reflog_bytes(&bytes, repo.object_format())
}

/// Parse complete reflog bytes, newest entry first.
///
/// A torn final line is ignored like Git does: every complete entry before the suffix is
/// returned. A reflog line without a message tab is valid and carries an empty message.
///
/// # Errors
///
/// Returns an error for a malformed complete line.
pub(crate) fn parse_reflog_bytes(
    bytes: &[u8],
    format: ObjectFormat,
) -> Result<Option<Vec<ReflogEntry>>> {
    let mut entries = Vec::new();
    let mut offset = 0;
    while offset < bytes.len() {
        let Some(relative_end) = bytes[offset..].iter().position(|&byte| byte == b'\n') else {
            break;
        };
        let end = offset + relative_end;
        entries.push(parse_reflog_entries_line(&bytes[offset..end], format)?);
        offset = end + 1;
    }
    if entries.is_empty() {
        return Ok(None);
    }
    entries.reverse();
    Ok(Some(entries))
}

fn parse_reflog_entries_line(line: &[u8], format: ObjectFormat) -> Result<ReflogEntry> {
    if line.contains(&0) {
        return Err(Error::CorruptObject(
            "reflog line contains a NUL byte".to_owned(),
        ));
    }
    // `git update-ref` without `-m` writes a line with no tab; its message is empty.
    let (left, message) = match line.iter().position(|&byte| byte == b'\t') {
        Some(tab) => (&line[..tab], BString::from(line[tab + 1..].to_vec())),
        None => (line, BString::new(Vec::new())),
    };
    let mut fields = left.splitn(3, |&byte| byte == b' ');
    let old_oid = parse_reflog_entry_oid(fields.next(), format)?;
    let new_oid = parse_reflog_entry_oid(fields.next(), format)?;
    let ident_and_time = fields.next().ok_or_else(|| {
        Error::CorruptObject("reflog line is missing identity and time".to_owned())
    })?;
    let tz_start = ident_and_time
        .iter()
        .rposition(|&byte| byte == b' ')
        .ok_or_else(|| Error::CorruptObject("reflog line is missing its timezone".to_owned()))?;
    let time_start = ident_and_time[..tz_start]
        .iter()
        .rposition(|&byte| byte == b' ')
        .ok_or_else(|| Error::CorruptObject("reflog line is missing its timestamp".to_owned()))?;
    let ident = &ident_and_time[..time_start];
    let timestamp = std::str::from_utf8(&ident_and_time[time_start + 1..tz_start])
        .ok()
        .and_then(|value| value.parse::<i64>().ok())
        .ok_or_else(|| Error::CorruptObject("reflog timestamp is malformed".to_owned()))?;
    let (name, email) = parse_reflog_identity(ident)?;
    let timezone = &ident_and_time[tz_start + 1..];
    if timezone.len() != 5
        || !matches!(timezone[0], b'+' | b'-')
        || !timezone[1..].iter().all(u8::is_ascii_digit)
    {
        return Err(Error::CorruptObject(
            "reflog timezone is malformed".to_owned(),
        ));
    }
    let hours = i16::from(timezone[1] - b'0') * 10 + i16::from(timezone[2] - b'0');
    let minutes = i16::from(timezone[3] - b'0') * 10 + i16::from(timezone[4] - b'0');
    let total = hours * 60 + minutes;
    let timezone_offset_minutes = if timezone[0] == b'-' { -total } else { total };
    Ok(ReflogEntry {
        old_oid,
        new_oid,
        name,
        email,
        timestamp,
        timezone_offset_minutes,
        message,
    })
}

fn parse_reflog_identity(ident: &[u8]) -> Result<(BString, BString)> {
    if !ident.ends_with(b">") {
        return Err(Error::CorruptObject(
            "reflog identity is malformed".to_owned(),
        ));
    }
    let open = ident[..ident.len() - 1]
        .iter()
        .rposition(|&byte| byte == b'<')
        .ok_or_else(|| Error::CorruptObject("reflog identity is malformed".to_owned()))?;
    let name = ident[..open].strip_suffix(b" ").unwrap_or(&ident[..open]);
    Ok((
        BString::from(name),
        BString::from(&ident[open + 1..ident.len() - 1]),
    ))
}

fn parse_reflog_entry_oid(field: Option<&[u8]>, format: ObjectFormat) -> Result<GitOid> {
    let hex = field
        .ok_or_else(|| Error::CorruptObject("reflog line is missing an object ID".to_owned()))?;
    if hex.len() != format.hex_len()
        || !hex
            .iter()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(Error::CorruptObject(
            "reflog line object ID is malformed".to_owned(),
        ));
    }
    GitOid::from_hex_for(hex, format)
        .map_err(|_| Error::CorruptObject("reflog line object ID is malformed".to_owned()))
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
    zero_oid_in(ObjectFormat::Sha1)
}

/// The all-zero object ID for `format`, used by Git when a ref is created.
#[must_use]
pub fn zero_oid_in(format: ObjectFormat) -> GitOid {
    format.zero()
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
        let zero = || zero_oid_in(view.object_format);
        let Some(leaf) = refs::view_head_target_ref(view)? else {
            return Ok(zero());
        };
        return Ok(refs::lookup_ref_in_view(view, leaf.as_slice())?
            .resolved_oid
            .unwrap_or_else(zero));
    }
    if trimmed.is_empty() {
        Ok(zero_oid_in(view.object_format))
    } else {
        Ok(GitOid::from_hex_for(trimmed, view.object_format)
            .unwrap_or_else(|_| zero_oid_in(view.object_format)))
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

fn log_exists(repo: &LocalRepository, path: &[u8]) -> Result<bool> {
    Ok(repo.logical_metadata(path)?.is_some())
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
    if refs::is_pseudo_ref(ref_name) {
        return Ok(None);
    }
    let path = log_path_for_ref(ref_name)?;
    let exists = log_exists(repo, path.as_slice())?;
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
    let source_exists = log_exists(repo, old_path.as_slice())?;
    let destination_exists = log_exists(repo, new_path.as_slice())?;
    if !ReflogPolicy::from_repo(repo)?.allows(new_ref, source_exists || destination_exists) {
        return Ok(Vec::new());
    }
    let mut message = BString::from(b"Branch: renamed ".to_vec());
    message.extend_from_slice(old_ref);
    message.extend_from_slice(b" to ");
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
    if refs::is_pseudo_ref(ref_name) {
        return Ok(None);
    }
    let path = log_path_for_ref(ref_name)?;
    if !log_exists(repo, path.as_slice())? {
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

/// One strictly parsed entry of `.git/logs/refs/stash`.
///
/// The raw line is kept so that views can restore the stash reflog byte for byte. Entries are
/// stored oldest first, matching the on-disk file; `git stash list` displays them newest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StashLogEntry {
    /// The first field: the `refs/stash` value before this entry was recorded.
    pub old: GitOid,
    /// The second field: the stash commit recorded by this entry.
    pub new: GitOid,
    /// The exact line bytes, including the trailing newline.
    pub raw: BString,
}

impl StashLogEntry {
    /// Return the reflog message (the bytes after the tab, excluding the newline).
    #[must_use]
    pub fn message(&self) -> &[u8] {
        let line = &self.raw[..self.raw.len() - 1];
        match line.iter().position(|&byte| byte == b'\t') {
            Some(tab) => &line[tab + 1..],
            None => &[],
        }
    }

    fn with_old(self, old: GitOid) -> Self {
        let mut raw = self.raw.clone();
        let len = self.new.format().hex_len();
        raw[..len].copy_from_slice(old.to_hex().as_bytes());
        Self {
            old,
            new: self.new,
            raw,
        }
    }
}

/// Return the `refs/stash` object ID recorded in `view`, if any.
///
/// A symbolic or packed-only stash ref is not modeled; the loose value is authoritative.
///
/// # Errors
///
/// Returns an error if the loose ref bytes are malformed.
pub fn lookup_stash_oid(view: &crate::recovery::View) -> Result<Option<GitOid>> {
    let Some((_, value)) = view
        .refs
        .iter()
        .find(|(name, _)| name.as_slice() == b"refs/stash")
    else {
        return Ok(None);
    };
    let trimmed = crate::reset::trim_newline(value.as_slice());
    if trimmed.starts_with(b"ref: ") {
        return Ok(None);
    }
    Ok(Some(GitOid::from_hex(trimmed)?))
}

/// Parse the whole stash reflog, refusing any malformed line.
///
/// Each line must be `<old> <new> <ident> <timestamp> <tz>\t<message>\n`, with lowercase
/// 40-hex object IDs, a signed decimal timestamp, a numeric timezone, and a single-line message.
///
/// # Errors
///
/// Returns an error if a line is truncated, malformed, or contains forbidden bytes.
pub fn parse_stash_log(bytes: &[u8]) -> Result<Vec<StashLogEntry>> {
    parse_stash_log_in(bytes, ObjectFormat::Sha1)
}

/// Parse a stash reflog whose format is not otherwise known, accepting both hash lengths.
///
/// # Errors
///
/// Returns an error if neither format produces a valid log.
pub fn parse_stash_log_auto(bytes: &[u8]) -> Result<Vec<StashLogEntry>> {
    parse_stash_log_in(bytes, ObjectFormat::Sha1)
        .or_else(|_| parse_stash_log_in(bytes, ObjectFormat::Sha256))
}

/// Parse a stash reflog using the repository's object format.
///
/// # Errors
///
/// Returns an error if a line is truncated, malformed, or uses a foreign object id length.
pub fn parse_stash_log_in(bytes: &[u8], format: ObjectFormat) -> Result<Vec<StashLogEntry>> {
    let mut entries = Vec::new();
    let mut offset = 0;
    while offset < bytes.len() {
        let relative_end = bytes[offset..]
            .iter()
            .position(|&byte| byte == b'\n')
            .ok_or_else(|| {
                Error::CorruptRecovery("stash reflog ends with an incomplete line".to_owned())
            })?;
        let end = offset + relative_end;
        let line = &bytes[offset..=end];
        let (old, new) = parse_stash_line(&line[..line.len() - 1], format)?;
        entries.push(StashLogEntry {
            old,
            new,
            raw: BString::from(line.to_vec()),
        });
        offset = end + 1;
    }
    Ok(entries)
}

fn parse_stash_line(line: &[u8], format: ObjectFormat) -> Result<(GitOid, GitOid)> {
    if line.contains(&0) {
        return Err(Error::CorruptRecovery(
            "stash reflog line contains a NUL byte".to_owned(),
        ));
    }
    let tab = line.iter().position(|&byte| byte == b'\t').ok_or_else(|| {
        Error::CorruptRecovery("stash reflog line is missing its message tab".to_owned())
    })?;
    if line[tab + 1..]
        .iter()
        .any(|&byte| byte == b'\n' || byte == b'\r')
    {
        return Err(Error::CorruptRecovery(
            "stash reflog message must be a single line".to_owned(),
        ));
    }
    let left = &line[..tab];
    let mut fields = left.splitn(3, |&byte| byte == b' ');
    let old = parse_stash_oid(fields.next(), format)?;
    let new = parse_stash_oid(fields.next(), format)?;
    let ident_and_time = fields.next().ok_or_else(|| {
        Error::CorruptRecovery("stash reflog line is missing identity and time".to_owned())
    })?;
    let timezone_end = ident_and_time.len();
    let timezone_start = last_space(ident_and_time, timezone_end).ok_or_else(|| {
        Error::CorruptRecovery("stash reflog line is missing its timezone".to_owned())
    })?;
    let timestamp_start = last_space(ident_and_time, timezone_start).ok_or_else(|| {
        Error::CorruptRecovery("stash reflog line is missing its timestamp".to_owned())
    })?;
    let ident = &ident_and_time[..timestamp_start];
    let timestamp = &ident_and_time[timestamp_start + 1..timezone_start];
    let timezone = &ident_and_time[timezone_start + 1..];
    if ident.is_empty() || ident.iter().any(|&byte| byte == b'\n' || byte == b'\r') {
        return Err(Error::CorruptRecovery(
            "stash reflog identity is malformed".to_owned(),
        ));
    }
    let digits = timestamp.strip_prefix(b"-").unwrap_or(timestamp);
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return Err(Error::CorruptRecovery(
            "stash reflog timestamp is malformed".to_owned(),
        ));
    }
    if timezone.len() != 5
        || !matches!(timezone[0], b'+' | b'-')
        || !timezone[1..].iter().all(u8::is_ascii_digit)
    {
        return Err(Error::CorruptRecovery(
            "stash reflog timezone is malformed".to_owned(),
        ));
    }
    Ok((old, new))
}

fn last_space(bytes: &[u8], end: usize) -> Option<usize> {
    bytes[..end].iter().rposition(|&byte| byte == b' ')
}

fn parse_stash_oid(field: Option<&[u8]>, format: ObjectFormat) -> Result<GitOid> {
    let hex = field.ok_or_else(|| {
        Error::CorruptRecovery("stash reflog line is missing an object ID".to_owned())
    })?;
    if hex.len() != format.hex_len()
        || !hex
            .iter()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(Error::CorruptRecovery(
            "stash reflog object ID is malformed".to_owned(),
        ));
    }
    let text = std::str::from_utf8(hex).map_err(|_| {
        Error::CorruptRecovery("stash reflog object ID is not lowercase hex".to_owned())
    })?;
    GitOid::from_hex_for(text.as_bytes(), format)
        .map_err(|_| Error::CorruptRecovery("stash reflog object ID is malformed".to_owned()))
}

/// Serialize stash reflog entries as the exact on-disk byte stream.
#[must_use]
pub fn serialize_stash_log(entries: &[StashLogEntry]) -> BString {
    let mut out = BString::new(Vec::with_capacity(
        entries.iter().map(|entry| entry.raw.len()).sum(),
    ));
    for entry in entries {
        out.extend_from_slice(&entry.raw);
    }
    out
}

/// Remove one stash entry and rewrite the following entry's old object ID like
/// `git reflog delete --rewrite --updateref` does.
///
/// `index` counts from the newest entry (`0` is `stash@{0}`). Returns the removed commit and
/// the rewritten log; an empty log means `refs/stash` and its log must both be removed.
///
/// # Errors
///
/// Returns an error if `index` does not name an existing entry.
pub fn drop_stash_entry(
    entries: &[StashLogEntry],
    index: usize,
) -> Result<(StashLogEntry, Vec<StashLogEntry>)> {
    let position = entries
        .len()
        .checked_sub(1)
        .and_then(|last| {
            if index <= last {
                Some(last - index)
            } else {
                None
            }
        })
        .ok_or_else(|| {
            Error::UnsupportedRepository(format!("stash@{{{index}}} is not a stash reference"))
        })?;
    let removed = entries[position].clone();
    let mut updated = entries.to_vec();
    updated.remove(position);
    if let Some(following) = updated.get_mut(position) {
        *following = following.clone().with_old(removed.old);
    }
    Ok((removed, updated))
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
/// A fresh mutation always appends its own line, even when an earlier operation produced a
/// byte-identical line (two quick resets with the same identity and timestamp are legitimate
/// distinct entries). Only `replay` — re-executing an action whose pending record was left at
/// that action by a crash — skips a line that is already present. Independently of replay, a
/// torn tail without a trailing newline is repaired: a fragment that prefixes `line` is
/// completed, and any other fragment is truncated back to the last newline so the new entry
/// stays parseable by ordinary Git. Both the log file and its parent directory are synced.
///
/// # Errors
///
/// Returns an error if a path is unsafe, a foreign symlink blocks the write, or I/O fails.
pub(crate) fn apply_append(
    root: &CheckedRoot,
    path: &[u8],
    line: &[u8],
    move_from: Option<&[u8]>,
    replay: bool,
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
    let (suffix, truncate_to) = append_suffix(&existing, line, replay)?;
    if suffix.is_empty() {
        return Ok(());
    }
    if let Some(length) = truncate_to {
        truncate_log(root, target, length)?;
    }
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

/// Work out what remains to append and whether a torn tail must be dropped.
///
/// The returned tuple is `(bytes to append, optional truncation length)`. An empty suffix means
/// the line is already present (only possible on replay). A truncation length removes an
/// unrelated partial line before the append so the new entry is parseable by ordinary Git.
fn append_suffix<'a>(
    existing: &[u8],
    line: &'a [u8],
    replay: bool,
) -> Result<(&'a [u8], Option<u64>)> {
    if existing.is_empty() {
        return Ok((line, None));
    }
    if existing.ends_with(b"\n") {
        // The log ends cleanly: only a replay may treat an identical final line as its own.
        if replay && existing.ends_with(line) {
            return Ok((&[], None));
        }
        return Ok((line, None));
    }
    let tail_start = existing
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |position| position + 1);
    let length = u64::try_from(tail_start).map_err(|_| {
        Error::CorruptRecovery("reflog length exceeds the addressable size".to_owned())
    })?;
    if replay && existing[..tail_start].ends_with(line) {
        // A completed copy followed by a torn fragment: drop the fragment, do not duplicate.
        return Ok((&[], Some(length)));
    }
    let tail = &existing[tail_start..];
    if line.starts_with(tail) {
        // A crash can leave any prefix of the line, not just the two object IDs; complete it.
        return Ok((&line[tail.len()..], None));
    }
    // The fragment is not a prefix of this line: start on a fresh line instead of producing a
    // single unparseable line that `git reflog` would silently ignore.
    Ok((line, Some(length)))
}

/// Truncate a reflog to `length` bytes, syncing the file and its parent directory.
fn truncate_log(root: &CheckedRoot, path: &[u8], length: u64) -> Result<()> {
    let (parent, leaf) = root.open_parent_dir(path, false)?;
    let fd = openat(
        parent.as_fd(),
        OsStr::from_bytes(&leaf),
        OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(std::io::Error::from)?;
    let file = File::from(fd);
    file.set_len(length)?;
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
