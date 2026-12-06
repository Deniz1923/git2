//! Undo-safe native Git `.pack` v2 + `.idx` v2 repacking and repository maintenance.
//!
//! Unlike `git gc`, [`repack`] never packs or rewrites `packed-refs` or loose refs,
//! preserving `git2 undo` compatibility across repository maintenance while writing
//! standard Git v2 packfiles and indexes (SHA-1 and SHA-256) with sliding-window
//! `OFS_DELTA` compression.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crc32fast::Hasher as Crc32Hasher;
use flate2::Compression;
use flate2::write::ZlibEncoder;
use gix_pack::Bundle;
use sha1::{Digest as _, Sha1};
use sha2::Sha256;

use crate::gc;
use crate::object::{GitOid, ObjectFormat, ObjectKind, RawObject};
use crate::recovery::RecoveryStore;
use crate::recovery::pack::DEFAULT_PACK_THRESHOLD_BYTES;
use crate::repository::LocalRepository;
use crate::retention::MAX_OBJECT_BYTES;
use crate::store::ObjectStore;
use crate::transaction::RecoveryRepository;
use crate::verify;
use crate::{Error, Result};

const PACK_MAGIC: &[u8; 4] = b"PACK";
const PACK_VERSION: u32 = 2;
const IDX_MAGIC: [u8; 4] = [0xff, b't', b'O', b'c'];
const IDX_VERSION: u32 = 2;
const MAX_DELTA_DEPTH: usize = 50;
const DELTA_BLOCK_LEN: usize = 16;
const MAX_DELTA_COPY_LEN: usize = 0xffff;
const DELTA_HASH_SLOTS: usize = 1 << 16;

static REPACK_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Options controlling native [`repack`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepackOptions {
    /// Pack objects from existing packs as well as loose objects (`-a`).
    pub all: bool,
    /// Prune loose objects (and superseded packs when `all` is true) after verifying the new pack (`-d`).
    pub prune_loose: bool,
    /// Estimate work without creating or deleting files.
    pub dry_run: bool,
    /// Sliding-window size for `OFS_DELTA` base selection.
    pub window: usize,
    /// Maximum `OFS_DELTA` chain depth (clamped to `<= 50`).
    pub depth: usize,
}

impl Default for RepackOptions {
    fn default() -> Self {
        Self {
            all: true,
            prune_loose: true,
            dry_run: false,
            window: 10,
            depth: MAX_DELTA_DEPTH,
        }
    }
}

/// Summary returned by [`repack`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepackReport {
    pub pack_id: Option<GitOid>,
    pub objects_packed: usize,
    pub delta_objects: usize,
    pub loose_pruned: usize,
    pub old_packs_pruned: usize,
    pub bytes_written: u64,
}

/// Options controlling [`run_maintenance`].
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaintenanceOptions {
    /// Repack `.git/objects/` natively (`git2 repack -a -d`).
    pub repack_git: bool,
    /// Pack eligible loose sidecar CAS payloads into Format 5 `.g2p`/`.g2i` packs.
    pub pack_sidecar: bool,
    /// Verify `.git/git2/` integrity after maintenance.
    pub verify_sidecar: bool,
    /// Report what maintenance would do without modifying disk.
    pub dry_run: bool,
}

impl Default for MaintenanceOptions {
    fn default() -> Self {
        Self {
            repack_git: true,
            pack_sidecar: true,
            verify_sidecar: true,
            dry_run: false,
        }
    }
}

/// Summary returned by [`run_maintenance`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaintenanceReport {
    pub repack: Option<RepackReport>,
    pub sidecar_packed_records: usize,
    pub sidecar_bytes_before: u64,
    pub sidecar_bytes_after: u64,
    pub verified: bool,
}

