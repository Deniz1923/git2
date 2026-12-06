//! Format 5 FastCDC+zstd chunk packfiles (`.g2p`), pack indexes (`.g2i`),
//! and chunk recipes (`git2-recipe\0\x01`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::sync::Arc;

use crc32fast::Hasher as Crc32Hasher;
use sha2::{Digest as _, Sha256};

use super::cdc::{CDC_MAX_SIZE, FastCdc};
use super::codec::{
    ContentId, DIGEST_HEX_LEN, DIGEST_LEN, MAX_CAS_BYTES, add_sizes, take_byte, take_exact,
};
use super::disk::{Directory, TempFile};
use crate::{Error, Result};

/// Recipe record header (`recipes/<2>/<62>`).
pub(crate) const RECIPE_MAGIC: &[u8] = b"git2-recipe\0\x01";
/// Packfile header (`packs/pack-<64hex>.g2p`).
pub(crate) const PACK_MAGIC: &[u8] = b"git2-pack\0\x01";
/// Pack index header (`packs/pack-<64hex>.g2i`).
pub(crate) const PIDX_MAGIC: &[u8] = b"git2-pidx\0\x01";

/// Maximum chunks permitted in one recipe (`1 GiB / 16 KiB`).
pub const MAX_CHUNKS_PER_RECIPE: usize = 65_536;
/// Maximum encoded byte length of one recipe record.
pub(crate) const MAX_RECIPE_BYTES: usize = RECIPE_MAGIC.len() + 8 + 8 + MAX_CHUNKS_PER_RECIPE * 36;
/// Maximum entries permitted in one `.g2p` / `.g2i` pack pair.
const MAX_PACK_ENTRIES: usize = 10_000_000;
/// Maximum encoded `.g2i` index size (128 MiB).
const MAX_PIDX_BYTES: usize = 128 * 1024 * 1024;
/// Extra framing slack allowed for a zstd-compressed chunk over raw length.
const MAX_ZSTD_FRAME_OVERHEAD: usize = 1024;
/// Default minimum payload size (64 KiB) packed into `.g2p` by `pack_loose_cas` / `--pack`.
pub const DEFAULT_PACK_THRESHOLD_BYTES: u64 = 64 * 1024;

const CODEC_RAW: u8 = 0x01;
const CODEC_ZSTD: u8 = 0x02;
const ZSTD_LEVEL: i32 = 3;

const PACK_HEADER_BYTES: usize = PACK_MAGIC.len() + 8;
const PACK_ENTRY_HEADER_BYTES: usize = DIGEST_LEN + 4 + 4 + 1;
const PACK_ENTRY_CRC_BYTES: usize = 4;
const PIDX_HEADER_BYTES: usize = PIDX_MAGIC.len() + DIGEST_LEN + 8;
const PIDX_ENTRY_BYTES: usize = DIGEST_LEN + 8 + 4 + 4;
const STREAM_BUF_BYTES: usize = 64 * 1024;

/// A verified chunk list describing how to reconstruct one logical CAS payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkRecipe {
    pub total_size: u64,
    pub chunks: Vec<(ContentId, u32)>,
}

impl ChunkRecipe {
    /// Encode this recipe into its canonical binary representation.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptRecovery`] if chunk counts, chunk lengths, or total size
    /// violate Format 5 bounds.
    pub fn encode(&self) -> Result<Vec<u8>> {
        if self.total_size == 0 || self.total_size > MAX_CAS_BYTES as u64 {
            return Err(Error::CorruptRecovery(format!(
                "recipe total size {} is outside 1..={MAX_CAS_BYTES}",
                self.total_size
            )));
        }
        if self.chunks.is_empty() || self.chunks.len() > MAX_CHUNKS_PER_RECIPE {
            return Err(Error::CorruptRecovery(format!(
                "recipe chunk count {} is outside 1..={MAX_CHUNKS_PER_RECIPE}",
                self.chunks.len()
            )));
        }
        let mut sum = 0_u64;
        for &(_, len) in &self.chunks {
            if len == 0 || len as usize > CDC_MAX_SIZE {
                return Err(Error::CorruptRecovery(format!(
                    "recipe chunk length {len} is outside 1..={CDC_MAX_SIZE}"
                )));
            }
            sum = sum
                .checked_add(u64::from(len))
                .ok_or_else(|| Error::CorruptRecovery("recipe size overflows".to_owned()))?;
        }
        if sum != self.total_size {
            return Err(Error::CorruptRecovery(format!(
                "recipe total size {} does not match chunk sum {sum}",
                self.total_size
            )));
        }
        let encoded_len = add_sizes(
            RECIPE_MAGIC.len() + 16,
            self.chunks
                .len()
                .checked_mul(DIGEST_LEN + 4)
                .ok_or_else(|| Error::CorruptRecovery("recipe byte length overflows".to_owned()))?,
        )?;
        let mut out = Vec::with_capacity(encoded_len);
        out.extend_from_slice(RECIPE_MAGIC);
        out.extend_from_slice(&self.total_size.to_le_bytes());
        out.extend_from_slice(&(self.chunks.len() as u64).to_le_bytes());
        for &(chunk_id, len) in &self.chunks {
            out.extend_from_slice(chunk_id.as_bytes());
            out.extend_from_slice(&len.to_le_bytes());
        }
        debug_assert_eq!(out.len(), encoded_len);
        Ok(out)
    }

    /// Decode and validate a `git2-recipe\0\x01` record.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptRecovery`] on bad magic, invalid bounds, mismatched sum,
    /// truncation, or trailing bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_RECIPE_BYTES {
            return Err(Error::CorruptRecovery(format!(
                "recipe record of {} bytes exceeds {MAX_RECIPE_BYTES}",
                bytes.len()
            )));
        }
        let mut input = bytes;
        let magic = take_exact(&mut input, RECIPE_MAGIC.len())
            .ok_or_else(|| Error::CorruptRecovery("truncated recipe header".to_owned()))?;
        if magic != RECIPE_MAGIC {
            return Err(Error::CorruptRecovery("invalid recipe header".to_owned()));
        }
        let total_size = read_u64_le(&mut input, "recipe total_size")?;
        if total_size == 0 || total_size > MAX_CAS_BYTES as u64 {
            return Err(Error::CorruptRecovery(format!(
                "recipe total_size {total_size} is outside 1..={MAX_CAS_BYTES}"
            )));
        }
        let count_u64 = read_u64_le(&mut input, "recipe chunk_count")?;
        let count = usize::try_from(count_u64)
            .map_err(|_| Error::CorruptRecovery("recipe chunk_count overflows".to_owned()))?;
        if count == 0 || count > MAX_CHUNKS_PER_RECIPE {
            return Err(Error::CorruptRecovery(format!(
                "recipe chunk_count {count} is outside 1..={MAX_CHUNKS_PER_RECIPE}"
            )));
        }
        let expected_remaining = count
            .checked_mul(DIGEST_LEN + 4)
            .ok_or_else(|| Error::CorruptRecovery("recipe chunk byte size overflows".to_owned()))?;
        if input.len() != expected_remaining {
            return Err(Error::CorruptRecovery(format!(
                "recipe payload length {} does not match {count} chunk entries",
                input.len()
            )));
        }
        let mut chunks = Vec::with_capacity(count);
        let mut sum = 0_u64;
        for _ in 0..count {
            let chunk_id = read_digest(&mut input, "recipe chunk_id")?;
            let len = read_u32_le(&mut input, "recipe chunk length")?;
            if len == 0 || len as usize > CDC_MAX_SIZE {
                return Err(Error::CorruptRecovery(format!(
                    "recipe chunk length {len} is outside 1..={CDC_MAX_SIZE}"
                )));
            }
            sum = sum
                .checked_add(u64::from(len))
                .ok_or_else(|| Error::CorruptRecovery("recipe size overflows".to_owned()))?;
            chunks.push((chunk_id, len));
        }
        if sum != total_size {
            return Err(Error::CorruptRecovery(format!(
                "recipe total_size {total_size} does not match chunk sum {sum}"
            )));
        }
        Ok(Self { total_size, chunks })
    }
}

