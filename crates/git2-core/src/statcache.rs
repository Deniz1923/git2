//! Versioned owner-private stat cache (`statcache` v2) for incremental worktree scans.
//!
//! The cache is a private, versioned file at `.git/git2/statcache`. It is derived data: it is
//! never a recovery view, never a GC reachability root, and safe to remove at any time.
//!
//! Version 2 (`git2-statcache\0\x02`) extends v1 with the active `fsmonitor` backend source,
//! opaque backend token, and associated baseline `view_id` so subsequent captures can skip
//! re-walking untouched files when an `fsmonitor` delta is available.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use bstr::{BStr, BString};
use sha2::{Digest, Sha256};

use crate::paths::FileStat;
use crate::recovery::ContentId;
use crate::{Error, Result};

const STAT_CACHE_V1_MAGIC: &[u8] = b"git2-statcache\0\x01";
const STAT_CACHE_MAGIC: &[u8] = b"git2-statcache\0\x02";

/// Hard limit for `.git/git2/statcache` size on disk (64 MiB).
pub const MAX_STAT_CACHE_BYTES: usize = 64 * 1024 * 1024;
const MAX_STAT_CACHE_ENTRIES: usize = 1_000_000;
const MAX_PATH_BYTES: usize = 16 * 1024;
const MAX_FSMONITOR_META_BYTES: usize = 4096;
const DIGEST_LEN: usize = 32;
// magic(16) + sec(8) + nsec(4) + opt_src_flag(1) + opt_tok_flag(1) + opt_view_flag(1) + count(8) + digest(32)
const STAT_CACHE_MIN_OVERHEAD: usize = STAT_CACHE_MAGIC.len() + 8 + 4 + 1 + 1 + 1 + 8 + DIGEST_LEN;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StatEntry {
    pub(crate) stat: FileStat,
    pub(crate) content: ContentId,
}

/// Version 2 incremental scan & `fsmonitor` state cache.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::similar_names)]
pub struct StatCache {
    written_at_sec: i64,
    written_at_nsec: u32,
    fsmonitor_source: Option<BString>,
    fsmonitor_token: Option<BString>,
    view_id: Option<ContentId>,
    entries: BTreeMap<BString, StatEntry>,
}

impl StatCache {
    /// Construct an empty v2 stat cache stamped at the current wall-clock time.
    #[must_use]
    pub fn new() -> Self {
        let (sec, subsec_nsec) = current_timestamp();
        Self {
            written_at_sec: sec,
            written_at_nsec: subsec_nsec,
            fsmonitor_source: None,
            fsmonitor_token: None,
            view_id: None,
            entries: BTreeMap::new(),
        }
    }

    #[allow(clippy::similar_names)]
    #[must_use]
    pub fn with_timestamp(written_at_sec: i64, written_at_nsec: u32) -> Self {
        Self {
            written_at_sec,
            written_at_nsec,
            fsmonitor_source: None,
            fsmonitor_token: None,
            view_id: None,
            entries: BTreeMap::new(),
        }
    }

    /// Wall-clock whole seconds when this cache was stamped (used for racy-clean checks).
    #[must_use]
    pub const fn written_at_sec(&self) -> i64 {
        self.written_at_sec
    }

    /// Wall-clock nanoseconds when this cache was stamped.
    #[must_use]
    pub const fn written_at_nsec(&self) -> u32 {
        self.written_at_nsec
    }

    /// Identifier of the `fsmonitor` backend that produced [`Self::fsmonitor_token`].
    #[must_use]
    pub fn fsmonitor_source(&self) -> Option<&BStr> {
        self.fsmonitor_source.as_deref().map(BStr::new)
    }

    /// Opaque `fsmonitor` clock token paired with this snapshot.
    #[must_use]
    pub fn fsmonitor_token(&self) -> Option<&BStr> {
        self.fsmonitor_token.as_deref().map(BStr::new)
    }

    /// Recovery `view_id` corresponding to the cached file set, when captured into a store.
    #[must_use]
    pub const fn view_id(&self) -> Option<ContentId> {
        self.view_id
    }

    /// Attach `fsmonitor` source & token metadata (truncated/ignored if oversized).
    pub fn set_fsmonitor_state(&mut self, source: Option<BString>, token: Option<BString>) {
        if let (Some(src), Some(tok)) = (source, token)
            && src.len() <= MAX_FSMONITOR_META_BYTES
            && tok.len() <= MAX_FSMONITOR_META_BYTES
        {
            self.fsmonitor_source = Some(src);
            self.fsmonitor_token = Some(tok);
        } else {
            self.fsmonitor_source = None;
            self.fsmonitor_token = None;
        }
    }

