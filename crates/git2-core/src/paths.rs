//! Descriptor-relative worktree entry reads that never follow symlinks or parent links.
//!
//! All worktree access during capture goes through one held-open root descriptor. On
//! Linux, directories are opened `O_PATH` for traversal only. Parent directories are
//! opened without following symlinks, leaves are inspected with no-follow metadata calls
//! before any open, and regular-file reads are bounded at read time by the caller's
//! limit, with a final size check so drift during a read fails instead of persisting a
//! truncated prefix.

use std::cell::Cell;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use bstr::BString;
use rustix::fs::{
    AtFlags, Dir, FileType, Mode, OFlags, fchmod, fstat, fsync, mkdirat, open, openat, readlinkat,
    renameat, statat, symlinkat, unlinkat,
};
use rustix::io::{Errno, read};
use sha2::{Digest as _, Sha256};

use crate::recovery::{ContentId, FileKind, RecoveryStore};
use crate::{Error, Result};

/// Read granularity for bounded regular-file capture.
const READ_CHUNK_BYTES: usize = 16 * 1024;

/// Symlink targets this long cannot be faithful on Linux; anything longer is refused.
const MAX_SYMLINK_TARGET_BYTES: usize = 64 * 1024;

/// Mode used by existing worktree-directory creation (`0o755` before umask).
const DEFAULT_DIR_MODE: Mode = Mode::RWXU
    .union(Mode::RGRP)
    .union(Mode::XGRP)
    .union(Mode::ROTH)
    .union(Mode::XOTH);

/// Filesystem entry classification observed without following symlinks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathEntryKind {
    Regular,
    Executable,
    Symlink,
    Directory,
    Other,
}

/// One faithfully capturable worktree entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedEntry {
    /// The entry kind observed on disk, never inferred from the index.
    pub kind: FileKind,
    /// Raw entry bytes: file content, or the target path for symlinks.
    pub bytes: Vec<u8>,
}

/// The stat identity of a worktree entry, used for change detection and the rebuildable cache.
///
/// Every field is read with no-follow metadata calls so symlinks and in-place rewrites cannot
/// masquerade as unchanged content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct FileStat {
    pub(crate) size: u64,
    pub(crate) mtime_sec: i64,
    pub(crate) mtime_nsec: i64,
    pub(crate) ctime_sec: i64,
    pub(crate) ctime_nsec: i64,
    pub(crate) dev: u64,
    pub(crate) ino: u64,
    pub(crate) mode: u32,
}

impl FileStat {
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        Self {
            size: metadata.len(),
            mtime_sec: metadata.mtime(),
            mtime_nsec: metadata.mtime_nsec(),
            ctime_sec: metadata.ctime(),
            ctime_nsec: metadata.ctime_nsec(),
            dev: metadata.dev(),
            ino: metadata.ino(),
            mode: metadata.mode(),
        }
    }
}

/// Metadata captured before a regular file is streamed, used to detect drift.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RegularStamp {
    pub(crate) kind: FileKind,
    pub(crate) stat: FileStat,
}

// Diagnostic counter: tests prove that a warm stat cache reuses content ids without reading
// worktree files again.
thread_local! {
    static CAPTURE_READ_COUNT: Cell<u64> = const { Cell::new(0) };
}

/// Reset the diagnostic count of captured file-content streams.
#[doc(hidden)]
pub fn reset_capture_read_count() {
    CAPTURE_READ_COUNT.with(|count| count.set(0));
}

/// Return the diagnostic count of captured file-content streams since the last reset.
#[must_use]
#[doc(hidden)]
pub fn capture_read_count() -> u64 {
    CAPTURE_READ_COUNT.with(Cell::get)
}

/// The result of classifying an entry without reading regular-file content.
pub(crate) enum EntryCapture {
    /// A symlink and its raw target bytes.
    Symlink(Vec<u8>),
    /// A regular or executable file and its pre-read stamp.
    Regular(RegularStamp),
}

/// An open, checked worktree or Git-metadata root.
///
/// A plain root (opened with [`Self::open`]) resolves every path below itself. A metadata root
/// (opened with the crate-private `open_metadata`) additionally knows the repository's common Git
/// directory and routes paths that Git stores there (shared refs, `packed-refs`, and their
/// reflogs) to a second held-open descriptor. Paths Git keeps per worktree (`HEAD`, `index`,
/// `refs/worktree/*`, `refs/bisect/*`, `refs/rewritten/*`, in-progress state, and their reflogs)
/// continue to resolve below the primary directory. For an ordinary repository the common and
/// per-worktree directories are the same and no second descriptor is opened.
pub struct CheckedRoot {
    fd: OwnedFd,
    common: Option<OwnedFd>,
    metadata_routing: bool,
}

/// Return true when Git stores `path` in the common directory rather than the per-worktree git
/// directory. Refs outside Git's three per-worktree prefixes, their reflogs, and `packed-refs`
/// are shared; everything else defaults to the per-worktree git directory.
pub(crate) fn metadata_is_shared(path: &[u8]) -> bool {
    if path == b"packed-refs"
        || path == b"packed-refs.lock"
        || path == b"shallow"
        || path == b"shallow.lock"
    {
        return true;
    }
    // The `refs` container itself is shared; individual paths below it are routed by prefix.
    // Without this, listing `refs` in a linked worktree only sees the empty per-worktree dir.
    if path == b"refs" {
        return true;
    }
    let logical = path.strip_prefix(b"logs/").unwrap_or(path);
    if logical.starts_with(b"refs/") {
        return !(logical.starts_with(b"refs/worktree/")
            || logical.starts_with(b"refs/bisect/")
            || logical.starts_with(b"refs/rewritten/"));
    }
    false
}

/// Flags for opening a directory that is only used as a traversal anchor.
///
/// On Linux, `O_PATH` obtains a traversal-only descriptor: parent directories are never
/// opened for reading, so a directory that is searchable but not readable still works.
#[cfg(target_os = "linux")]
fn directory_flags(follow_root: bool) -> OFlags {
    let mut flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
    if !follow_root {
        flags |= OFlags::NOFOLLOW;
    }
    flags
}

