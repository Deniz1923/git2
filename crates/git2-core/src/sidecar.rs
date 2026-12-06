//! Verified, SHA-256-integrity-checked archiving and restoration of `.git/git2/` sidecars.
//!
//! `git2 sidecar export` writes a self-contained, path-sorted binary archive of
//! an adopted sidecar (`format`, `policy`, `HEAD`, optional `horizon`, and all
//! `operations/`, `views/`, and compressed `cas/` records) with a trailing SHA-256
//! checksum. `git2 sidecar import` stages, checksum-verifies, and runs a full
//! [`crate::verify`] audit on the staged sidecar before atomically publishing it
//! into `<git_dir>/git2/`.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rustix::fs::{
    AtFlags, Mode, OFlags, RenameFlags, linkat, mkdirat, open, openat, renameat_with, unlinkat,
};
use rustix::io::Errno;
use sha2::{Digest as _, Sha256};

use crate::object::ObjectFormat;
use crate::recovery::{
    ContentId, MAX_CAS_BYTES, MAX_OPERATION_BYTES, MAX_VIEW_BYTES, RecoveryStore,
};
use crate::repository::LocalRepository;
use crate::transaction::RecoveryRepository;
use crate::verify;
use crate::{Error, Result};

const ARCHIVE_MAGIC: &[u8] = b"git2-sidecar-archive\0\x01";
const ARCHIVE_CHUNK: usize = 64 * 1024;
const MAX_ARCHIVE_PATH_BYTES: usize = 4096;
const MAX_ARCHIVE_RECORDS: usize = 10_000_000;
const CAS_ZLIB_OVERHEAD: usize = 1024 * 1024;
const TEMP_PREFIX: &str = "tmp_git2_";

const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const DIR_MODE: Mode = Mode::RUSR.union(Mode::WUSR).union(Mode::XUSR);
const FILE_MODE: Mode = Mode::RUSR.union(Mode::WUSR);

static ARCHIVE_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Result of exporting a verified recovery sidecar to an archive file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportOutcome {
    /// Repository object format recorded in the archive header.
    pub object_format: ObjectFormat,
    /// Number of allowlisted sidecar files written to the archive.
    pub entry_count: usize,
    /// Total size of the written archive file in bytes.
    pub archive_bytes: u64,
    /// Trailing SHA-256 digest covering the archive header and all entry records.
    pub archive_sha256: ContentId,
}

/// Result of importing and verifying a sidecar archive into an unadopted repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportOutcome {
    /// Repository object format of the imported sidecar.
    pub object_format: ObjectFormat,
    /// Number of sidecar files imported from the archive.
    pub entry_count: usize,
    /// Verified operation records in the imported store.
    pub operations: usize,
    /// Verified view records in the imported store.
    pub views: usize,
    /// Verified CAS records in the imported store.
    pub cas: usize,
    /// Selected recovery `HEAD` operation ID in the imported store.
    pub head: ContentId,
}

#[derive(Clone, Copy)]
pub(crate) enum EntryKind {
    Format,
    Policy,
    Pointer,
    Operation,
    View,
    Cas,
    Recipe,
    Pack,
}

impl EntryKind {
    const fn max_bytes(self) -> usize {
        match self {
            Self::Format | Self::Policy => 32,
            Self::Pointer => 65,
            Self::Operation => MAX_OPERATION_BYTES,
            Self::View => MAX_VIEW_BYTES,
            Self::Cas => MAX_CAS_BYTES + CAS_ZLIB_OVERHEAD,
            Self::Recipe => crate::recovery::pack::MAX_RECIPE_BYTES,
            Self::Pack => MAX_CAS_BYTES.saturating_mul(2),
        }
    }
}