/// Location of one chunk inside a `.g2p` packfile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackLocation {
    pub offset: u64,
    pub raw_len: u32,
    pub compressed_len: u32,
}

/// One entry in a sorted `.g2i` pack index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackIndexEntry {
    pub chunk_id: ContentId,
    pub offset: u64,
    pub raw_len: u32,
    pub compressed_len: u32,
}

/// Sorted binary index (`packs/pack-<64hex>.g2i`) for one `.g2p` packfile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackIndex {
    pack_id: ContentId,
    entries: Vec<PackIndexEntry>,
}

impl PackIndex {
    /// Return the pack identifier (`pack_id`) covered by this index.
    #[must_use]
    pub const fn pack_id(&self) -> ContentId {
        self.pack_id
    }

    /// Return the sorted entries in this index.
    #[must_use]
    pub fn entries(&self) -> &[PackIndexEntry] {
        &self.entries
    }

    /// Binary-search for `chunk_id` in this pack index.
    #[must_use]
    pub fn lookup(&self, chunk_id: ContentId) -> Option<PackLocation> {
        self.entries
            .binary_search_by_key(&chunk_id, |entry| entry.chunk_id)
            .ok()
            .map(|idx| {
                let entry = self.entries[idx];
                PackLocation {
                    offset: entry.offset,
                    raw_len: entry.raw_len,
                    compressed_len: entry.compressed_len,
                }
            })
    }

    /// Encode this pack index with its trailing SHA-256 checksum.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptRecovery`] if entries are unsorted, duplicate, or out of bounds.
    pub fn encode(&self) -> Result<Vec<u8>> {
        if self.entries.len() > MAX_PACK_ENTRIES {
            return Err(Error::CorruptRecovery(
                "pack index entry count exceeds limit".to_owned(),
            ));
        }
        let body_len = PIDX_HEADER_BYTES
            .checked_add(
                self.entries
                    .len()
                    .checked_mul(PIDX_ENTRY_BYTES)
                    .ok_or_else(|| {
                        Error::CorruptRecovery("pack index size overflows".to_owned())
                    })?,
            )
            .ok_or_else(|| Error::CorruptRecovery("pack index size overflows".to_owned()))?;
        let total_len = add_sizes(body_len, DIGEST_LEN)?;
        if total_len > MAX_PIDX_BYTES {
            return Err(Error::CorruptRecovery(format!(
                "pack index size {total_len} exceeds {MAX_PIDX_BYTES}"
            )));
        }

        let mut out = Vec::with_capacity(total_len);
        out.extend_from_slice(PIDX_MAGIC);
        out.extend_from_slice(self.pack_id.as_bytes());
        out.extend_from_slice(&(self.entries.len() as u64).to_le_bytes());

        let mut prev: Option<ContentId> = None;
        for entry in &self.entries {
            if prev.is_some_and(|p| p >= entry.chunk_id) {
                return Err(Error::CorruptRecovery(
                    "pack index entries must be strictly sorted by chunk_id".to_owned(),
                ));
            }
            validate_index_entry(entry)?;
            prev = Some(entry.chunk_id);
            out.extend_from_slice(entry.chunk_id.as_bytes());
            out.extend_from_slice(&entry.offset.to_le_bytes());
            out.extend_from_slice(&entry.raw_len.to_le_bytes());
            out.extend_from_slice(&entry.compressed_len.to_le_bytes());
        }
        let trailer = Sha256::digest(&out);
        out.extend_from_slice(&trailer);
        debug_assert_eq!(out.len(), total_len);
        Ok(out)
    }

    /// Decode and verify a `.g2i` pack index, including its trailing SHA-256 and strict sorting.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptRecovery`] on bad magic, checksum mismatch, unsorted entries,
    /// invalid bounds, or trailing bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_PIDX_BYTES || bytes.len() < PIDX_HEADER_BYTES + DIGEST_LEN {
            return Err(Error::CorruptRecovery(format!(
                "pack index has invalid byte length {}",
                bytes.len()
            )));
        }
        let (body, trailer) = bytes.split_at(bytes.len() - DIGEST_LEN);
        if Sha256::digest(body).as_slice() != trailer {
            return Err(Error::CorruptRecovery(
                "pack index trailer SHA-256 mismatch".to_owned(),
            ));
        }

        let mut input = body;
        let magic = take_exact(&mut input, PIDX_MAGIC.len())
            .ok_or_else(|| Error::CorruptRecovery("truncated pack index header".to_owned()))?;
        if magic != PIDX_MAGIC {
            return Err(Error::CorruptRecovery(
                "invalid pack index magic".to_owned(),
            ));
        }
        let pack_id = read_digest(&mut input, "pack_id")?;
        let count_u64 = read_u64_le(&mut input, "pack index entry_count")?;
        let count = usize::try_from(count_u64)
            .map_err(|_| Error::CorruptRecovery("pack index entry_count overflows".to_owned()))?;
        if count > MAX_PACK_ENTRIES {
            return Err(Error::CorruptRecovery(
                "pack index entry_count exceeds limit".to_owned(),
            ));
        }
        let expected_bytes = count
            .checked_mul(PIDX_ENTRY_BYTES)
            .ok_or_else(|| Error::CorruptRecovery("pack index byte count overflows".to_owned()))?;
        if input.len() != expected_bytes {
            return Err(Error::CorruptRecovery(format!(
                "pack index body length {} does not match {count} entries",
                input.len()
            )));
        }

        let mut entries = Vec::with_capacity(count);
        let mut prev: Option<ContentId> = None;
        for _ in 0..count {
            let chunk_id = read_digest(&mut input, "pack index chunk_id")?;
            let offset = read_u64_le(&mut input, "pack index offset")?;
            let raw_len = read_u32_le(&mut input, "pack index raw_len")?;
            let compressed_len = read_u32_le(&mut input, "pack index compressed_len")?;
            let entry = PackIndexEntry {
                chunk_id,
                offset,
                raw_len,
                compressed_len,
            };
            validate_index_entry(&entry)?;
            if prev.is_some_and(|p| p >= chunk_id) {
                return Err(Error::CorruptRecovery(
                    "pack index entries are not strictly sorted".to_owned(),
                ));
            }
            prev = Some(chunk_id);
            entries.push(entry);
        }

        Ok(Self { pack_id, entries })
    }
}

