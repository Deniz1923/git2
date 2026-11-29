//! Rebuildable stat cache for incremental worktree scans.
//!
//! The cache is a private, versioned file at `.git/git2/statcache`. It is derived data: it is
//! never a reachability root, never part of a view, and may be deleted at any time. A corrupt or
//! unknown-version cache is ignored and rebuilt on the next successful capture. Entries are
//! bounded in count and size, and are only trusted when every stat field still matches and the
//! content id is present in the CAS.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use bstr::{BString, ByteSlice};
use sha2::{Digest as _, Sha256};

use crate::paths::FileStat;
use crate::recovery::{
    ContentId, DIGEST_LEN, read_bytes, read_count, read_u64, take_exact, write_bytes, write_count,
};
use crate::{Error, Result};

/// On-disk marker and version of the stat-cache record.
const STAT_CACHE_MAGIC: &[u8] = b"git2-statcache\0\x01";
/// Largest cache record written or read.
pub(crate) const MAX_STAT_CACHE_BYTES: usize = 64 * 1024 * 1024;
/// Largest number of entries kept in a cache record.
const MAX_STAT_ENTRIES: usize = 1_000_000;
/// Largest single cached path.
const MAX_STAT_PATH_BYTES: usize = 16 * 1024;
/// Fixed overhead of the record header and trailing digest.
const STAT_CACHE_OVERHEAD: usize = STAT_CACHE_MAGIC.len() + 8 + 8 + 8 + DIGEST_LEN;

/// A snapshot of one path's stat identity and the content id it hashed to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StatEntry {
    stat: FileStat,
    content: ContentId,
}

/// A rebuildable mapping from worktree path to last known stat identity and content id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StatCache {
    /// The wall-clock time at which this cache was created, used for racy-clean protection.
    written_at_sec: i64,
    written_at_nsec: u64,
    entries: BTreeMap<BString, StatEntry>,
}

impl StatCache {
    /// Start a fresh cache whose write time is the current instant.
    #[must_use]
    pub(crate) fn new() -> Self {
        let now = SystemTime::now();
        let (secs, nanos) = match now.duration_since(UNIX_EPOCH) {
            Ok(duration) => (
                i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
                u64::from(duration.subsec_nanos()),
            ),
            Err(error) => {
                let duration = error.duration();
                (
                    -i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
                    u64::from(duration.subsec_nanos()),
                )
            }
        };
        Self {
            written_at_sec: secs,
            written_at_nsec: nanos,
            entries: BTreeMap::new(),
        }
    }

    /// Return the cached content id when `stat` matches exactly and the entry is not racily clean.
    #[must_use]
    pub(crate) fn lookup(&self, path: &[u8], stat: &FileStat) -> Option<ContentId> {
        let entry = self.entries.get(path.as_bstr())?;
        if entry.stat != *stat {
            return None;
        }
        // Git-style racy-clean protection for coarse filesystems: compare whole seconds, not
        // nanoseconds. On a 1 s/2 s timestamp filesystem a same-size edit just after the cache
        // was written keeps an mtime in the same second; comparing nanoseconds would call it
        // clean and record stale content, so only a strictly older second can be reused.
        if stat.mtime_sec >= self.written_at_sec {
            return None;
        }
        Some(entry.content)
    }

    /// Record one entry. Later writes for the same path replace earlier ones.
    pub(crate) fn insert(&mut self, path: &BString, stat: FileStat, content: ContentId) {
        if path.len() > MAX_STAT_PATH_BYTES || self.entries.len() >= MAX_STAT_ENTRIES {
            return;
        }
        self.entries
            .insert(path.clone(), StatEntry { stat, content });
    }

