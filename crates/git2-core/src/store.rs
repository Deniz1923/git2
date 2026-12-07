//! Loose-object storage with packed-object reads delegated to gix.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;

use crate::object::{
    GitOid, ObjectFormat, ObjectHasher, ObjectKind, RawObject, canonical_object_parts,
    hash_object_in,
};
use crate::{Error, Result};

#[cfg(unix)]
mod packed;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Decoded objects are cached per reader so a history walk does not re-inflate identical trees.
const MAX_OBJECT_CACHE_BYTES: usize = 32 * 1024 * 1024;
/// Cap the cache by entry count as well: many tiny trees must not pin one hash-map node each.
const MAX_OBJECT_CACHE_ENTRIES: usize = 4096;

/// Access to a Git repository's object database.
pub struct ObjectStore {
    repository: gix::Repository,
    git_dir: PathBuf,
    format: ObjectFormat,
}

impl ObjectStore {
    /// Discover a repository from `path` or one of its parents.
    ///
    /// # Errors
    ///
    /// Returns an error if no repository is found or its object format is unsupported.
    pub fn discover(path: impl AsRef<Path>) -> Result<Self> {
        #[cfg(unix)]
        let repository = crate::repository::discover_gix(path.as_ref())?;
        #[cfg(not(unix))]
        let repository =
            gix::discover(path.as_ref()).map_err(|error| Error::Gix(error.to_string()))?;
        Self::from_repository(repository)
    }