fn validate_index_entry(entry: &PackIndexEntry) -> Result<()> {
    if entry.offset < PACK_HEADER_BYTES as u64 {
        return Err(Error::CorruptRecovery(format!(
            "pack index entry offset {} lies inside header",
            entry.offset
        )));
    }
    if entry.raw_len == 0 || entry.raw_len as usize > CDC_MAX_SIZE {
        return Err(Error::CorruptRecovery(format!(
            "pack index raw_len {} is outside 1..={CDC_MAX_SIZE}",
            entry.raw_len
        )));
    }
    let max_compressed = (entry.raw_len as usize).saturating_add(MAX_ZSTD_FRAME_OVERHEAD);
    if entry.compressed_len == 0 || entry.compressed_len as usize > max_compressed {
        return Err(Error::CorruptRecovery(format!(
            "pack index compressed_len {} is outside 1..={max_compressed}",
            entry.compressed_len
        )));
    }
    Ok(())
}

/// Streaming writer that constructs one immutable `.g2p` packfile and its `.g2i` index.
pub struct PackWriter<'a> {
    temp: TempFile<'a>,
    offset: u64,
    entries: BTreeMap<ContentId, PackIndexEntry>,
}

impl<'a> PackWriter<'a> {
    /// Start writing a new chunk packfile inside `packs_dir`.
    ///
    /// # Errors
    ///
    /// Returns an error if the temporary pack file cannot be created or initialized.
    pub fn start(packs_dir: &'a Directory) -> Result<Self> {
        let mut temp = packs_dir.create_temp_rw()?;
        temp.file().write_all(PACK_MAGIC)?;
        temp.file().write_all(&0_u64.to_le_bytes())?;
        Ok(Self {
            temp,
            offset: PACK_HEADER_BYTES as u64,
            entries: BTreeMap::new(),
        })
    }

    /// Return `true` if `chunk_id` has already been staged into this pack.
    #[must_use]
    pub fn contains(&self, chunk_id: ContentId) -> bool {
        self.entries.contains_key(&chunk_id)
    }

    /// Return `true` when zero chunks have been added.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Compress (with zstd when beneficial) and append one chunk to the packfile.
    ///
    /// Returns `Ok(true)` if the chunk was written, or `Ok(false)` if already present.
    ///
    /// # Errors
    ///
    /// Returns an error if `raw_bytes` is empty or exceeds [`CDC_MAX_SIZE`], or I/O fails.
    pub fn add_chunk(&mut self, chunk_id: ContentId, raw_bytes: &[u8]) -> Result<bool> {
        if raw_bytes.is_empty() || raw_bytes.len() > CDC_MAX_SIZE {
            return Err(Error::CorruptRecovery(format!(
                "pack chunk length {} is outside 1..={CDC_MAX_SIZE}",
                raw_bytes.len()
            )));
        }
        if self.entries.contains_key(&chunk_id) {
            return Ok(false);
        }

        let compressed = zstd::stream::encode_all(Cursor::new(raw_bytes), ZSTD_LEVEL)?;
        let (codec, payload): (u8, &[u8]) = if compressed.len() < raw_bytes.len() {
            (CODEC_ZSTD, &compressed)
        } else {
            (CODEC_RAW, raw_bytes)
        };

        let raw_len = u32::try_from(raw_bytes.len())
            .map_err(|_| Error::CorruptRecovery("chunk raw_len overflows u32".to_owned()))?;
        let compressed_len = u32::try_from(payload.len())
            .map_err(|_| Error::CorruptRecovery("chunk compressed_len overflows u32".to_owned()))?;

        let mut hdr = [0_u8; PACK_ENTRY_HEADER_BYTES];
        hdr[..DIGEST_LEN].copy_from_slice(chunk_id.as_bytes());
        hdr[DIGEST_LEN..DIGEST_LEN + 4].copy_from_slice(&raw_len.to_le_bytes());
        hdr[DIGEST_LEN + 4..DIGEST_LEN + 8].copy_from_slice(&compressed_len.to_le_bytes());
        hdr[DIGEST_LEN + 8] = codec;

        let mut crc = Crc32Hasher::new();
        crc.update(&hdr);
        crc.update(payload);
        let crc_bytes = crc.finalize().to_le_bytes();

        let file = self.temp.file();
        file.write_all(&hdr)?;
        file.write_all(payload)?;
        file.write_all(&crc_bytes)?;

        let entry_offset = self.offset;
        let entry_bytes = PACK_ENTRY_HEADER_BYTES as u64
            + u64::from(compressed_len)
            + PACK_ENTRY_CRC_BYTES as u64;
        self.offset = self
            .offset
            .checked_add(entry_bytes)
            .ok_or_else(|| Error::CorruptRecovery("packfile offset overflows u64".to_owned()))?;

        self.entries.insert(
            chunk_id,
            PackIndexEntry {
                chunk_id,
                offset: entry_offset,
                raw_len,
                compressed_len,
            },
        );
        Ok(true)
    }

    /// Append a pre-verified raw/compressed chunk payload directly without recompression.
    pub(crate) fn add_raw_encoded_chunk(
        &mut self,
        chunk_id: ContentId,
        raw_len: u32,
        codec: u8,
        payload: &[u8],
    ) -> Result<bool> {
        if raw_len == 0 || raw_len as usize > CDC_MAX_SIZE {
            return Err(Error::CorruptRecovery(format!(
                "pack chunk raw_len {raw_len} is outside 1..={CDC_MAX_SIZE}"
            )));
        }
        if !matches!(codec, CODEC_RAW | CODEC_ZSTD) {
            return Err(Error::CorruptRecovery(format!(
                "unknown chunk codec {codec}"
            )));
        }
        if self.entries.contains_key(&chunk_id) {
            return Ok(false);
        }
        let compressed_len = u32::try_from(payload.len())
            .map_err(|_| Error::CorruptRecovery("chunk compressed_len overflows u32".to_owned()))?;
        let mut hdr = [0_u8; PACK_ENTRY_HEADER_BYTES];
        hdr[..DIGEST_LEN].copy_from_slice(chunk_id.as_bytes());
        hdr[DIGEST_LEN..DIGEST_LEN + 4].copy_from_slice(&raw_len.to_le_bytes());
        hdr[DIGEST_LEN + 4..DIGEST_LEN + 8].copy_from_slice(&compressed_len.to_le_bytes());
        hdr[DIGEST_LEN + 8] = codec;

        let mut crc = Crc32Hasher::new();
        crc.update(&hdr);
        crc.update(payload);
        let crc_bytes = crc.finalize().to_le_bytes();

        let file = self.temp.file();
        file.write_all(&hdr)?;
        file.write_all(payload)?;
        file.write_all(&crc_bytes)?;

        let entry_offset = self.offset;
        let entry_bytes = PACK_ENTRY_HEADER_BYTES as u64
            + u64::from(compressed_len)
            + PACK_ENTRY_CRC_BYTES as u64;
        self.offset = self
            .offset
            .checked_add(entry_bytes)
            .ok_or_else(|| Error::CorruptRecovery("packfile offset overflows u64".to_owned()))?;

        self.entries.insert(
            chunk_id,
            PackIndexEntry {
                chunk_id,
                offset: entry_offset,
                raw_len,
                compressed_len,
            },
        );
        Ok(true)
    }