/// Export a verified recovery sidecar to a new, SHA-256-checksummed archive file.
///
/// The store must have no pending transactions and must pass a full read-only
/// [`verify::verify`] audit. The destination `archive_path` must not already exist.
///
/// # Errors
///
/// Returns an error if another `git2` writer holds the lock, `pending/` is non-empty,
/// verification fails, `archive_path` already exists or has an invalid parent directory,
/// or streaming/syncing the archive fails.
pub fn export(repo: &RecoveryRepository, archive_path: &Path) -> Result<ExportOutcome> {
    let store = repo.store();
    let _lock = store.try_lock()?;
    if !store.pending_is_empty()? {
        return Err(Error::UnsupportedRepository(
            "a pending transaction exists; reconcile it with `git2 recover` before exporting"
                .to_owned(),
        ));
    }
    let audit = verify::verify(repo)?;
    if !audit.is_ok() {
        let first = &audit.issues[0];
        return Err(Error::CorruptRecovery(format!(
            "cannot export corrupt recovery store ([{}]: {})",
            first.scope, first.message
        )));
    }
    let object_format = match audit.object_format {
        Some(fmt) => fmt,
        None => repo.object_format()?,
    };

    let (parent_dir, file_name) = split_archive_target(archive_path)?;
    if fs::symlink_metadata(archive_path).is_ok() {
        return Err(Error::UnsupportedRepository(format!(
            "archive path {} already exists; remove it or choose a different path",
            archive_path.display()
        )));
    }

    let entries = collect_export_entries(store.root())?;
    let parent_fd = open_parent_dir(&parent_dir)?;
    let mut temp = create_temp_file(&parent_fd, "tmp_git2_export")?;
    let (digest, payload_bytes) = {
        let mut writer = HashedWriter::new(temp.file());
        writer.write_all(ARCHIVE_MAGIC)?;
        writer.write_all(&[object_format.code()])?;
        writer.write_all(&(entries.len() as u64).to_le_bytes())?;

        let mut buf = vec![0_u8; ARCHIVE_CHUNK];
        for rel in &entries {
            let full = store.root().join(rel);
            let mut src = File::open(&full)?;
            let data_len = src.metadata()?.len();
            let path_bytes = rel.as_bytes();
            writer.write_all(&(path_bytes.len() as u64).to_le_bytes())?;
            writer.write_all(path_bytes)?;
            writer.write_all(&data_len.to_le_bytes())?;
            let mut copied = 0_u64;
            loop {
                let n = src.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                copied = copied.checked_add(n as u64).ok_or_else(|| {
                    Error::CorruptRecovery("sidecar entry length overflows".to_owned())
                })?;
                if copied > data_len {
                    return Err(Error::CorruptRecovery(format!(
                        "sidecar entry {rel} grew during export"
                    )));
                }
                writer.write_all(&buf[..n])?;
            }
            if copied != data_len {
                return Err(Error::CorruptRecovery(format!(
                    "sidecar entry {rel} shrank during export"
                )));
            }
        }

        let (raw_file, digest, payload_bytes) = writer.finish();
        raw_file.write_all(digest.as_bytes())?;
        raw_file.sync_all()?;
        (digest, payload_bytes)
    };

    match linkat(
        parent_fd.as_fd(),
        &temp.name,
        parent_fd.as_fd(),
        &file_name,
        AtFlags::empty(),
    ) {
        Ok(()) => {}
        Err(Errno::EXIST) => {
            return Err(Error::UnsupportedRepository(format!(
                "archive path {} already exists; remove it or choose a different path",
                archive_path.display()
            )));
        }
        Err(err) => return Err(io::Error::from(err).into()),
    }
    temp.remove()?;
    parent_fd.sync_all()?;

    Ok(ExportOutcome {
        object_format,
        entry_count: entries.len(),
        archive_bytes: payload_bytes + 32,
        archive_sha256: digest,
    })
}

