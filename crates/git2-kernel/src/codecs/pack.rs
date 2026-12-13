//! Pure binary codecs for Format 5 `ChunkRecipe`, `.g2i` `PackIndex`, and `.g2p` pack headers.

use alloc::vec::Vec;

use super::framing::{
    add_sizes, read_fixed, read_u32, read_u64, take_byte, take_exact, MAX_CAS_BYTES,
};
use super::{Digest32, DIGEST_LEN};
use crate::error::{k_corrupt, KernelError, KernelResult};

/// Recipe record header (`recipes/<2>/<62>`).
pub const RECIPE_MAGIC: &[u8] = b"git2-recipe\0\x01";
/// Packfile header (`packs/pack-<64hex>.g2p`).
pub const PACK_MAGIC: &[u8] = b"git2-pack\0\x01";
/// Pack index header (`packs/pack-<64hex>.g2i`).
pub const PIDX_MAGIC: &[u8] = b"git2-pidx\0\x01";

/// Maximum `FastCDC` chunk size (256 KiB).
pub const CDC_MAX_SIZE: usize = 256 * 1024;
/// Maximum chunks permitted in one recipe (`1 GiB / 16 KiB`).
pub const MAX_CHUNKS_PER_RECIPE: usize = 65_536;
/// Maximum encoded byte length of one recipe record.
pub const MAX_RECIPE_BYTES: usize = RECIPE_MAGIC.len() + 8 + 8 + MAX_CHUNKS_PER_RECIPE * 36;
/// Maximum entries permitted in one `.g2p` / `.g2i` pack pair.
pub const MAX_PACK_ENTRIES: usize = 10_000_000;
/// Maximum encoded `.g2i` index size (128 MiB).
pub const MAX_PIDX_BYTES: usize = 128 * 1024 * 1024;
/// Extra framing slack allowed for a zstd-compressed chunk over raw length.
pub const MAX_ZSTD_FRAME_OVERHEAD: usize = 1024;

pub const PACK_HEADER_BYTES: usize = PACK_MAGIC.len() + 8;
pub const PIDX_HEADER_BYTES: usize = PIDX_MAGIC.len() + DIGEST_LEN + 8;
pub const PIDX_ENTRY_BYTES: usize = DIGEST_LEN + 8 + 4 + 4;

pub const CODEC_RAW: u8 = 0x01;
pub const CODEC_ZSTD: u8 = 0x02;

/// Pure Format 5 chunk recipe (`git2-recipe\0\x01`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelChunkRecipe {
    pub total_size: u64,
    pub chunks: Vec<(Digest32, u32)>,
}

impl KernelChunkRecipe {
    /// Encode this recipe into its canonical binary representation.
    ///
    /// # Errors
    ///
    /// Returns [`KernelError::Corrupt`] if chunk counts, lengths, or sum violate Format 5 bounds.
    pub fn encode(&self) -> KernelResult<Vec<u8>> {
        if self.total_size == 0 || self.total_size > MAX_CAS_BYTES as u64 {
            return Err(k_corrupt!(
                "recipe total size {} is outside 1..={MAX_CAS_BYTES}",
                self.total_size
            ));
        }
        if self.chunks.is_empty() || self.chunks.len() > MAX_CHUNKS_PER_RECIPE {
            return Err(k_corrupt!(
                "recipe chunk count {} is outside 1..={MAX_CHUNKS_PER_RECIPE}",
                self.chunks.len()
            ));
        }
        let mut sum = 0_u64;
        for &(_, len) in &self.chunks {
            if len == 0 || len as usize > CDC_MAX_SIZE {
                return Err(k_corrupt!(
                    "recipe chunk length {len} is outside 1..={CDC_MAX_SIZE}"
                ));
            }
            sum = sum
                .checked_add(u64::from(len))
                .ok_or_else(|| KernelError::Corrupt("recipe size overflows".into()))?;
        }
        if sum != self.total_size {
            return Err(k_corrupt!(
                "recipe total size {} does not match chunk sum {sum}",
                self.total_size
            ));
        }
        let encoded_len = add_sizes(
            RECIPE_MAGIC.len() + 16,
            self.chunks
                .len()
                .checked_mul(DIGEST_LEN + 4)
                .ok_or_else(|| KernelError::Corrupt("recipe byte length overflows".into()))?,
        )?;
        let mut out = Vec::with_capacity(encoded_len);
        out.extend_from_slice(RECIPE_MAGIC);
        out.extend_from_slice(&self.total_size.to_le_bytes());
        out.extend_from_slice(&(self.chunks.len() as u64).to_le_bytes());
        for &(chunk_id, len) in &self.chunks {
            out.extend_from_slice(&chunk_id);
            out.extend_from_slice(&len.to_le_bytes());
        }
        debug_assert_eq!(out.len(), encoded_len);
        Ok(out)
    }