    /// Finalize, fsync, and publish `.g2p` then `.g2i` into `packs_dir`.
    ///
    /// Returns `Ok(None)` without publishing anything if zero chunks were added.
    ///
    /// # Errors
    ///
    /// Returns an error if sealing, hashing, syncing, or publishing `.g2p`/`.g2i` fails.
    pub fn finish(mut self, packs_dir: &Directory) -> Result<Option<ContentId>> {
        if self.entries.is_empty() {
            self.temp.remove()?;
            return Ok(None);
        }
        let count = self.entries.len() as u64;
        let pack_id = {
            let file = self.temp.file();
            file.seek(SeekFrom::Start(PACK_MAGIC.len() as u64))?;
            file.write_all(&count.to_le_bytes())?;
            file.flush()?;

            file.seek(SeekFrom::Start(0))?;
            let mut hasher = Sha256::new();
            let mut buf = vec![0_u8; STREAM_BUF_BYTES];
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            let digest = hasher.finalize();
            let mut id_bytes = [0_u8; DIGEST_LEN];
            id_bytes.copy_from_slice(&digest);
            let pack_id = ContentId(id_bytes);
            file.seek(SeekFrom::End(0))?;
            file.write_all(pack_id.as_bytes())?;
            file.sync_all()?;
            pack_id
        };

        let pack_name = pack_file_name(pack_id);
        let index_name = index_file_name(pack_id);
        if packs_dir.link_temp_new(self.temp.name(), packs_dir.as_fd(), &pack_name)? {
            packs_dir.sync()?;
        } else {
            // Another identical pack already exists; verify its size matches before proceeding.
            let existing_size = packs_dir.file_size(&pack_name)?;
            let expected_size = self.offset + DIGEST_LEN as u64;
            if existing_size != expected_size {
                return Err(Error::CorruptRecovery(format!(
                    "existing pack {pack_name} has unexpected length {existing_size} (expected {expected_size})"
                )));
            }
        }
        self.temp.remove()?;

        let index = PackIndex {
            pack_id,
            entries: self.entries.into_values().collect(),
        };
        let encoded_index = index.encode()?;
        packs_dir.write_immutable(&index_name, &encoded_index)?;
        Ok(Some(pack_id))
    }
}

/// Collection of verified `.g2i` pack indexes inside `.git/git2/packs/`.
#[derive(Debug, Clone, Default)]
pub struct PackCatalog {
    packs: Vec<PackIndex>,
}

impl PackCatalog {
    /// Load and validate all `.g2i` pack indexes in `packs_dir`, verifying each
    /// matching `.g2p` packfile exists.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptRecovery`] if a pack index is malformed, has a mismatched
    /// `pack_id`, or lacks its `.g2p` counterpart.
    pub fn open_dir(packs_dir: &std::path::Path) -> Result<Self> {
        let dir = Directory::open_git_dir(packs_dir)?;
        Self::open(&dir)
    }

    /// Load and validate all `.g2i` pack indexes in `packs_dir`, verifying each
    /// matching `.g2p` packfile exists.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptRecovery`] if a pack index is malformed, has a mismatched
    /// `pack_id`, or lacks its `.g2p` counterpart.
    pub(crate) fn open(packs_dir: &Directory) -> Result<Self> {
        let mut packs = Vec::new();
        for (name, kind) in packs_dir.entries()? {
            if name.starts_with("tmp_git2_") {
                continue;
            }
            if !kind.is_file() {
                return Err(Error::CorruptRecovery(format!(
                    "unexpected non-file entry {name:?} in packs/"
                )));
            }
            if let Some(hex_id) = parse_pack_filename(&name, ".g2p") {
                if !packs_dir.exists(&index_file_name(hex_id))? {
                    return Err(Error::CorruptRecovery(format!(
                        "packfile {name} is missing its .g2i index"
                    )));
                }
                continue;
            }
            if parse_pack_filename(&name, ".g2p").is_none()
                && parse_pack_filename(&name, ".g2i").is_none()
            {
                return Err(Error::CorruptRecovery(format!(
                    "unexpected file {name:?} in packs/"
                )));
            }
            let Some(expected_id) = parse_pack_filename(&name, ".g2i") else {
                return Err(Error::CorruptRecovery(format!(
                    "unexpected file {name:?} in packs/"
                )));
            };
            let bytes = packs_dir.read(&name, MAX_PIDX_BYTES)?;
            let index = PackIndex::decode(&bytes)?;
            if index.pack_id() != expected_id {
                return Err(Error::CorruptRecovery(format!(
                    "pack index {name} declares mismatched pack_id {}",
                    index.pack_id()
                )));
            }
            let g2p_name = pack_file_name(expected_id);
            let _ = packs_dir
                .file_size(&g2p_name)
                .map_err(|error| match error {
                    Error::Io(io_err) if io_err.kind() == io::ErrorKind::NotFound => {
                        Error::CorruptRecovery(format!("pack index {name} is missing {g2p_name}"))
                    }
                    other => other,
                })?;
            packs.push(index);
        }
        Ok(Self { packs })
    }

    /// Return all loaded pack indexes.
    #[must_use]
    pub fn packs(&self) -> &[PackIndex] {
        &self.packs
    }

    /// Find which pack holds `chunk_id`.
    #[must_use]
    pub fn lookup(&self, chunk_id: ContentId) -> Option<(ContentId, PackLocation)> {
        for pack in &self.packs {
            if let Some(loc) = pack.lookup(chunk_id) {
                return Some((pack.pack_id(), loc));
            }
        }
        None
    }
}

/// Streaming, SHA-256-verified reader over one packed `ChunkRecipe`.
pub struct PackedCasReader {
    packs_dir: Directory,
    catalog: Arc<PackCatalog>,
    recipe: ChunkRecipe,
    expected_id: ContentId,
    limit: usize,
    next_chunk: usize,
    chunk_buf: Vec<u8>,
    chunk_pos: usize,
    total_out: u64,
    hasher: Option<Sha256>,
    open_packs: BTreeMap<ContentId, (File, u64)>,
    verified: bool,
    ended: bool,
}

impl PackedCasReader {
    /// Open a streaming reader over `recipe` backed by `packs_dir` and `catalog`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptRecovery`] if `recipe.total_size` exceeds `limit`.
    pub(crate) fn new(
        packs_dir: Directory,
        catalog: Arc<PackCatalog>,
        recipe: ChunkRecipe,
        expected_id: ContentId,
        limit: usize,
    ) -> Result<Self> {
        let limit = limit.min(MAX_CAS_BYTES);
        if recipe.total_size > limit as u64 {
            return Err(Error::CorruptRecovery(format!(
                "recovery content {expected_id} exceeds the {limit} byte limit"
            )));
        }
        Ok(Self {
            packs_dir,
            catalog,
            recipe,
            expected_id,
            limit,
            next_chunk: 0,
            chunk_buf: Vec::new(),
            chunk_pos: 0,
            total_out: 0,
            hasher: Some(Sha256::new()),
            open_packs: BTreeMap::new(),
            verified: false,
            ended: false,
        })
    }

    /// Stream the verified reconstructed payload into `writer` and return total byte length.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptRecovery`] on any missing chunk, CRC mismatch, zstd bomb,
    /// chunk digest mismatch, or full-payload SHA-256 mismatch.
    pub fn copy_to<W: Write>(mut self, mut writer: W) -> Result<u64> {
        let mut buf = vec![0_u8; STREAM_BUF_BYTES];
        loop {
            let n = self.read_verified(&mut buf)?;
            if n == 0 {
                break;
            }
            writer.write_all(&buf[..n])?;
        }
        if !self.verified {
            return Err(Error::CorruptRecovery(format!(
                "truncated packed CAS content {}",
                self.expected_id
            )));
        }
        Ok(self.total_out)
    }