/// Import a verified sidecar archive into an unadopted repository's `<git_dir>/git2/`.
///
/// The archive checksum, allowlisted relative paths, per-record size bounds, object
/// format, and full [`verify::verify`] integrity checks all complete inside a
/// private staging directory before atomic publication. Any refusal or failure leaves
/// `<git_dir>` untouched with zero leftover staging directories.
///
/// # Errors
///
/// Returns an error if the repository already has a recovery store, the archive is
/// missing, corrupt, truncated, has trailing bytes, fails checksum verification, uses a
/// different Git object format, or fails full sidecar verification.
pub fn import(repo: &LocalRepository, archive_path: &Path) -> Result<ImportOutcome> {
    if RecoveryStore::exists(repo.git_dir())? {
        return Err(Error::UnsupportedRepository(
            "this repository already has a git2 recovery store; remove or archive it before importing"
                .to_owned(),
        ));
    }

    let file = OpenOptions::new().read(true).open(archive_path)?;
    if !file.metadata()?.is_file() {
        return Err(Error::UnsupportedRepository(format!(
            "archive path {} is not a regular file",
            archive_path.display()
        )));
    }
    let mut reader = HashedReader::new(file);
    let (object_format, entry_count) = read_archive_header(&mut reader, repo.object_format())?;

    let git_dir_fd = open_dir_nofollow(repo.git_dir())?;
    let staging = create_staging_dir(&git_dir_fd, repo.git_dir())?;
    let staging_fd = open_dir_nofollow(&staging.path)?;
    for namespace in ["cas", "operations", "packs", "pending", "recipes", "views"] {
        io_result(mkdirat(&staging_fd, namespace, DIR_MODE))?;
    }

    let (fanout_dirs, staged_tags) = stage_import_entries(&mut reader, &staging_fd, entry_count)?;

    let (mut raw_file, computed_digest) = reader.finish();
    let mut expected_digest = [0_u8; 32];
    read_exact_or_corrupt(
        &mut raw_file,
        &mut expected_digest,
        "sidecar archive digest",
    )?;
    let mut trailing = [0_u8; 1];
    if raw_file.read(&mut trailing)? != 0 {
        return Err(Error::CorruptRecovery(
            "sidecar archive has trailing bytes".to_owned(),
        ));
    }
    if computed_digest.as_bytes() != &expected_digest {
        return Err(Error::CorruptRecovery(
            "sidecar archive checksum mismatch".to_owned(),
        ));
    }

    for key in &fanout_dirs {
        if let Some((ns, fanout)) = key.split_once('/') {
            let ns_fd = open_child_dir(&staging_fd, ns)?;
            open_child_dir(&ns_fd, fanout)?.sync_all()?;
        }
    }
    for ns in ["cas", "operations", "packs", "pending", "recipes", "views"] {
        open_child_dir(&staging_fd, ns)?.sync_all()?;
    }
    if staged_tags {
        open_child_dir(&staging_fd, "tags")?.sync_all()?;
    }
    staging_fd.sync_all()?;

    let staged_store = RecoveryStore::open_store_dir(&staging.path)?;
    let audit = verify::verify_store(&staged_store, Some(repo.object_format()))?;
    if !audit.is_ok() {
        let first = &audit.issues[0];
        return Err(Error::CorruptRecovery(format!(
            "imported sidecar failed verification ([{}]: {})",
            first.scope, first.message
        )));
    }
    let head = audit.head.ok_or_else(|| {
        Error::CorruptRecovery("imported sidecar has no recovery HEAD".to_owned())
    })?;

    match renameat_with(
        &git_dir_fd,
        &staging.name,
        &git_dir_fd,
        "git2",
        RenameFlags::NOREPLACE,
    ) {
        Ok(()) => {}
        Err(Errno::EXIST) => {
            return Err(Error::UnsupportedRepository(
                "this repository already has a git2 recovery store".to_owned(),
            ));
        }
        Err(err) => return Err(io::Error::from(err).into()),
    }
    staging.disarm();
    git_dir_fd.sync_all()?;

    Ok(ImportOutcome {
        object_format,
        entry_count,
        operations: audit.operations_checked,
        views: audit.views_checked,
        cas: audit.cas_checked,
        head,
    })
}