    /// Encode the cache with a trailing digest, bounding the record to a fixed size.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut output = Vec::with_capacity(STAT_CACHE_OVERHEAD.min(4096));
        output.extend_from_slice(STAT_CACHE_MAGIC);
        output.extend_from_slice(&self.written_at_sec.to_le_bytes());
        output.extend_from_slice(&self.written_at_nsec.to_le_bytes());
        write_count(&mut output, self.entries.len());
        let mut written = 0_usize;
        for (path, entry) in &self.entries {
            let mut record = Vec::new();
            write_bytes(&mut record, path.as_slice());
            record.extend_from_slice(&entry.stat.size.to_le_bytes());
            record.extend_from_slice(&entry.stat.mtime_sec.to_le_bytes());
            record.extend_from_slice(&entry.stat.mtime_nsec.to_le_bytes());
            record.extend_from_slice(&entry.stat.ctime_sec.to_le_bytes());
            record.extend_from_slice(&entry.stat.ctime_nsec.to_le_bytes());
            record.extend_from_slice(&entry.stat.dev.to_le_bytes());
            record.extend_from_slice(&entry.stat.ino.to_le_bytes());
            record.extend_from_slice(&entry.stat.mode.to_le_bytes());
            record.extend_from_slice(entry.content.as_bytes());
            if output
                .len()
                .saturating_add(record.len())
                .saturating_add(DIGEST_LEN)
                > MAX_STAT_CACHE_BYTES
            {
                break;
            }
            output.extend_from_slice(&record);
            written += 1;
        }
        if written != self.entries.len() {
            // Keep the declared count consistent with the bounded payload.
            let count_offset = STAT_CACHE_MAGIC.len() + 16;
            output[count_offset..count_offset + 8].copy_from_slice(&(written as u64).to_le_bytes());
        }
        let digest = Sha256::digest(&output);
        output.extend_from_slice(&digest);
        output
    }

    /// Decode and validate a cache record.
    ///
    /// Returns an error for unknown versions, truncation, trailing bytes, over-long records,
    /// duplicate or unsorted paths, and digest mismatches. Callers treat that as a cache miss.
    pub(crate) fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_STAT_CACHE_BYTES || bytes.len() < STAT_CACHE_OVERHEAD {
            return Err(corrupt("cache record has an invalid length"));
        }
        let (body, digest) = bytes.split_at(bytes.len() - DIGEST_LEN);
        if Sha256::digest(body).as_slice() != digest {
            return Err(corrupt("cache record digest mismatch"));
        }
        let mut input = body;
        let magic = take_exact(&mut input, STAT_CACHE_MAGIC.len())
            .ok_or_else(|| corrupt("truncated cache header"))?;
        if magic != STAT_CACHE_MAGIC {
            return Err(corrupt("unknown cache version"));
        }
        let secs = i64::from_le_bytes(
            take_exact(&mut input, 8)
                .ok_or_else(|| corrupt("truncated cache write time"))?
                .try_into()
                .map_err(|_| corrupt("truncated cache write time"))?,
        );
        let nanos = read_u64(&mut input)?;
        let count = read_count(&mut input)?;
        if count > MAX_STAT_ENTRIES {
            return Err(corrupt("cache entry count exceeds the bound"));
        }
        let mut entries = BTreeMap::new();
        let mut previous: Option<BString> = None;
        for _ in 0..count {
            let path = read_bytes(&mut input)?;
            if path.len() > MAX_STAT_PATH_BYTES {
                return Err(corrupt("cached path exceeds the bound"));
            }
            if previous.is_some_and(|name| name.as_slice() >= path.as_slice()) {
                return Err(corrupt("cached paths are not strictly sorted"));
            }
            let stat = FileStat {
                size: read_u64(&mut input)?,
                mtime_sec: i64::from_le_bytes(
                    take_exact(&mut input, 8)
                        .ok_or_else(|| corrupt("truncated cache mtime"))?
                        .try_into()
                        .map_err(|_| corrupt("truncated cache mtime"))?,
                ),
                mtime_nsec: i64::from_le_bytes(
                    take_exact(&mut input, 8)
                        .ok_or_else(|| corrupt("truncated cache mtime nanoseconds"))?
                        .try_into()
                        .map_err(|_| corrupt("truncated cache mtime nanoseconds"))?,
                ),
                ctime_sec: i64::from_le_bytes(
                    take_exact(&mut input, 8)
                        .ok_or_else(|| corrupt("truncated cache ctime"))?
                        .try_into()
                        .map_err(|_| corrupt("truncated cache ctime"))?,
                ),
                ctime_nsec: i64::from_le_bytes(
                    take_exact(&mut input, 8)
                        .ok_or_else(|| corrupt("truncated cache ctime nanoseconds"))?
                        .try_into()
                        .map_err(|_| corrupt("truncated cache ctime nanoseconds"))?,
                ),
                dev: read_u64(&mut input)?,
                ino: read_u64(&mut input)?,
                mode: u32::from_le_bytes(
                    take_exact(&mut input, 4)
                        .ok_or_else(|| corrupt("truncated cache mode"))?
                        .try_into()
                        .map_err(|_| corrupt("truncated cache mode"))?,
                ),
            };
            let content_bytes = take_exact(&mut input, DIGEST_LEN)
                .ok_or_else(|| corrupt("truncated cache content id"))?;
            let mut digest_bytes = [0_u8; DIGEST_LEN];
            digest_bytes.copy_from_slice(content_bytes);
            previous = Some(path.clone());
            entries.insert(
                path,
                StatEntry {
                    stat,
                    content: ContentId::from_digest(digest_bytes),
                },
            );
        }
        if !input.is_empty() {
            return Err(corrupt("cache record has trailing bytes"));
        }
        Ok(Self {
            written_at_sec: secs,
            written_at_nsec: nanos,
            entries,
        })
    }
}