/// Flags for opening a directory that is only used as a traversal anchor.
#[cfg(not(target_os = "linux"))]
fn directory_flags(follow_root: bool) -> OFlags {
    let mut flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NONBLOCK | OFlags::CLOEXEC;
    if !follow_root {
        flags |= OFlags::NOFOLLOW;
    }
    flags
}

impl CheckedRoot {
    /// Open `root` as the base for checked, descriptor-relative entry reads.
    ///
    /// # Errors
    ///
    /// Returns an error if `root` cannot be opened as a directory.
    pub fn open(root: &Path) -> Result<Self> {
        let fd = open(root, directory_flags(true), Mode::empty()).map_err(io::Error::from)?;
        Ok(Self {
            fd,
            common: None,
            metadata_routing: false,
        })
    }

    /// Open a Git-metadata root that routes shared paths to `common_dir`.
    ///
    /// # Errors
    ///
    /// Returns an error if either directory cannot be opened.
    pub(crate) fn open_metadata(git_dir: &Path, common_dir: &Path) -> Result<Self> {
        let fd = open(git_dir, directory_flags(true), Mode::empty()).map_err(io::Error::from)?;
        let common = if git_dir == common_dir {
            None
        } else {
            Some(open(common_dir, directory_flags(true), Mode::empty()).map_err(io::Error::from)?)
        };
        Ok(Self {
            fd,
            common,
            metadata_routing: true,
        })
    }