    /// Decode and validate a `git2-recipe\0\x01` record.
    ///
    /// # Errors
    ///
    /// Returns [`KernelError::Corrupt`] on bad magic, invalid bounds, mismatched sum,
    /// truncation, or trailing bytes.
    pub fn decode(bytes: &[u8]) -> KernelResult<Self> {
        if bytes.len() > MAX_RECIPE_BYTES {
            return Err(k_corrupt!(
                "recipe record of {} bytes exceeds {MAX_RECIPE_BYTES}",
                bytes.len()
            ));
        }
        let mut input = bytes;
        let magic = take_exact(&mut input, RECIPE_MAGIC.len())
            .ok_or_else(|| KernelError::Corrupt("truncated recipe header".into()))?;
        if !super::framing::magic_eq(magic, RECIPE_MAGIC) {
            return Err(KernelError::Corrupt("invalid recipe header".into()));
        }
        let total_size = read_u64(&mut input)?;
        if total_size == 0 || total_size > MAX_CAS_BYTES as u64 {
            return Err(k_corrupt!(
                "recipe total_size {total_size} is outside 1..={MAX_CAS_BYTES}"
            ));
        }
        let count_u64 = read_u64(&mut input)?;
        let count = usize::try_from(count_u64)
            .map_err(|_| KernelError::Corrupt("recipe chunk_count overflows".into()))?;
        if count == 0 || count > MAX_CHUNKS_PER_RECIPE {
            return Err(k_corrupt!(
                "recipe chunk_count {count} is outside 1..={MAX_CHUNKS_PER_RECIPE}"
            ));
        }
        let expected_remaining = count
            .checked_mul(DIGEST_LEN + 4)
            .ok_or_else(|| KernelError::Corrupt("recipe chunk byte size overflows".into()))?;
        if input.len() != expected_remaining {
            return Err(k_corrupt!(
                "recipe payload length {} does not match {count} chunk entries",
                input.len()
            ));
        }
        let mut chunks = super::framing::vec_with_cap(count);
        let mut sum = 0_u64;
        for _ in 0..count {
            let chunk_id = read_fixed::<DIGEST_LEN>(&mut input, "recipe chunk_id")?;
            let len = read_u32(&mut input, "recipe chunk length")?;
            if len == 0 || len as usize > CDC_MAX_SIZE {
                return Err(k_corrupt!(
                    "recipe chunk length {len} is outside 1..={CDC_MAX_SIZE}"
                ));
            }
            sum = sum
                .checked_add(u64::from(len))
                .ok_or_else(|| KernelError::Corrupt("recipe size overflows".into()))?;
            chunks.push((chunk_id, len));
        }
        if sum != total_size {
            return Err(k_corrupt!(
                "recipe total_size {total_size} does not match chunk sum {sum}"
            ));
        }
        Ok(Self { total_size, chunks })
    }
}

/// Location of one chunk inside a `.g2p` packfile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KernelPackLocation {
    pub offset: u64,
    pub raw_len: u32,
    pub compressed_len: u32,
}

/// One entry in a sorted `.g2i` pack index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KernelPackIndexEntry {
    pub chunk_id: Digest32,
    pub offset: u64,
    pub raw_len: u32,
    pub compressed_len: u32,
}

/// Pure sorted `.g2i` pack index body (excluding the trailing 32-byte SHA-256 checksum).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelPackIndexBody {
    pub pack_id: Digest32,
    pub entries: Vec<KernelPackIndexEntry>,
}

