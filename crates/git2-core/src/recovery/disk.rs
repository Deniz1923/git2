//! Owner-private, descriptor-relative storage for recovery records.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsFd, BorrowedFd};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rustix::fs::{
    AtFlags, Dir, FileType, Mode, OFlags, Stat, fstat, linkat, mkdirat, open, openat, renameat,
    statat, unlinkat,
};
use rustix::io::Errno;
use rustix::process::geteuid;

use crate::{Error, Result};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const FILE_FLAGS: OFlags = OFlags::NOFOLLOW
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);
const DIR_MODE: Mode = Mode::RUSR.union(Mode::WUSR).union(Mode::XUSR);
const FILE_MODE: Mode = Mode::RUSR.union(Mode::WUSR);

#[derive(Debug, Clone)]
pub(crate) struct Directory(Arc<File>);

impl Directory {
    pub(super) fn open_git_dir(path: &Path) -> Result<Self> {
        Ok(Self(Arc::new(File::from(io_result(open(
            path,
            DIR_FLAGS,
            Mode::empty(),
        ))?))))
    }

    pub(crate) fn open_child(&self, name: &str, strict: bool) -> Result<Self> {
        let fd = io_result(openat(&*self.0, name, DIR_FLAGS, Mode::empty()))?;
        let file = File::from(fd);
        check_permissions(&io_result(fstat(&file))?, strict, name)?;
        Ok(Self(Arc::new(file)))
    }

    pub(super) fn require_private(&self) -> Result<()> {
        check_permissions(&io_result(fstat(&*self.0))?, true, "git2")
    }

    pub(crate) fn create_child(&self, name: &str, exclusive: bool) -> Result<Self> {
        let created = match mkdirat(&*self.0, name, DIR_MODE) {
            Ok(()) => true,
            Err(Errno::EXIST) if !exclusive => false,
            Err(error) => return Err(io::Error::from(error).into()),
        };
        let dir = self.open_child(name, true)?;
        if created {
            self.0.sync_all()?;
        }
        Ok(dir)
    }

    pub(crate) fn exists(&self, name: &str) -> Result<bool> {
        match statat(&*self.0, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => Ok(true),
            Err(Errno::NOENT) => Ok(false),
            Err(error) => Err(io::Error::from(error).into()),
        }
    }

    /// List this directory's entries in byte order without following symlinks.
    pub(crate) fn entries(&self) -> Result<Vec<(String, FileType)>> {
        let mut iterator = io_result(Dir::read_from(&*self.0))?;
        let mut names = Vec::new();
        while let Some(entry) = iterator.read() {
            let entry = io_result(entry)?;
            let name = entry.file_name().to_str().map_err(|_| {
                Error::CorruptRecovery("a recovery entry name is not UTF-8".to_owned())
            })?;
            if name == "." || name == ".." {
                continue;
            }
            names.push((name.to_owned(), entry.file_type()));
        }
        names.sort_by(|left, right| left.0.cmp(&right.0));
        Ok(names)
    }

    /// Return the on-disk byte size of a regular entry.
    pub(crate) fn file_size(&self, name: &str) -> Result<u64> {
        let stat = io_result(statat(&*self.0, name, AtFlags::SYMLINK_NOFOLLOW))?;
        check_regular(&stat, true, name)?;
        u64::try_from(stat.st_size).map_err(|_| {
            Error::CorruptRecovery(format!("recovery entry {name} has a negative size"))
        })
    }

    /// Remove an empty child directory, tolerating a concurrent deletion.
    pub(crate) fn remove_empty_child(&self, name: &str) -> Result<()> {
        match unlinkat(&*self.0, name, AtFlags::REMOVEDIR) {
            Ok(()) => {
                self.0.sync_all()?;
                Ok(())
            }
            Err(Errno::NOENT | Errno::NOTEMPTY) => Ok(()),
            Err(error) => Err(io::Error::from(error).into()),
        }
    }

    pub(crate) fn read(&self, name: &str, limit: usize) -> Result<Vec<u8>> {
        self.read_with_permissions(name, limit, true)
    }