    /// Select the descriptor a metadata path resolves below.
    fn fd_for(&self, path: &[u8]) -> BorrowedFd<'_> {
        if self.metadata_routing
            && metadata_is_shared(path)
            && let Some(common) = &self.common
        {
            return common.as_fd();
        }
        let root: BorrowedFd<'_> = self.fd.as_fd();
        root
    }

    /// Read one worktree-relative byte path relative to the root.
    ///
    /// Parent directories are traversed without following symlinks, a symlink leaf is read
    /// as its target without ever opening the link, and a regular leaf is read through a
    /// descriptor whose own metadata is the last word on kind, mode, and size. A read never
    /// blocks: only regular files are opened, and opens stay non-blocking.
    ///
    /// # Errors
    ///
    /// Returns an error if the path is not a plain relative byte path, crosses a symlinked
    /// parent, is a special file or directory, or exceeds `limit` bytes. Absent paths
    /// return `Ok(None)` so they can be distinguished from access errors.
    pub fn read_entry(&self, path: &[u8], limit: u64) -> Result<Option<CapturedEntry>> {
        let (parents, leaf) = checked_split(path)?;
        let entry = read_at(self.fd_for(path), path, &parents, leaf, limit)?;
        let Some(entry) = entry else {
            return Ok(None);
        };
        if entry.kind == FileKind::Symlink && entry.bytes.len() > MAX_SYMLINK_TARGET_BYTES {
            return Err(Error::UnsupportedRepository(format!(
                "symlink {:?} has a target too long to capture",
                BString::from(path)
            )));
        }
        Ok(Some(entry))
    }

    /// Classify `path` and capture regular-file metadata without reading its content.
    ///
    /// Regular files are only opened long enough to stamp their identity, size, and
    /// modification time; the content itself is streamed later by [`Self::hash_regular`]
    /// or [`Self::capture_regular_into_cas`], both of which verify the stamp again after
    /// reading so a file that changes mid-capture is refused.
    pub(crate) fn classify_entry(&self, path: &[u8], limit: u64) -> Result<Option<EntryCapture>> {
        let (parents, leaf) = checked_split(path)?;
        let Some(parent) = traverse_parents_ro(self.fd_for(path), path, &parents, false)? else {
            return Ok(None);
        };
        let name = OsStr::from_bytes(leaf);
        let stat = match statat(parent.as_fd(), name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => return Err(io::Error::from(error).into()),
        };
        let file_type = FileType::from_raw_mode(stat.st_mode);
        if file_type.is_symlink() {
            let target = readlinkat(parent.as_fd(), name, Vec::new()).map_err(io::Error::from)?;
            if target.as_bytes().len() > MAX_SYMLINK_TARGET_BYTES {
                return Err(Error::UnsupportedRepository(format!(
                    "symlink {:?} has a target too long to capture",
                    BString::from(path)
                )));
            }
            return Ok(Some(EntryCapture::Symlink(target.into_bytes())));
        }
        if !file_type.is_file() {
            return Err(Error::UnsupportedRepository(
                "special files and directories cannot be captured as files".to_owned(),
            ));
        }
        let file = match openat(
            parent.as_fd(),
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(file) => File::from(file),
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => return Err(io::Error::from(error).into()),
        };
        let descriptor_stat = fstat(file.as_fd()).map_err(io::Error::from)?;
        if !FileType::from_raw_mode(descriptor_stat.st_mode).is_file() {
            return Err(Error::UnsupportedRepository(
                "special files and directories cannot be captured as files".to_owned(),
            ));
        }
        let metadata = file.metadata()?;
        let size = metadata.len();
        if size > limit {
            return Err(capture_size_error(path, size, limit));
        }
        Ok(Some(EntryCapture::Regular(RegularStamp {
            kind: if descriptor_stat.st_mode & 0o111 == 0 {
                FileKind::Regular
            } else {
                FileKind::Executable
            },
            stat: FileStat::from_metadata(&metadata),
        })))
    }

    /// Read a regular entry's stat identity without reading or following its content.
    pub(crate) fn stat_regular(&self, path: &[u8]) -> Result<Option<FileStat>> {
        let (parents, leaf) = checked_split(path)?;
        let Some(parent) = traverse_parents_ro(self.fd.as_fd(), path, &parents, false)? else {
            return Ok(None);
        };
        let file = match openat(
            parent.as_fd(),
            OsStr::from_bytes(leaf),
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(file) => File::from(file),
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => return Err(io::Error::from(error).into()),
        };
        let descriptor_stat = fstat(file.as_fd()).map_err(io::Error::from)?;
        if !FileType::from_raw_mode(descriptor_stat.st_mode).is_file() {
            return Ok(None);
        }
        Ok(Some(FileStat::from_metadata(&file.metadata()?)))
    }

    /// Stream-hash a regular entry previously classified in `stamp`.
    pub(crate) fn hash_regular(
        &self,
        path: &[u8],
        stamp: &RegularStamp,
        limit: u64,
    ) -> Result<ContentId> {
        let file = self.open_stamped(path, stamp, limit)?;
        CAPTURE_READ_COUNT.with(|count| count.set(count.get() + 1));
        let mut hasher = Sha256::new();
        let mut chunk = [0_u8; READ_CHUNK_BYTES];
        let mut read_bytes = 0_u64;
        while read_bytes < stamp.stat.size {
            let want = usize::try_from((stamp.stat.size - read_bytes).min(chunk.len() as u64))
                .unwrap_or(chunk.len());
            let read_now = read(file.as_fd(), &mut chunk[..want]).map_err(io::Error::from)?;
            if read_now == 0 {
                break;
            }
            hasher.update(&chunk[..read_now]);
            read_bytes += read_now as u64;
        }
        check_unchanged(path, &file, stamp)?;
        let digest = hasher.finalize();
        let mut bytes = [0_u8; 32];
        bytes.copy_from_slice(&digest);
        Ok(ContentId::from_digest(bytes))
    }

    /// Stream a regular entry directly into the CAS, enforcing `limit` as it reads.
    pub(crate) fn capture_regular_into_cas(
        &self,
        path: &[u8],
        stamp: &RegularStamp,
        limit: u64,
        store: &RecoveryStore,
    ) -> Result<ContentId> {
        let file = self.open_stamped(path, stamp, limit)?;
        CAPTURE_READ_COUNT.with(|count| count.set(count.get() + 1));
        let id =
            store.put_content_from_reader(&file, usize::try_from(limit).unwrap_or(usize::MAX))?;
        check_unchanged(path, &file, stamp)?;
        Ok(id)
    }

    /// Hash one entry without retaining its content in memory.
    pub(crate) fn hash_entry(
        &self,
        path: &[u8],
        limit: u64,
    ) -> Result<Option<(FileKind, ContentId)>> {
        match self.classify_entry(path, limit)? {
            None => Ok(None),
            Some(EntryCapture::Symlink(target)) => {
                Ok(Some((FileKind::Symlink, ContentId::for_bytes(&target))))
            }
            Some(EntryCapture::Regular(stamp)) => {
                let id = self.hash_regular(path, &stamp, limit)?;
                Ok(Some((stamp.kind, id)))
            }
        }
    }

    /// Reopen a regular file and verify it still matches its capture stamp.
    fn open_stamped(&self, path: &[u8], stamp: &RegularStamp, limit: u64) -> Result<File> {
        let (parents, leaf) = checked_split(path)?;
        let Some(parent) = traverse_parents_ro(self.fd_for(path), path, &parents, false)? else {
            return Err(changed_error(path));
        };
        let file = match openat(
            parent.as_fd(),
            OsStr::from_bytes(leaf),
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(file) => File::from(file),
            Err(Errno::NOENT) => return Err(changed_error(path)),
            Err(error) => return Err(io::Error::from(error).into()),
        };
        let descriptor_stat = fstat(file.as_fd()).map_err(io::Error::from)?;
        if !FileType::from_raw_mode(descriptor_stat.st_mode).is_file() {
            return Err(changed_error(path));
        }
        if FileStat::from_metadata(&file.metadata()?) != stamp.stat {
            return Err(changed_error(path));
        }
        let metadata = file.metadata()?;
        if metadata.len() > limit {
            return Err(capture_size_error(path, metadata.len(), limit));
        }
        Ok(file)
    }

    /// Atomically write a regular or executable entry whose bytes are produced by `fill`.
    ///
    /// The staged temporary file is renamed into place only after `fill` succeeds and the
    /// file is synced, so a failed producer never leaves a published worktree entry.
    pub(crate) fn write_regular_with(
        &self,
        path: &[u8],
        executable: bool,
        explicit_mode: Option<Mode>,
        temp_name: &str,
        fill: impl FnOnce(&mut File) -> Result<()>,
    ) -> Result<()> {
        if is_unsafe_component(temp_name.as_bytes()) || temp_name.contains('/') {
            return Err(unsafe_path_error(temp_name.as_bytes()));
        }
        let (parent, leaf) = self.open_parent_dir(path, true)?;
        let leaf_os = OsStr::from_bytes(&leaf);
        if let Ok(stat) = statat(parent.as_fd(), leaf_os, AtFlags::SYMLINK_NOFOLLOW)
            && FileType::from_raw_mode(stat.st_mode).is_dir()
        {
            return Err(Error::UnsupportedRepository(format!(
                "cannot replace directory {:?} with a file",
                BString::from(path)
            )));
        }
        let temp_os = OsStr::new(temp_name);
        let _ = unlinkat(parent.as_fd(), temp_os, AtFlags::empty());
        let mut guard = TempEntryGuard {
            parent: parent.as_fd(),
            name: temp_os,
            active: false,
        };
        let mode = explicit_mode.unwrap_or_else(|| {
            if executable {
                Mode::RWXU | Mode::RGRP | Mode::XGRP | Mode::ROTH | Mode::XOTH
            } else {
                Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::ROTH
            }
        });
        let fd = openat(
            parent.as_fd(),
            temp_os,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            mode,
        )
        .map_err(io::Error::from)?;
        guard.active = true;
        let staged_file = File::from(fd);
        if explicit_mode.is_some() {
            // `openat` mode is masked by the umask; a move must preserve the exact bits.
            fchmod(&staged_file, mode).map_err(io::Error::from)?;
        }
        let mut staged_file = staged_file;
        fill(&mut staged_file)?;
        staged_file.sync_all()?;
        drop(staged_file);
        renameat(parent.as_fd(), temp_os, parent.as_fd(), leaf_os).map_err(io::Error::from)?;
        guard.active = false;
        fsync(parent.as_fd()).map_err(io::Error::from)?;
        Ok(())
    }

    /// Replace a directory's permission bits with exact `mode` bits (not umask-masked).
    pub(crate) fn set_dir_mode(&self, path: &[u8], mode: u32) -> Result<()> {
        let (parents, leaf) = checked_split(path)?;
        let Some(parent) = traverse_parents_ro(self.fd_for(path), path, &parents, false)? else {
            return Ok(());
        };
        let directory = openat(
            parent.as_fd(),
            OsStr::from_bytes(leaf),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?;
        fchmod(&directory, Mode::from_bits_truncate(mode & 0o7777)).map_err(io::Error::from)?;
        Ok(())
    }

    /// Read a regular file entry (refusing symlinks and directories) relative to the root.
    pub(crate) fn read_file_raw(&self, path: &[u8], limit: u64) -> Result<Option<Vec<u8>>> {
        let Some(entry) = self.read_entry(path, limit)? else {
            return Ok(None);
        };
        if entry.kind == FileKind::Symlink {
            return Err(Error::UnsupportedRepository(format!(
                "path {:?} must not be a symlink",
                BString::from(path)
            )));
        }
        Ok(Some(entry.bytes))
    }

    /// Inspect `path` without following a final symlink or any symlinked parent.
    pub(crate) fn entry_kind(&self, path: &[u8]) -> Result<Option<PathEntryKind>> {
        let (parents, leaf) = checked_split(path)?;
        let Some(parent) = traverse_parents_ro(self.fd_for(path), path, &parents, false)? else {
            return Ok(None);
        };
        let stat = match statat(
            parent.as_fd(),
            OsStr::from_bytes(leaf),
            AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => return Err(io::Error::from(error).into()),
        };
        Ok(Some(entry_kind_from_mode(stat.st_mode)))
    }

    /// Inspect the permission bits of `path` without following a final symlink.
    pub(crate) fn entry_permissions(&self, path: &[u8]) -> Result<Option<u32>> {
        let (parents, leaf) = checked_split(path)?;
        let Some(parent) = traverse_parents_ro(self.fd_for(path), path, &parents, false)? else {
            return Ok(None);
        };
        match statat(
            parent.as_fd(),
            OsStr::from_bytes(leaf),
            AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Ok(stat) => Ok(Some(stat.st_mode & 0o7777)),
            Err(Errno::NOENT) => Ok(None),
            Err(error) => Err(io::Error::from(error).into()),
        }
    }

    /// Inspect `(st_dev, st_ino)` for `path` without following symlinks, refusing non-regular files.
    pub(crate) fn stat_regular_dev_ino(&self, path: &[u8]) -> Result<Option<(u64, u64)>> {
        let (parents, leaf) = checked_split(path)?;
        let Some(parent) = traverse_parents_ro(self.fd_for(path), path, &parents, false)? else {
            return Ok(None);
        };
        let stat = match statat(
            parent.as_fd(),
            OsStr::from_bytes(leaf),
            AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => return Err(io::Error::from(error).into()),
        };
        if !FileType::from_raw_mode(stat.st_mode).is_file() {
            return Err(Error::CorruptRecovery(format!(
                "lock entry {:?} is not a regular file",
                BString::from(path)
            )));
        }
        Ok(Some((stat.st_dev, stat.st_ino)))
    }

    /// Open the validated parent directory for `path` with `O_RDONLY` (creating parents if requested).
    pub(crate) fn open_parent_dir(
        &self,
        path: &[u8],
        create_missing: bool,
    ) -> Result<(OwnedFd, Vec<u8>)> {
        let (parents, leaf) = checked_split(path)?;
        let parent = traverse_parents_rw(self.fd_for(path), path, &parents, create_missing)?
            .ok_or_else(|| {
                Error::Io(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("missing parent directory for {:?}", BString::from(path)),
                ))
            })?;
        Ok((parent, leaf.to_vec()))
    }

    /// Ensure `path` exists as a real directory without following symlinks.
    pub(crate) fn ensure_dir(&self, path: &[u8]) -> Result<()> {
        self.ensure_dir_with_mode(path, DEFAULT_DIR_MODE)
    }

    /// Ensure `path` exists as a real directory, creating missing components with `mode`
    /// (masked by the process umask).
    pub(crate) fn ensure_dir_with_mode(&self, path: &[u8], mode: Mode) -> Result<()> {
        let (parents, leaf) = checked_split(path)?;
        let mut components = parents;
        components.push(leaf);
        let mut current = open_dot_rw(self.fd_for(path))?;
        for component in components {
            current = open_or_create_dir(current.as_fd(), path, component, true, mode)?
                .expect("create_missing=true either succeeds or returns Err");
        }
        Ok(())
    }

    /// Remove an empty directory at `path` if it exists; absent paths succeed idempotently.
    pub(crate) fn remove_empty_dir(&self, path: &[u8]) -> Result<()> {
        let (parents, leaf) = checked_split(path)?;
        let Some(parent) = traverse_parents_rw(self.fd_for(path), path, &parents, false)? else {
            return Ok(());
        };
        let leaf_os = OsStr::from_bytes(leaf);
        match statat(parent.as_fd(), leaf_os, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if FileType::from_raw_mode(stat.st_mode).is_dir() => {}
            Ok(_) => {
                return Err(Error::UnsupportedRepository(format!(
                    "expected directory at {:?}, found non-directory",
                    BString::from(path)
                )));
            }
            Err(Errno::NOENT) => return Ok(()),
            Err(error) => return Err(io::Error::from(error).into()),
        }
        match unlinkat(parent.as_fd(), leaf_os, AtFlags::REMOVEDIR) {
            Ok(()) => {}
            Err(Errno::NOENT) => return Ok(()),
            Err(error) => return Err(io::Error::from(error).into()),
        }
        fsync(parent.as_fd()).map_err(io::Error::from)?;
        Ok(())
    }

    /// Atomically write or replace a regular file, executable, or symlink at `path`.
    pub(crate) fn write_entry_atomic(
        &self,
        path: &[u8],
        kind: FileKind,
        bytes: &[u8],
        temp_name: &str,
    ) -> Result<()> {
        if is_unsafe_component(temp_name.as_bytes()) || temp_name.contains('/') {
            return Err(unsafe_path_error(temp_name.as_bytes()));
        }
        if kind == FileKind::Symlink && bytes.len() > MAX_SYMLINK_TARGET_BYTES {
            return Err(Error::UnsupportedRepository(format!(
                "symlink {:?} has a target too long to write",
                BString::from(path)
            )));
        }
        let (parent, leaf) = self.open_parent_dir(path, true)?;
        let leaf_os = OsStr::from_bytes(&leaf);
        if let Ok(stat) = statat(parent.as_fd(), leaf_os, AtFlags::SYMLINK_NOFOLLOW)
            && FileType::from_raw_mode(stat.st_mode).is_dir()
        {
            return Err(Error::UnsupportedRepository(format!(
                "cannot replace directory {:?} with a file or symlink",
                BString::from(path)
            )));
        }
        let temp_os = OsStr::new(temp_name);
        let _ = unlinkat(parent.as_fd(), temp_os, AtFlags::empty());
        let mut guard = TempEntryGuard {
            parent: parent.as_fd(),
            name: temp_os,
            active: false,
        };
        match kind {
            FileKind::Regular | FileKind::Executable => {
                let mode = if kind == FileKind::Executable {
                    Mode::RWXU | Mode::RGRP | Mode::XGRP | Mode::ROTH | Mode::XOTH
                } else {
                    Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::ROTH
                };
                let fd = openat(
                    parent.as_fd(),
                    temp_os,
                    OFlags::WRONLY
                        | OFlags::CREATE
                        | OFlags::EXCL
                        | OFlags::NOFOLLOW
                        | OFlags::CLOEXEC,
                    mode,
                )
                .map_err(io::Error::from)?;
                guard.active = true;
                let mut file = File::from(fd);
                file.write_all(bytes)?;
                file.sync_all()?;
                drop(file);
            }
            FileKind::Symlink => {
                symlinkat(OsStr::from_bytes(bytes), parent.as_fd(), temp_os)
                    .map_err(io::Error::from)?;
                guard.active = true;
            }
        }
        renameat(parent.as_fd(), temp_os, parent.as_fd(), leaf_os).map_err(io::Error::from)?;
        guard.active = false;
        fsync(parent.as_fd()).map_err(io::Error::from)?;
        Ok(())
    }

    /// Atomically create or replace a regular file with mode `0o666` masked by the process umask.
    ///
    /// Initialization uses this for Git metadata files whose permissions must honor the umask,
    /// unlike worktree restoration which preserves exact captured modes.
    pub(crate) fn write_new_file_atomic(
        &self,
        path: &[u8],
        bytes: &[u8],
        temp_name: &str,
    ) -> Result<()> {
        if is_unsafe_component(temp_name.as_bytes()) || temp_name.contains('/') {
            return Err(unsafe_path_error(temp_name.as_bytes()));
        }
        let (parent, leaf) = self.open_parent_dir(path, true)?;
        let leaf_os = OsStr::from_bytes(&leaf);
        if let Ok(stat) = statat(parent.as_fd(), leaf_os, AtFlags::SYMLINK_NOFOLLOW)
            && FileType::from_raw_mode(stat.st_mode).is_dir()
        {
            return Err(Error::UnsupportedRepository(format!(
                "cannot replace directory {:?} with a file",
                BString::from(path)
            )));
        }
        let temp_os = OsStr::new(temp_name);
        let _ = unlinkat(parent.as_fd(), temp_os, AtFlags::empty());
        let mut guard = TempEntryGuard {
            parent: parent.as_fd(),
            name: temp_os,
            active: false,
        };
        let fd = openat(
            parent.as_fd(),
            temp_os,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR | Mode::RGRP | Mode::WGRP | Mode::ROTH | Mode::WOTH,
        )
        .map_err(io::Error::from)?;
        guard.active = true;
        let mut file = File::from(fd);
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        renameat(parent.as_fd(), temp_os, parent.as_fd(), leaf_os).map_err(io::Error::from)?;
        guard.active = false;
        fsync(parent.as_fd()).map_err(io::Error::from)?;
        Ok(())
    }

    /// Remove a regular file or symlink at `path`; absent paths succeed idempotently.
    pub(crate) fn remove_entry(&self, path: &[u8]) -> Result<()> {
        let (parents, leaf) = checked_split(path)?;
        let Some(parent) = traverse_parents_rw(self.fd_for(path), path, &parents, false)? else {
            return Ok(());
        };
        let leaf_os = OsStr::from_bytes(leaf);
        match statat(parent.as_fd(), leaf_os, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if FileType::from_raw_mode(stat.st_mode).is_dir() => {
                return Err(Error::UnsupportedRepository(format!(
                    "cannot remove directory {:?} as a file entry",
                    BString::from(path)
                )));
            }
            Ok(_) => {}
            Err(Errno::NOENT) => return Ok(()),
            Err(error) => return Err(io::Error::from(error).into()),
        }
        match unlinkat(parent.as_fd(), leaf_os, AtFlags::empty()) {
            Ok(()) => {}
            Err(Errno::NOENT) => return Ok(()),
            Err(error) => return Err(io::Error::from(error).into()),
        }
        fsync(parent.as_fd()).map_err(io::Error::from)?;
        Ok(())
    }

    /// Recursively remove a directory tree without following symlinks.
    ///
    /// The tree root must itself be a real directory. Every descent uses a no-follow directory
    /// descriptor, and symlink entries are unlinked rather than traversed.
    pub(crate) fn remove_tree_no_follow(&self, path: &[u8]) -> Result<()> {
        let (parents, leaf) = checked_split(path)?;
        let Some(parent) = traverse_parents_rw(self.fd_for(path), path, &parents, false)? else {
            return Ok(());
        };
        let leaf_os = OsStr::from_bytes(leaf);
        let stat = match statat(parent.as_fd(), leaf_os, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => return Ok(()),
            Err(error) => return Err(io::Error::from(error).into()),
        };
        if !FileType::from_raw_mode(stat.st_mode).is_dir() {
            return Err(Error::UnsupportedRepository(format!(
                "refusing to remove {:?}: it is not a directory",
                BString::from(path)
            )));
        }
        let directory = openat(
            parent.as_fd(),
            leaf_os,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?;
        remove_dir_entries_no_follow(directory.as_fd())?;
        unlinkat(parent.as_fd(), leaf_os, AtFlags::REMOVEDIR).map_err(io::Error::from)?;
        fsync(parent.as_fd()).map_err(io::Error::from)?;
        Ok(())
    }

    /// Remove a stray temporary sibling `temp_name` in `path`'s parent directory if present.
    pub(crate) fn cleanup_temp(&self, path: &[u8], temp_name: &str) -> Result<()> {
        if is_unsafe_component(temp_name.as_bytes()) || temp_name.contains('/') {
            return Err(unsafe_path_error(temp_name.as_bytes()));
        }
        let (parents, _) = checked_split(path)?;
        let Some(parent) = traverse_parents_rw(self.fd_for(path), path, &parents, false)? else {
            return Ok(());
        };
        match unlinkat(parent.as_fd(), OsStr::new(temp_name), AtFlags::empty()) {
            Ok(()) => {
                fsync(parent.as_fd()).map_err(io::Error::from)?;
            }
            Err(Errno::NOENT) => {}
            Err(error) => return Err(io::Error::from(error).into()),
        }
        Ok(())
    }

    /// List direct children of directory `path` (or the root when `path` is empty) without following symlinks.
    pub(crate) fn list_dir_entries(&self, path: &[u8]) -> Result<Vec<(BString, PathEntryKind)>> {
        let dir_fd = if path.is_empty() || path == b"." {
            open_dot_rw(self.fd_for(path))?
        } else {
            let (parents, leaf) = checked_split(path)?;
            let Some(parent) = traverse_parents_rw(self.fd_for(path), path, &parents, false)?
            else {
                return Ok(Vec::new());
            };
            let Some(dir_fd) =
                open_or_create_dir(parent.as_fd(), path, leaf, false, DEFAULT_DIR_MODE)?
            else {
                return Ok(Vec::new());
            };
            dir_fd
        };
        let mut dir = Dir::read_from(dir_fd.as_fd()).map_err(io::Error::from)?;
        let mut entries = Vec::new();
        while let Some(entry) = dir.read() {
            let entry = entry.map_err(io::Error::from)?;
            let name_c = entry.file_name();
            let name = name_c.to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            let stat = statat(dir_fd.as_fd(), name_c, AtFlags::SYMLINK_NOFOLLOW)
                .map_err(io::Error::from)?;
            entries.push((BString::from(name), entry_kind_from_mode(stat.st_mode)));
        }
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        Ok(entries)
    }
}