fn corrupt(message: &str) -> Error {
    Error::CorruptRecovery(format!("invalid stat cache: {message}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_stat() -> FileStat {
        FileStat {
            size: 12,
            mtime_sec: 100,
            mtime_nsec: 1,
            ctime_sec: 100,
            ctime_nsec: 2,
            dev: 1,
            ino: 2,
            mode: 0o100_644,
        }
    }

    #[test]
    fn cache_round_trips_and_reuses_matching_entries() {
        let mut cache = StatCache::new();
        cache.written_at_sec = 200;
        cache.written_at_nsec = 0;
        let stat = sample_stat();
        let id = ContentId::for_bytes(b"content");
        cache.insert(&BString::from(b"file.bin".to_vec()), stat, id);
        let decoded = StatCache::decode(&cache.encode()).unwrap();
        assert_eq!(decoded, cache);
        assert_eq!(decoded.lookup(b"file.bin", &stat), Some(id));
        let mut changed = stat;
        changed.size += 1;
        assert_eq!(decoded.lookup(b"file.bin", &changed), None);
    }

    #[test]
    fn racily_clean_entries_are_not_reused() {
        let mut cache = StatCache::new();
        cache.written_at_sec = 100;
        cache.written_at_nsec = 1;
        let stat = sample_stat();
        cache.insert(
            &BString::from(b"racy".to_vec()),
            stat,
            ContentId::for_bytes(b"old"),
        );
        let decoded = StatCache::decode(&cache.encode()).unwrap();
        assert_eq!(decoded.lookup(b"racy", &stat), None);
    }

    #[test]
    fn same_second_mtime_on_coarse_filesystem_is_racily_clean() {
        let mut cache = StatCache::new();
        // The cache was written late in second 100 with nanosecond precision.
        cache.written_at_sec = 100;
        cache.written_at_nsec = 900_000_000;
        let id = ContentId::for_bytes(b"content");
        // A filesystem with 1 s granularity reports mtime_nsec = 0 for a same-size edit made
        // after the cache write; the nanosecond comparison used to call this clean.
        let mut coarse = sample_stat();
        coarse.mtime_nsec = 0;
        let mut older = coarse;
        older.mtime_sec = 99;
        cache.insert(&BString::from(b"coarse".to_vec()), coarse, id);
        cache.insert(&BString::from(b"older".to_vec()), older, id);
        let decoded = StatCache::decode(&cache.encode()).unwrap();

        assert_eq!(decoded.lookup(b"coarse", &coarse), None);
        assert_eq!(decoded.lookup(b"older", &older), Some(id));
    }

    #[test]
    fn corrupt_and_unknown_versions_are_rejected() {
        let mut cache = StatCache::new();
        cache.insert(
            &BString::from(b"path".to_vec()),
            sample_stat(),
            ContentId::for_bytes(b"content"),
        );
        let encoded = cache.encode();
        let mut corrupt_digest = encoded.clone();
        *corrupt_digest.last_mut().unwrap() ^= 0xff;
        assert!(StatCache::decode(&corrupt_digest).is_err());
        let mut unknown_version = encoded;
        unknown_version[STAT_CACHE_MAGIC.len() - 1] = 0x09;
        assert!(StatCache::decode(&unknown_version).is_err());
        assert!(StatCache::decode(&[0_u8; STAT_CACHE_OVERHEAD]).is_err());
    }
}