/// Pack Git objects under `<common_dir>/objects/pack/` natively without touching refs or `packed-refs`.
///
/// # Errors
///
/// Returns an error if objects cannot be read, delta/pack encoding fails, verification of the
/// written `.pack`/`.idx` fails, or pruning fails.
#[allow(clippy::too_many_lines)]
pub fn repack(repo: &LocalRepository, options: &RepackOptions) -> Result<RepackReport> {
    let common_dir = repo.common_dir();
    let objects_dir = common_dir.join("objects");
    let packs_dir = objects_dir.join("pack");
    let store = ObjectStore::open(repo.git_dir())?;
    let format = store.object_format();

    let (loose_paths, mut all_oids) = collect_loose_objects(&objects_dir, format)?;
    let existing_packs = collect_existing_pack_stems(&packs_dir, format)?;
    if options.all {
        for (_, idx_path) in &existing_packs {
            let idx = gix_pack::index::File::at(idx_path, format.to_gix())
                .map_err(|err| Error::Gix(err.to_string()))?;
            for i in 0..idx.num_objects() {
                all_oids.insert(GitOid::from_raw(idx.oid_at_index(i).as_bytes(), format)?);
            }
        }
    }

    if all_oids.is_empty() {
        return Ok(RepackReport {
            pack_id: None,
            objects_packed: 0,
            delta_objects: 0,
            loose_pruned: 0,
            old_packs_pruned: 0,
            bytes_written: 0,
        });
    }

    if options.dry_run {
        return Ok(RepackReport {
            pack_id: None,
            objects_packed: all_oids.len(),
            delta_objects: 0,
            loose_pruned: if options.prune_loose {
                loose_paths.len()
            } else {
                0
            },
            old_packs_pruned: if options.all && options.prune_loose {
                existing_packs.len()
            } else {
                0
            },
            bytes_written: 0,
        });
    }

    fs::create_dir_all(&packs_dir)?;
    let mut reader = store.bounded_reader(MAX_OBJECT_BYTES)?;
    let mut objects: Vec<(GitOid, RawObject)> = Vec::with_capacity(all_oids.len());
    for oid in &all_oids {
        let obj = reader.read(*oid)?;
        objects.push((*oid, obj));
    }

    // Cluster by object kind and descending size for effective sliding-window OFS_DELTA compression.
    objects.sort_by(|(oid_a, obj_a), (oid_b, obj_b)| {
        kind_code(obj_a.kind)
            .cmp(&kind_code(obj_b.kind))
            .then_with(|| obj_b.data.len().cmp(&obj_a.data.len()))
            .then_with(|| oid_a.cmp(oid_b))
    });

    let pack_name_oid = compute_pack_name_hash(&all_oids, format)?;
    let stem = format!("pack-{}", pack_name_oid.to_hex());
    let pack_path = packs_dir.join(format!("{stem}.pack"));
    let idx_path = packs_dir.join(format!("{stem}.idx"));

    if options.all
        && loose_paths.is_empty()
        && existing_packs.len() == 1
        && existing_packs[0].0 == stem
        && Bundle::at(&idx_path, format.to_gix()).is_ok()
    {
        return Ok(RepackReport {
            pack_id: Some(pack_name_oid),
            objects_packed: all_oids.len(),
            delta_objects: 0,
            loose_pruned: 0,
            old_packs_pruned: 0,
            bytes_written: 0,
        });
    }

    let (bytes_written, delta_objects, index_entries, pack_checksum) =
        write_pack_and_index_temp(&packs_dir, &pack_path, &idx_path, &objects, options, format)?;

    // Verify readability via gix_pack before pruning any covered loose objects or old packs.
    let bundle = Bundle::at(&idx_path, format.to_gix())
        .map_err(|err| Error::CorruptObject(format!("repacked pack verification failed: {err}")))?;
    if bundle.index.num_objects() as usize != index_entries.len() {
        return Err(Error::CorruptObject(format!(
            "repacked index count {} != {}",
            bundle.index.num_objects(),
            index_entries.len()
        )));
    }
    if bundle.index.pack_checksum().as_bytes() != pack_checksum.as_slice() {
        return Err(Error::CorruptObject(
            "repacked index pack_checksum mismatch".to_owned(),
        ));
    }

    let mut loose_pruned = 0_usize;
    let mut old_packs_pruned = 0_usize;
    if options.prune_loose {
        for (oid, path) in &loose_paths {
            if all_oids.contains(oid) && fs::remove_file(path).is_ok() {
                loose_pruned += 1;
            }
        }
        if options.all {
            for (old_stem, old_idx) in existing_packs {
                if old_stem == stem {
                    continue;
                }
                let old_pack = old_idx.with_extension("pack");
                let _ = fs::remove_file(&old_idx);
                let _ = fs::remove_file(&old_pack);
                old_packs_pruned += 1;
            }
        }
        sync_dir(&packs_dir)?;
    }

    Ok(RepackReport {
        pack_id: Some(pack_name_oid),
        objects_packed: objects.len(),
        delta_objects,
        loose_pruned,
        old_packs_pruned,
        bytes_written,
    })
}