    pub(super) fn read_with_permissions(
        &self,
        name: &str,
        limit: usize,
        strict: bool,
    ) -> Result<Vec<u8>> {
        let file = self.open_regular(name, OFlags::RDONLY, strict)?;
        let length = file.metadata()?.len();
        let limit = limit as u64;
        if length > limit {
            return Err(too_large(name, limit));
        }
        let mut bytes = Vec::new();
        file.take(limit + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit {
            return Err(too_large(name, limit));
        }
        Ok(bytes)
    }

    pub(super) fn open_lock(&self) -> Result<File> {
        self.open_named_lock("lock")
    }

    pub(super) fn open_named_lock(&self, name: &str) -> Result<File> {
        match self.create_file(name, OFlags::RDWR) {
            Ok(file) => {
                file.sync_all()?;
                self.0.sync_all()?;
                Ok(file)
            }
            Err(Error::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists => {
                self.open_regular(name, OFlags::RDWR, true)
            }
            Err(error) => Err(error),
        }
    }

    pub(crate) fn remove_if_exists(&self, name: &str) -> Result<()> {
        match unlinkat(&*self.0, name, AtFlags::empty()) {
            Ok(()) => {
                self.0.sync_all()?;
                Ok(())
            }
            Err(Errno::NOENT) => Ok(()),
            Err(error) => Err(io::Error::from(error).into()),
        }
    }

    pub(crate) fn create_stage_file(&self, name: &str, bytes: &[u8]) -> Result<(u64, u64)> {
        let _ = unlinkat(&*self.0, name, AtFlags::empty());
        let mut file = self.create_file(name, OFlags::WRONLY)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        let stat = io_result(fstat(&file))?;
        self.0.sync_all()?;
        Ok((stat.st_dev, stat.st_ino))
    }

    pub(crate) fn link_to(
        &self,
        name: &str,
        target_dir: BorrowedFd<'_>,
        target_name: &OsStr,
    ) -> Result<bool> {
        match linkat(&*self.0, name, target_dir, target_name, AtFlags::empty()) {
            Ok(()) => Ok(true),
            Err(Errno::EXIST) => Ok(false),
            Err(error) => Err(io::Error::from(error).into()),
        }
    }

    pub(crate) fn sync(&self) -> Result<()> {
        self.0.sync_all()?;
        Ok(())
    }

    /// Return a borrowed descriptor for this directory.
    pub(crate) fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }

    /// Open a named immutable record for bounded streaming reads.
    pub(crate) fn open_regular_read(&self, name: &str) -> Result<File> {
        self.open_regular(name, OFlags::RDONLY, true)
    }

    /// Create a unique, create-only temporary file in this directory for streaming writes.
    ///
    /// The returned guard removes the temporary file on drop unless it is explicitly
    /// published or removed.
    pub(crate) fn create_temp(&self) -> Result<TempFile<'_>> {
        self.create_temp_with_flags(OFlags::WRONLY)
    }