    /// Associate a persisted recovery `view_id` with this stat cache.
    pub fn set_view_id(&mut self, view_id: Option<ContentId>) {
        self.view_id = view_id;
    }

    /// Number of cached path entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no path entries are recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn lookup(&self, path: &[u8], stat: &FileStat) -> Option<ContentId> {
        let entry = self.entries.get(BStr::new(path))?;
        if entry.stat != *stat {
            return None;
        }
        // Git-style whole-second racy-clean guard against coarse filesystem timestamps.
        if stat.mtime_sec >= self.written_at_sec {
            return None;
        }
        Some(entry.content)
    }

    pub(crate) fn get_entry(&self, path: &[u8]) -> Option<&StatEntry> {
        self.entries.get(BStr::new(path))
    }

    pub(crate) fn insert(&mut self, path: &BString, stat: FileStat, content: ContentId) {
        if path.len() > MAX_PATH_BYTES || self.entries.len() >= MAX_STAT_CACHE_ENTRIES {
            return;
        }
        self.entries
            .insert(path.clone(), StatEntry { stat, content });
    }

    /// Encode this cache in v2 canonical wire format with trailing SHA-256 digest.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut output = Vec::with_capacity(STAT_CACHE_MIN_OVERHEAD.min(4096));
        output.extend_from_slice(STAT_CACHE_MAGIC);
        output.extend_from_slice(&self.written_at_sec.to_le_bytes());
        output.extend_from_slice(&self.written_at_nsec.to_le_bytes());
        encode_opt_bytes(
            &mut output,
            self.fsmonitor_source.as_deref().map(Vec::as_slice),
        );
        encode_opt_bytes(
            &mut output,
            self.fsmonitor_token.as_deref().map(Vec::as_slice),
        );
        match self.view_id {
            Some(id) => {
                output.push(1);
                output.extend_from_slice(id.as_bytes());
            }
            None => output.push(0),
        }

        let count_offset = output.len();
        output.extend_from_slice(&0_u64.to_le_bytes());
        let mut written = 0_u64;
        for (path, entry) in &self.entries {
            if path.len() > MAX_PATH_BYTES || written >= MAX_STAT_CACHE_ENTRIES as u64 {
                continue;
            }
            let record_bytes = 8 + path.len() + 8 + 8 + 8 + 8 + 8 + 8 + 8 + 4 + 32;
            if output
                .len()
                .saturating_add(record_bytes)
                .saturating_add(DIGEST_LEN)
                > MAX_STAT_CACHE_BYTES
            {
                break;
            }
            output.extend_from_slice(&(path.len() as u64).to_le_bytes());
            output.extend_from_slice(path.as_slice());
            output.extend_from_slice(&entry.stat.size.to_le_bytes());
            output.extend_from_slice(&entry.stat.mtime_sec.to_le_bytes());
            output.extend_from_slice(&entry.stat.mtime_nsec.to_le_bytes());
            output.extend_from_slice(&entry.stat.ctime_sec.to_le_bytes());
            output.extend_from_slice(&entry.stat.ctime_nsec.to_le_bytes());
            output.extend_from_slice(&entry.stat.dev.to_le_bytes());
            output.extend_from_slice(&entry.stat.ino.to_le_bytes());
            output.extend_from_slice(&entry.stat.mode.to_le_bytes());
            output.extend_from_slice(entry.content.as_bytes());
            written += 1;
        }
        output[count_offset..count_offset + 8].copy_from_slice(&written.to_le_bytes());

        let digest: [u8; DIGEST_LEN] = Sha256::digest(&output).into();
        output.extend_from_slice(&digest);
        output
    }

    /// Decode a v2 stat cache, rejecting v1, unknown versions, truncated data, or bad digests.
    ///
    /// # Errors
    ///
    /// Returns [`Error::CorruptRecovery`] when the cache is legacy v1, malformed, or digest-invalid;
    /// callers should treat `Err` as a signal to discard and rebuild the cache cleanly.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_STAT_CACHE_BYTES || bytes.len() < STAT_CACHE_MIN_OVERHEAD {
            return Err(corrupt("invalid statcache size"));
        }
        let body_len = bytes.len() - DIGEST_LEN;
        let expected_digest = &bytes[body_len..];
        let actual_digest: [u8; DIGEST_LEN] = Sha256::digest(&bytes[..body_len]).into();
        if actual_digest.as_slice() != expected_digest {
            return Err(corrupt("statcache digest mismatch"));
        }

        let mut input = &bytes[..body_len];
        let magic = take_exact(&mut input, STAT_CACHE_MAGIC.len())?;
        if magic == STAT_CACHE_V1_MAGIC {
            return Err(corrupt("statcache v1 superseded by v2"));
        }
        if magic != STAT_CACHE_MAGIC {
            return Err(corrupt("unsupported statcache version"));
        }
        let written_at_sec = read_i64(&mut input)?;
        let subsec_nanos = read_u32(&mut input)?;
        let fsmonitor_source = decode_opt_bytes(&mut input)?;
        let fsmonitor_token = decode_opt_bytes(&mut input)?;
        let view_id = decode_opt_content_id(&mut input)?;
        let count_raw = read_u64(&mut input)?;
        let count = usize::try_from(count_raw)
            .ok()
            .filter(|count| *count <= MAX_STAT_CACHE_ENTRIES)
            .ok_or_else(|| corrupt("statcache entry count exceeds bound"))?;

        let mut entries = BTreeMap::new();
        let mut previous: Option<BString> = None;
        for _ in 0..count {
            let path_len_raw = read_u64(&mut input)?;
            let path_len = usize::try_from(path_len_raw)
                .ok()
                .filter(|len| *len <= MAX_PATH_BYTES)
                .ok_or_else(|| corrupt("statcache path length exceeds bound"))?;
            let path = BString::from(take_exact(&mut input, path_len)?);
            if let Some(prev) = &previous
                && path <= *prev
            {
                return Err(corrupt("statcache entries are unsorted or duplicated"));
            }
            previous = Some(path.clone());

            let stat = FileStat {
                size: read_u64(&mut input)?,
                mtime_sec: read_i64(&mut input)?,
                mtime_nsec: read_i64(&mut input)?,
                ctime_sec: read_i64(&mut input)?,
                ctime_nsec: read_i64(&mut input)?,
                dev: read_u64(&mut input)?,
                ino: read_u64(&mut input)?,
                mode: read_u32(&mut input)?,
            };
            let content_bytes: [u8; 32] = take_exact(&mut input, 32)?
                .try_into()
                .map_err(|_| corrupt("truncated statcache content id"))?;
            entries.insert(
                path,
                StatEntry {
                    stat,
                    content: ContentId::from_digest(content_bytes),
                },
            );
        }
        if !input.is_empty() {
            return Err(corrupt("trailing bytes in statcache"));
        }

        Ok(Self {
            written_at_sec,
            written_at_nsec: subsec_nanos,
            fsmonitor_source,
            fsmonitor_token,
            view_id,
            entries,
        })
    }
}