/// Run combined native maintenance across `.git/objects/` and `.git/git2/`.
///
/// # Errors
///
/// Returns an error if repacking, sidecar packing, or verification fails.
pub fn run_maintenance(
    repo: &LocalRepository,
    options: &MaintenanceOptions,
) -> Result<MaintenanceReport> {
    let adopted = RecoveryStore::exists(repo.git_dir())?;
    let (sidecar_bytes_before, sidecar_packed_records, sidecar_bytes_after) = if adopted {
        let store = RecoveryStore::open(repo.git_dir())?;
        let before = gc::storage(&store)?.total_bytes;
        if options.pack_sidecar && !options.dry_run {
            let packed_records = {
                let _lock = store.try_lock()?;
                if store.has_pending()? || store.pending_dir()?.exists("migrate")? {
                    return Err(Error::UnsupportedRepository(
                        "pending transaction or migration exists; resolve before maintenance"
                            .to_owned(),
                    ));
                }
                store
                    .pack_loose_cas(DEFAULT_PACK_THRESHOLD_BYTES)?
                    .records_packed
            };
            let after = gc::storage(&store)?.total_bytes;
            (before, packed_records, after)
        } else {
            (before, 0, before)
        }
    } else {
        (0, 0, 0)
    };

    let repack_report = if options.repack_git {
        Some(repack(
            repo,
            &RepackOptions {
                dry_run: options.dry_run,
                ..RepackOptions::default()
            },
        )?)
    } else {
        None
    };

    let verified = if adopted && options.verify_sidecar {
        let recovery = RecoveryRepository::open(repo.git_dir())?;
        let audit = verify::verify(&recovery)?;
        if !audit.is_ok() {
            let first = &audit.issues[0];
            return Err(Error::CorruptRecovery(format!(
                "maintenance verification failed ([{}]: {})",
                first.scope, first.message
            )));
        }
        true
    } else {
        false
    };

    Ok(MaintenanceReport {
        repack: repack_report,
        sidecar_packed_records,
        sidecar_bytes_before,
        sidecar_bytes_after,
        verified,
    })
}

#[derive(Clone, Copy)]
struct WrittenEntry {
    oid: GitOid,
    offset: u64,
    crc32: u32,
}

#[derive(Clone)]
struct WindowSlot<'a> {
    kind: ObjectKind,
    data: &'a [u8],
    offset: u64,
    depth: usize,
}