fn read_archive_header(
    reader: &mut HashedReader,
    expected_format: ObjectFormat,
) -> Result<(ObjectFormat, usize)> {
    let mut magic = [0_u8; ARCHIVE_MAGIC.len()];
    read_exact_or_corrupt(reader, &mut magic, "sidecar archive header")?;
    if magic != ARCHIVE_MAGIC {
        return Err(Error::CorruptRecovery(
            "invalid sidecar archive header".to_owned(),
        ));
    }
    let mut fmt_buf = [0_u8; 1];
    read_exact_or_corrupt(reader, &mut fmt_buf, "sidecar archive object format")?;
    let object_format = ObjectFormat::from_code(fmt_buf[0])?;
    if object_format != expected_format {
        return Err(Error::UnsupportedRepository(format!(
            "sidecar archive uses {object_format} but this repository uses {expected_format}"
        )));
    }
    let count_u64 = read_u64_le(reader, "sidecar archive entry count")?;
    let entry_count = usize::try_from(count_u64).map_err(|_| {
        Error::CorruptRecovery("sidecar archive entry count does not fit this platform".to_owned())
    })?;
    if entry_count > MAX_ARCHIVE_RECORDS {
        return Err(Error::CorruptRecovery(format!(
            "sidecar archive entry count {entry_count} exceeds safety limit"
        )));
    }
    Ok((object_format, entry_count))
}

fn stage_import_entries(
    reader: &mut HashedReader,
    staging_fd: &File,
    entry_count: usize,
) -> Result<(BTreeSet<String>, bool)> {
    let mut fanout_dirs: BTreeSet<String> = BTreeSet::new();
    let mut staged_tags = false;
    let mut prev_path: Option<String> = None;
    let mut saw_format = false;
    let mut saw_policy = false;
    let mut saw_head = false;
    let mut copy_buf = vec![0_u8; ARCHIVE_CHUNK];

    for _ in 0..entry_count {
        let path_len_u64 = read_u64_le(reader, "sidecar entry path length")?;
        let path_len = usize::try_from(path_len_u64).map_err(|_| {
            Error::CorruptRecovery(
                "sidecar entry path length does not fit this platform".to_owned(),
            )
        })?;
        if path_len == 0 || path_len > MAX_ARCHIVE_PATH_BYTES {
            return Err(Error::CorruptRecovery(format!(
                "sidecar entry path length {path_len} is out of bounds"
            )));
        }
        let mut path_bytes = vec![0_u8; path_len];
        read_exact_or_corrupt(reader, &mut path_bytes, "sidecar entry path")?;
        let rel = String::from_utf8(path_bytes).map_err(|_| {
            Error::CorruptRecovery("sidecar entry path is not valid UTF-8".to_owned())
        })?;
        if let Some(prev) = &prev_path
            && prev >= &rel
        {
            return Err(Error::CorruptRecovery(format!(
                "sidecar archive entries are unsorted or duplicate at {rel:?}"
            )));
        }
        let kind = validate_archive_entry_path(&rel)?;
        prev_path = Some(rel.clone());

        match kind {
            EntryKind::Format => saw_format = true,
            EntryKind::Policy => saw_policy = true,
            EntryKind::Pointer if rel == "HEAD" => saw_head = true,
            _ => {}
        }

        let data_len = read_u64_le(reader, "sidecar entry data length")?;
        if data_len > kind.max_bytes() as u64 {
            return Err(Error::CorruptRecovery(format!(
                "sidecar entry {rel} length {data_len} exceeds {} byte limit",
                kind.max_bytes()
            )));
        }

        let mut target_dir = None;
        let file_name = if let Some((ns, fanout, leaf)) = split_three(&rel) {
            let fanout_key = format!("{ns}/{fanout}");
            let ns_fd = open_child_dir(staging_fd, ns)?;
            if fanout_dirs.insert(fanout_key) {
                match mkdirat(&ns_fd, fanout, DIR_MODE) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(err) => return Err(io::Error::from(err).into()),
                }
            }
            let dir_fd = open_child_dir(&ns_fd, fanout)?;
            target_dir = Some(dir_fd);
            leaf
        } else if let Some(pack_file) = rel.strip_prefix("packs/") {
            target_dir = Some(open_child_dir(staging_fd, "packs")?);
            pack_file
        } else if let Some(tag_name) = rel.strip_prefix("tags/") {
            if !staged_tags {
                match mkdirat(staging_fd, "tags", DIR_MODE) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(err) => return Err(io::Error::from(err).into()),
                }
                staged_tags = true;
            }
            target_dir = Some(open_child_dir(staging_fd, "tags")?);
            tag_name
        } else {
            rel.as_str()
        };
        let parent_ref = target_dir.as_ref().unwrap_or(staging_fd);
        let fd = io_result(openat(
            parent_ref,
            file_name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            FILE_MODE,
        ))?;
        let mut out = File::from(fd);

        let mut remaining = data_len;
        while remaining > 0 {
            let to_read =
                usize::try_from(remaining.min(copy_buf.len() as u64)).unwrap_or(copy_buf.len());
            read_exact_or_corrupt(reader, &mut copy_buf[..to_read], "sidecar entry payload")?;
            out.write_all(&copy_buf[..to_read])?;
            remaining -= to_read as u64;
        }
        out.sync_all()?;
    }

    if !saw_format || !saw_policy || !saw_head {
        return Err(Error::CorruptRecovery(
            "sidecar archive is missing required format, policy, or HEAD entry".to_owned(),
        ));
    }
    Ok((fanout_dirs, staged_tags))
}