fn check_unchanged(path: &[u8], file: &File, stamp: &RegularStamp) -> Result<()> {
    let descriptor_stat = fstat(file.as_fd()).map_err(io::Error::from)?;
    if !FileType::from_raw_mode(descriptor_stat.st_mode).is_file()
        || FileStat::from_metadata(&file.metadata()?) != stamp.stat
    {
        return Err(changed_error(path));
    }
    Ok(())
}

fn changed_error(path: &[u8]) -> Error {
    Error::Io(io::Error::new(
        io::ErrorKind::UnexpectedEof,
        format!(
            "eligible file {:?} changed while being captured",
            BString::from(path)
        ),
    ))
}

fn capture_size_error(path: &[u8], size: u64, limit: u64) -> Error {
    Error::UnsupportedRepository(format!(
        "eligible file {:?} is {size} bytes, over the {limit} byte safety limit",
        BString::from(path)
    ))
}

fn entry_kind_from_mode(st_mode: u32) -> PathEntryKind {
    let file_type = FileType::from_raw_mode(st_mode);
    if file_type.is_symlink() {
        PathEntryKind::Symlink
    } else if file_type.is_dir() {
        PathEntryKind::Directory
    } else if file_type.is_file() {
        if st_mode & 0o111 == 0 {
            PathEntryKind::Regular
        } else {
            PathEntryKind::Executable
        }
    } else {
        PathEntryKind::Other
    }
}