#[allow(clippy::too_many_lines)]
fn write_pack_and_index_temp(
    packs_dir: &Path,
    final_pack: &Path,
    final_idx: &Path,
    objects: &[(GitOid, RawObject)],
    options: &RepackOptions,
    format: ObjectFormat,
) -> Result<(u64, usize, Vec<WrittenEntry>, Vec<u8>)> {
    let counter = REPACK_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_pack = packs_dir.join(format!("tmp_pack_{pid}_{counter}.pack"));
    let tmp_idx = packs_dir.join(format!("tmp_idx_{pid}_{counter}.idx"));

    let result = (|| -> Result<(u64, usize, Vec<WrittenEntry>, Vec<u8>)> {
        let mut pack_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_pack)?;
        let mut pack_hasher = PackHasher::new(format);

        let mut header = [0_u8; 12];
        header[..4].copy_from_slice(PACK_MAGIC);
        header[4..8].copy_from_slice(&PACK_VERSION.to_be_bytes());
        let obj_count_u32 = u32::try_from(objects.len())
            .map_err(|_| Error::UnsupportedRepository("too many objects for pack v2".to_owned()))?;
        header[8..12].copy_from_slice(&obj_count_u32.to_be_bytes());
        pack_file.write_all(&header)?;
        pack_hasher.update(&header);

        let mut offset = 12_u64;
        let max_depth = options.depth.min(MAX_DELTA_DEPTH);
        let window_cap = options.window;
        let mut window: Vec<WindowSlot<'_>> = Vec::with_capacity(window_cap);
        let mut written_entries = Vec::with_capacity(objects.len());
        let mut delta_objects = 0_usize;

        for (oid, obj) in objects {
            let mut best_delta: Option<(u64, usize, Vec<u8>)> = None;
            if window_cap > 0 && max_depth > 0 && obj.data.len() >= DELTA_BLOCK_LEN {
                for base in window.iter().rev() {
                    if base.kind != obj.kind || base.depth >= max_depth {
                        continue;
                    }
                    if base.data.len() > obj.data.len() * 8 || obj.data.len() > base.data.len() * 8
                    {
                        continue;
                    }
                    let delta = encode_git_delta(base.data, &obj.data);
                    if delta.len() * 10 < obj.data.len() * 9 {
                        let replace = best_delta
                            .as_ref()
                            .is_none_or(|(_, _, prev)| delta.len() < prev.len());
                        if replace {
                            best_delta = Some((base.offset, base.depth + 1, delta));
                        }
                    }
                }
            }

            let entry_offset = offset;
            let mut crc = Crc32Hasher::new();

            let depth_used =
                if let Some((base_offset, next_depth, delta_bytes)) = best_delta {
                    let raw_compressed = compress_zlib(&delta_bytes)?;
                    let hdr = encode_pack_entry_header(6, delta_bytes.len());
                    let dist = entry_offset - base_offset;
                    let ofs = encode_ofs_delta_distance(dist);

                    pack_file.write_all(&hdr)?;
                    pack_file.write_all(&ofs)?;
                    pack_file.write_all(&raw_compressed)?;
                    pack_hasher.update(&hdr);
                    pack_hasher.update(&ofs);
                    pack_hasher.update(&raw_compressed);
                    crc.update(&hdr);
                    crc.update(&ofs);
                    crc.update(&raw_compressed);
                    offset += (hdr.len() + ofs.len() + raw_compressed.len()) as u64;
                    delta_objects += 1;
                    next_depth
                } else {
                    let raw_compressed = compress_zlib(&obj.data)?;
                    let hdr = encode_pack_entry_header(kind_code(obj.kind), obj.data.len());

                    pack_file.write_all(&hdr)?;
                    pack_file.write_all(&raw_compressed)?;
                    pack_hasher.update(&hdr);
                    pack_hasher.update(&raw_compressed);
                    crc.update(&hdr);
                    crc.update(&raw_compressed);
                    offset += (hdr.len() + raw_compressed.len()) as u64;
                    0
                };

            written_entries.push(WrittenEntry {
                oid: *oid,
                offset: entry_offset,
                crc32: crc.finalize(),
            });

            if window_cap > 0 {
                if window.len() == window_cap {
                    window.remove(0);
                }
                window.push(WindowSlot {
                    kind: obj.kind,
                    data: &obj.data,
                    offset: entry_offset,
                    depth: depth_used,
                });
            }
        }

        let pack_checksum = pack_hasher.finalize();
        pack_file.write_all(&pack_checksum)?;
        pack_file.sync_all()?;
        let pack_len = offset + pack_checksum.len() as u64;
        drop(pack_file);

        // Sort entries by OID for `.idx` v2.
        written_entries.sort_by_key(|entry| entry.oid);
        let idx_bytes = encode_idx_v2(&written_entries, &pack_checksum, format)?;
        {
            let mut idx_file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_idx)?;
            idx_file.write_all(&idx_bytes)?;
            idx_file.sync_all()?;
        }

        // Strict Git publication order: .pack first, then .idx, then sync pack dir.
        fs::rename(&tmp_pack, final_pack)?;
        fs::rename(&tmp_idx, final_idx)?;
        sync_dir(packs_dir)?;

        let total_written = pack_len + idx_bytes.len() as u64;
        Ok((total_written, delta_objects, written_entries, pack_checksum))
    })();

    if result.is_err() {
        let _ = fs::remove_file(&tmp_pack);
        let _ = fs::remove_file(&tmp_idx);
    }
    result
}