fn split_archive_target(archive_path: &Path) -> Result<(PathBuf, String)> {
    let file_name = archive_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            Error::UnsupportedRepository(format!("invalid archive path {}", archive_path.display()))
        })?
        .to_owned();
    let parent = match archive_path.parent() {
        Some(path) if !path.as_os_str().is_empty() => path.to_path_buf(),
        _ => PathBuf::from("."),
    };
    Ok((parent, file_name))
}

fn collect_export_entries(root: &Path) -> Result<Vec<String>> {
    let mut entries = Vec::new();
    for top in ["format", "policy", "HEAD", "horizon"] {
        if root.join(top).exists() {
            entries.push(top.to_owned());
        }
    }
    for ns in ["cas", "operations", "recipes", "views"] {
        let ns_dir = root.join(ns);
        if !ns_dir.is_dir() {
            continue;
        }
        for fanout_entry in fs::read_dir(&ns_dir)? {
            let fanout_entry = fanout_entry?;
            let fanout_name = fanout_entry
                .file_name()
                .into_string()
                .map_err(|_| Error::CorruptRecovery("non-UTF-8 fanout directory".to_owned()))?;
            if fanout_name.starts_with(TEMP_PREFIX) || !fanout_entry.file_type()?.is_dir() {
                continue;
            }
            for leaf_entry in fs::read_dir(fanout_entry.path())? {
                let leaf_entry = leaf_entry?;
                let leaf_name = leaf_entry
                    .file_name()
                    .into_string()
                    .map_err(|_| Error::CorruptRecovery("non-UTF-8 record name".to_owned()))?;
                if leaf_name.starts_with(TEMP_PREFIX) {
                    continue;
                }
                let rel = format!("{ns}/{fanout_name}/{leaf_name}");
                validate_archive_entry_path(&rel)?;
                entries.push(rel);
            }
        }
    }
    let packs_dir = root.join("packs");
    if packs_dir.is_dir() {
        for pack_entry in fs::read_dir(&packs_dir)? {
            let pack_entry = pack_entry?;
            let pack_name = pack_entry
                .file_name()
                .into_string()
                .map_err(|_| Error::CorruptRecovery("non-UTF-8 pack filename".to_owned()))?;
            if pack_name.starts_with(TEMP_PREFIX) {
                continue;
            }
            let rel = format!("packs/{pack_name}");
            validate_archive_entry_path(&rel)?;
            entries.push(rel);
        }
    }
    let tags_dir = root.join("tags");
    if tags_dir.is_dir() {
        for tag_entry in fs::read_dir(&tags_dir)? {
            let tag_entry = tag_entry?;
            let tag_name = tag_entry
                .file_name()
                .into_string()
                .map_err(|_| Error::CorruptRecovery("non-UTF-8 checkpoint tag name".to_owned()))?;
            if tag_name.starts_with(TEMP_PREFIX) {
                continue;
            }
            let rel = format!("tags/{tag_name}");
            validate_archive_entry_path(&rel)?;
            entries.push(rel);
        }
    }
    entries.sort();
    Ok(entries)
}