impl Default for StatCache {
    fn default() -> Self {
        Self::new()
    }
}

fn current_timestamp() -> (i64, u32) {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => (
            i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
            d.subsec_nanos(),
        ),
        Err(_) => (0, 0),
    }
}

fn encode_opt_bytes(output: &mut Vec<u8>, value: Option<&[u8]>) {
    match value {
        Some(bytes) => {
            output.push(1);
            output.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
            output.extend_from_slice(bytes);
        }
        None => output.push(0),
    }
}

fn decode_opt_bytes(input: &mut &[u8]) -> Result<Option<BString>> {
    let flag = take_exact(input, 1)?[0];
    match flag {
        0 => Ok(None),
        1 => {
            let len_raw = read_u64(input)?;
            let len = usize::try_from(len_raw)
                .ok()
                .filter(|n| *n <= MAX_FSMONITOR_META_BYTES)
                .ok_or_else(|| corrupt("statcache fsmonitor metadata exceeds bound"))?;
            Ok(Some(BString::from(take_exact(input, len)?)))
        }
        _ => Err(corrupt("invalid statcache optional byte flag")),
    }
}

fn decode_opt_content_id(input: &mut &[u8]) -> Result<Option<ContentId>> {
    let flag = take_exact(input, 1)?[0];
    match flag {
        0 => Ok(None),
        1 => {
            let id_bytes: [u8; 32] = take_exact(input, 32)?
                .try_into()
                .map_err(|_| corrupt("truncated statcache view_id"))?;
            Ok(Some(ContentId::from_digest(id_bytes)))
        }
        _ => Err(corrupt("invalid statcache optional view_id flag")),
    }
}

fn corrupt(message: &str) -> Error {
    Error::CorruptRecovery(message.to_owned())
}

fn take_exact<'a>(input: &mut &'a [u8], len: usize) -> Result<&'a [u8]> {
    if input.len() < len {
        return Err(corrupt("truncated statcache"));
    }
    let (head, tail) = input.split_at(len);
    *input = tail;
    Ok(head)
}

fn read_u64(input: &mut &[u8]) -> Result<u64> {
    let bytes: [u8; 8] = take_exact(input, 8)?
        .try_into()
        .map_err(|_| corrupt("truncated statcache u64"))?;
    Ok(u64::from_le_bytes(bytes))
}