/// Validate bounds on one `.g2i` pack index entry.
///
/// # Errors
///
/// Returns [`KernelError::Corrupt`] if offset, raw length, or compressed length are invalid.
pub fn validate_index_entry(entry: &KernelPackIndexEntry) -> KernelResult<()> {
    if entry.offset < PACK_HEADER_BYTES as u64 {
        return Err(k_corrupt!(
            "pack index entry offset {} lies inside header",
            entry.offset
        ));
    }
    if entry.raw_len == 0 || entry.raw_len as usize > CDC_MAX_SIZE {
        return Err(k_corrupt!(
            "pack index raw_len {} is outside 1..={CDC_MAX_SIZE}",
            entry.raw_len
        ));
    }
    let max_compressed = (entry.raw_len as usize).saturating_add(MAX_ZSTD_FRAME_OVERHEAD);
    if entry.compressed_len == 0 || entry.compressed_len as usize > max_compressed {
        return Err(k_corrupt!(
            "pack index compressed_len {} is outside 1..={max_compressed}",
            entry.compressed_len
        ));
    }
    Ok(())
}

impl KernelPackIndexBody {
    /// Binary-search for `chunk_id` in the sorted entries.
    #[must_use]
    pub fn lookup(&self, chunk_id: Digest32) -> Option<KernelPackLocation> {
        self.entries
            .binary_search_by_key(&chunk_id, |entry| entry.chunk_id)
            .ok()
            .map(|idx| {
                let entry = self.entries[idx];
                KernelPackLocation {
                    offset: entry.offset,
                    raw_len: entry.raw_len,
                    compressed_len: entry.compressed_len,
                }
            })
    }

    /// Encode the canonical `.g2i` body (without the 32-byte SHA-256 trailer).
    ///
    /// # Errors
    ///
    /// Returns [`KernelError::Corrupt`] if entries are unsorted, duplicate, or out of bounds.
    pub fn encode_body(&self) -> KernelResult<Vec<u8>> {
        if self.entries.len() > MAX_PACK_ENTRIES {
            return Err(KernelError::Corrupt(
                "pack index entry count exceeds limit".into(),
            ));
        }
        let body_len = PIDX_HEADER_BYTES
            .checked_add(
                self.entries
                    .len()
                    .checked_mul(PIDX_ENTRY_BYTES)
                    .ok_or_else(|| KernelError::Corrupt("pack index size overflows".into()))?,
            )
            .ok_or_else(|| KernelError::Corrupt("pack index size overflows".into()))?;
        let total_len = add_sizes(body_len, DIGEST_LEN)?;
        if total_len > MAX_PIDX_BYTES {
            return Err(k_corrupt!(
                "pack index size {total_len} exceeds {MAX_PIDX_BYTES}"
            ));
        }

        let mut out = Vec::with_capacity(total_len);
        out.extend_from_slice(PIDX_MAGIC);
        out.extend_from_slice(&self.pack_id);
        out.extend_from_slice(&(self.entries.len() as u64).to_le_bytes());

        let mut prev: Option<Digest32> = None;
        for entry in &self.entries {
            if prev.is_some_and(|p| p >= entry.chunk_id) {
                return Err(KernelError::Corrupt(
                    "pack index entries must be strictly sorted by chunk_id".into(),
                ));
            }
            validate_index_entry(entry)?;
            prev = Some(entry.chunk_id);
            out.extend_from_slice(&entry.chunk_id);
            out.extend_from_slice(&entry.offset.to_le_bytes());
            out.extend_from_slice(&entry.raw_len.to_le_bytes());
            out.extend_from_slice(&entry.compressed_len.to_le_bytes());
        }
        debug_assert_eq!(out.len(), body_len);
        Ok(out)
    }