    /// Read up to `buf.len()` verified bytes, returning `0` only after full-payload verification.
    pub(crate) fn read_verified(&mut self, buf: &mut [u8]) -> Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        while self.chunk_pos == self.chunk_buf.len() {
            if self.ended {
                return Ok(0);
            }
            if self.next_chunk == self.recipe.chunks.len() {
                if self.total_out != self.recipe.total_size {
                    return Err(Error::CorruptRecovery(format!(
                        "packed CAS content {} length {} does not match recipe {}",
                        self.expected_id, self.total_out, self.recipe.total_size
                    )));
                }
                let digest = self
                    .hasher
                    .take()
                    .expect("hasher finalized once")
                    .finalize();
                if digest.as_slice() != self.expected_id.as_bytes() {
                    return Err(Error::CorruptRecovery(format!(
                        "recovery content {} has the wrong digest",
                        self.expected_id
                    )));
                }
                self.verified = true;
                self.ended = true;
                return Ok(0);
            }

            let (chunk_id, expected_len) = self.recipe.chunks[self.next_chunk];
            self.next_chunk += 1;

            let (pack_id, loc) = self.catalog.lookup(chunk_id).ok_or_else(|| {
                Error::CorruptRecovery(format!(
                    "missing packed chunk {chunk_id} for CAS content {}",
                    self.expected_id
                ))
            })?;
            if loc.raw_len != expected_len {
                return Err(Error::CorruptRecovery(format!(
                    "packed chunk {chunk_id} raw_len {} does not match recipe length {expected_len}",
                    loc.raw_len
                )));
            }

            if !self.open_packs.contains_key(&pack_id) {
                let g2p = self.packs_dir.open_regular_read(&pack_file_name(pack_id))?;
                let len = g2p.metadata()?.len();
                self.open_packs.insert(pack_id, (g2p, len));
            }
            let (file, pack_len) = self
                .open_packs
                .get_mut(&pack_id)
                .expect("pack handle inserted");
            let chunk_bytes = read_verified_chunk_from_file(file, *pack_len, loc, chunk_id)?;

            self.total_out = self
                .total_out
                .checked_add(chunk_bytes.len() as u64)
                .ok_or_else(|| {
                    Error::CorruptRecovery("packed CAS length overflows u64".to_owned())
                })?;
            if self.total_out > self.limit as u64 || self.total_out > self.recipe.total_size {
                return Err(Error::CorruptRecovery(format!(
                    "recovery content {} exceeds the {} byte limit",
                    self.expected_id, self.limit
                )));
            }
            self.hasher
                .as_mut()
                .expect("hasher active until EOF")
                .update(&chunk_bytes);
            self.chunk_buf = chunk_bytes;
            self.chunk_pos = 0;
        }

        let n = buf.len().min(self.chunk_buf.len() - self.chunk_pos);
        buf[..n].copy_from_slice(&self.chunk_buf[self.chunk_pos..self.chunk_pos + n]);
        self.chunk_pos += n;
        Ok(n)
    }
}

impl Read for PackedCasReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read_verified(buf).map_err(|error| match error {
            Error::Io(cause) => cause,
            other => io::Error::new(io::ErrorKind::InvalidData, other.to_string()),
        })
    }
}

fn read_verified_chunk_from_file(
    file: &mut File,
    pack_len: u64,
    loc: PackLocation,
    expected_chunk_id: ContentId,
) -> Result<Vec<u8>> {
    if loc.raw_len == 0 || loc.raw_len as usize > CDC_MAX_SIZE {
        return Err(Error::CorruptRecovery(format!(
            "chunk {expected_chunk_id} raw_len {} is out of bounds",
            loc.raw_len
        )));
    }
    let max_compressed = (loc.raw_len as usize).saturating_add(MAX_ZSTD_FRAME_OVERHEAD);
    if loc.compressed_len == 0 || loc.compressed_len as usize > max_compressed {
        return Err(Error::CorruptRecovery(format!(
            "chunk {expected_chunk_id} compressed_len {} is out of bounds",
            loc.compressed_len
        )));
    }
    let entry_total = PACK_ENTRY_HEADER_BYTES as u64
        + u64::from(loc.compressed_len)
        + PACK_ENTRY_CRC_BYTES as u64;
    let entry_end = loc
        .offset
        .checked_add(entry_total)
        .ok_or_else(|| Error::CorruptRecovery("pack entry offset overflows".to_owned()))?;
    let trailer_start = pack_len
        .checked_sub(DIGEST_LEN as u64)
        .ok_or_else(|| Error::CorruptRecovery("truncated packfile trailer".to_owned()))?;
    if loc.offset < PACK_HEADER_BYTES as u64 || entry_end > trailer_start {
        return Err(Error::CorruptRecovery(format!(
            "chunk {expected_chunk_id} offset {}..{entry_end} lies outside packfile bounds",
            loc.offset
        )));
    }

    file.seek(SeekFrom::Start(loc.offset))?;
    let mut hdr = [0_u8; PACK_ENTRY_HEADER_BYTES];
    file.read_exact(&mut hdr)?;

    let mut hdr_slice = hdr.as_slice();
    let chunk_id = read_digest(&mut hdr_slice, "pack entry chunk_id")?;
    let raw_len = read_u32_le(&mut hdr_slice, "pack entry raw_len")?;
    let compressed_len = read_u32_le(&mut hdr_slice, "pack entry compressed_len")?;
    let codec = take_byte(&mut hdr_slice)?;
    if chunk_id != expected_chunk_id
        || raw_len != loc.raw_len
        || compressed_len != loc.compressed_len
    {
        return Err(Error::CorruptRecovery(format!(
            "pack entry header mismatch for chunk {expected_chunk_id}"
        )));
    }

    let mut payload = vec![0_u8; compressed_len as usize];
    file.read_exact(&mut payload)?;
    let mut crc_bytes = [0_u8; PACK_ENTRY_CRC_BYTES];
    file.read_exact(&mut crc_bytes)?;

    let mut crc = Crc32Hasher::new();
    crc.update(&hdr);
    crc.update(&payload);
    if crc.finalize() != u32::from_le_bytes(crc_bytes) {
        return Err(Error::CorruptRecovery(format!(
            "pack entry CRC32 mismatch for chunk {expected_chunk_id}"
        )));
    }

    decode_chunk_payload(expected_chunk_id, raw_len, codec, &payload)
}

pub(crate) fn decode_chunk_payload(
    chunk_id: ContentId,
    raw_len: u32,
    codec: u8,
    payload: &[u8],
) -> Result<Vec<u8>> {
    if raw_len == 0 || raw_len as usize > CDC_MAX_SIZE {
        return Err(Error::CorruptRecovery(format!(
            "chunk {chunk_id} raw_len {raw_len} is out of bounds"
        )));
    }
    let out = match codec {
        CODEC_RAW => {
            if payload.len() != raw_len as usize {
                return Err(Error::CorruptRecovery(format!(
                    "raw chunk {chunk_id} length {} != declared raw_len {raw_len}",
                    payload.len()
                )));
            }
            payload.to_vec()
        }
        CODEC_ZSTD => {
            let mut decoder = zstd::stream::read::Decoder::with_buffer(Cursor::new(payload))
                .map_err(|err| {
                    Error::CorruptRecovery(format!("corrupt zstd chunk {chunk_id}: {err}"))
                })?
                .single_frame();
            let mut out = Vec::with_capacity(raw_len as usize);
            (&mut decoder)
                .take(u64::from(raw_len) + 1)
                .read_to_end(&mut out)
                .map_err(|err| {
                    Error::CorruptRecovery(format!("corrupt zstd chunk {chunk_id}: {err}"))
                })?;
            if out.len() != raw_len as usize {
                return Err(Error::CorruptRecovery(format!(
                    "zstd chunk {chunk_id} decompressed to {} bytes (expected {raw_len})",
                    out.len()
                )));
            }
            let consumed = decoder.finish().position();
            if consumed != payload.len() as u64 {
                return Err(Error::CorruptRecovery(format!(
                    "zstd chunk {chunk_id} has trailing compressed bytes ({consumed} != {})",
                    payload.len()
                )));
            }
            out
        }
        other => {
            return Err(Error::CorruptRecovery(format!(
                "unknown chunk codec {other} for chunk {chunk_id}"
            )));
        }
    };
    if ContentId::for_bytes(&out) != chunk_id {
        return Err(Error::CorruptRecovery(format!(
            "chunk {chunk_id} SHA-256 digest mismatch"
        )));
    }
    Ok(out)
}