fn read_i64(input: &mut &[u8]) -> Result<i64> {
    let bytes: [u8; 8] = take_exact(input, 8)?
        .try_into()
        .map_err(|_| corrupt("truncated statcache i64"))?;
    Ok(i64::from_le_bytes(bytes))
}

fn read_u32(input: &mut &[u8]) -> Result<u32> {
    let bytes: [u8; 4] = take_exact(input, 4)?
        .try_into()
        .map_err(|_| corrupt("truncated statcache u32"))?;
    Ok(u32::from_le_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_stat() -> FileStat {
        FileStat {
            size: 123,
            mtime_sec: 1_700_000_000,
            mtime_nsec: 456,
            ctime_sec: 1_700_000_000,
            ctime_nsec: 456,
            dev: 7,
            ino: 99,
            mode: 0o100_644,
        }
    }

    #[test]
    fn cache_round_trips_and_reuses_matching_entries() {
        let mut cache = StatCache::with_timestamp(1_700_000_010, 0);
        let path = BString::from("tracked.txt");
        let id = ContentId::for_bytes(b"hello");
        cache.insert(&path, sample_stat(), id);
        cache.set_fsmonitor_state(
            Some(BString::from("git2-watch")),
            Some(BString::from("3:42")),
        );
        cache.set_view_id(Some(ContentId::for_bytes(b"view")));

        let encoded = cache.encode();
        let decoded = StatCache::decode(&encoded).unwrap();
        assert_eq!(decoded, cache);
        assert_eq!(decoded.fsmonitor_source(), Some(BStr::new("git2-watch")));
        assert_eq!(decoded.fsmonitor_token(), Some(BStr::new("3:42")));
        assert_eq!(decoded.view_id(), Some(ContentId::for_bytes(b"view")));
        assert_eq!(decoded.lookup(b"tracked.txt", &sample_stat()), Some(id));
    }

    #[test]
    fn racily_clean_entries_are_not_reused() {
        let mut cache = StatCache::with_timestamp(1_700_000_000, 0);
        let path = BString::from("racy.txt");
        let id = ContentId::for_bytes(b"racy");
        cache.insert(&path, sample_stat(), id);

        let decoded = StatCache::decode(&cache.encode()).unwrap();
        assert_eq!(decoded.lookup(b"racy.txt", &sample_stat()), None);
    }

    #[test]
    fn same_second_mtime_on_coarse_filesystem_is_racily_clean() {
        let mut cache = StatCache::with_timestamp(1_700_000_000, 900_000_000);
        let path = BString::from("coarse.txt");
        let id = ContentId::for_bytes(b"coarse");
        let stat = FileStat {
            mtime_sec: 1_700_000_000,
            mtime_nsec: 0,
            ..sample_stat()
        };
        cache.insert(&path, stat, id);

        let decoded = StatCache::decode(&cache.encode()).unwrap();
        assert_eq!(decoded.lookup(b"coarse.txt", &stat), None);
    }

    #[test]
    fn corrupt_and_unknown_and_v1_versions_are_rejected() {
        let cache = StatCache::with_timestamp(1_700_000_010, 0);
        let encoded = cache.encode();

        let mut corrupt_digest = encoded.clone();
        corrupt_digest[0] ^= 0xff;
        assert!(StatCache::decode(&corrupt_digest).is_err());

        let mut unknown_version = encoded;
        unknown_version[STAT_CACHE_MAGIC.len() - 1] = 0x09;
        let body_len = unknown_version.len() - DIGEST_LEN;
        let new_digest: [u8; DIGEST_LEN] = Sha256::digest(&unknown_version[..body_len]).into();
        unknown_version[body_len..].copy_from_slice(&new_digest);
        assert!(StatCache::decode(&unknown_version).is_err());

        // Legacy v1 payload with valid digest is rejected cleanly (rebuilt by RecoveryStore::read_stat_cache).
        let mut v1 = Vec::new();
        v1.extend_from_slice(STAT_CACHE_V1_MAGIC);
        v1.extend_from_slice(&1_700_000_000_i64.to_le_bytes());
        v1.extend_from_slice(&0_u64.to_le_bytes());
        v1.extend_from_slice(&0_u64.to_le_bytes());
        let v1_digest: [u8; DIGEST_LEN] = Sha256::digest(&v1).into();
        v1.extend_from_slice(&v1_digest);
        assert!(StatCache::decode(&v1).is_err());

        assert!(StatCache::decode(&[0_u8; STAT_CACHE_MIN_OVERHEAD]).is_err());
    }
}