struct TempEntryGuard<'a> {
    parent: BorrowedFd<'a>,
    name: &'a OsStr,
    active: bool,
}

impl Drop for TempEntryGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = unlinkat(self.parent, self.name, AtFlags::empty());
        }
    }
}

fn remove_dir_entries_no_follow(directory: BorrowedFd<'_>) -> Result<()> {
    let mut reader = Dir::read_from(directory).map_err(io::Error::from)?;
    let mut names = Vec::new();
    while let Some(entry) = reader.read() {
        let entry = entry.map_err(io::Error::from)?;
        let name = entry.file_name().to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        names.push(name.to_vec());
    }
    drop(reader);
    for name in names {
        let name = OsStr::from_bytes(&name);
        let stat = match statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => continue,
            Err(error) => return Err(io::Error::from(error).into()),
        };
        if FileType::from_raw_mode(stat.st_mode).is_dir() {
            let child = openat(
                directory,
                name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(io::Error::from)?;
            remove_dir_entries_no_follow(child.as_fd())?;
            unlinkat(directory, name, AtFlags::REMOVEDIR).map_err(io::Error::from)?;
        } else {
            unlinkat(directory, name, AtFlags::empty()).map_err(io::Error::from)?;
        }
    }
    fsync(directory).map_err(io::Error::from)?;
    Ok(())
}