    /// Decode and validate a `.g2i` body slice (after the caller verifies the 32-byte SHA-256 trailer).
    ///
    /// # Errors
    ///
    /// Returns [`KernelError::Corrupt`] on bad magic, unsorted/duplicate entries, invalid bounds,
    /// truncation, or trailing bytes.
    pub fn decode_body(body: &[u8]) -> KernelResult<Self> {
        if body.len() > MAX_PIDX_BYTES.saturating_sub(DIGEST_LEN) || body.len() < PIDX_HEADER_BYTES
        {
            return Err(k_corrupt!(
                "pack index has invalid body length {}",
                body.len()
            ));
        }
        let mut input = body;
        let magic = take_exact(&mut input, PIDX_MAGIC.len())
            .ok_or_else(|| KernelError::Corrupt("truncated pack index header".into()))?;
        if !super::framing::magic_eq(magic, PIDX_MAGIC) {
            return Err(KernelError::Corrupt("invalid pack index magic".into()));
        }
        let pack_id = read_fixed::<DIGEST_LEN>(&mut input, "pack_id")?;
        let count_u64 = read_u64(&mut input)?;
        let count = usize::try_from(count_u64)
            .map_err(|_| KernelError::Corrupt("pack index entry_count overflows".into()))?;
        if count > MAX_PACK_ENTRIES {
            return Err(KernelError::Corrupt(
                "pack index entry_count exceeds limit".into(),
            ));
        }
        let expected_bytes = count
            .checked_mul(PIDX_ENTRY_BYTES)
            .ok_or_else(|| KernelError::Corrupt("pack index byte count overflows".into()))?;
        if input.len() != expected_bytes {
            return Err(k_corrupt!(
                "pack index body length {} does not match {count} entries",
                input.len()
            ));
        }

        let mut entries = super::framing::vec_with_cap(count);
        let mut prev: Option<Digest32> = None;
        for _ in 0..count {
            let chunk_id = read_fixed::<DIGEST_LEN>(&mut input, "pack index chunk_id")?;
            let offset = read_u64(&mut input)?;
            let raw_len = read_u32(&mut input, "pack index raw_len")?;
            let compressed_len = read_u32(&mut input, "pack index compressed_len")?;
            let entry = KernelPackIndexEntry {
                chunk_id,
                offset,
                raw_len,
                compressed_len,
            };
            validate_index_entry(&entry)?;
            if prev.is_some_and(|p| p >= chunk_id) {
                return Err(KernelError::Corrupt(
                    "pack index entries are not strictly sorted".into(),
                ));
            }
            prev = Some(chunk_id);
            entries.push(entry);
        }

        Ok(Self { pack_id, entries })
    }
}

/// Decoded header of a `.g2p` packfile entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KernelPackEntryHeader {
    pub chunk_id: Digest32,
    pub raw_len: u32,
    pub compressed_len: u32,
    pub codec: u8,
}

/// Decode a `.g2p` packfile header and return its declared entry count.
///
/// # Errors
///
/// Returns [`KernelError::Corrupt`] on bad magic, truncation, or entry count above limit.
pub fn decode_pack_header(input: &mut &[u8]) -> KernelResult<usize> {
    let magic = take_exact(input, PACK_MAGIC.len())
        .ok_or_else(|| KernelError::Corrupt("truncated pack header".into()))?;
    if !super::framing::magic_eq(magic, PACK_MAGIC) {
        return Err(KernelError::Corrupt("invalid pack header magic".into()));
    }
    let count_u64 = read_u64(input)?;
    let count = usize::try_from(count_u64)
        .map_err(|_| KernelError::Corrupt("pack entry count overflows".into()))?;
    if count > MAX_PACK_ENTRIES {
        return Err(KernelError::Corrupt(
            "pack entry count exceeds limit".into(),
        ));
    }
    Ok(count)
}

/// Decode and bounds-check one `.g2p` packfile entry header.
///
/// # Errors
///
/// Returns [`KernelError::Corrupt`] on truncation, invalid codec byte, or out-of-bounds lengths.
pub fn decode_pack_entry_header(input: &mut &[u8]) -> KernelResult<KernelPackEntryHeader> {
    let chunk_id = read_fixed::<DIGEST_LEN>(input, "pack chunk_id")?;
    let raw_len = read_u32(input, "pack raw_len")?;
    let compressed_len = read_u32(input, "pack compressed_len")?;
    let codec = take_byte(input)?;
    if raw_len == 0 || raw_len as usize > CDC_MAX_SIZE {
        return Err(k_corrupt!(
            "pack entry raw_len {raw_len} is outside 1..={CDC_MAX_SIZE}"
        ));
    }
    let max_compressed = (raw_len as usize).saturating_add(MAX_ZSTD_FRAME_OVERHEAD);
    if compressed_len == 0 || compressed_len as usize > max_compressed {
        return Err(k_corrupt!(
            "pack entry compressed_len {compressed_len} is outside 1..={max_compressed}"
        ));
    }
    if codec != CODEC_RAW && codec != CODEC_ZSTD {
        return Err(k_corrupt!("unknown pack chunk codec {codec}"));
    }
    if codec == CODEC_RAW && compressed_len != raw_len {
        return Err(k_corrupt!(
            "raw pack chunk compressed_len {compressed_len} != raw_len {raw_len}"
        ));
    }
    Ok(KernelPackEntryHeader {
        chunk_id,
        raw_len,
        compressed_len,
        codec,
    })
}