    /// Create a unique, create-only read-write temporary file for multi-pass streaming writes.
    pub(crate) fn create_temp_rw(&self) -> Result<TempFile<'_>> {
        self.create_temp_with_flags(OFlags::RDWR)
    }

    fn create_temp_with_flags(&self, flags: OFlags) -> Result<TempFile<'_>> {
        loop {
            let number = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let name = format!("tmp_git2_{}_{number}", std::process::id());
            match self.create_file(&name, flags) {
                Ok(file) => {
                    return Ok(TempFile {
                        dir: self,
                        name,
                        file: Some(file),
                    });
                }
                Err(Error::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
    }

    /// Publish a previously created temporary file into `target` under `name` without
    /// replacing an existing entry. Returns `false` if another writer won the race.
    pub(crate) fn link_temp_new(
        &self,
        temp_name: &str,
        target: BorrowedFd<'_>,
        name: &str,
    ) -> Result<bool> {
        match linkat(&*self.0, temp_name, target, name, AtFlags::empty()) {
            Ok(()) => Ok(true),
            Err(Errno::EXIST) => Ok(false),
            Err(error) => Err(io::Error::from(error).into()),
        }
    }

    pub(super) fn publish_new(&self, name: &str, bytes: &[u8]) -> Result<bool> {
        if self.exists(name)? {
            return Ok(false);
        }
        let temp = self.stage(bytes)?;
        let published = match linkat(&*self.0, &temp.name, &*self.0, name, AtFlags::empty()) {
            Ok(()) => true,
            Err(Errno::EXIST) => false,
            Err(error) => return Err(io::Error::from(error).into()),
        };
        temp.remove()?;
        if published {
            self.0.sync_all()?;
        }
        Ok(published)
    }

    pub(crate) fn write_immutable(&self, name: &str, bytes: &[u8]) -> Result<()> {
        if self.exists(name)? {
            self.verify_existing(name, bytes)?;
        } else {
            let temp = self.stage(bytes)?;
            match linkat(&*self.0, &temp.name, &*self.0, name, AtFlags::empty()) {
                Ok(()) => {}
                Err(Errno::EXIST) => self.verify_existing(name, bytes)?,
                Err(error) => return Err(io::Error::from(error).into()),
            }
            temp.remove()?;
        }
        self.0.sync_all()?;
        Ok(())
    }

    pub(crate) fn write_pointer(&self, name: &str, bytes: &[u8]) -> Result<()> {
        if self.exists(name)? {
            self.open_regular(name, OFlags::RDONLY, true)?;
        }
        let mut temp = self.stage(bytes)?;
        io_result(renameat(&*self.0, &temp.name, &*self.0, name))?;
        temp.active = false;
        self.0.sync_all()?;
        Ok(())
    }

    fn open_regular(&self, name: &str, flags: OFlags, strict: bool) -> Result<File> {
        let stat = io_result(statat(&*self.0, name, AtFlags::SYMLINK_NOFOLLOW))?;
        check_regular(&stat, strict, name)?;
        let fd = io_result(openat(&*self.0, name, FILE_FLAGS | flags, Mode::empty()))?;
        let file = File::from(fd);
        check_regular(&io_result(fstat(&file))?, strict, name)?;
        Ok(file)
    }

    fn create_file(&self, name: &str, flags: OFlags) -> Result<File> {
        let fd = io_result(openat(
            &*self.0,
            name,
            FILE_FLAGS | flags | OFlags::CREATE | OFlags::EXCL,
            FILE_MODE,
        ))?;
        Ok(File::from(fd))
    }

    fn stage(&self, bytes: &[u8]) -> Result<StagedFile<'_>> {
        loop {
            let number = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let name = format!("tmp_git2_{}_{number}", std::process::id());
            match self.create_file(&name, OFlags::WRONLY) {
                Ok(mut file) => {
                    let temp = StagedFile {
                        dir: self,
                        name,
                        active: true,
                    };
                    file.write_all(bytes)?;
                    file.sync_all()?;
                    return Ok(temp);
                }
                Err(Error::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
    }

    fn verify_existing(&self, name: &str, expected: &[u8]) -> Result<()> {
        let mut file = self.open_regular(name, OFlags::RDONLY, true)?;
        if file.metadata()?.len() != expected.len() as u64 || !compare_bytes(&mut file, expected)? {
            return Err(Error::CorruptRecovery(format!(
                "immutable record {name} has unexpected content"
            )));
        }
        Ok(())
    }
}

/// A create-only temporary file that is removed unless explicitly consumed.
pub(crate) struct TempFile<'a> {
    dir: &'a Directory,
    name: String,
    file: Option<File>,
}

impl TempFile<'_> {
    /// Borrow the underlying file for incremental writes.
    pub(crate) fn file(&mut self) -> &mut File {
        self.file.as_mut().expect("temporary file is still open")
    }

    /// The temporary file's name inside its directory.
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// Flush all written bytes to stable storage before publication.
    pub(crate) fn sync(&self) -> Result<()> {
        self.file
            .as_ref()
            .expect("temporary file is still open")
            .sync_all()?;
        Ok(())
    }

    /// Remove the temporary file, leaving any published hard link intact.
    pub(crate) fn remove(mut self) -> Result<()> {
        io_result(unlinkat(&*self.dir.0, &self.name, AtFlags::empty()))?;
        self.file.take();
        Ok(())
    }
}

impl Drop for TempFile<'_> {
    fn drop(&mut self) {
        if self.file.is_some() {
            let _ = unlinkat(&*self.dir.0, &self.name, AtFlags::empty());
        }
    }
}

struct StagedFile<'a> {
    dir: &'a Directory,
    name: String,
    active: bool,
}

impl StagedFile<'_> {
    fn remove(mut self) -> Result<()> {
        io_result(unlinkat(&*self.dir.0, &self.name, AtFlags::empty()))?;
        self.active = false;
        Ok(())
    }
}

impl Drop for StagedFile<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = unlinkat(&*self.dir.0, &self.name, AtFlags::empty());
        }
    }
}

fn check_regular(stat: &Stat, strict: bool, name: &str) -> Result<()> {
    if !FileType::from_raw_mode(stat.st_mode).is_file() {
        return Err(Error::CorruptRecovery(format!(
            "recovery entry {name} is not a regular file"
        )));
    }
    check_permissions(stat, strict, name)
}

fn check_permissions(stat: &Stat, strict: bool, name: &str) -> Result<()> {
    if stat.st_uid != geteuid().as_raw() || (strict && stat.st_mode & 0o077 != 0) {
        return Err(Error::UnsupportedRepository(format!(
            "recovery entry {name} must be owned by the current user and private to that user"
        )));
    }
    Ok(())
}

fn compare_bytes(file: &mut File, expected: &[u8]) -> Result<bool> {
    let mut buffer = [0; 8192];
    for chunk in expected.chunks(buffer.len()) {
        let actual = &mut buffer[..chunk.len()];
        match file.read_exact(actual) {
            Ok(()) if actual == chunk => {}
            Ok(()) => return Ok(false),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(file.read(&mut buffer[..1])? == 0)
}

fn too_large(name: &str, limit: u64) -> Error {
    Error::CorruptRecovery(format!(
        "recovery record {name} exceeds the {limit} byte limit"
    ))
}

fn io_result<T>(result: rustix::io::Result<T>) -> Result<T> {
    result.map_err(|error| io::Error::from(error).into())
}