fn open_dot_rw(root: BorrowedFd<'_>) -> Result<OwnedFd> {
    openat(
        root,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| Error::Io(io::Error::from(error)))
}

fn open_or_create_dir(
    parent: BorrowedFd<'_>,
    full_path: &[u8],
    component: &[u8],
    create_missing: bool,
    mode: Mode,
) -> Result<Option<OwnedFd>> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let name = OsStr::from_bytes(component);
    match openat(parent, name, flags, Mode::empty()) {
        Ok(dir) => Ok(Some(dir)),
        Err(Errno::NOENT) if create_missing => {
            match mkdirat(parent, name, mode) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(error) => return Err(io::Error::from(error).into()),
            }
            fsync(parent).map_err(io::Error::from)?;
            openat(parent, name, flags, Mode::empty())
                .map(Some)
                .map_err(|error| Error::Io(io::Error::from(error)))
        }
        Err(Errno::NOENT) => Ok(None),
        Err(Errno::LOOP) => Err(Error::UnsupportedRepository(format!(
            "worktree path {:?} crosses a symlink",
            BString::from(full_path)
        ))),
        Err(Errno::NOTDIR) => match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if FileType::from_raw_mode(stat.st_mode).is_symlink() => {
                Err(Error::UnsupportedRepository(format!(
                    "worktree path {:?} crosses a symlink",
                    BString::from(full_path)
                )))
            }
            Ok(_) => Err(Error::UnsupportedRepository(format!(
                "path {:?} has a non-directory parent",
                BString::from(full_path)
            ))),
            Err(error) => Err(io::Error::from(error).into()),
        },
        Err(error) => Err(io::Error::from(error).into()),
    }
}