pub(crate) fn validate_archive_entry_path(rel: &str) -> Result<EntryKind> {
    match rel {
        "format" => return Ok(EntryKind::Format),
        "policy" => return Ok(EntryKind::Policy),
        "HEAD" | "horizon" => return Ok(EntryKind::Pointer),
        _ => {}
    }
    if let Some(tag_name) = rel.strip_prefix("tags/")
        && crate::recovery::validate_tag_name(tag_name).is_ok()
    {
        return Ok(EntryKind::Pointer);
    }
    if let Some(pack_name) = rel.strip_prefix("packs/")
        && (crate::recovery::pack::parse_pack_filename(pack_name, ".g2p").is_some()
            || crate::recovery::pack::parse_pack_filename(pack_name, ".g2i").is_some())
    {
        return Ok(EntryKind::Pack);
    }
    if let Some((ns, fanout, leaf)) = split_three(rel)
        && is_lower_hex(fanout, 2)
        && is_lower_hex(leaf, 62)
    {
        return match ns {
            "operations" => Ok(EntryKind::Operation),
            "views" => Ok(EntryKind::View),
            "cas" => Ok(EntryKind::Cas),
            "recipes" => Ok(EntryKind::Recipe),
            _ => Err(Error::CorruptRecovery(format!(
                "disallowed sidecar archive path {rel:?}"
            ))),
        };
    }
    Err(Error::CorruptRecovery(format!(
        "disallowed sidecar archive path {rel:?}"
    )))
}

fn split_three(rel: &str) -> Option<(&str, &str, &str)> {
    let (a, rest) = rel.split_once('/')?;
    let (b, c) = rest.split_once('/')?;
    if c.contains('/') {
        return None;
    }
    Some((a, b, c))
}

fn is_lower_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn open_parent_dir(path: &Path) -> Result<File> {
    let fd = io_result(open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    ))?;
    Ok(File::from(fd))
}

fn open_dir_nofollow(path: &Path) -> Result<File> {
    let fd = io_result(open(path, DIR_FLAGS, Mode::empty()))?;
    Ok(File::from(fd))
}

fn open_child_dir(parent: &File, name: &str) -> Result<File> {
    let fd = io_result(openat(parent, name, DIR_FLAGS, Mode::empty()))?;
    Ok(File::from(fd))
}

fn create_temp_file<'a>(dir: &'a File, prefix: &str) -> Result<ArchiveTempFile<'a>> {
    loop {
        let seq = ARCHIVE_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!("{prefix}_{}_{seq}", std::process::id());
        match openat(
            dir,
            &name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            FILE_MODE,
        ) {
            Ok(fd) => {
                return Ok(ArchiveTempFile {
                    dir,
                    name,
                    file: Some(File::from(fd)),
                });
            }
            Err(Errno::EXIST) => {}
            Err(err) => return Err(io::Error::from(err).into()),
        }
    }
}