/// Summary of verifying one `.g2p` + `.g2i` packfile pair.
#[derive(Debug, Clone)]
pub(crate) struct VerifiedPack {
    pub(crate) entries: Vec<VerifiedPackEntry>,
}

/// Metadata + encoded location of one verified entry inside a `.g2p` packfile.
#[derive(Debug, Clone, Copy)]
pub(crate) struct VerifiedPackEntry {
    pub(crate) chunk_id: ContentId,
    pub(crate) offset: u64,
    pub(crate) raw_len: u32,
    pub(crate) compressed_len: u32,
    pub(crate) codec: u8,
}

/// Fully audit one `.g2p` + `.g2i` pair: headers, trailer SHA-256s, strict sort,
/// entry offsets, CRC32s, zstd decompression bounds, and per-chunk SHA-256s.
#[allow(clippy::too_many_lines)]
pub(crate) fn verify_pack_pair(packs_dir: &Directory, pack_id: ContentId) -> Result<VerifiedPack> {
    let index_name = index_file_name(pack_id);
    let pack_name = pack_file_name(pack_id);
    let idx_bytes = packs_dir.read(&index_name, MAX_PIDX_BYTES)?;
    let index = PackIndex::decode(&idx_bytes)?;
    if index.pack_id() != pack_id {
        return Err(Error::CorruptRecovery(format!(
            "pack index {index_name} declares mismatched pack_id {}",
            index.pack_id()
        )));
    }

    let mut file = packs_dir.open_regular_read(&pack_name)?;
    let total_len = file.metadata()?.len();
    if total_len < (PACK_HEADER_BYTES + DIGEST_LEN) as u64 {
        return Err(Error::CorruptRecovery(format!(
            "packfile {pack_name} is truncated ({total_len} bytes)"
        )));
    }

    let mut pack_hasher = Sha256::new();
    let mut header = [0_u8; PACK_HEADER_BYTES];
    file.read_exact(&mut header)?;
    pack_hasher.update(header);
    if &header[..PACK_MAGIC.len()] != PACK_MAGIC {
        return Err(Error::CorruptRecovery(format!(
            "packfile {pack_name} has invalid magic"
        )));
    }
    let mut count_bytes = [0_u8; 8];
    count_bytes.copy_from_slice(&header[PACK_MAGIC.len()..]);
    let entry_count = usize::try_from(u64::from_le_bytes(count_bytes))
        .map_err(|_| Error::CorruptRecovery("packfile entry_count overflows".to_owned()))?;
    if entry_count != index.entries().len() {
        return Err(Error::CorruptRecovery(format!(
            "packfile {pack_name} entry_count {entry_count} != index count {}",
            index.entries().len()
        )));
    }

    let mut offset = PACK_HEADER_BYTES as u64;
    let body_end = total_len - DIGEST_LEN as u64;
    let mut verified_entries = Vec::with_capacity(entry_count);
    let mut seen_chunks = BTreeSet::new();

    for i in 0..entry_count {
        if offset + PACK_ENTRY_HEADER_BYTES as u64 + PACK_ENTRY_CRC_BYTES as u64 > body_end {
            return Err(Error::CorruptRecovery(format!(
                "packfile {pack_name} truncated before entry {i}"
            )));
        }
        let mut hdr = [0_u8; PACK_ENTRY_HEADER_BYTES];
        file.read_exact(&mut hdr)?;
        pack_hasher.update(hdr);

        let mut hdr_slice = hdr.as_slice();
        let chunk_id = read_digest(&mut hdr_slice, "pack entry chunk_id")?;
        let raw_len = read_u32_le(&mut hdr_slice, "pack entry raw_len")?;
        let compressed_len = read_u32_le(&mut hdr_slice, "pack entry compressed_len")?;
        let codec = take_byte(&mut hdr_slice)?;
        if raw_len == 0 || raw_len as usize > CDC_MAX_SIZE {
            return Err(Error::CorruptRecovery(format!(
                "packfile {pack_name} chunk {chunk_id} raw_len {raw_len} out of bounds"
            )));
        }
        let max_compressed = (raw_len as usize).saturating_add(MAX_ZSTD_FRAME_OVERHEAD);
        if compressed_len == 0 || compressed_len as usize > max_compressed {
            return Err(Error::CorruptRecovery(format!(
                "packfile {pack_name} chunk {chunk_id} compressed_len {compressed_len} out of bounds"
            )));
        }
        let entry_end = offset + PACK_ENTRY_HEADER_BYTES as u64 + u64::from(compressed_len) + 4;
        if entry_end > body_end {
            return Err(Error::CorruptRecovery(format!(
                "packfile {pack_name} entry {i} extends past trailer"
            )));
        }
        let Some(idx_loc) = index.lookup(chunk_id) else {
            return Err(Error::CorruptRecovery(format!(
                "packfile {pack_name} chunk {chunk_id} is absent from {index_name}"
            )));
        };
        if idx_loc.offset != offset
            || idx_loc.raw_len != raw_len
            || idx_loc.compressed_len != compressed_len
        {
            return Err(Error::CorruptRecovery(format!(
                "pack index {index_name} disagrees with {pack_name} for chunk {chunk_id}"
            )));
        }
        if !seen_chunks.insert(chunk_id) {
            return Err(Error::CorruptRecovery(format!(
                "packfile {pack_name} contains duplicate chunk {chunk_id}"
            )));
        }

        let mut payload = vec![0_u8; compressed_len as usize];
        file.read_exact(&mut payload)?;
        pack_hasher.update(&payload);

        let mut crc_bytes = [0_u8; PACK_ENTRY_CRC_BYTES];
        file.read_exact(&mut crc_bytes)?;
        pack_hasher.update(crc_bytes);

        let mut crc = Crc32Hasher::new();
        crc.update(&hdr);
        crc.update(&payload);
        if crc.finalize() != u32::from_le_bytes(crc_bytes) {
            return Err(Error::CorruptRecovery(format!(
                "packfile {pack_name} chunk {chunk_id} CRC32 mismatch"
            )));
        }
        let _ = decode_chunk_payload(chunk_id, raw_len, codec, &payload)?;

        verified_entries.push(VerifiedPackEntry {
            chunk_id,
            offset,
            raw_len,
            compressed_len,
            codec,
        });
        offset = entry_end;
    }

    if offset != body_end {
        return Err(Error::CorruptRecovery(format!(
            "packfile {pack_name} has {} trailing bytes before trailer",
            body_end - offset
        )));
    }
    let mut trailer = [0_u8; DIGEST_LEN];
    file.read_exact(&mut trailer)?;
    if pack_hasher.finalize().as_slice() != trailer || trailer != *pack_id.as_bytes() {
        return Err(Error::CorruptRecovery(format!(
            "packfile {pack_name} trailer SHA-256 mismatch"
        )));
    }

    Ok(VerifiedPack {
        entries: verified_entries,
    })
}