fn traverse_parents_ro(
    root: BorrowedFd<'_>,
    full_path: &[u8],
    parents: &[&[u8]],
    create_missing: bool,
) -> Result<Option<OwnedFd>> {
    if parents.is_empty() {
        return openat(root, ".", directory_flags(true), Mode::empty())
            .map(Some)
            .map_err(|error| Error::Io(io::Error::from(error)));
    }
    if create_missing {
        return traverse_parents_rw(root, full_path, parents, true);
    }
    let mut current = openat(root, ".", directory_flags(true), Mode::empty())
        .map_err(|error| Error::Io(io::Error::from(error)))?;
    for component in parents {
        let name = OsStr::from_bytes(component);
        match openat(current.as_fd(), name, directory_flags(false), Mode::empty()) {
            Ok(next) => current = next,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::LOOP) => {
                return Err(Error::UnsupportedRepository(format!(
                    "worktree path {:?} crosses a symlink",
                    BString::from(full_path)
                )));
            }
            Err(Errno::NOTDIR) => match statat(current.as_fd(), name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) if FileType::from_raw_mode(stat.st_mode).is_symlink() => {
                    return Err(Error::UnsupportedRepository(format!(
                        "worktree path {:?} crosses a symlink",
                        BString::from(full_path)
                    )));
                }
                Ok(_) => return Err(Error::Io(io::Error::from(Errno::NOTDIR))),
                Err(error) => return Err(io::Error::from(error).into()),
            },
            Err(error) => return Err(io::Error::from(error).into()),
        }
    }
    Ok(Some(current))
}

fn traverse_parents_rw(
    root: BorrowedFd<'_>,
    full_path: &[u8],
    parents: &[&[u8]],
    create_missing: bool,
) -> Result<Option<OwnedFd>> {
    let Some((last, prefix)) = parents.split_last() else {
        return open_dot_rw(root).map(Some);
    };
    let current = if create_missing {
        let mut dir = open_dot_rw(root)?;
        for component in prefix {
            dir = open_or_create_dir(dir.as_fd(), full_path, component, true, DEFAULT_DIR_MODE)?
                .expect("create_missing=true returns Some or Err");
        }
        dir
    } else {
        let Some(dir) = traverse_parents_ro(root, full_path, prefix, false)? else {
            return Ok(None);
        };
        dir
    };
    open_or_create_dir(
        current.as_fd(),
        full_path,
        last,
        create_missing,
        DEFAULT_DIR_MODE,
    )
}

/// Walk `parents` without following symlinks, then read the leaf entry.
fn read_at(
    directory: BorrowedFd<'_>,
    path: &[u8],
    parents: &[&[u8]],
    leaf: &[u8],
    limit: u64,
) -> Result<Option<CapturedEntry>> {
    let Some((component, rest)) = parents.split_first() else {
        return read_leaf_at(directory, path, leaf, limit);
    };
    let child = openat(
        directory,
        OsStr::from_bytes(component),
        directory_flags(false),
        Mode::empty(),
    );
    match child {
        Ok(child) => read_at(child.as_fd(), path, rest, leaf, limit),
        Err(Errno::NOENT) => Ok(None),
        Err(Errno::LOOP) => Err(Error::UnsupportedRepository(format!(
            "worktree path {:?} crosses a symlink",
            BString::from(path)
        ))),
        // Linux reports ENOTDIR when a directory-opened component is a symlink (with
        // O_NOFOLLOW) or a regular file; a no-follow stat decides which one it is.
        Err(Errno::NOTDIR) => match statat(
            directory,
            OsStr::from_bytes(component),
            AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Ok(stat) if FileType::from_raw_mode(stat.st_mode).is_symlink() => {
                Err(Error::UnsupportedRepository(format!(
                    "worktree path {:?} crosses a symlink",
                    BString::from(path)
                )))
            }
            // A regular ancestor cannot contain the path, but unlike a symlinked parent
            // it is no capture-fidelity hazard: the original ENOTDIR access error is
            // kept deliberately rather than recasting the path as absent.
            Ok(_) => Err(Error::Io(io::Error::from(Errno::NOTDIR))),
            Err(error) => Err(Error::Io(io::Error::from(error))),
        },
        Err(error) => Err(Error::Io(io::Error::from(error))),
    }
}

