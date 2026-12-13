//! Versioned, owner-private, content-addressed storage for recovery views.
//!
//! The database under `.git/git2` is format `5\n`: a private `format` marker, a
//! versioned `policy` record, an advisory `lock`, immutable zlib-compressed
//! SHA-256 content under `cas` and/or FastCDC+zstd packs under `packs/`+`recipes/`,
//! immutable records under `operations` and `views`, a `pending` directory for
//! the mutation journal, and one atomically replaced `HEAD` pointer. Every
//! filesystem access is descriptor-relative and never follows symlinks, and
//! effective ownership and permission bits are verified along the way. Legacy
//! format 1, 2, and 3 databases are refused byte-for-byte untouched, and format 4
//! databases are refused untouched with guidance to run `git2 sidecar migrate`.

use std::fs::File;
use std::io::{self, Cursor, Read, Take, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bstr::BString;
use flate2::{Compression, write::ZlibEncoder};
use sha2::{Digest as _, Sha256};

use crate::object::ObjectFormat;
use crate::statcache::{MAX_STAT_CACHE_BYTES, StatCache};
use crate::{Error, Result};

mod cas;
pub(crate) mod cdc;
mod codec;
pub(crate) mod disk;
pub(crate) mod pack;

pub(crate) use self::cas::CasReader;
use self::cas::{
    CAS_STREAM_CHUNK, CAS_ZLIB_OVERHEAD, compress_cas, read_cas_entry, stream_record_too_large,
    verify_cas_equal, verify_readers_equal,
};
pub(crate) use self::codec::validate_operation_message;
pub use self::codec::{
    CapturePolicy, ContentId, FileKind, FileRecord, IdPrefix, MAX_OPERATION_MESSAGE_BYTES,
    MIN_PREFIX_HEX_LEN, Operation, OperationKind, RecordKind, RefStorage, RetainedObject,
    SHORT_PREFIX_HEX_LEN, View, resolve_from_candidates,
};
use self::codec::{DIGEST_HEX_LEN, POLICY_MAGIC, parse_policy, policy_record, verify_id};
pub(crate) use self::codec::{
    DIGEST_LEN, MAX_CAS_BYTES, MAX_FIELD_BYTES, MAX_OPERATION_BYTES, MAX_VIEW_BYTES, add_sizes,
    check_count, check_view_size_for_conflict, check_view_size_for_shallow, checked_field,
    read_bytes, read_content_id, read_count, read_fixed, read_fixed_bytes, read_u64, take_byte,
    take_exact, validate_conflict_pseudo_path, write_bytes, write_count,
};
use self::disk::Directory;
use self::pack::{
    ChunkRecipe, MAX_RECIPE_BYTES, PackCatalog, PackLooseOutcome, PackedCasReader,
    pack_loose_cas_entries,
};

/// The on-disk format marker this version writes and reads.
const FORMAT: &[u8] = b"5\n";
/// Previous format 4 marker, refused untouched with migration guidance.
const FORMAT_4: &[u8] = b"4\n";
/// Optional additive pointer to the oldest operation retained by `git2 gc`.
///
/// Format 3 readers that do not know about this file keep working on stores
/// where no collection has happened; horizon-aware readers stop their parent
/// walk at the named operation instead of following a pruned parent.
const HORIZON_RECORD: &str = "horizon";
const TAGS_DIR: &str = "tags";

/// Maximum byte length of a named checkpoint tag under `.git/git2/tags/`.
pub const MAX_TAG_NAME_BYTES: usize = 128;

/// Validate a checkpoint session tag name.
///
/// Tag names must be 1..=[`MAX_TAG_NAME_BYTES`] ASCII characters from `[A-Za-z0-9._-]`,
/// must not be `.` or `..`, must not start with `-` or `tmp_git2_`, and must not be
/// indistinguishable from an 8..=64 hex recovery ID/prefix.
///
/// # Errors
///
/// Returns [`Error::UnsupportedRepository`] if the tag name violates any rule.
pub fn validate_tag_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > MAX_TAG_NAME_BYTES {
        return Err(Error::UnsupportedRepository(format!(
            "checkpoint tag name must be between 1 and {MAX_TAG_NAME_BYTES} bytes"
        )));
    }
    if name == "." || name == ".." || name.starts_with('-') || name.starts_with("tmp_git2_") {
        return Err(Error::UnsupportedRepository(format!(
            "invalid checkpoint tag name {name:?}"
        )));
    }
    if !name
        .bytes()
        .all(|b| matches!(b, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-'))
    {
        return Err(Error::UnsupportedRepository(format!(
            "checkpoint tag name {name:?} may only use ASCII [A-Za-z0-9._-]"
        )));
    }
    if (MIN_PREFIX_HEX_LEN..=DIGEST_HEX_LEN).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(Error::UnsupportedRepository(format!(
            "checkpoint tag name {name:?} collides with hexadecimal view ID syntax"
        )));
    }
    Ok(())
}

/// The private recovery database rooted at `.git/git2`.
#[derive(Debug, Clone)]
pub struct RecoveryStore {
    root: PathBuf,
    directory: Directory,
    /// When known, the owning repository's object format; views of another format are refused.
    expected_format: Option<ObjectFormat>,
}

/// An exclusive advisory lock for one recovery database.
pub struct RecoveryLock {
    file: File,
}

impl Drop for RecoveryLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

impl RecoveryStore {
    /// Create a brand-new format 5 recovery database under `git_dir`.
    ///
    /// Creation is exclusive: any pre-existing `git2` entry is refused without
    /// modifying a byte, and a legacy format 1, 2, or 3 store earns the same
    /// preservation advice that opening reports.
    ///
    /// # Errors
    ///
    /// Returns an error if the policy exceeds the implementation bounds, a store
    /// already exists, or the private layout cannot be created durably.
    pub fn initialize(git_dir: impl AsRef<Path>, policy: CapturePolicy) -> Result<Self> {
        let policy = policy.validate()?;
        let handle = Directory::open_git_dir(git_dir.as_ref())?;
        let directory = match handle.create_child("git2", true) {
            Ok(directory) => directory,
            Err(Error::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists => {
                // Diagnose the existing store so legacy formats stay actionable.
                return match Self::open(git_dir.as_ref()) {
                    Ok(_) => Err(Error::UnsupportedRepository(
                        "this repository already has a git2 recovery store".to_owned(),
                    )),
                    Err(error) => Err(error),
                };
            }
            Err(error) => return Err(error),
        };
        for namespace in ["cas", "operations", "packs", "pending", "recipes", "views"] {
            directory.create_child(namespace, true)?;
        }
        directory.write_immutable("policy", &policy_record(policy))?;
        directory.write_immutable("format", FORMAT)?;
        Ok(Self {
            root: git_dir.as_ref().join("git2"),
            directory,
            expected_format: None,
        })
    }

    /// Report whether a recovery store entry exists under `git_dir`, without following it.
    ///
    /// # Errors
    ///
    /// Returns an error if the Git directory cannot be inspected.
    pub fn exists(git_dir: impl AsRef<Path>) -> Result<bool> {
        Directory::open_git_dir(git_dir.as_ref())?.exists("git2")
    }

    /// Open an existing format 5 recovery database.
    ///
    /// Opening first reads only the format marker with relaxed permission checks,
    /// so a legacy format 1, 2, or 3 store earns format-specific preservation advice
    /// even when its old directories and files carry ordinary 0755/0644 modes, and a
    /// format 4 store directs the caller to `git2 sidecar migrate`. For format 5,
    /// open validates the store and its top-level entries. Fanout directories and
    /// records are checked when accessed.
    ///
    /// # Errors
    ///
    /// Returns an error if the database is absent, unsafe, or malformed.
    pub fn open(git_dir: impl AsRef<Path>) -> Result<Self> {
        let handle = Directory::open_git_dir(git_dir.as_ref())?;
        let directory = handle.open_child("git2", false)?;
        Self::open_validated(git_dir.as_ref().join("git2"), directory)
    }

    /// Return the Git directory that owns this recovery store.
    pub(crate) fn git_dir(&self) -> &Path {
        self.root.parent().unwrap_or(&self.root)
    }

    pub(crate) fn open_store_dir(store_dir: &Path) -> Result<Self> {
        let directory = Directory::open_git_dir(store_dir)?;
        Self::open_validated(store_dir.to_path_buf(), directory)
    }

    /// Open a format 4 or format 5 store strictly for `git2 sidecar migrate` or rollback.
    pub(crate) fn open_for_migration(git_dir: &Path) -> Result<(Self, Vec<u8>)> {
        let handle = Directory::open_git_dir(git_dir)?;
        let directory = handle.open_child("git2", false)?;
        let actual = required_entry(
            directory.read_with_permissions("format", 32, false),
            "format",
        )?;
        if matches!(actual.as_slice(), b"1\n" | b"2\n" | b"3\n") {
            let legacy = actual[0] as char;
            let why = if actual == b"3\n" {
                " Format 3 views can contain another worktree's private refs in linked-worktree repositories."
            } else {
                ""
            };
            return Err(Error::UnsupportedRepository(format!(
                "git2 recovery format {legacy} is not supported; the store was left untouched.{why} \
                 Archive the entire .git/git2 directory separately before adopting again"
            )));
        }
        if actual != FORMAT_4 && actual != FORMAT {
            return Err(Error::UnsupportedRepository(format!(
                "unsupported git2 recovery format {:?}; the store was left untouched",
                BString::from(actual)
            )));
        }
        directory.require_private()?;
        for namespace in ["cas", "operations", "pending", "views"] {
            required_entry(directory.open_child(namespace, true), namespace)?;
        }
        if actual == FORMAT {
            for namespace in ["packs", "recipes"] {
                required_entry(directory.open_child(namespace, true), namespace)?;
            }
        }
        let store = Self {
            root: git_dir.join("git2"),
            directory,
            expected_format: None,
        };
        store.policy()?;
        Ok((store, actual))
    }

    fn open_validated(root: PathBuf, directory: Directory) -> Result<Self> {
        let actual = required_entry(
            directory.read_with_permissions("format", 32, false),
            "format",
        )?;
        if matches!(actual.as_slice(), b"1\n" | b"2\n" | b"3\n") {
            let legacy = actual[0] as char;
            let why = if actual == b"3\n" {
                " Format 3 views can contain another worktree's private refs in linked-worktree repositories."
            } else {
                ""
            };
            return Err(Error::UnsupportedRepository(format!(
                "git2 recovery format {legacy} is not supported; the store was left untouched.{why} \
                 Archive the entire .git/git2 directory separately before adopting again"
            )));
        }
        if actual == FORMAT_4 {
            return Err(Error::UnsupportedRepository(
                "git2 recovery format 4 requires migration; the store was left untouched. \
                 Run 'git2 sidecar migrate' to upgrade format 4 -> 5"
                    .to_owned(),
            ));
        }
        if actual != FORMAT {
            return Err(Error::UnsupportedRepository(format!(
                "unsupported git2 recovery format {:?}; the store was left untouched",
                BString::from(actual)
            )));
        }
        directory.require_private()?;
        let format = required_entry(directory.read("format", FORMAT.len()), "format")?;
        if format != FORMAT {
            return Err(Error::CorruptRecovery(
                "the recovery format marker changed while opening".to_owned(),
            ));
        }
        for namespace in ["cas", "operations", "packs", "pending", "recipes", "views"] {
            required_entry(directory.open_child(namespace, true), namespace)?;
        }
        let store = Self {
            root,
            directory,
            expected_format: None,
        };
        store.policy()?;
        Ok(store)
    }

    /// Return the root of the private database.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Return the persisted capture policy.
    ///
    /// # Errors
    ///
    /// Returns an error if the policy record is unreadable or malformed.
    pub fn policy(&self) -> Result<CapturePolicy> {
        let bytes = required_entry(
            self.directory
                .read("policy", POLICY_MAGIC.len() + size_of::<u64>()),
            "policy",
        )?;
        parse_policy(&bytes)
    }
}

pub(crate) fn parse_policy_for_fuzz(bytes: &[u8]) -> Result<CapturePolicy> {
    parse_policy(bytes)
}

/// Streaming, SHA-256-verified CAS reader over either a loose `cas/` entry or a
/// Format 5 packed `recipes/` + `packs/` entry.
pub(crate) enum ContentReader {
    Loose(CasReader<Take<File>>),
    Packed(PackedCasReader),
}

impl ContentReader {
    pub(crate) fn copy_to<W: Write>(self, writer: W) -> Result<u64> {
        match self {
            Self::Loose(reader) => reader.copy_to(writer),
            Self::Packed(reader) => reader.copy_to(writer),
        }
    }
}

impl Read for ContentReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Loose(reader) => reader.read(buf),
            Self::Packed(reader) => reader.read(buf),
        }
    }
}