struct ArchiveTempFile<'a> {
    dir: &'a File,
    name: String,
    file: Option<File>,
}

impl ArchiveTempFile<'_> {
    fn file(&mut self) -> &mut File {
        self.file.as_mut().expect("temp file still open")
    }

    fn remove(mut self) -> Result<()> {
        self.file.take();
        io_result(unlinkat(self.dir, &self.name, AtFlags::empty()))?;
        Ok(())
    }
}

impl Drop for ArchiveTempFile<'_> {
    fn drop(&mut self) {
        if self.file.is_some() {
            let _ = unlinkat(self.dir, &self.name, AtFlags::empty());
        }
    }
}

struct StagingDirGuard {
    name: String,
    path: PathBuf,
    armed: bool,
}

impl StagingDirGuard {
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn create_staging_dir(git_dir_fd: &File, git_dir: &Path) -> Result<StagingDirGuard> {
    loop {
        let seq = ARCHIVE_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!("tmp_git2_import_{}_{seq}", std::process::id());
        match mkdirat(git_dir_fd, &name, DIR_MODE) {
            Ok(()) => {
                return Ok(StagingDirGuard {
                    path: git_dir.join(&name),
                    name,
                    armed: true,
                });
            }
            Err(Errno::EXIST) => {}
            Err(err) => return Err(io::Error::from(err).into()),
        }
    }
}

struct HashedWriter<'a> {
    inner: &'a mut File,
    hasher: Sha256,
    written: u64,
}

impl<'a> HashedWriter<'a> {
    fn new(inner: &'a mut File) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            written: 0,
        }
    }

    fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
        self.inner.write_all(bytes)?;
        self.hasher.update(bytes);
        self.written = self
            .written
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| Error::CorruptRecovery("sidecar archive size overflows".to_owned()))?;
        Ok(())
    }

    fn finish(self) -> (&'a mut File, ContentId, u64) {
        let digest = self.hasher.finalize();
        let mut raw = [0_u8; 32];
        raw.copy_from_slice(&digest);
        (self.inner, ContentId::from_digest(raw), self.written)
    }
}

struct HashedReader {
    inner: File,
    hasher: Sha256,
}

impl HashedReader {
    fn new(inner: File) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
        }
    }

    fn finish(self) -> (File, ContentId) {
        let digest = self.hasher.finalize();
        let mut raw = [0_u8; 32];
        raw.copy_from_slice(&digest);
        (self.inner, ContentId::from_digest(raw))
    }
}

impl Read for HashedReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.hasher.update(&buf[..n]);
        }
        Ok(n)
    }
}

fn read_exact_or_corrupt(reader: &mut impl Read, buf: &mut [u8], noun: &str) -> Result<()> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = reader.read(&mut buf[filled..])?;
        if n == 0 {
            return Err(Error::CorruptRecovery(format!("truncated {noun}")));
        }
        filled += n;
    }
    Ok(())
}

fn read_u64_le(reader: &mut impl Read, noun: &str) -> Result<u64> {
    let mut buf = [0_u8; size_of::<u64>()];
    read_exact_or_corrupt(reader, &mut buf, noun)?;
    Ok(u64::from_le_bytes(buf))
}

fn io_result<T>(result: rustix::io::Result<T>) -> Result<T> {
    result.map_err(|error| io::Error::from(error).into())
}