fn encode_idx_v2(
    sorted_entries: &[WrittenEntry],
    pack_checksum: &[u8],
    format: ObjectFormat,
) -> Result<Vec<u8>> {
    let oid_len = format.raw_len();
    let count = sorted_entries.len();
    let mut out = Vec::with_capacity(8 + 256 * 4 + count * (oid_len + 8) + oid_len * 2);
    out.extend_from_slice(&IDX_MAGIC);
    out.extend_from_slice(&IDX_VERSION.to_be_bytes());

    let mut fanout = [0_u32; 256];
    for entry in sorted_entries {
        let first = usize::from(entry.oid.as_slice()[0]);
        fanout[first] += 1;
    }
    let mut running = 0_u32;
    for slot in &mut fanout {
        running = running
            .checked_add(*slot)
            .ok_or_else(|| Error::CorruptObject("pack index fanout overflows u32".to_owned()))?;
        *slot = running;
        out.extend_from_slice(&running.to_be_bytes());
    }

    for entry in sorted_entries {
        out.extend_from_slice(entry.oid.as_slice());
    }
    for entry in sorted_entries {
        out.extend_from_slice(&entry.crc32.to_be_bytes());
    }

    let mut large_offsets = Vec::new();
    for entry in sorted_entries {
        if let Ok(off32) = u32::try_from(entry.offset)
            && off32 < 0x8000_0000
        {
            out.extend_from_slice(&off32.to_be_bytes());
        } else {
            let large_idx = u32::try_from(large_offsets.len())
                .map_err(|_| Error::CorruptObject("too many large offsets in idx v2".to_owned()))?;
            out.extend_from_slice(&(0x8000_0000_u32 | large_idx).to_be_bytes());
            large_offsets.push(entry.offset);
        }
    }
    for large in large_offsets {
        out.extend_from_slice(&large.to_be_bytes());
    }

    out.extend_from_slice(pack_checksum);
    let mut hasher = PackHasher::new(format);
    hasher.update(&out);
    let idx_checksum = hasher.finalize();
    out.extend_from_slice(&idx_checksum);
    Ok(out)
}

fn collect_loose_objects(
    objects_dir: &Path,
    format: ObjectFormat,
) -> Result<(BTreeMap<GitOid, PathBuf>, BTreeSet<GitOid>)> {
    let mut paths = BTreeMap::new();
    let mut oids = BTreeSet::new();
    let expected_rest = format.hex_len() - 2;
    let Ok(entries) = fs::read_dir(objects_dir) else {
        return Ok((paths, oids));
    };
    for entry in entries {
        let entry = entry?;
        let fanout = entry.file_name();
        let Some(fanout_str) = fanout.to_str() else {
            continue;
        };
        if fanout_str.len() != 2 || !fanout_str.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        if !entry.file_type()?.is_dir() {
            continue;
        }
        for leaf in fs::read_dir(entry.path())? {
            let leaf = leaf?;
            let leaf_name = leaf.file_name();
            let Some(leaf_str) = leaf_name.to_str() else {
                continue;
            };
            if leaf_str.len() != expected_rest || !leaf_str.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            if !leaf.file_type()?.is_file() {
                continue;
            }
            let hex = format!("{fanout_str}{leaf_str}");
            let oid = GitOid::from_hex_for(hex.as_bytes(), format)?;
            oids.insert(oid);
            paths.insert(oid, leaf.path());
        }
    }
    Ok((paths, oids))
}

fn collect_existing_pack_stems(
    packs_dir: &Path,
    format: ObjectFormat,
) -> Result<Vec<(String, PathBuf)>> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(packs_dir) else {
        return Ok(out);
    };
    let expected_hex = format.hex_len();
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if !entry.file_type()?.is_file() || path.extension() != Some(OsStr::new("idx")) {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(OsStr::to_str) else {
            continue;
        };
        if let Some(hex) = stem.strip_prefix("pack-")
            && hex.len() == expected_hex
            && path.with_extension("pack").is_file()
        {
            out.push((stem.to_owned(), path));
        }
    }
    out.sort();
    Ok(out)
}

fn compute_pack_name_hash(oids: &BTreeSet<GitOid>, format: ObjectFormat) -> Result<GitOid> {
    let mut hasher = PackHasher::new(format);
    for oid in oids {
        hasher.update(oid.as_slice());
    }
    let digest = hasher.finalize();
    GitOid::from_raw(&digest, format)
}

