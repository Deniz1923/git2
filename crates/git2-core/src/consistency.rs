//! Multi-phase consistency checks against concurrent ordinary Git activity.
//!
//! Capture is deliberately optimistic: cheap fingerprints of HEAD, refs, and the index are read
//! before and after the worktree scan, and every captured file's stat identity is re-checked
//! afterwards. A mismatch is retried a bounded number of times before refusing, so a view is
//! never persisted from a state that was changing underneath the scan. Mutations additionally
//! re-verify the worktree paths their plan touches immediately before entering `Applying`.

use std::collections::BTreeSet;
use std::path::Path;

use bstr::BString;

use crate::paths::{CheckedRoot, EntryCapture, FileStat, PathEntryKind};
use crate::recovery::{ContentId, MAX_FIELD_BYTES, View};
use crate::transaction::Action;
use crate::{Error, Result};

/// How many times a capture is retried when live state changes during the scan.
pub(crate) const CAPTURE_RETRIES: usize = 3;

/// The error returned when a capture could not observe a stable repository.
pub(crate) fn retry_error() -> Error {
    Error::UnsupportedRepository("repository changed during capture; retry".to_owned())
}

/// Report whether an error came from a file drifting while it was being read.
pub(crate) fn is_race_error(error: &Error) -> bool {
    match error {
        // A file or ref lock that ordinary Git renames away between listing and opening.
        Error::Io(cause) => matches!(
            cause.kind(),
            std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::NotFound
        ),
        Error::Gix(message) => {
            message.contains("index checksum mismatch")
                || message.contains("index is shorter than its checksum")
        }
        Error::UnsupportedRepository(message) => message.contains("disappeared during capture"),
        _ => false,
    }
}

fn lock_error(path: &[u8]) -> Error {
    Error::UnsupportedRepository(format!(
        "unknown Git lock {} is present; wait for the other Git process to finish",
        BString::from(path)
    ))
}

/// Refuse immediately if Git's own lock files are present at the start of a capture.
///
/// # Errors
///
/// Returns [`Error::UnsupportedRepository`] if any `index.lock`, `HEAD.lock`, `packed-refs.lock`,
/// or loose-ref `.lock` file exists, and [`Error::Io`] if the Git metadata cannot be inspected.
pub(crate) fn ensure_no_foreign_locks(git_dir: &Path) -> Result<()> {
    let root = CheckedRoot::open(git_dir)?;
    for name in [
        b"index.lock".as_slice(),
        b"HEAD.lock",
        b"packed-refs.lock",
        b"shallow.lock",
    ] {
        if root.entry_kind(name)?.is_some() {
            return Err(lock_error(name));
        }
    }
    if root.entry_kind(b"reftable")?.is_some()
        && root.entry_kind(b"reftable/tables.list.lock")?.is_some()
    {
        return Err(lock_error(b"reftable/tables.list.lock"));
    }
    let mut directories = vec![BString::from(b"refs".to_vec())];
    while let Some(directory) = directories.pop() {
        for (name, kind) in root.list_dir_entries(directory.as_slice())? {
            let mut full = directory.clone();
            full.push(b'/');
            full.extend_from_slice(name.as_slice());
            if kind == PathEntryKind::Directory {
                directories.push(full);
            } else if name.ends_with(b".lock") {
                return Err(lock_error(full.as_slice()));
            }
        }
    }
    Ok(())
}

/// Cheap fingerprints of the Git metadata that ordinary Git mutates in place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MetadataFingerprint {
    head: Option<Vec<u8>>,
    index: Option<FileStat>,
    refs: Vec<(BString, Vec<u8>)>,
    shallow: Option<Vec<u8>>,
}

impl MetadataFingerprint {
    /// Read HEAD, index stat, packed refs, loose ref bytes, and shallow bytes from the Git directory.
    ///
    /// # Errors
    ///
    /// Returns an error if the metadata cannot be inspected or an eligible file is unsafe.
    pub(crate) fn capture(git_dir: &Path) -> Result<Self> {
        let root = CheckedRoot::open(git_dir)?;
        let head = root.read_file_raw(b"HEAD", MAX_FIELD_BYTES as u64)?;
        let index = root.stat_regular(b"index")?;
        let shallow = root.read_file_raw(b"shallow", MAX_FIELD_BYTES as u64)?;
        let mut refs = Vec::new();
        if let Some(packed) = root.read_file_raw(b"packed-refs", MAX_FIELD_BYTES as u64)? {
            refs.push((BString::from(b"packed-refs".to_vec()), packed));
        }
        let mut directories = vec![BString::from(b"refs".to_vec())];
        while let Some(directory) = directories.pop() {
            for (name, kind) in root.list_dir_entries(directory.as_slice())? {
                let mut full = directory.clone();
                full.push(b'/');
                full.extend_from_slice(name.as_slice());
                if kind == PathEntryKind::Directory {
                    directories.push(full);
                    continue;
                }
                if let Some(bytes) = root.read_file_raw(full.as_slice(), MAX_FIELD_BYTES as u64)? {
                    refs.push((full, bytes));
                }
            }
        }
        if root.entry_kind(b"reftable")?.is_some() {
            let list = root
                .read_file_raw(b"reftable/tables.list", MAX_FIELD_BYTES as u64)?
                .unwrap_or_default();
            refs.push((BString::from(b"reftable/tables.list".to_vec()), list));
        }
        refs.sort_by(|left, right| left.0.cmp(&right.0));
        Ok(Self {
            head,
            index,
            refs,
            shallow,
        })
    }
}