pub(crate) fn decode_archive_bytes_for_fuzz(bytes: &[u8]) -> Result<()> {
    let mut cursor = io::Cursor::new(bytes);
    let mut magic = [0_u8; ARCHIVE_MAGIC.len()];
    read_exact_or_corrupt(&mut cursor, &mut magic, "sidecar archive header")?;
    if magic != ARCHIVE_MAGIC {
        return Err(Error::CorruptRecovery(
            "invalid sidecar archive header".to_owned(),
        ));
    }
    let mut fmt_buf = [0_u8; 1];
    read_exact_or_corrupt(&mut cursor, &mut fmt_buf, "sidecar archive object format")?;
    let _ = ObjectFormat::from_code(fmt_buf[0])?;

    let count_u64 = read_u64_le(&mut cursor, "sidecar archive entry count")?;
    let entry_count = usize::try_from(count_u64).map_err(|_| {
        Error::CorruptRecovery("sidecar archive entry count does not fit this platform".to_owned())
    })?;
    if entry_count > MAX_ARCHIVE_RECORDS {
        return Err(Error::CorruptRecovery(format!(
            "sidecar archive entry count {entry_count} exceeds safety limit"
        )));
    }

    let mut prev_path: Option<String> = None;
    let mut saw_format = false;
    let mut saw_policy = false;
    let mut saw_head = false;
    for _ in 0..entry_count {
        let path_len_u64 = read_u64_le(&mut cursor, "sidecar entry path length")?;
        let path_len = usize::try_from(path_len_u64)
            .map_err(|_| Error::CorruptRecovery("sidecar entry path length overflow".to_owned()))?;
        if path_len == 0 || path_len > MAX_ARCHIVE_PATH_BYTES {
            return Err(Error::CorruptRecovery(
                "sidecar entry path length out of bounds".to_owned(),
            ));
        }
        let mut path_bytes = vec![0_u8; path_len];
        read_exact_or_corrupt(&mut cursor, &mut path_bytes, "sidecar entry path")?;
        let rel = String::from_utf8(path_bytes)
            .map_err(|_| Error::CorruptRecovery("sidecar entry path invalid UTF-8".to_owned()))?;
        if let Some(prev) = &prev_path
            && prev >= &rel
        {
            return Err(Error::CorruptRecovery(
                "unsorted or duplicate archive entry".to_owned(),
            ));
        }
        let kind = validate_archive_entry_path(&rel)?;
        prev_path = Some(rel.clone());
        match kind {
            EntryKind::Format => saw_format = true,
            EntryKind::Policy => saw_policy = true,
            EntryKind::Pointer if rel == "HEAD" => saw_head = true,
            _ => {}
        }

        let data_len = read_u64_le(&mut cursor, "sidecar entry data length")?;
        if data_len > kind.max_bytes() as u64 {
            return Err(Error::CorruptRecovery(
                "sidecar entry length exceeds limit".to_owned(),
            ));
        }
        let payload_len = usize::try_from(data_len)
            .map_err(|_| Error::CorruptRecovery("sidecar entry data length overflow".to_owned()))?;
        let pos = usize::try_from(cursor.position())
            .map_err(|_| Error::CorruptRecovery("cursor overflow".to_owned()))?;
        let end = pos
            .checked_add(payload_len)
            .filter(|e| *e <= bytes.len())
            .ok_or_else(|| Error::CorruptRecovery("truncated sidecar entry payload".to_owned()))?;
        cursor.set_position(end as u64);
    }

    if !saw_format || !saw_policy || !saw_head {
        return Err(Error::CorruptRecovery(
            "missing required format, policy, or HEAD entry".to_owned(),
        ));
    }
    let body_end = usize::try_from(cursor.position())
        .map_err(|_| Error::CorruptRecovery("cursor overflow".to_owned()))?;
    let expected_end = body_end
        .checked_add(32)
        .ok_or_else(|| Error::CorruptRecovery("checksum overflow".to_owned()))?;
    if bytes.len() != expected_end {
        return Err(Error::CorruptRecovery(
            "truncated or trailing bytes in archive checksum".to_owned(),
        ));
    }
    let digest = Sha256::digest(&bytes[..body_end]);
    if digest.as_slice() != &bytes[body_end..] {
        return Err(Error::CorruptRecovery(
            "sidecar archive checksum mismatch".to_owned(),
        ));
    }
    Ok(())
}