const fn kind_code(kind: ObjectKind) -> u8 {
    match kind {
        ObjectKind::Commit => 1,
        ObjectKind::Tree => 2,
        ObjectKind::Blob => 3,
        ObjectKind::Tag => 4,
    }
}

fn encode_pack_entry_header(type_code: u8, mut size: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(10);
    let mut first = ((type_code & 0x07) << 4) | u8::try_from(size & 0x0f).expect("4 bits");
    size >>= 4;
    if size > 0 {
        first |= 0x80;
    }
    out.push(first);
    while size > 0 {
        let mut byte = u8::try_from(size & 0x7f).expect("7 bits");
        size >>= 7;
        if size > 0 {
            byte |= 0x80;
        }
        out.push(byte);
    }
    out
}

fn encode_ofs_delta_distance(mut dist: u64) -> Vec<u8> {
    let mut buf = Vec::with_capacity(10);
    buf.push(u8::try_from(dist & 0x7f).expect("7 bits"));
    loop {
        dist >>= 7;
        if dist == 0 {
            break;
        }
        dist -= 1;
        buf.push(0x80 | u8::try_from(dist & 0x7f).expect("7 bits"));
    }
    buf.reverse();
    buf
}

/// Encode a standard Git binary delta from `base` to `target`.
pub(crate) fn encode_git_delta(base: &[u8], target: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    write_leb128(&mut out, base.len());
    write_leb128(&mut out, target.len());

    if base.len() < DELTA_BLOCK_LEN || target.len() < DELTA_BLOCK_LEN {
        emit_insert(&mut out, target);
        return out;
    }

    let mut table = vec![u32::MAX; DELTA_HASH_SLOTS];
    let step = 4_usize;
    let mut pos = 0_usize;
    while pos + DELTA_BLOCK_LEN <= base.len() {
        let h = hash_block(&base[pos..pos + DELTA_BLOCK_LEN]);
        table[h] = u32::try_from(pos).unwrap_or(u32::MAX);
        pos += step;
    }

    let mut t_pos = 0_usize;
    let mut pending_insert_start = 0_usize;
    while t_pos + DELTA_BLOCK_LEN <= target.len() {
        let h = hash_block(&target[t_pos..t_pos + DELTA_BLOCK_LEN]);
        let candidate = table[h];
        if candidate != u32::MAX {
            let b_start = candidate as usize;
            if b_start + DELTA_BLOCK_LEN <= base.len()
                && base[b_start..b_start + DELTA_BLOCK_LEN]
                    == target[t_pos..t_pos + DELTA_BLOCK_LEN]
            {
                let mut match_len = DELTA_BLOCK_LEN;
                while match_len < MAX_DELTA_COPY_LEN
                    && b_start + match_len < base.len()
                    && t_pos + match_len < target.len()
                    && base[b_start + match_len] == target[t_pos + match_len]
                {
                    match_len += 1;
                }
                if pending_insert_start < t_pos {
                    emit_insert(&mut out, &target[pending_insert_start..t_pos]);
                }
                emit_copy(&mut out, b_start, match_len);
                t_pos += match_len;
                pending_insert_start = t_pos;
                continue;
            }
        }
        t_pos += 1;
    }
    if pending_insert_start < target.len() {
        emit_insert(&mut out, &target[pending_insert_start..]);
    }
    out
}