/// Fuzz helper: parse an arbitrary `.g2p` byte slice in memory without touching disk.
pub(crate) fn decode_pack_bytes_for_fuzz(bytes: &[u8]) -> Result<()> {
    if bytes.len() < PACK_HEADER_BYTES + DIGEST_LEN {
        return Err(Error::CorruptRecovery("truncated packfile".to_owned()));
    }
    let (body, trailer) = bytes.split_at(bytes.len() - DIGEST_LEN);
    if Sha256::digest(body).as_slice() != trailer {
        return Err(Error::CorruptRecovery(
            "packfile trailer checksum mismatch".to_owned(),
        ));
    }
    let mut input = body;
    let magic = take_exact(&mut input, PACK_MAGIC.len())
        .ok_or_else(|| Error::CorruptRecovery("truncated packfile magic".to_owned()))?;
    if magic != PACK_MAGIC {
        return Err(Error::CorruptRecovery("invalid packfile magic".to_owned()));
    }
    let count_u64 = read_u64_le(&mut input, "pack entry_count")?;
    let count = usize::try_from(count_u64)
        .map_err(|_| Error::CorruptRecovery("pack entry_count overflows".to_owned()))?;
    if count > MAX_PACK_ENTRIES {
        return Err(Error::CorruptRecovery(
            "pack entry_count exceeds limit".to_owned(),
        ));
    }
    for _ in 0..count {
        let hdr = take_exact(&mut input, PACK_ENTRY_HEADER_BYTES)
            .ok_or_else(|| Error::CorruptRecovery("truncated pack entry".to_owned()))?;
        let mut hdr_slice = hdr;
        let chunk_id = read_digest(&mut hdr_slice, "chunk_id")?;
        let raw_len = read_u32_le(&mut hdr_slice, "raw_len")?;
        let compressed_len = read_u32_le(&mut hdr_slice, "compressed_len")?;
        let codec = take_byte(&mut hdr_slice)?;
        if raw_len == 0 || raw_len as usize > CDC_MAX_SIZE {
            return Err(Error::CorruptRecovery(
                "pack entry raw_len out of bounds".to_owned(),
            ));
        }
        let max_compressed = (raw_len as usize).saturating_add(MAX_ZSTD_FRAME_OVERHEAD);
        if compressed_len == 0 || compressed_len as usize > max_compressed {
            return Err(Error::CorruptRecovery(
                "pack entry compressed_len out of bounds".to_owned(),
            ));
        }
        let payload = take_exact(&mut input, compressed_len as usize)
            .ok_or_else(|| Error::CorruptRecovery("truncated pack payload".to_owned()))?;
        let crc_bytes = take_exact(&mut input, PACK_ENTRY_CRC_BYTES)
            .ok_or_else(|| Error::CorruptRecovery("truncated pack crc".to_owned()))?;
        let mut crc = Crc32Hasher::new();
        crc.update(hdr);
        crc.update(payload);
        if crc.finalize() != u32::from_le_bytes(crc_bytes.try_into().expect("4 bytes")) {
            return Err(Error::CorruptRecovery(
                "pack entry crc32 mismatch".to_owned(),
            ));
        }
        let _ = decode_chunk_payload(chunk_id, raw_len, codec, payload)?;
    }
    if !input.is_empty() {
        return Err(Error::CorruptRecovery(
            "packfile has trailing bytes".to_owned(),
        ));
    }
    Ok(())
}

/// Outcome of packing eligible loose CAS records into `.g2p` + `recipes/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PackLooseOutcome {
    pub records_packed: usize,
    pub chunks_written: usize,
    pub chunks_reused: usize,
    pub bytes_before: u64,
    pub bytes_after: u64,
}

/// Stream eligible loose CAS payloads (`>= min_payload_bytes`) into FastCDC+zstd packs,
/// publish recipes, and unlink redundant loose copies only after packs, indexes, and
/// recipes are durably synced.
///
/// When `unlink_loose` is `false`, loose copies are retained (used during Format 4 -> 5
/// migration prior to flipping the format marker).
#[allow(clippy::too_many_lines)]
pub(crate) fn pack_loose_cas_entries(
    root_dir: &Directory,
    min_payload_bytes: u64,
    unlink_loose: bool,
) -> Result<PackLooseOutcome> {
    let cas_root = root_dir.open_child("cas", true)?;
    let packs_dir = root_dir.open_child("packs", true)?;
    let recipes_root = root_dir.open_child("recipes", true)?;
    let existing_catalog = PackCatalog::open(&packs_dir)?;

    let mut loose_records: Vec<(String, String, ContentId, u64)> = Vec::new();
    for (fanout, kind) in cas_root.entries()? {
        if !kind.is_dir() || fanout.len() != 2 || !fanout.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let fanout_dir = cas_root.open_child(&fanout, true)?;
        for (name, entry_kind) in fanout_dir.entries()? {
            if !entry_kind.is_file() || name.starts_with("tmp_git2_") || name.len() != 62 {
                continue;
            }
            let full_hex = format!("{fanout}{name}");
            let id = ContentId::from_hex(full_hex.as_bytes())?;
            let on_disk_bytes = fanout_dir.file_size(&name)?;
            loose_records.push((fanout.clone(), name, id, on_disk_bytes));
        }
    }

    let mut outcome = PackLooseOutcome::default();
    if loose_records.is_empty() {
        return Ok(outcome);
    }

    let mut writer = PackWriter::start(&packs_dir)?;
    let mut pending_recipes: Vec<(String, String, ContentId, Vec<u8>)> = Vec::new();

    for (fanout, name, id, on_disk_bytes) in loose_records {
        // If a recipe already exists for this ContentId, verify/skip re-chunking; if unlinking,
        // we can remove the duplicate loose copy once verified.
        if let Some(existing_recipe_dir) = recipes_root
            .open_child(&fanout, true)
            .ok()
            .filter(|dir| dir.exists(&name).unwrap_or(false))
        {
            let bytes = existing_recipe_dir.read(&name, MAX_RECIPE_BYTES)?;
            let _ = ChunkRecipe::decode(&bytes)?;
            outcome.bytes_before = outcome.bytes_before.saturating_add(on_disk_bytes);
            if unlink_loose {
                let fanout_dir = cas_root.open_child(&fanout, true)?;
                fanout_dir.remove_if_exists(&name)?;
            }
            continue;
        }

        let fanout_dir = cas_root.open_child(&fanout, true)?;
        let file = fanout_dir.open_regular_read(&name)?;
        let compressed_len = file.metadata()?.len();
        let compressed_limit =
            (MAX_CAS_BYTES as u64).saturating_add(super::cas::CAS_ZLIB_OVERHEAD as u64);
        if compressed_len > compressed_limit {
            return Err(super::cas::stream_record_too_large(id, compressed_limit));
        }

        let cas_reader = super::cas::CasReader::new(
            file.take(compressed_len),
            MAX_CAS_BYTES,
            compressed_len,
            id,
        );
        let mut cdc = FastCdc::new(cas_reader);
        let mut chunk_buf = Vec::new();
        let mut chunks: Vec<(ContentId, u32)> = Vec::new();
        let mut buffered_small: Vec<(ContentId, Vec<u8>)> = Vec::new();
        let mut total_size = 0_u64;

        while cdc.read_chunk(&mut chunk_buf)? {
            let chunk_len = u32::try_from(chunk_buf.len())
                .map_err(|_| Error::CorruptRecovery("chunk length overflows u32".to_owned()))?;
            total_size = total_size
                .checked_add(u64::from(chunk_len))
                .ok_or_else(|| Error::CorruptRecovery("CAS payload length overflows".to_owned()))?;
            let chunk_id = ContentId::for_bytes(&chunk_buf);
            if total_size < min_payload_bytes {
                buffered_small.push((chunk_id, chunk_buf.clone()));
                continue;
            }
            for (small_id, small_bytes) in buffered_small.drain(..) {
                let small_len = u32::try_from(small_bytes.len())
                    .map_err(|_| Error::CorruptRecovery("chunk length overflows u32".to_owned()))?;
                stage_chunk(
                    &existing_catalog,
                    &mut writer,
                    small_id,
                    &small_bytes,
                    &mut outcome,
                )?;
                chunks.push((small_id, small_len));
            }
            stage_chunk(
                &existing_catalog,
                &mut writer,
                chunk_id,
                &chunk_buf,
                &mut outcome,
            )?;
            chunks.push((chunk_id, chunk_len));
        }

        if total_size < min_payload_bytes || chunks.is_empty() {
            continue;
        }

        let recipe = ChunkRecipe { total_size, chunks };
        let encoded_recipe = recipe.encode()?;
        outcome.bytes_before = outcome.bytes_before.saturating_add(on_disk_bytes);
        outcome.records_packed += 1;
        pending_recipes.push((fanout, name, id, encoded_recipe));
    }

    let new_pack_id = writer.finish(&packs_dir)?;
    if let Some(pack_id) = new_pack_id {
        let pack_size = packs_dir.file_size(&pack_file_name(pack_id))?;
        let idx_size = packs_dir.file_size(&index_file_name(pack_id))?;
        outcome.bytes_after = outcome
            .bytes_after
            .saturating_add(pack_size)
            .saturating_add(idx_size);
    }

    for (fanout, name, _id, encoded_recipe) in &pending_recipes {
        let recipe_dir = recipes_root.create_child(fanout, false)?;
        recipe_dir.write_immutable(name, encoded_recipe)?;
        outcome.bytes_after = outcome
            .bytes_after
            .saturating_add(encoded_recipe.len() as u64);
    }
    recipes_root.sync()?;

    if unlink_loose {
        for (fanout, name, _, _) in &pending_recipes {
            let fanout_dir = cas_root.open_child(fanout, true)?;
            fanout_dir.remove_if_exists(name)?;
            if fanout_dir.entries()?.is_empty() {
                cas_root.remove_empty_child(fanout)?;
            }
        }
    }

    Ok(outcome)
}