/// A fingerprint of one captured worktree path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EntryFingerprint {
    /// A regular or executable file and its full stat identity.
    Regular(FileStat),
    /// A symlink's raw target bytes.
    Symlink(Vec<u8>),
    /// No capturable file at this path.
    Missing,
}

impl EntryFingerprint {
    /// Derive a fingerprint from the classification used during capture.
    #[must_use]
    pub(crate) fn from_capture(capture: &EntryCapture) -> Self {
        match capture {
            EntryCapture::Regular(stamp) => Self::Regular(stamp.stat),
            EntryCapture::Symlink(target) => Self::Symlink(target.clone()),
        }
    }
}

/// Re-classify a worktree path for comparison with a captured entry.
fn entry_fingerprint(root: &CheckedRoot, path: &[u8], limit: u64) -> Result<EntryFingerprint> {
    // A file/directory swap can leave an ENOTDIR parent on one side of the transition; that
    // is simply "no capturable file at this path", not a failed consistency check.
    let kind = match root.entry_kind(path) {
        Ok(kind) => kind,
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotADirectory => None,
        // A tracked path below a symlinked directory is absent from the worktree; the symlink
        // itself is a separate entry and is never traversed for a write.
        Err(Error::UnsupportedRepository(message)) if message.contains("crosses a symlink") => None,
        Err(error) => return Err(error),
    };
    let Some(kind) = kind else {
        return Ok(EntryFingerprint::Missing);
    };
    match kind {
        PathEntryKind::Regular
        | PathEntryKind::Executable
        | PathEntryKind::Symlink
        | PathEntryKind::Other => match root.classify_entry(path, limit) {
            Ok(Some(capture)) => Ok(EntryFingerprint::from_capture(&capture)),
            Ok(None) => Ok(EntryFingerprint::Missing),
            Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotADirectory => {
                Ok(EntryFingerprint::Missing)
            }
            Err(error) => Err(error),
        },
        PathEntryKind::Directory => Ok(EntryFingerprint::Missing),
    }
}

/// Re-check every captured worktree path against its fingerprint.
///
/// # Errors
///
/// Returns an error if the worktree root cannot be inspected.
pub(crate) fn fingerprints_match(
    workdir: &Path,
    recorded: &[(BString, EntryFingerprint)],
    limit: u64,
) -> Result<bool> {
    let root = CheckedRoot::open(workdir)?;
    for (path, expected) in recorded {
        if entry_fingerprint(&root, path.as_slice(), limit)? != *expected {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Verify that the live worktree still matches the captured `before` view on every path the
/// mutation plan touches. This closes the gap between view capture and entering `Applying`.
///
/// # Errors
///
/// Returns the retry error when a touched path diverged, or [`Error::Io`] if it cannot be read.
pub(crate) fn verify_worktree_preconditions(
    workdir: &Path,
    before: &View,
    actions: &[Action],
    limit: u64,
) -> Result<()> {
    let root = CheckedRoot::open(workdir)?;
    let mut checked = BTreeSet::new();
    for action in actions {
        let path = match action {
            Action::WriteWorktreeEntry { path, .. }
            | Action::RemoveWorktreeEntry { path, .. }
            | Action::EnsureDir { path, .. }
            | Action::RemoveEmptyDir { path, .. } => path.as_slice(),
            _ => continue,
        };
        if !checked.insert(path.to_vec()) {
            continue;
        }
        let expected = before
            .files
            .iter()
            .find(|file| file.path.as_slice() == path)
            .map(|file| (file.kind, file.content));
        let actual = match entry_fingerprint(&root, path, limit)? {
            EntryFingerprint::Missing => None,
            EntryFingerprint::Symlink(target) => Some((
                crate::recovery::FileKind::Symlink,
                ContentId::for_bytes(&target),
            )),
            EntryFingerprint::Regular(stat) => match root.classify_entry(path, limit)? {
                Some(EntryCapture::Regular(stamp)) if stamp.stat == stat => {
                    Some((stamp.kind, root.hash_regular(path, &stamp, limit)?))
                }
                _ => None,
            },
        };
        if actual != expected {
            return Err(retry_error());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_names_are_reported_with_the_full_path() {
        let error = lock_error(b"refs/heads/main.lock");
        assert!(error.to_string().contains("refs/heads/main.lock"));
        assert!(is_race_error(&Error::Io(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "changed"
        ))));
        assert!(!is_race_error(&retry_error()));
        assert!(is_race_error(&Error::Gix(
            "index checksum mismatch".to_owned()
        )));
    }
}