fn hash_block(block: &[u8]) -> usize {
    let mut h = 0x811c_9dc5_u32;
    for &b in &block[..DELTA_BLOCK_LEN] {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    ((h >> 16) ^ h) as usize & (DELTA_HASH_SLOTS - 1)
}

fn write_leb128(out: &mut Vec<u8>, mut value: usize) {
    loop {
        let mut byte = u8::try_from(value & 0x7f).expect("7 bits");
        value >>= 7;
        if value > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
}

fn emit_insert(out: &mut Vec<u8>, mut bytes: &[u8]) {
    while !bytes.is_empty() {
        let chunk = bytes.len().min(127);
        out.push(u8::try_from(chunk).expect("<= 127"));
        out.extend_from_slice(&bytes[..chunk]);
        bytes = &bytes[chunk..];
    }
}

fn emit_copy(out: &mut Vec<u8>, offset: usize, size: usize) {
    let off = u32::try_from(offset).unwrap_or(u32::MAX);
    let len = u32::try_from(size).unwrap_or(u32::MAX);
    let mut cmd = 0x80_u8;
    let mut args = [0_u8; 7];
    let mut arg_count = 0_usize;
    for shift in 0..4 {
        let b = ((off >> (shift * 8)) & 0xff) as u8;
        if b != 0 {
            cmd |= 1 << shift;
            args[arg_count] = b;
            arg_count += 1;
        }
    }
    for shift in 0..3 {
        let b = ((len >> (shift * 8)) & 0xff) as u8;
        if b != 0 {
            cmd |= 1 << (4 + shift);
            args[arg_count] = b;
            arg_count += 1;
        }
    }
    out.push(cmd);
    out.extend_from_slice(&args[..arg_count]);
}

fn compress_zlib(raw: &[u8]) -> Result<Vec<u8>> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(raw)?;
    Ok(encoder.finish()?)
}

fn sync_dir(dir: &Path) -> Result<()> {
    File::open(dir)?.sync_all()?;
    Ok(())
}

enum PackHasher {
    Sha1(Sha1),
    Sha256(Sha256),
}

impl PackHasher {
    fn new(format: ObjectFormat) -> Self {
        match format {
            ObjectFormat::Sha1 => Self::Sha1(Sha1::new()),
            ObjectFormat::Sha256 => Self::Sha256(Sha256::new()),
        }
    }

    fn update(&mut self, bytes: &[u8]) {
        match self {
            Self::Sha1(h) => h.update(bytes),
            Self::Sha256(h) => h.update(bytes),
        }
    }

    fn finalize(self) -> Vec<u8> {
        match self {
            Self::Sha1(h) => h.finalize().to_vec(),
            Self::Sha256(h) => h.finalize().to_vec(),
        }
    }
}

/// Fuzz helper exercising Git delta encoding/decoding and pack varint decoders without panic.
pub(crate) fn fuzz_pack_writer_inputs(data: &[u8]) {
    let mid = data.len() / 2;
    let (base, target) = data.split_at(mid);
    let delta = encode_git_delta(base, target);
    if let Ok(reconstructed) = apply_git_delta_bounded(base, &delta, target.len() + 64) {
        assert_eq!(reconstructed, target);
    }
    let _ = apply_git_delta_bounded(base, data, 1024 * 1024);
    let _ = parse_pack_header_and_varints(data);
}

fn apply_git_delta_bounded(base: &[u8], delta: &[u8], limit: usize) -> Result<Vec<u8>> {
    let mut pos = 0_usize;
    let base_len = read_leb128(delta, &mut pos)?;
    if base_len != base.len() {
        return Err(Error::CorruptObject("delta base length mismatch".to_owned()));
    }
    let target_len = read_leb128(delta, &mut pos)?;
    if target_len > limit {
        return Err(Error::CorruptObject("delta target exceeds limit".to_owned()));
    }
    let mut out = Vec::with_capacity(target_len);
    while pos < delta.len() {
        let cmd = delta[pos];
        pos += 1;
        if cmd & 0x80 != 0 {
            let mut cp_off = 0_usize;
            let mut cp_len = 0_usize;
            for shift in 0..4 {
                if cmd & (1 << shift) != 0 {
                    let b = *delta
                        .get(pos)
                        .ok_or_else(|| Error::CorruptObject("truncated copy offset".to_owned()))?;
                    pos += 1;
                    cp_off |= usize::from(b) << (shift * 8);
                }
            }
            for shift in 0..3 {
                if cmd & (1 << (4 + shift)) != 0 {
                    let b = *delta
                        .get(pos)
                        .ok_or_else(|| Error::CorruptObject("truncated copy size".to_owned()))?;
                    pos += 1;
                    cp_len |= usize::from(b) << (shift * 8);
                }
            }
            if cp_len == 0 {
                cp_len = 0x10000;
            }
            let end = cp_off
                .checked_add(cp_len)
                .filter(|&e| e <= base.len())
                .ok_or_else(|| Error::CorruptObject("delta copy out of bounds".to_owned()))?;
            if out.len() + cp_len > target_len {
                return Err(Error::CorruptObject("delta overflows target".to_owned()));
            }
            out.extend_from_slice(&base[cp_off..end]);
        } else if cmd != 0 {
            let len = usize::from(cmd);
            let end = pos
                .checked_add(len)
                .filter(|&e| e <= delta.len())
                .ok_or_else(|| Error::CorruptObject("truncated delta insert".to_owned()))?;
            if out.len() + len > target_len {
                return Err(Error::CorruptObject("delta overflows target".to_owned()));
            }
            out.extend_from_slice(&delta[pos..end]);
            pos = end;
        } else {
            return Err(Error::CorruptObject("reserved delta opcode 0".to_owned()));
        }
    }
    if out.len() != target_len {
        return Err(Error::CorruptObject("truncated delta result".to_owned()));
    }
    Ok(out)
}

fn read_leb128(bytes: &[u8], pos: &mut usize) -> Result<usize> {
    let mut val = 0_usize;
    let mut shift = 0_u32;
    loop {
        let b = *bytes
            .get(*pos)
            .ok_or_else(|| Error::CorruptObject("truncated leb128".to_owned()))?;
        *pos += 1;
        val |= usize::from(b & 0x7f).checked_shl(shift).ok_or_else(|| {
            Error::CorruptObject("leb128 shift overflow".to_owned())
        })?;
        if b & 0x80 == 0 {
            return Ok(val);
        }
        shift += 7;
        if shift >= usize::BITS {
            return Err(Error::CorruptObject("leb128 overflow".to_owned()));
        }
    }
}

fn parse_pack_header_and_varints(data: &[u8]) -> Result<()> {
    let mut cursor = io::Cursor::new(data);
    let mut hdr = [0_u8; 12];
    cursor.read_exact(&mut hdr)?;
    if &hdr[..4] != PACK_MAGIC {
        return Err(Error::CorruptObject("bad pack magic".to_owned()));
    }
    let version = u32::from_be_bytes(hdr[4..8].try_into().expect("4 bytes"));
    if version != PACK_VERSION {
        return Err(Error::CorruptObject("bad pack version".to_owned()));
    }
    let mut pos = 12_usize;
    while pos < data.len() {
        let first = data[pos];
        pos += 1;
        let kind = (first >> 4) & 0x07;
        let mut c = first;
        while c & 0x80 != 0 {
            c = *data
                .get(pos)
                .ok_or_else(|| Error::CorruptObject("truncated varint".to_owned()))?;
            pos += 1;
        }
        if kind == 6 {
            let mut ofs_c = *data
                .get(pos)
                .ok_or_else(|| Error::CorruptObject("truncated ofs".to_owned()))?;
            pos += 1;
            while ofs_c & 0x80 != 0 {
                ofs_c = *data
                    .get(pos)
                    .ok_or_else(|| Error::CorruptObject("truncated ofs".to_owned()))?;
                pos += 1;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ofs_delta_distance_round_trips() {
        for dist in [1_u64, 127, 128, 129, 16_383, 16_511, 1_048_576, 100_000_000] {
            let enc = encode_ofs_delta_distance(dist);
            let mut ofs = u64::from(enc[0] & 0x7f);
            let mut idx = 0;
            while enc[idx] & 0x80 != 0 {
                idx += 1;
                ofs = ((ofs + 1) << 7) + u64::from(enc[idx] & 0x7f);
            }
            assert_eq!(ofs, dist, "failed round-trip for {dist}");
        }
    }

    #[test]
    fn git_delta_encoder_round_trips_edits() {
        let base = b"alpha beta gamma delta epsilon zeta eta theta iota kappa\n".repeat(10);
        let mut target = base.clone();
        target.splice(50..60, b"REPLACED_BLOCK".iter().copied());
        target.extend_from_slice(b"TAIL_BYTES");
        let delta = encode_git_delta(&base, &target);
        assert!(delta.len() < target.len() / 2);
        let decoded = apply_git_delta_bounded(&base, &delta, target.len() + 64).unwrap();
        assert_eq!(decoded, target);
    }
}