fn stage_chunk(
    existing_catalog: &PackCatalog,
    writer: &mut PackWriter<'_>,
    chunk_id: ContentId,
    chunk_bytes: &[u8],
    outcome: &mut PackLooseOutcome,
) -> Result<()> {
    if existing_catalog.lookup(chunk_id).is_some() || writer.contains(chunk_id) {
        outcome.chunks_reused += 1;
        return Ok(());
    }
    if writer.add_chunk(chunk_id, chunk_bytes)? {
        outcome.chunks_written += 1;
    } else {
        outcome.chunks_reused += 1;
    }
    Ok(())
}

/// Open a [`PackedCasReader`] directly against a `packs/` directory path (test/support helper).
///
/// # Errors
///
/// Returns an error if `packs_dir` cannot be opened or `recipe.total_size` exceeds `limit`.
pub fn open_packed_reader_at(
    packs_dir: &std::path::Path,
    recipe: ChunkRecipe,
    expected_id: ContentId,
    limit: usize,
) -> Result<PackedCasReader> {
    let dir = Directory::open_git_dir(packs_dir)?;
    let catalog = Arc::new(PackCatalog::open(&dir)?);
    PackedCasReader::new(dir, catalog, recipe, expected_id, limit)
}

/// Write chunks through `PackWriter` into `packs_dir` and return the resulting `pack_id`.
///
/// # Errors
///
/// Returns an error if writing, compressing, or publishing the pack fails.
pub fn write_pack_at(packs_dir: &std::path::Path, chunks: &[&[u8]]) -> Result<Option<ContentId>> {
    let dir = Directory::open_git_dir(packs_dir)?;
    let mut writer = PackWriter::start(&dir)?;
    for chunk in chunks {
        let id = ContentId::for_bytes(chunk);
        writer.add_chunk(id, chunk)?;
    }
    writer.finish(&dir)
}

/// Read the raw encoded payload bytes (without decompressing) for a previously
/// verified entry inside `pack-<pack_id>.g2p` so GC compaction can copy live
/// chunks directly into a new pack.
pub(crate) fn read_raw_encoded_chunk(
    packs_dir: &Directory,
    pack_id: ContentId,
    entry: &VerifiedPackEntry,
) -> Result<Vec<u8>> {
    let mut file = packs_dir.open_regular_read(&pack_file_name(pack_id))?;
    file.seek(SeekFrom::Start(
        entry.offset + PACK_ENTRY_HEADER_BYTES as u64,
    ))?;
    let mut payload = vec![0_u8; entry.compressed_len as usize];
    file.read_exact(&mut payload)?;
    Ok(payload)
}

/// Format the canonical `.g2p` pack filename for `pack_id`.
#[must_use]
pub(crate) fn pack_file_name(pack_id: ContentId) -> String {
    format!("pack-{}.g2p", pack_id.to_hex())
}

/// Format the canonical `.g2i` pack index filename for `pack_id`.
#[must_use]
pub(crate) fn index_file_name(pack_id: ContentId) -> String {
    format!("pack-{}.g2i", pack_id.to_hex())
}

/// Parse `pack-<64hex><ext>` into its [`ContentId`].
#[must_use]
pub(crate) fn parse_pack_filename(name: &str, ext: &str) -> Option<ContentId> {
    let rest = name.strip_prefix("pack-")?.strip_suffix(ext)?;
    if rest.len() != DIGEST_HEX_LEN {
        return None;
    }
    ContentId::from_hex(rest.as_bytes()).ok()
}

fn read_digest(input: &mut &[u8], label: &str) -> Result<ContentId> {
    let bytes = take_exact(input, DIGEST_LEN)
        .ok_or_else(|| Error::CorruptRecovery(format!("truncated {label}")))?;
    let mut buf = [0_u8; DIGEST_LEN];
    buf.copy_from_slice(bytes);
    Ok(ContentId(buf))
}

fn read_u64_le(input: &mut &[u8], label: &str) -> Result<u64> {
    let bytes =
        take_exact(input, 8).ok_or_else(|| Error::CorruptRecovery(format!("truncated {label}")))?;
    Ok(u64::from_le_bytes(bytes.try_into().expect("8 bytes")))
}

fn read_u32_le(input: &mut &[u8], label: &str) -> Result<u32> {
    let bytes =
        take_exact(input, 4).ok_or_else(|| Error::CorruptRecovery(format!("truncated {label}")))?;
    Ok(u32::from_le_bytes(bytes.try_into().expect("4 bytes")))
}