    /// Open a repository at the exact worktree or Git-directory path.
    ///
    /// # Errors
    ///
    /// Returns an error if `path` is not a repository or its object format is unsupported.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let repository = gix::open(path.as_ref()).map_err(|error| Error::Gix(error.to_string()))?;
        Self::from_repository(repository)
    }

    pub(crate) fn from_repository(repository: gix::Repository) -> Result<Self> {
        let format = ObjectFormat::from_gix(repository.object_hash())?;
        // Loose and packed objects always live in the common dir. For a linked worktree
        // `repository.path()` is the per-worktree git dir, which has no `objects/`.
        let git_dir = repository.common_dir().to_path_buf();
        Ok(Self {
            repository,
            git_dir,
            format,
        })
    }

    /// Return the Git directory that owns the object database (the common dir).
    #[must_use]
    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// Return the repository's object format.
    #[must_use]
    pub fn object_format(&self) -> ObjectFormat {
        self.format
    }

    /// Read an object, using the loose format directly and gix as a packed-object fallback.
    ///
    /// # Errors
    ///
    /// Returns an error if the object is absent, corrupt, or cannot be read.
    pub fn read(&self, id: GitOid) -> Result<RawObject> {
        let loose_path = self.loose_path(id);
        match fs::symlink_metadata(&loose_path) {
            Ok(meta) => {
                if !meta.file_type().is_file() {
                    return Err(Error::CorruptObject(format!(
                        "loose object {id} is not a regular file"
                    )));
                }
                return read_loose(&loose_path, id);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }

        let object = self
            .repository
            .try_find_object(gix::hash::ObjectId::from_bytes_or_panic(id.as_slice()))
            .map_err(|error| Error::Gix(error.to_string()))?
            .ok_or(Error::ObjectNotFound(id))?;
        Ok(RawObject {
            kind: from_gix_kind(object.kind),
            data: object.data.clone(),
        })
    }

    /// Use only local loose and indexed pack files, without replacement refs.
    #[cfg(unix)]
    pub(crate) fn bounded_reader(&self, limit: usize) -> Result<BoundedReader> {
        let objects_dir = self.git_dir.join("objects");
        if !fs::symlink_metadata(&objects_dir)?.is_dir() {
            return Err(Error::UnsupportedRepository(
                "Git objects must live in a real objects directory".to_owned(),
            ));
        }
        Ok(BoundedReader {
            root: crate::paths::CheckedRoot::open(&objects_dir)?,
            objects_dir,
            packs: None,
            cache: crate::bounded_cache::BoundedCache::new(
                MAX_OBJECT_CACHE_ENTRIES,
                MAX_OBJECT_CACHE_BYTES,
            ),
            limit,
            format: self.format,
        })
    }

    /// Write a canonical loose object atomically and return its identifier.
    ///
    /// # Errors
    ///
    /// Returns an error if the object cannot be compressed or persisted.
    pub fn write(&self, object: &RawObject) -> Result<GitOid> {
        let id = object.id_in(self.format);
        let target = self.loose_path(id);
        match fs::symlink_metadata(&target) {
            Ok(meta) if meta.file_type().is_file() => {
                read_loose(&target, id)?;
                return Ok(id);
            }
            Ok(_) => {
                return Err(Error::CorruptObject(format!(
                    "loose object {id} is not a regular file"
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }

        let parent = target
            .parent()
            .ok_or_else(|| Error::CorruptObject("loose object path has no parent".to_owned()))?;
        let objects_dir = self.git_dir.join("objects");
        match fs::symlink_metadata(&objects_dir) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => {
                return Err(Error::UnsupportedRepository(
                    "Git objects must live in a real objects directory".to_owned(),
                ));
            }
            Err(error) => return Err(error.into()),
        }
        let parent_created = match fs::symlink_metadata(parent) {
            Ok(meta) if meta.file_type().is_dir() => false,
            Ok(_) => {
                return Err(Error::CorruptObject(format!(
                    "loose object directory {} is not a directory",
                    parent.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(parent)?;
                true
            }
            Err(error) => return Err(error.into()),
        };

        let compressed = compress(&object.canonical_bytes())?;
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temporary = parent.join(format!("tmp_obj_{}_{}", std::process::id(), counter));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(&compressed)?;
        file.sync_all()?;
        drop(file);

        match fs::rename(&temporary, &target) {
            Ok(()) => {}
            Err(error) => {
                let _ = fs::remove_file(&temporary);
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::PermissionDenied
                ) && fs::symlink_metadata(&target).is_ok_and(|meta| meta.file_type().is_file())
                {
                    read_loose(&target, id)?;
                } else {
                    return Err(error.into());
                }
            }
        }

        File::open(parent)?.sync_all()?;
        if parent_created {
            File::open(&objects_dir)?.sync_all()?;
        }
        Ok(id)
    }

    /// Write a loose object by streaming its canonical bytes from `reader`.
    ///
    /// The canonical bytes are compressed into a create-only temporary file while a
    /// SHA-1 digest is computed incrementally. The object is published only after the
    /// digest matches `expected`, so corrupt data never becomes a visible loose object.
    ///
    /// # Errors
    ///
    /// Returns an error if the object already exists with different bytes, the stream
    /// exceeds `limit`, cannot be read or compressed, or hashes to another identifier.
    // Mirrors `write`'s durability checks while streaming; keeping them inline avoids
    // duplicating the loose-object publication protocol in a second helper.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn write_canonical_from_reader<R: Read>(
        &self,
        expected: GitOid,
        mut reader: R,
        limit: usize,
    ) -> Result<()> {
        let target = self.loose_path(expected);
        match fs::symlink_metadata(&target) {
            Ok(meta) if meta.file_type().is_file() => {
                read_loose(&target, expected)?;
                return Ok(());
            }
            Ok(_) => {
                return Err(Error::CorruptObject(format!(
                    "loose object {expected} is not a regular file"
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let parent = target
            .parent()
            .ok_or_else(|| Error::CorruptObject("loose object path has no parent".to_owned()))?;
        let objects_dir = self.git_dir.join("objects");
        match fs::symlink_metadata(&objects_dir) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(Error::UnsupportedRepository(
                    "Git objects must live in a real objects directory".to_owned(),
                ));
            }
            Err(error) => return Err(error.into()),
        }
        let parent_created = match fs::symlink_metadata(parent) {
            Ok(meta) if meta.is_dir() => false,
            Ok(_) => {
                return Err(Error::CorruptObject(format!(
                    "loose object directory {} is not a directory",
                    parent.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(parent)?;
                true
            }
            Err(error) => return Err(error.into()),
        };

        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temporary = parent.join(format!("tmp_obj_{}_{}", std::process::id(), counter));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        let outcome = (|| -> Result<()> {
            let mut hasher = ObjectHasher::new(self.format);
            {
                let mut encoder = ZlibEncoder::new(&mut file, Compression::fast());
                let mut chunk = vec![0_u8; 64 * 1024];
                let mut total = 0_usize;
                loop {
                    let read = reader.read(&mut chunk)?;
                    if read == 0 {
                        break;
                    }
                    total = total.checked_add(read).ok_or_else(|| {
                        Error::CorruptObject("streamed loose object is too large".to_owned())
                    })?;
                    if total > limit {
                        return Err(Error::CorruptObject(format!(
                            "streamed loose object exceeds the {limit} byte limit"
                        )));
                    }
                    hasher.update(&chunk[..read]);
                    encoder.write_all(&chunk[..read])?;
                }
                encoder.finish()?;
            }
            file.sync_all()?;
            if hasher.finish() != expected {
                return Err(Error::CorruptObject(format!(
                    "streamed loose object {expected} did not match its identifier"
                )));
            }
            Ok(())
        })();
        drop(file);
        if outcome.is_err() {
            let _ = fs::remove_file(&temporary);
            return outcome;
        }
        match fs::rename(&temporary, &target) {
            Ok(()) => {}
            Err(error) => {
                let _ = fs::remove_file(&temporary);
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::PermissionDenied
                ) && fs::symlink_metadata(&target).is_ok_and(|meta| meta.file_type().is_file())
                {
                    read_loose(&target, expected)?;
                } else {
                    return Err(error.into());
                }
            }
        }
        File::open(parent)?.sync_all()?;
        if parent_created {
            File::open(&objects_dir)?.sync_all()?;
        }
        Ok(())
    }

    fn loose_path(&self, id: GitOid) -> PathBuf {
        let hex = id.to_hex();
        self.git_dir.join("objects").join(&hex[..2]).join(&hex[2..])
    }
}

pub(crate) fn from_gix_kind(kind: gix::objs::Kind) -> ObjectKind {
    match kind {
        gix::objs::Kind::Blob => ObjectKind::Blob,
        gix::objs::Kind::Tree => ObjectKind::Tree,
        gix::objs::Kind::Commit => ObjectKind::Commit,
        gix::objs::Kind::Tag => ObjectKind::Tag,
    }
}

#[cfg(unix)]
pub(crate) struct BoundedReader {
    root: crate::paths::CheckedRoot,
    objects_dir: PathBuf,
    packs: Option<packed::PackedObjects>,
    cache: crate::bounded_cache::BoundedCache<GitOid, std::sync::Arc<RawObject>>,
    limit: usize,
    format: ObjectFormat,
}

#[cfg(unix)]
impl BoundedReader {
    /// Return the repository object format used by this reader.
    pub(crate) fn read_expected(&mut self, id: GitOid, expected: ObjectKind) -> Result<Vec<u8>> {
        let obj = self.read_shared(id)?;
        if obj.kind != expected {
            return Err(Error::CorruptObject(format!(
                "object {id} is a {}, expected {expected}",
                obj.kind
            )));
        }
        Ok(obj.data.clone())
    }

    pub(crate) fn unique_prefix(&mut self, id: GitOid, min_len: usize) -> String {
        let full = id.to_hex().clone();
        let start = min_len.max(4).min(full.len());
        for len in start..=full.len() {
            let prefix = &full[..len];
            if self.lookup_abbreviated(prefix).ok().flatten() == Some(id) {
                return prefix.to_owned();
            }
        }
        full
    }

    pub(crate) fn format(&self) -> ObjectFormat {
        self.format
    }

    pub(crate) fn read(&mut self, id: GitOid) -> Result<RawObject> {
        Ok((*self.read_shared(id)?).clone())
    }

    /// Read an object without copying cached bytes. Callers that only borrow the payload (for
    /// example the repeated tree walks in `log --name-status`) avoid a full object copy per hit.
    pub(crate) fn read_shared(&mut self, id: GitOid) -> Result<std::sync::Arc<RawObject>> {
        if let Some(object) = self.cache.get(&id) {
            return Ok(std::sync::Arc::clone(object));
        }
        let result = match self.read_physical(id) {
            Err(Error::ObjectNotFound(_))
                if gix::hash::ObjectId::from_bytes_or_panic(id.as_slice()).is_empty_tree() =>
            {
                Ok(RawObject {
                    kind: ObjectKind::Tree,
                    data: Vec::new(),
                })
            }
            other => other,
        }?;
        let object = std::sync::Arc::new(result);
        if object.data.len() <= MAX_OBJECT_CACHE_BYTES {
            let bytes = object
                .data
                .len()
                .saturating_add(std::mem::size_of::<RawObject>());
            self.cache.insert(id, std::sync::Arc::clone(&object), bytes);
        }
        Ok(object)
    }

    /// Resolve a unique abbreviated hexadecimal object ID against loose and packed objects.
    ///
    /// gix's own prefix lookup cannot represent a SHA-256 prefix shorter than a full object ID,
    /// so git2 resolves prefixes using the repository's actual object format.
    ///
    /// # Errors
    ///
    /// Returns an error if an object directory or pack index cannot be read, or if the prefix
    /// is ambiguous.
    pub(crate) fn lookup_abbreviated(&mut self, hex: &str) -> Result<Option<GitOid>> {
        if hex.len() < 4
            || hex.len() >= self.format.hex_len()
            || !hex.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Ok(None);
        }
        let prefix = gix::hash::Prefix::from_hex(hex).map_err(|error| {
            Error::UnsupportedRepository(format!("invalid abbreviated object ID {hex:?}: {error}"))
        })?;
        let mut candidates = std::collections::BTreeSet::new();

        let empty_tree = hash_object_in(ObjectKind::Tree, b"", self.format);
        if empty_tree.to_hex().starts_with(hex) {
            candidates.insert(empty_tree);
        }

        let bytes = hex.as_bytes();
        let loose_dirs = if bytes.len() <= 2 {
            self.root.list_dir_entries(b"")?
        } else {
            vec![(
                bstr::BString::from(&bytes[..2]),
                crate::paths::PathEntryKind::Directory,
            )]
        };
        for (dir, kind) in loose_dirs {
            if kind != crate::paths::PathEntryKind::Directory {
                continue;
            }
            if bytes.len() <= 2 && !dir.as_slice().starts_with(bytes) {
                continue;
            }
            for (name, entry_kind) in self.root.list_dir_entries(dir.as_slice())? {
                if entry_kind == crate::paths::PathEntryKind::Directory {
                    continue;
                }
                let mut full = Vec::with_capacity(self.format.hex_len());
                full.extend_from_slice(dir.as_slice());
                full.extend_from_slice(name.as_slice());
                if full.len() == self.format.hex_len()
                    && full.starts_with(bytes)
                    && full.iter().all(u8::is_ascii_hexdigit)
                    && let Ok(oid) = GitOid::from_hex_for(&full, self.format)
                {
                    candidates.insert(oid);
                }
            }
        }

        self.ensure_packs()?;
        if let Some(packs) = &self.packs {
            candidates.extend(packs.lookup_prefix(prefix)?);
        }
        // A repack during this process can move an object into a pack that did not exist when
        // this reader first opened its pack list. Retry once against a fresh list on a miss.
        if candidates.is_empty() {
            self.refresh_packs()?;
            if let Some(packs) = &self.packs {
                candidates.extend(packs.lookup_prefix(prefix)?);
            }
        }

        match candidates.len() {
            0 => Ok(None),
            1 => Ok(candidates.into_iter().next()),
            count => Err(Error::UnsupportedRepository(format!(
                "ambiguous object ID prefix {hex:?} matches {count} objects"
            ))),
        }
    }

    pub(crate) fn read_physical(&mut self, id: GitOid) -> Result<RawObject> {
        let hex = id.to_hex();
        let path = format!("{}/{}", &hex[..2], &hex[2..]);
        // A cheap existence check avoids the checked path traversal for the common case of an
        // object that only exists in a pack. If anything at the loose path needs inspection (a
        // file, directory, or symlinked parent), the checked read below still has the final say.
        let loose_path = self.objects_dir.join(&hex[..2]).join(&hex[2..]);
        let inspect_loose = !matches!(
            fs::symlink_metadata(&loose_path),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                )
        );
        // Allow zlib framing/expansion overhead for incompressible payloads.
        let compressed_limit = (self.limit + 1024 * 1024) as u64;
        if inspect_loose
            && let Some(entry) = self.root.read_entry(path.as_bytes(), compressed_limit)?
        {
            if entry.kind == crate::recovery::FileKind::Symlink {
                return Err(Error::CorruptObject(format!(
                    "loose object {id} is a symlink"
                )));
            }
            return decode_loose(entry.bytes.as_slice(), id, Some(self.limit));
        }
        let object = self.read_packed(id)?.ok_or(Error::ObjectNotFound(id))?;
        verify_object_id(&object, id)?;
        Ok(object)
    }

    fn ensure_packs(&mut self) -> Result<()> {
        if self.packs.is_none() {
            self.refresh_packs()?;
        }
        Ok(())
    }

    fn refresh_packs(&mut self) -> Result<()> {
        self.packs = Some(packed::PackedObjects::open(
            &self.objects_dir,
            self.limit,
            self.format,
        )?);
        Ok(())
    }

    /// Read from the pack list, refreshing it once when the cached list misses.
    ///
    /// Git rescans the object database after an on-disk miss so a concurrent repack/gc cannot
    /// make objects disappear from an already-open reader.
    fn read_packed(&mut self, id: GitOid) -> Result<Option<RawObject>> {
        // The all-zero ID never exists; avoid a pointless pack rescan for deleted reflog entries.
        if id.as_slice().iter().all(|byte| *byte == 0) {
            return Ok(None);
        }
        self.ensure_packs()?;
        let first = self
            .packs
            .as_mut()
            .expect("packs were just opened")
            .read(id);
        if let Ok(Some(object)) = first {
            return Ok(Some(object));
        }
        // A miss or a stale-pack error is retried against a freshly scanned pack list.
        self.refresh_packs()?;
        self.packs
            .as_mut()
            .expect("packs were just opened")
            .read(id)
    }
}

fn read_loose(path: &Path, expected: GitOid) -> Result<RawObject> {
    let file = File::open(path)?;
    decode_loose(file, expected, None)
}

fn decode_loose(input: impl Read, expected: GitOid, limit: Option<usize>) -> Result<RawObject> {
    let mut decoder = ZlibDecoder::new(input);
    let mut canonical = Vec::new();
    if let Some(limit) = limit {
        let canonical_limit = limit + 32;
        decoder
            .take(canonical_limit as u64 + 1)
            .read_to_end(&mut canonical)?;
        if canonical.len() > canonical_limit {
            return Err(object_too_large(expected, limit));
        }
    } else {
        decoder.read_to_end(&mut canonical)?;
    }
    let (kind, data) = canonical_object_parts(&canonical)?;
    if let Some(limit) = limit
        && data.len() > limit
    {
        return Err(object_too_large(expected, limit));
    }
    let object = RawObject {
        kind,
        data: data.to_vec(),
    };
    verify_object_id(&object, expected)?;
    Ok(object)
}

fn object_too_large(id: GitOid, limit: usize) -> Error {
    Error::UnsupportedRepository(format!(
        "Git object {id} exceeds the {limit} byte retention limit"
    ))
}

fn verify_object_id(object: &RawObject, expected: GitOid) -> Result<()> {
    let actual = object.id_in(expected.format());
    if actual != expected {
        return Err(Error::CorruptObject(format!(
            "Git object {expected} has content that hashes to {actual}"
        )));
    }
    Ok(())
}

fn compress(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(bytes)?;
    Ok(encoder.finish()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loose_retention_refuses_payloads_over_its_budget() {
        let object = RawObject {
            kind: ObjectKind::Blob,
            data: vec![b'x'; 256],
        };
        let compressed = compress(&object.canonical_bytes()).unwrap();
        assert!(matches!(
            decode_loose(compressed.as_slice(), object.id(), Some(16)),
            Err(Error::UnsupportedRepository(_))
        ));
        assert_eq!(
            decode_loose(compressed.as_slice(), object.id(), Some(256)).unwrap(),
            object
        );
    }

    #[cfg(unix)]
    #[test]
    fn reader_refreshes_its_pack_list_after_a_repack() {
        use std::process::Command;

        let directory = tempfile::tempdir().unwrap();
        let run = |arguments: &[&str]| {
            let output = Command::new("git")
                .args(arguments)
                .current_dir(directory.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {arguments:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            output
        };
        run(&["init", "--quiet", "-b", "main"]);
        run(&["config", "user.name", "Test"]);
        run(&["config", "user.email", "test@example.invalid"]);
        fs::write(directory.path().join("a"), b"one\n").unwrap();
        fs::write(directory.path().join("b"), b"two\n").unwrap();
        run(&["add", "-A"]);
        run(&["commit", "--quiet", "-m", "one"]);
        let head = String::from_utf8(run(&["rev-parse", "HEAD"]).stdout)
            .unwrap()
            .trim()
            .to_owned();
        let head = GitOid::from_hex(head.as_bytes()).unwrap();

        let store = ObjectStore::open(directory.path()).unwrap();
        let mut reader = store.bounded_reader(1024 * 1024).unwrap();
        // Populate the cached (currently empty) pack list while the objects are all loose.
        assert_eq!(reader.lookup_abbreviated("dead").unwrap(), None);
        run(&["gc", "--quiet", "--prune=now"]);

        let object = reader.read(head).expect("committed object after repack");
        assert_eq!(object.kind, ObjectKind::Commit);
    }
}