/// Read the leaf entry relative to its open parent directory.
fn read_leaf_at(
    directory: BorrowedFd<'_>,
    path: &[u8],
    leaf: &[u8],
    limit: u64,
) -> Result<Option<CapturedEntry>> {
    let name = OsStr::from_bytes(leaf);
    let stat = match statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(Errno::NOENT) => return Ok(None),
        Err(error) => return Err(Error::Io(io::Error::from(error))),
    };
    let file_type = FileType::from_raw_mode(stat.st_mode);
    if file_type.is_symlink() {
        let target = readlinkat(directory, name, Vec::new()).map_err(io::Error::from)?;
        return Ok(Some(CapturedEntry {
            kind: FileKind::Symlink,
            bytes: target.into_bytes(),
        }));
    }
    if !file_type.is_file() {
        return Err(Error::UnsupportedRepository(
            "special files and directories cannot be captured as files".to_owned(),
        ));
    }
    let file = openat(
        directory,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    );
    let file = match file {
        Ok(file) => file,
        Err(Errno::NOENT) => return Ok(None),
        Err(error) => return Err(Error::Io(io::Error::from(error))),
    };
    // Only regular files are ever opened, and O_NONBLOCK keeps even a raced-in FIFO from
    // blocking; the descriptor's own metadata decides what is actually being read.
    let stat = fstat(file.as_fd()).map_err(io::Error::from)?;
    if !FileType::from_raw_mode(stat.st_mode).is_file() {
        return Err(Error::UnsupportedRepository(
            "special files and directories cannot be captured as files".to_owned(),
        ));
    }
    let size = u64::try_from(stat.st_size).unwrap_or(u64::MAX);
    if size > limit {
        return Err(Error::UnsupportedRepository(format!(
            "eligible file {:?} is {size} bytes, over the {limit} byte safety limit",
            BString::from(path)
        )));
    }
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(usize::try_from(size).unwrap_or(0))
        .map_err(|_| Error::Io(io::Error::other("cannot reserve the capture buffer")))?;
    let mut chunk = [0_u8; READ_CHUNK_BYTES];
    let mut read_bytes = 0_u64;
    while read_bytes < size {
        let want =
            usize::try_from((size - read_bytes).min(chunk.len() as u64)).unwrap_or(chunk.len());
        let read_now = read(file.as_fd(), &mut chunk[..want]).map_err(io::Error::from)?;
        if read_now == 0 {
            break;
        }
        read_bytes += read_now as u64;
        bytes.extend_from_slice(&chunk[..read_now]);
    }
    // Refuse size drift in either direction instead of persisting a truncated prefix:
    // a short read means the file shrank mid-capture, and a size that grew afterwards
    // means the bytes read are no longer the whole file.
    let final_stat = fstat(file.as_fd()).map_err(io::Error::from)?;
    if read_bytes != size || u64::try_from(final_stat.st_size).unwrap_or(u64::MAX) != size {
        return Err(Error::Io(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!(
                "eligible file {:?} changed size while being captured",
                BString::from(path)
            ),
        )));
    }
    let kind = if stat.st_mode & 0o111 == 0 {
        FileKind::Regular
    } else {
        FileKind::Executable
    };
    Ok(Some(CapturedEntry { kind, bytes }))
}

/// Split a worktree-relative byte path into validated parent components and its leaf name.
pub(crate) fn checked_split(path: &[u8]) -> Result<(Vec<&[u8]>, &[u8])> {
    let mut components: Vec<&[u8]> = path.split(|byte| *byte == b'/').collect();
    // Splitting any slice yields at least one component, so the `None` arm below is
    // unreachable; it only exists to keep this function total without panicking.
    let Some(leaf) = components.pop() else {
        return Err(unsafe_path_error(path));
    };
    if is_unsafe_component(leaf) || components.iter().copied().any(is_unsafe_component) {
        return Err(unsafe_path_error(path));
    }
    Ok((components, leaf))
}

/// One path component is unusable when empty, relative, or reserved Git metadata.
fn is_unsafe_component(component: &[u8]) -> bool {
    component.is_empty() || component == b"." || component == b".." || component == b".git"
}

/// The refusal used for any path that is not a plain worktree-relative byte path.
fn unsafe_path_error(path: &[u8]) -> Error {
    Error::UnsupportedRepository(format!("unsafe worktree path {:?}", BString::from(path)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread::sleep;
    use std::time::Duration;

    #[test]
    fn regular_file_stamp_refuses_content_changed_after_classify() {
        let dir = tempfile::tempdir().unwrap();
        let root = CheckedRoot::open(dir.path()).unwrap();
        let path = b"file.bin";
        let initial = vec![b'a'; 4096];
        std::fs::write(dir.path().join("file.bin"), &initial).unwrap();
        let stamp = match root.classify_entry(path, 1024 * 1024).unwrap().unwrap() {
            EntryCapture::Regular(stamp) => stamp,
            EntryCapture::Symlink(_) => panic!("expected a regular file"),
        };
        assert_eq!(
            root.hash_regular(path, &stamp, 1024 * 1024).unwrap(),
            ContentId::for_bytes(&initial)
        );

        sleep(Duration::from_millis(10));
        let changed = vec![b'b'; 4096];
        std::fs::write(dir.path().join("file.bin"), &changed).unwrap();
        assert!(
            root.hash_regular(path, &stamp, 1024 * 1024).is_err(),
            "a file changed after classification must be refused"
        );
    }

    #[test]
    fn classify_entry_enforces_the_capture_limit() {
        let dir = tempfile::tempdir().unwrap();
        let root = CheckedRoot::open(dir.path()).unwrap();
        std::fs::write(dir.path().join("file.bin"), vec![b'x'; 4096]).unwrap();
        assert!(root.classify_entry(b"file.bin", 1024).is_err());
    }
}