impl RecoveryStore {
    /// Acquire the database's exclusive advisory lock.
    ///
    /// # Errors
    ///
    /// Returns an error immediately if another git2 process holds the lock.
    pub fn try_lock(&self) -> Result<RecoveryLock> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let file = self.directory.open_lock()?;
            match file.try_lock() {
                Ok(()) => return Ok(RecoveryLock { file }),
                Err(std::fs::TryLockError::WouldBlock) => {
                    if self.watch_lock_is_active() && std::time::Instant::now() < deadline {
                        std::thread::sleep(std::time::Duration::from_millis(2));
                        continue;
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "recovery lock is held by another git2 process",
                    )
                    .into());
                }
                Err(std::fs::TryLockError::Error(cause)) => return Err(cause.into()),
            }
        }
    }

    fn watch_lock_is_active(&self) -> bool {
        if !self.directory.exists("watch.lock").unwrap_or(false) {
            return false;
        }
        let Ok(file) = self.directory.open_named_lock("watch.lock") else {
            return false;
        };
        matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock))
    }

    pub(crate) fn try_lock_watch_activity(&self) -> Result<Option<RecoveryLock>> {
        let file = self.directory.open_named_lock("watch.lock")?;
        match file.try_lock() {
            Ok(()) => Ok(Some(RecoveryLock { file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(cause)) => Err(cause.into()),
        }
    }

    /// Attempt to acquire the advisory recovery lock without blocking or treating lock
    /// contention as an error.
    ///
    /// Returns `Ok(None)` on `EWOULDBLOCK`/`WouldBlock`, making it safe for background
    /// monitors such as `git2 watch` to defer cleanly whenever an interactive command is active.
    ///
    /// # Errors
    ///
    /// Returns an error if the lock descriptor cannot be opened or locking fails with an I/O
    /// error other than `WouldBlock`.
    pub fn try_lock_optional(&self) -> Result<Option<RecoveryLock>> {
        let file = self.directory.open_lock()?;
        match file.try_lock() {
            Ok(()) => Ok(Some(RecoveryLock { file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(cause)) => Err(cause.into()),
        }
    }

    /// Store content once and return its identifier.
    ///
    /// # Errors
    ///
    /// Returns an error if the content exceeds the store's payload limit or cannot
    /// be compressed or persisted without replacing existing bytes.
    pub fn put_content(&self, bytes: &[u8]) -> Result<ContentId> {
        if bytes.len() > MAX_CAS_BYTES {
            return Err(Error::CorruptRecovery(format!(
                "content of {} bytes exceeds the {MAX_CAS_BYTES} byte store limit",
                bytes.len()
            )));
        }
        let id = ContentId::for_bytes(bytes);
        let dir = self.fanout_directory("cas", id, true)?;
        let name = record_name(id);
        if dir.exists(&name)? {
            let existing = read_cas_entry(&dir, &name, id, bytes.len())?;
            if existing != bytes {
                return Err(Error::CorruptRecovery(format!(
                    "immutable record {name} has unexpected content"
                )));
            }
            return Ok(id);
        }
        if self.has_recipe(id)? {
            let mut existing = self.open_packed_reader(id, bytes.len())?;
            let mut provided = Cursor::new(bytes);
            verify_readers_equal(&mut existing, &mut provided, &name)?;
            return Ok(id);
        }

        let compressed = compress_cas(bytes)?;
        if !dir.publish_new(&name, &compressed)? {
            let existing = read_cas_entry(&dir, &name, id, bytes.len())?;
            if existing != bytes {
                return Err(Error::CorruptRecovery(format!(
                    "immutable record {name} has unexpected content"
                )));
            }
            dir.sync()?;
        }
        Ok(id)
    }

    /// Read content and verify that it still matches its identifier.
    ///
    /// # Errors
    ///
    /// Returns an error if the content is absent, unsafe, unreadable, or corrupt.
    pub fn read_content(&self, id: ContentId) -> Result<Vec<u8>> {
        self.read_content_bounded(id, MAX_CAS_BYTES)
    }

    pub(crate) fn read_content_bounded(&self, id: ContentId, limit: usize) -> Result<Vec<u8>> {
        let limit = limit.min(MAX_CAS_BYTES);
        if let Some(dir) = self.open_fanout_if_exists("cas", id)? {
            let name = record_name(id);
            if dir.exists(&name)? {
                return read_cas_entry(&dir, &name, id, limit);
            }
        }
        if self.has_recipe(id)? {
            let mut out = Vec::new();
            self.open_packed_reader(id, limit)?.copy_to(&mut out)?;
            return Ok(out);
        }
        let dir = self.fanout_directory("cas", id, false)?;
        read_cas_entry(&dir, &record_name(id), id, limit)
    }

    /// Report whether a CAS record exists on disk (loose or packed) without decompressing its payload.
    pub(crate) fn has_content(&self, id: ContentId) -> Result<bool> {
        let name = record_name(id);
        if let Some(dir) = self.open_fanout_if_exists("cas", id)?
            && dir.exists(&name)?
        {
            return Ok(true);
        }
        self.has_recipe(id)
    }

    /// Report whether a Format 5 recipe record exists under `recipes/<2>/<62>`.
    pub(crate) fn has_recipe(&self, id: ContentId) -> Result<bool> {
        let Some(dir) = self.open_fanout_if_exists("recipes", id)? else {
            return Ok(false);
        };
        dir.exists(&record_name(id))
    }

    fn open_fanout_if_exists(&self, namespace: &str, id: ContentId) -> Result<Option<Directory>> {
        let hex = id.to_hex();
        let parent = match self.directory.open_child(namespace, true) {
            Ok(dir) => dir,
            Err(Error::Io(cause)) if cause.kind() == io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        match parent.open_child(&hex[..2], true) {
            Ok(dir) => Ok(Some(dir)),
            Err(Error::Io(cause)) if cause.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn open_packed_reader(
        &self,
        id: ContentId,
        limit: usize,
    ) -> Result<PackedCasReader> {
        let recipe_dir = self.fanout_directory("recipes", id, false)?;
        let recipe_bytes = recipe_dir.read(&record_name(id), MAX_RECIPE_BYTES)?;
        let recipe = ChunkRecipe::decode(&recipe_bytes)?;
        let packs_dir = self.directory.open_child("packs", true)?;
        let catalog = Arc::new(PackCatalog::open(&packs_dir)?);
        PackedCasReader::new(packs_dir, catalog, recipe, id, limit)
    }

    /// Pack eligible loose `cas/` records (`>= min_payload_bytes`) into FastCDC+zstd
    /// packfiles (`packs/`) + `recipes/` and remove redundant loose copies.
    ///
    /// # Errors
    ///
    /// Returns an error if reading, chunking, compressing, or verifying any CAS payload fails.
    pub fn pack_loose_cas(&self, min_payload_bytes: u64) -> Result<PackLooseOutcome> {
        pack_loose_cas_entries(&self.directory, min_payload_bytes, true)
    }

    /// Read the rebuildable stat cache, ignoring any corrupt or unknown-version record.
    pub(crate) fn read_stat_cache(&self) -> Option<StatCache> {
        match self.directory.read("statcache", MAX_STAT_CACHE_BYTES) {
            Ok(bytes) => StatCache::decode(&bytes).ok(),
            Err(Error::Io(cause)) if cause.kind() == io::ErrorKind::NotFound => None,
            // Derived data: a cache that cannot be read is simply rebuilt.
            Err(_) => None,
        }
    }

    /// Atomically replace the rebuildable stat cache.
    ///
    /// # Errors
    ///
    /// Returns an error if the cache cannot be encoded or published durably.
    pub(crate) fn write_stat_cache(&self, cache: &StatCache) -> Result<()> {
        let bytes = cache.encode();
        self.directory.write_pointer("statcache", &bytes)
    }

    /// Persist an immutable view and return its identifier.
    ///
    /// # Errors
    ///
    /// Returns an error if the view cannot be encoded within record bounds or
    /// cannot be persisted without replacing existing bytes.
    pub fn put_view(&self, view: &View) -> Result<ContentId> {
        let bytes = view.encode()?;
        let id = ContentId::for_bytes(&bytes);
        self.fanout_directory("views", id, true)?
            .write_immutable(&record_name(id), &bytes)?;
        Ok(id)
    }

    /// Read and validate an immutable view.
    ///
    /// # Errors
    ///
    /// Returns an error if the view is absent, unsafe, corrupt, or cannot be decoded.
    pub fn read_view(&self, id: ContentId) -> Result<View> {
        let bytes = self
            .fanout_directory("views", id, false)?
            .read(&record_name(id), MAX_VIEW_BYTES)?;
        verify_id(id, &bytes, "view")?;
        match self.expected_format {
            Some(format) => View::decode_for(&bytes, format),
            None => View::decode(&bytes),
        }
    }

    /// Persist an immutable operation and return its identifier.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation cannot be encoded within record bounds or
    /// cannot be persisted without replacing existing bytes.
    pub fn put_operation(&self, operation: &Operation) -> Result<ContentId> {
        let bytes = operation.encode()?;
        let id = ContentId::for_bytes(&bytes);
        self.fanout_directory("operations", id, true)?
            .write_immutable(&record_name(id), &bytes)?;
        Ok(id)
    }

    /// Read and validate an immutable operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation is absent, unsafe, corrupt, or cannot be decoded.
    pub fn read_operation(&self, id: ContentId) -> Result<Operation> {
        let bytes = self
            .fanout_directory("operations", id, false)?
            .read(&record_name(id), MAX_OPERATION_BYTES)?;
        verify_id(id, &bytes, "operation")?;
        Operation::decode(&bytes)
    }

    /// Atomically publish an operation as the selected HEAD.
    ///
    /// The selected operation, its immediate parent, and its before/after views
    /// must exist and pass decoding and digest checks.
    ///
    /// # Errors
    ///
    /// Returns an error if any of those records are missing or corrupt, or the
    /// pointer cannot be replaced.
    pub fn set_head(&self, id: ContentId) -> Result<()> {
        let operation = self.read_operation(id)?;
        if let Some(parent) = operation.parent {
            self.read_operation(parent)?;
        }
        self.read_view(operation.before)?;
        if operation.after != operation.before {
            self.read_view(operation.after)?;
        }
        let mut value = id.to_hex().into_bytes();
        value.push(b'\n');
        self.directory.write_pointer("HEAD", &value)
    }

    /// Bind this store to a repository object format so cross-format records are refused.
    #[must_use]
    pub fn with_format(mut self, format: ObjectFormat) -> Self {
        self.expected_format = Some(format);
        self
    }

    /// Return the object format this store is bound to, when known.
    #[must_use]
    pub fn format(&self) -> Option<ObjectFormat> {
        self.expected_format
    }

    /// Read the currently selected operation identifier.
    ///
    /// # Errors
    ///
    /// Returns an error if the pointer is absent or malformed.
    pub fn head(&self) -> Result<ContentId> {
        let value = required_entry(self.directory.read("HEAD", DIGEST_HEX_LEN + 1), "HEAD")?;
        let hex = value
            .strip_suffix(b"\n")
            .ok_or_else(|| Error::CorruptRecovery("git2 HEAD has no newline".to_owned()))?;
        ContentId::from_hex(hex)
    }

    /// Resolve the view selected by the current operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the HEAD operation is absent or corrupt.
    pub fn current_view(&self) -> Result<ContentId> {
        self.read_operation(self.head()?)
            .map(|operation| operation.after)
    }

    /// Resolve an abbreviated operation or view ID against records stored on disk.
    ///
    /// Only the single two-character fanout directory named by the prefix is
    /// inspected. Ambiguous prefixes are refused with the number of matching
    /// records; full 64-character identifiers keep their existing behavior.
    ///
    /// # Errors
    ///
    /// Returns an error if the fanout directory cannot be inspected, or if the
    /// prefix matches zero or more than one stored record.
    pub fn resolve_prefix(&self, kind: RecordKind, prefix: &IdPrefix) -> Result<ContentId> {
        if prefix.is_full() {
            return ContentId::from_hex(prefix.as_hex().as_bytes());
        }
        let hex = prefix.as_hex();
        let parent = self.directory.open_child(kind.directory(), true)?;
        let fanout = &hex[..2];
        let dir = match parent.open_child(fanout, true) {
            Ok(dir) => dir,
            Err(Error::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                return resolve_from_candidates(kind, prefix, std::iter::empty());
            }
            Err(error) => return Err(error),
        };
        let suffix = &hex[2..];
        let mut candidates = Vec::new();
        for (name, _) in dir.entries()? {
            if name.len() != DIGEST_HEX_LEN - 2 || !name.starts_with(suffix) {
                continue;
            }
            let mut full = String::with_capacity(DIGEST_HEX_LEN);
            full.push_str(fanout);
            full.push_str(&name);
            if let Ok(id) = ContentId::from_hex(full.as_bytes()) {
                candidates.push(id);
            }
        }
        resolve_from_candidates(kind, prefix, candidates)
    }

    /// Read the optional collection horizon, the oldest operation still retained.
    ///
    /// A store that has never been collected returns `None`. A malformed horizon
    /// is treated as corruption rather than silently ignored.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptRecovery`] if the record exists but is malformed,
    /// or an I/O error if the store cannot be inspected.
    pub fn horizon(&self) -> Result<Option<ContentId>> {
        let bytes = match self.directory.read(HORIZON_RECORD, DIGEST_HEX_LEN + 1) {
            Ok(bytes) => bytes,
            Err(Error::Io(error)) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let hex = bytes
            .strip_suffix(b"\n")
            .ok_or_else(|| Error::CorruptRecovery("git2 horizon has no newline".to_owned()))?;
        ContentId::from_hex(hex).map(Some)
    }

    /// Publish a collection horizon with the same durability as `HEAD`.
    ///
    /// # Errors
    ///
    /// Returns an error if the pointer cannot be written durably.
    pub(crate) fn write_horizon(&self, id: ContentId) -> Result<()> {
        let mut value = id.to_hex().into_bytes();
        value.push(b'\n');
        self.directory.write_pointer(HORIZON_RECORD, &value)
    }

    /// Walk from `HEAD` back to the root, stopping at the collection horizon.
    ///
    /// The result is ordered newest first. When a horizon exists the named
    /// operation is included but its parent is never read, because a successful
    /// collection may have pruned that parent.
    ///
    /// # Errors
    ///
    /// Returns an error if `HEAD`, a kept operation, or the horizon is missing or corrupt.
    pub fn chain(&self) -> Result<Vec<ContentId>> {
        let horizon = self.horizon()?;
        let mut chain = Vec::new();
        let mut cursor = Some(self.head()?);
        while let Some(id) = cursor {
            let operation = self.read_operation(id)?;
            chain.push(id);
            if horizon == Some(id) {
                break;
            }
            cursor = operation.parent;
        }
        Ok(chain)
    }

    /// Report whether the `pending` directory contains any entry at all.
    ///
    /// Garbage collection refuses debris as well as active transactions: an
    /// interrupted writer may still need any record in that directory.
    ///
    /// # Errors
    ///
    /// Returns an error if the directory cannot be inspected.
    pub fn pending_is_empty(&self) -> Result<bool> {
        Ok(self
            .directory
            .open_child("pending", true)?
            .entries()?
            .is_empty())
    }

    /// Open a top-level namespace directory for read-only scanning.
    pub(crate) fn namespace_dir(&self, name: &str) -> Result<Directory> {
        self.directory.open_child(name, true)
    }

    /// Store the pseudo-state snapshot captured before `operation`.
    pub(crate) fn put_pseudo_snapshot(&self, operation: ContentId, bytes: &[u8]) -> Result<()> {
        self.directory.create_child("pseudo", false)?;
        let dir = self.fanout_directory("pseudo", operation, true)?;
        let hex = operation.to_hex();
        dir.write_pointer(&hex[2..], bytes)
    }

    /// Read the pseudo-state snapshot captured before `operation`, when one was written.
    pub(crate) fn read_pseudo_snapshot(&self, operation: ContentId) -> Result<Option<Vec<u8>>> {
        if !self.directory.exists("pseudo")? {
            return Ok(None);
        }
        let hex = operation.to_hex();
        let parent = self.directory.open_child("pseudo", true)?;
        if !parent.exists(&hex[..2])? {
            return Ok(None);
        }
        let dir = parent.open_child(&hex[..2], true)?;
        if !dir.exists(&hex[2..])? {
            return Ok(None);
        }
        Ok(Some(dir.read(&hex[2..], MAX_OPERATION_BYTES)?))
    }

    /// Return a handle to the store root for read-only scanning.
    pub(crate) fn root_dir(&self) -> Directory {
        self.directory.clone()
    }

    /// Report whether an active or delegated pending transaction record exists.
    ///
    /// # Errors
    ///
    /// Returns an error if the `pending` directory or entry cannot be inspected.
    pub fn has_pending(&self) -> Result<bool> {
        let dir = self.pending_dir()?;
        Ok(dir.exists("active")? || dir.exists("delegated")?)
    }

    pub(crate) fn pending_dir(&self) -> Result<Directory> {
        self.directory.open_child("pending", true)
    }

    /// Open the fanout directory that holds one record, creating it if requested.
    fn fanout_directory(&self, namespace: &str, id: ContentId, create: bool) -> Result<Directory> {
        let hex = id.to_hex();
        let parent = self.directory.open_child(namespace, true)?;
        if create {
            parent.create_child(&hex[..2], false)
        } else {
            parent.open_child(&hex[..2], true)
        }
    }

    /// Stream bytes from `reader` into the content-addressed store.
    ///
    /// Bytes are hashed with SHA-256 and compressed with zlib while being written to a
    /// create-only temporary file in the CAS directory. The record is published under the
    /// computed identifier using the same no-replace discipline as [`Self::put_content`].
    /// If the identifier already exists, the existing record is compared with the streamed
    /// bytes by decompressing both incrementally, without loading either into memory.
    ///
    /// The `limit` caps uncompressed bytes during streaming: a source that grows past it is
    /// refused and any temporary file is removed.
    ///
    /// # Errors
    ///
    /// Returns an error if the stream exceeds `limit`, the source cannot be read, the
    /// compressed record cannot be written or synced, or an existing record differs.
    pub fn put_content_from_reader<R: Read>(
        &self,
        mut reader: R,
        limit: usize,
    ) -> Result<ContentId> {
        let limit = limit.min(MAX_CAS_BYTES);
        let cas = self.directory.open_child("cas", true)?;
        let mut temp = cas.create_temp()?;
        let result = (|| -> Result<ContentId> {
            let mut hasher = Sha256::new();
            {
                // Compression level affects only the encoding, not the RFC 1950 format
                // or the content id; a fast level keeps large streaming captures cheap.
                let mut encoder = ZlibEncoder::new(temp.file(), Compression::fast());
                let mut chunk = vec![0_u8; CAS_STREAM_CHUNK];
                let mut total = 0_usize;
                loop {
                    let read = reader.read(&mut chunk)?;
                    if read == 0 {
                        break;
                    }
                    total = total.checked_add(read).ok_or_else(|| {
                        Error::UnsupportedRepository("streamed content is too large".to_owned())
                    })?;
                    if total > limit {
                        return Err(Error::UnsupportedRepository(format!(
                            "streamed content exceeds the {limit} byte limit"
                        )));
                    }
                    hasher.update(&chunk[..read]);
                    encoder.write_all(&chunk[..read])?;
                }
                encoder.finish()?;
            }
            temp.sync()?;
            let digest = hasher.finalize();
            let mut bytes = [0_u8; DIGEST_LEN];
            bytes.copy_from_slice(&digest);
            let id = ContentId(bytes);
            let dir = self.fanout_directory("cas", id, true)?;
            let name = record_name(id);
            if dir.exists(&name)? {
                verify_cas_equal(&dir, &name, &cas, temp.name(), limit, id)?;
                return Ok(id);
            }
            if self.has_recipe(id)? {
                let mut existing = self.open_packed_reader(id, limit)?;
                let temp_file = cas.open_regular_read(temp.name())?;
                let temp_len = temp_file.metadata()?.len();
                let mut right = CasReader::new(temp_file.take(temp_len), limit, temp_len, id);
                verify_readers_equal(&mut existing, &mut right, &name)?;
                return Ok(id);
            }
            if cas.link_temp_new(temp.name(), dir.as_fd(), &name)? {
                dir.sync()?;
            } else {
                verify_cas_equal(&dir, &name, &cas, temp.name(), limit, id)?;
            }
            Ok(id)
        })();
        if result.is_err() {
            let _ = temp.remove();
        } else {
            temp.remove()?;
        }
        result
    }

    /// Stream CAS content to `writer`, verifying bounds and the content identifier.
    ///
    /// Decompression is incremental and enforces the compressed-size bound, the
    /// uncompressed `limit`, zlib stream end, absence of trailing bytes, Adler-32, and a
    /// final SHA-256 check against `id`. The writer only receives bytes from a verified
    /// record; when used with a staged worktree file, callers publish after this returns.
    ///
    /// # Errors
    ///
    /// Returns an error if the record is absent, unsafe, over a limit, truncated, has
    /// trailing bytes, fails decompression, or does not match `id`.
    pub fn read_content_to_writer<W: Write>(
        &self,
        id: ContentId,
        writer: W,
        limit: usize,
    ) -> Result<u64> {
        self.content_reader(id, limit)?.copy_to(writer)
    }

    /// Verify a CAS record by streaming it without retaining its bytes.
    pub(crate) fn verify_content_bounded(&self, id: ContentId, limit: usize) -> Result<u64> {
        self.content_reader(id, limit)?.copy_to(io::sink())
    }

    /// Open a bounded streaming reader over a loose or packed CAS record.
    pub(crate) fn content_reader(&self, id: ContentId, limit: usize) -> Result<ContentReader> {
        let limit = limit.min(MAX_CAS_BYTES);
        let name = record_name(id);
        if let Some(dir) = self.open_fanout_if_exists("cas", id)?
            && dir.exists(&name)?
        {
            let file = dir.open_regular_read(&name)?;
            let compressed_len = file.metadata()?.len();
            let compressed_limit = (limit as u64).saturating_add(CAS_ZLIB_OVERHEAD as u64);
            if compressed_len > compressed_limit {
                return Err(stream_record_too_large(id, compressed_limit));
            }
            return Ok(ContentReader::Loose(CasReader::new(
                file.take(compressed_len),
                limit,
                compressed_len,
                id,
            )));
        }
        if self.has_recipe(id)? {
            return Ok(ContentReader::Packed(self.open_packed_reader(id, limit)?));
        }
        let dir = self.fanout_directory("cas", id, false)?;
        let file = dir.open_regular_read(&name)?;
        let compressed_len = file.metadata()?.len();
        let compressed_limit = (limit as u64).saturating_add(CAS_ZLIB_OVERHEAD as u64);
        if compressed_len > compressed_limit {
            return Err(stream_record_too_large(id, compressed_limit));
        }
        Ok(ContentReader::Loose(CasReader::new(
            file.take(compressed_len),
            limit,
            compressed_len,
            id,
        )))
    }

    /// Write or update a named checkpoint tag pointing at `view_id`.
    ///
    /// # Errors
    ///
    /// Returns an error if the tag name is invalid, `view_id` does not exist or is
    /// corrupt, the tag already exists without `force`, or durable I/O fails.
    pub fn write_tag(&self, name: &str, view_id: ContentId, force: bool) -> Result<()> {
        validate_tag_name(name)?;
        self.read_view(view_id)?;
        let tags = self.directory.create_child(TAGS_DIR, false)?;
        if !force && tags.exists(name)? {
            return Err(Error::UnsupportedRepository(format!(
                "checkpoint tag {name:?} already exists; pass `--force` to overwrite"
            )));
        }
        let mut value = view_id.to_hex().into_bytes();
        value.push(b'\n');
        tags.write_pointer(name, &value)
    }

    /// Read one named checkpoint tag if present.
    ///
    /// # Errors
    ///
    /// Returns an error if the tag name is invalid or the stored tag pointer is corrupt.
    pub fn read_tag(&self, name: &str) -> Result<Option<ContentId>> {
        validate_tag_name(name)?;
        let Some(tags) = self.tags_dir_optional()? else {
            return Ok(None);
        };
        let bytes = match tags.read(name, DIGEST_HEX_LEN + 1) {
            Ok(bytes) => bytes,
            Err(Error::Io(error)) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        parse_pointer_id(&bytes, &format!("tag {name:?}")).map(Some)
    }

    /// List all named checkpoint tags sorted lexicographically by name.
    ///
    /// # Errors
    ///
    /// Returns an error if `tags/` or any tag record is unreadable or corrupt.
    pub fn list_tags(&self) -> Result<Vec<(String, ContentId)>> {
        let Some(tags) = self.tags_dir_optional()? else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for (name, kind) in tags.entries()? {
            if name.starts_with("tmp_git2_") {
                continue;
            }
            if !kind.is_file() {
                return Err(Error::CorruptRecovery(format!(
                    "unexpected non-file tag entry {name:?}"
                )));
            }
            validate_tag_name(&name)?;
            let bytes = tags.read(&name, DIGEST_HEX_LEN + 1)?;
            let view_id = parse_pointer_id(&bytes, &format!("tag {name:?}"))?;
            out.push((name, view_id));
        }
        Ok(out)
    }

    /// Delete a named checkpoint tag and return the view ID it pointed to.
    ///
    /// # Errors
    ///
    /// Returns an error if `name` is invalid, absent, or corrupt, or unlinking fails.
    pub fn delete_tag(&self, name: &str) -> Result<ContentId> {
        validate_tag_name(name)?;
        let Some(view_id) = self.read_tag(name)? else {
            return Err(Error::UnsupportedRepository(format!(
                "checkpoint tag {name:?} does not exist"
            )));
        };
        let tags = self.directory.open_child(TAGS_DIR, true)?;
        tags.remove_if_exists(name)?;
        Ok(view_id)
    }

    /// Resolve either a named checkpoint tag or a full/abbreviated view ID prefix.
    ///
    /// # Errors
    ///
    /// Returns an error if `raw` does not match an existing tag or unique stored view ID.
    pub fn resolve_view_ref(&self, raw: &str) -> Result<ContentId> {
        if validate_tag_name(raw).is_ok()
            && let Some(view_id) = self.read_tag(raw)?
        {
            return Ok(view_id);
        }
        let prefix = IdPrefix::parse(raw.as_bytes())?;
        self.resolve_prefix(RecordKind::View, &prefix)
    }

    pub(crate) fn tags_dir_optional(&self) -> Result<Option<Directory>> {
        match self.directory.open_child(TAGS_DIR, true) {
            Ok(dir) => Ok(Some(dir)),
            Err(Error::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

fn parse_pointer_id(bytes: &[u8], label: &str) -> Result<ContentId> {
    let hex = bytes
        .strip_suffix(b"\n")
        .ok_or_else(|| Error::CorruptRecovery(format!("git2 {label} has no newline")))?;
    ContentId::from_hex(hex)
}

fn required_entry<T>(entry: Result<T>, name: &str) -> Result<T> {
    entry.map_err(|error| match error {
        Error::Io(cause) if cause.kind() == io::ErrorKind::NotFound => Error::CorruptRecovery(
            format!("incomplete .git/git2 store: missing {name}. Archive the entire directory separately before adopting again"),
        ),
        error => error,
    })
}

/// The record's file name inside its fanout directory.
fn record_name(id: ContentId) -> String {
    id.to_hex()[2..].to_owned()
}

#[cfg(test)]
mod tests {
    use super::codec::{
        MAX_RECORDS, OPERATION_MAGIC, RETAINED_OBJECT_BYTES, SHA1_OID_LEN, VIEW_MAGIC,
    };
    use super::*;
    use crate::object::GitOid;

    fn sample_view(content: ContentId) -> View {
        View {
            head: BString::from(b"ref: refs/heads/main\n".to_vec()),
            refs: vec![(
                BString::from(b"refs/heads/main".to_vec()),
                BString::from(b"0000000000000000000000000000000000000000\n".to_vec()),
            )],
            index: Some(content),
            files: vec![FileRecord {
                path: BString::from(vec![b'n', 0xff]),
                kind: FileKind::Executable,
                content,
            }],
            retained_objects: Vec::new(),
            object_format: ObjectFormat::Sha1,
            ref_storage: crate::recovery::RefStorage::Files,
            shallow_oids: Vec::new(),
            conflict_pseudo: Vec::new(),
        }
    }

    #[test]
    fn view_round_trips_non_utf8_paths() {
        let view = sample_view(ContentId::for_bytes(b"content"));
        assert_eq!(View::decode(&view.encode().unwrap()).unwrap(), view);
    }

    #[test]
    fn content_and_views_are_deduplicated_and_verified() {
        let directory = tempfile::tempdir().unwrap();
        let store = RecoveryStore::initialize(directory.path(), CapturePolicy::default()).unwrap();
        assert_eq!(store.policy().unwrap(), CapturePolicy::default());
        let content = store.put_content(b"same bytes").unwrap();
        assert_eq!(store.put_content(b"same bytes").unwrap(), content);
        assert_eq!(store.read_content(content).unwrap(), b"same bytes");

        let view = sample_view(content);
        let id = store.put_view(&view).unwrap();
        assert_eq!(store.put_view(&view).unwrap(), id);
        assert_eq!(store.read_view(id).unwrap(), view);

        let operation = Operation {
            parent: None,
            before: id,
            after: id,
            kind: OperationKind::Adopt,
            timestamp_seconds: 123,
            message: None,
        };
        let operation_id = store.put_operation(&operation).unwrap();
        assert_eq!(store.read_operation(operation_id).unwrap(), operation);
        store.set_head(operation_id).unwrap();
        assert_eq!(store.head().unwrap(), operation_id);
        assert_eq!(store.current_view().unwrap(), id);
    }

    #[test]
    fn malformed_views_are_rejected() {
        let view = sample_view(ContentId::for_bytes(b"content"));
        let mut encoded = view.encode().unwrap();
        encoded.pop();
        assert!(matches!(
            View::decode(&encoded),
            Err(Error::CorruptRecovery(_))
        ));
    }

    #[test]
    fn view_truncations_are_refused() {
        let view = sample_view(ContentId::for_bytes(b"content"));
        let encoded = view.encode().unwrap();
        for end in 0..encoded.len() {
            assert!(
                View::decode(&encoded[..end]).is_err(),
                "truncation at {end}"
            );
        }
        assert_eq!(View::decode(&encoded).unwrap(), view);
    }

    #[test]
    fn advisory_lock_excludes_a_second_writer() {
        let directory = tempfile::tempdir().unwrap();
        let store = RecoveryStore::initialize(directory.path(), CapturePolicy::default()).unwrap();
        let first = store.try_lock().unwrap();
        assert!(store.try_lock().is_err());
        drop(first);
        assert!(store.try_lock().is_ok());
    }

    #[test]
    fn retained_objects_round_trip_and_reject_disorder() {
        let mut view = sample_view(ContentId::for_bytes(b"content"));
        view.retained_objects = vec![
            RetainedObject {
                oid: GitOid::from_bytes([0x11; SHA1_OID_LEN]),
                content: ContentId::for_bytes(b"first"),
            },
            RetainedObject {
                oid: GitOid::from_bytes([0x22; SHA1_OID_LEN]),
                content: ContentId::for_bytes(b"second"),
            },
        ];
        assert_eq!(View::decode(&view.encode().unwrap()).unwrap(), view);

        let mut descending = view.clone();
        descending.retained_objects.reverse();
        assert!(descending.encode().is_err());

        let mut encoded = view.encode().unwrap();
        let first_oid = encoded.len() - RETAINED_OBJECT_BYTES * 2;
        encoded[first_oid] = 0xff;
        assert!(View::decode(&encoded).is_err());
    }

    #[test]
    fn view_counts_are_bounded_by_remaining_bytes() {
        let mut claimed = VIEW_MAGIC.to_vec();
        claimed.extend_from_slice(&0_u64.to_le_bytes());
        claimed.extend_from_slice(&(MAX_RECORDS as u64).to_le_bytes());
        assert!(View::decode(&claimed).is_err());

        let mut oversize = sample_view(ContentId::for_bytes(b"content"));
        oversize.head = vec![0; MAX_FIELD_BYTES + 1].into();
        assert!(oversize.encode().is_err());
    }

    #[test]
    fn operations_are_bounded_and_reject_unknown_kinds() {
        let id = ContentId::for_bytes(b"view");
        let operation = Operation {
            parent: None,
            before: id,
            after: id,
            kind: OperationKind::Git2(vec![b'x'; MAX_OPERATION_BYTES].into()),
            timestamp_seconds: 0,
            message: None,
        };
        assert!(operation.encode().is_err());

        let mut huge = vec![0; MAX_OPERATION_BYTES + 1];
        huge[..OPERATION_MAGIC.len()].copy_from_slice(OPERATION_MAGIC);
        assert!(Operation::decode(&huge).is_err());

        let adopt = Operation {
            parent: None,
            before: id,
            after: id,
            kind: OperationKind::Adopt,
            timestamp_seconds: 0,
            message: None,
        };
        let mut unknown = adopt.encode().unwrap();
        let kind_byte = unknown.len() - 1;
        unknown[kind_byte] = 7;
        assert!(Operation::decode(&unknown).is_err());
    }

    #[test]
    fn policy_records_round_trip_within_bounds() {
        let record = policy_record(CapturePolicy::default());
        assert_eq!(parse_policy(&record).unwrap(), CapturePolicy::default());

        let mut tampered = record;
        *tampered.last_mut().unwrap() = 1;
        assert!(parse_policy(&tampered).is_err());

        assert!(CapturePolicy { max_file_bytes: 0 }.validate().is_ok());
        assert!(
            CapturePolicy {
                max_file_bytes: CapturePolicy::MAX_FILE_BYTES
            }
            .validate()
            .is_ok()
        );
        assert!(
            CapturePolicy {
                max_file_bytes: CapturePolicy::MAX_FILE_BYTES + 1
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn initialize_is_exclusive_and_preserves_legacy_stores() {
        for (marker, expected) in [
            (b"1\n".as_slice(), '1'),
            (b"2\n".as_slice(), '2'),
            (b"3\n".as_slice(), '3'),
        ] {
            let git_dir = tempfile::tempdir().unwrap();
            let root = git_dir.path().join("git2");
            std::fs::create_dir(&root).unwrap();
            std::fs::write(root.join("format"), marker).unwrap();
            assert!(RecoveryStore::initialize(git_dir.path(), CapturePolicy::default()).is_err());
            assert!(matches!(
                RecoveryStore::open(git_dir.path()),
                Err(Error::UnsupportedRepository(message)) if message.contains(expected)
            ));
            assert_eq!(std::fs::read(root.join("format")).unwrap(), marker);
            assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
        }
    }

    #[test]
    fn cas_bounded_read_rejects_decompression_over_limit() {
        let git_dir = tempfile::tempdir().unwrap();
        let store = RecoveryStore::initialize(git_dir.path(), CapturePolicy::default()).unwrap();
        let payload = vec![0_u8; 16_384];
        let id = store.put_content(&payload).unwrap();
        assert!(matches!(
            store.read_content_bounded(id, 1024),
            Err(Error::CorruptRecovery(_))
        ));
        assert_eq!(store.read_content_bounded(id, 16_384).unwrap(), payload);
    }

    #[test]
    fn initialize_refuses_oversize_policy_before_touching_disk() {
        let git_dir = tempfile::tempdir().unwrap();
        assert!(
            RecoveryStore::initialize(
                git_dir.path(),
                CapturePolicy {
                    max_file_bytes: CapturePolicy::MAX_FILE_BYTES + 1
                },
            )
            .is_err()
        );
        assert!(!git_dir.path().join("git2").exists());
    }

    #[test]
    fn exists_reports_store_presence_without_creating_it() {
        let git_dir = tempfile::tempdir().unwrap();
        assert!(!RecoveryStore::exists(git_dir.path()).unwrap());
        RecoveryStore::initialize(git_dir.path(), CapturePolicy::default()).unwrap();
        assert!(RecoveryStore::exists(git_dir.path()).unwrap());
        assert_eq!(
            std::fs::read_dir(git_dir.path().join("git2"))
                .unwrap()
                .count(),
            8
        );
    }

    #[test]
    fn horizon_stops_the_chain_before_a_pruned_parent() {
        let git_dir = tempfile::tempdir().unwrap();
        let store = RecoveryStore::initialize(git_dir.path(), CapturePolicy::default()).unwrap();
        let view = store
            .put_view(&sample_view(ContentId::for_bytes(b"content")))
            .unwrap();
        let root = store
            .put_operation(&Operation {
                parent: None,
                before: view,
                after: view,
                kind: OperationKind::Adopt,
                timestamp_seconds: 1,
                message: None,
            })
            .unwrap();
        let child = store
            .put_operation(&Operation {
                parent: Some(root),
                before: view,
                after: view,
                kind: OperationKind::Git2(BString::from(b"add".to_vec())),
                timestamp_seconds: 2,
                message: None,
            })
            .unwrap();
        store.set_head(child).unwrap();
        assert_eq!(store.chain().unwrap(), vec![child, root]);
        store.write_horizon(child).unwrap();
        assert_eq!(store.horizon().unwrap(), Some(child));
        assert_eq!(store.chain().unwrap(), vec![child]);
        // Simulate a successful collection of the parent.
        let hex = root.to_hex();
        let parent_path = git_dir
            .path()
            .join("git2/operations")
            .join(&hex[..2])
            .join(&hex[2..]);
        std::fs::remove_file(parent_path).unwrap();
        assert_eq!(store.chain().unwrap(), vec![child]);
        assert!(store.read_operation(root).is_err());
    }

    #[test]
    fn set_head_requires_the_referenced_views() {
        let git_dir = tempfile::tempdir().unwrap();
        let store = RecoveryStore::initialize(git_dir.path(), CapturePolicy::default()).unwrap();
        let missing = ContentId::for_bytes(b"missing view");
        let operation_id = store
            .put_operation(&Operation {
                parent: None,
                before: missing,
                after: missing,
                kind: OperationKind::Adopt,
                timestamp_seconds: 0,
                message: None,
            })
            .unwrap();
        assert!(store.set_head(operation_id).is_err());
        assert!(store.head().is_err());
    }
}
