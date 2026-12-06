use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Cursor, Read};

use git2_core::Error;
use git2_core::recovery::{CapturePolicy, ContentId, RecoveryStore};
use git2_core::recovery_pack_support::{
    CDC_MAX_SIZE, CDC_MIN_SIZE, ChunkRecipe, DEFAULT_PACK_THRESHOLD_BYTES, FastCdc, PackCatalog,
    PackIndex, open_packed_reader_at, write_pack_at,
};

use crate::Rng;

fn pseudo_random_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut rng = Rng::new(seed);
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        let word = rng.next().to_le_bytes();
        let take = (len - out.len()).min(word.len());
        out.extend_from_slice(&word[..take]);
    }
    out
}

fn chunk_all(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut cdc = FastCdc::new(Cursor::new(bytes));
    let mut chunks = Vec::new();
    let mut buf = Vec::new();
    while cdc.read_chunk(&mut buf).expect("chunk read") {
        chunks.push(buf.clone());
    }
    chunks
}

#[test]
fn cdc_reconstructs_exact_bytes_and_enforces_size_bounds() {
    for (seed, len) in [
        (1, 0_usize),
        (2, 1),
        (3, 16 * 1024),
        (4, 64 * 1024),
        (5, 1024 * 1024),
        (6, 8 * 1024 * 1024),
    ] {
        let input = pseudo_random_bytes(seed, len);
        let chunks = chunk_all(&input);
        if len == 0 {
            assert!(chunks.is_empty());
        } else {
            assert!(!chunks.is_empty());
            for chunk in &chunks[..chunks.len().saturating_sub(1)] {
                assert!(
                    (CDC_MIN_SIZE..=CDC_MAX_SIZE).contains(&chunk.len()),
                    "non-final chunk length {} out of bounds for input len {len}",
                    chunk.len()
                );
            }
            let last = chunks.last().unwrap();
            assert!(!last.is_empty() && last.len() <= CDC_MAX_SIZE);
        }
        let reconstructed: Vec<u8> = chunks.into_iter().flatten().collect();
        assert_eq!(reconstructed, input);
    }
}

#[test]
fn cdc_preserves_chunks_after_localized_insertion() {
    let original = pseudo_random_bytes(0xdead_beef_cafe_1234, 4 * 1024 * 1024);
    let mut edited = Vec::with_capacity(original.len() + 17);
    edited.extend_from_slice(&original[..1000]);
    edited.extend_from_slice(b"INSERTED-17-BYTES");
    edited.extend_from_slice(&original[1000..]);

    let original_chunks = chunk_all(&original);
    let edited_chunks = chunk_all(&edited);

    let orig_ids: BTreeSet<ContentId> = original_chunks
        .iter()
        .map(|chunk| ContentId::for_bytes(chunk))
        .collect();
    let preserved = edited_chunks
        .iter()
        .filter(|chunk| orig_ids.contains(&ContentId::for_bytes(chunk)))
        .count();
    let ratio = (preserved as f64) / (original_chunks.len() as f64);
    assert!(
        ratio > 0.90,
        "expected >90% chunk preservation after 17-byte insertion at offset 1000, got {:.2}% ({preserved}/{})",
        ratio * 100.0,
        original_chunks.len()
    );
}

#[test]
fn pack_recipe_and_index_round_trip_and_dedup_ten_versions() {
    let packs_dir = tempfile::tempdir().unwrap();
    let base = pseudo_random_bytes(0x1234_5678_9abc_def0, 4 * 1024 * 1024);

    let mut versions = Vec::new();
    for v in 0..10_usize {
        let mut buf = base.clone();
        let offset = (v * 350_000) % (buf.len() - 4096);
        for b in &mut buf[offset..offset + 4096] {
            *b ^= u8::try_from((v + 1) * 17 & 0xff).unwrap();
        }
        versions.push(buf);
    }

    let mut all_chunk_bytes: Vec<Vec<u8>> = Vec::new();
    let mut recipes = Vec::new();
    for version in &versions {
        let chunks = chunk_all(version);
        let mut recipe_entries = Vec::with_capacity(chunks.len());
        for chunk in chunks {
            let cid = ContentId::for_bytes(&chunk);
            recipe_entries.push((cid, u32::try_from(chunk.len()).unwrap()));
            all_chunk_bytes.push(chunk);
        }
        let recipe = ChunkRecipe {
            total_size: u64::try_from(version.len()).unwrap(),
            chunks: recipe_entries,
        };
        let encoded = recipe.encode().unwrap();
        assert_eq!(ChunkRecipe::decode(&encoded).unwrap(), recipe);
        recipes.push((ContentId::for_bytes(version), recipe));
    }

    let chunk_refs: Vec<&[u8]> = all_chunk_bytes.iter().map(Vec::as_slice).collect();
    let pack_id = write_pack_at(packs_dir.path(), &chunk_refs)
        .unwrap()
        .expect("non-empty pack");
    let hex = pack_id.to_hex();
    let g2p_size = fs::metadata(packs_dir.path().join(format!("pack-{hex}.g2p")))
        .unwrap()
        .len();
    let g2i_size = fs::metadata(packs_dir.path().join(format!("pack-{hex}.g2i")))
        .unwrap()
        .len();

    let total_packed_bytes = g2p_size + g2i_size;
    assert!(
        total_packed_bytes < (base.len() as u64 * 3) / 2,
        "10 versions of 4 MiB file should pack to <1.5x single-version size, got {total_packed_bytes} bytes"
    );

    let catalog = PackCatalog::open_dir(packs_dir.path()).unwrap();
    assert_eq!(catalog.packs().len(), 1);
    let idx_bytes = fs::read(packs_dir.path().join(format!("pack-{hex}.g2i"))).unwrap();
    let decoded_idx = PackIndex::decode(&idx_bytes).unwrap();
    assert_eq!(decoded_idx.encode().unwrap(), idx_bytes);

    for (version, (expected_id, recipe)) in versions.iter().zip(recipes.into_iter()) {
        let mut reader =
            open_packed_reader_at(packs_dir.path(), recipe, expected_id, version.len()).unwrap();
        let mut reconstructed = Vec::new();
        reader.read_to_end(&mut reconstructed).unwrap();
        assert_eq!(&reconstructed, version);
    }
}

#[test]
fn pack_rejects_bit_flips_in_g2p_g2i_and_recipe() {
    let packs_dir = tempfile::tempdir().unwrap();
    let payload = b"compressible chunk bytes ".repeat(2000);
    let cid = ContentId::for_bytes(&payload);
    let pack_id = write_pack_at(packs_dir.path(), &[payload.as_slice()])
        .unwrap()
        .unwrap();
    let hex = pack_id.to_hex();
    let g2p_path = packs_dir.path().join(format!("pack-{hex}.g2p"));
    let g2i_path = packs_dir.path().join(format!("pack-{hex}.g2i"));

    let recipe = ChunkRecipe {
        total_size: u64::try_from(payload.len()).unwrap(),
        chunks: vec![(cid, u32::try_from(payload.len()).unwrap())],
    };
    let mut bad_recipe_len = recipe.encode().unwrap();
    bad_recipe_len[13] ^= 0x01;
    assert!(matches!(
        ChunkRecipe::decode(&bad_recipe_len),
        Err(Error::CorruptRecovery(_))
    ));
    let mut bad_recipe_cid_bytes = recipe.encode().unwrap();
    bad_recipe_cid_bytes[30] ^= 0x01;
    let bad_recipe_cid = ChunkRecipe::decode(&bad_recipe_cid_bytes).unwrap();
    let mut bad_cid_reader =
        open_packed_reader_at(packs_dir.path(), bad_recipe_cid, cid, payload.len()).unwrap();
    let mut tmp = Vec::new();
    assert!(bad_cid_reader.read_to_end(&mut tmp).is_err());

    let orig_g2i = fs::read(&g2i_path).unwrap();
    let mut bad_g2i = orig_g2i.clone();
    bad_g2i[20] ^= 0x01;
    assert!(matches!(
        PackIndex::decode(&bad_g2i),
        Err(Error::CorruptRecovery(_))
    ));

    // Flip a byte inside the compressed payload of .g2p (after the 19-byte header + 41-byte entry header).
    let orig_g2p = fs::read(&g2p_path).unwrap();
    let mut bad_g2p = orig_g2p.clone();
    bad_g2p[19 + 41 + 2] ^= 0xff;
    fs::write(&g2p_path, &bad_g2p).unwrap();

    let mut reader =
        open_packed_reader_at(packs_dir.path(), recipe.clone(), cid, payload.len()).unwrap();
    let mut out = Vec::new();
    let err = reader.read_to_end(&mut out).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(
        err.to_string().contains("CRC32") || err.to_string().contains("corrupt"),
        "unexpected error: {err}"
    );

    // Restore .g2p and corrupt .g2i offset on disk -> PackCatalog::open_dir catches checksum mismatch.
    fs::write(&g2p_path, &orig_g2p).unwrap();
    fs::write(&g2i_path, &bad_g2i).unwrap();
    assert!(matches!(
        PackCatalog::open_dir(packs_dir.path()),
        Err(Error::CorruptRecovery(_))
    ));
}

fn id_bytes(id: ContentId) -> [u8; 32] {
    let hex = id.to_hex();
    let mut out = [0_u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap();
    }
    out
}

#[test]
fn pack_rejects_zstd_bomb_without_oversized_allocation() {
    let packs_dir = tempfile::tempdir().unwrap();
    // Create a valid 200 KiB zero chunk compressed with zstd, then forge a .g2p claiming raw_len = 16 bytes
    // while keeping CRC32 valid over the forged entry header — PackedCasReader / decode_chunk_payload
    // must stop at 17 bytes and reject with CorruptRecovery.
    let zeros = vec![0_u8; 200 * 1024];
    let zstd_payload = zstd::stream::encode_all(Cursor::new(&zeros), 3).unwrap();
    assert!(zstd_payload.len() < 128);

    let fake_chunk = b"1234567890abcdef";
    let fake_cid = ContentId::for_bytes(fake_chunk);

    // Construct a forged .g2p + .g2i where raw_len = 16, codec = 0x02 (zstd), payload = 200 KiB zstd frame.
    let mut pack_body = Vec::new();
    pack_body.extend_from_slice(b"git2-pack\0\x01");
    pack_body.extend_from_slice(&1_u64.to_le_bytes());
    let entry_offset = pack_body.len() as u64;
    let mut entry_hdr = Vec::new();
    entry_hdr.extend_from_slice(&id_bytes(fake_cid));
    entry_hdr.extend_from_slice(&16_u32.to_le_bytes());
    entry_hdr.extend_from_slice(&u32::try_from(zstd_payload.len()).unwrap().to_le_bytes());
    entry_hdr.push(0x02);
    let mut crc = crc32fast::Hasher::new();
    crc.update(&entry_hdr);
    crc.update(&zstd_payload);
    pack_body.extend_from_slice(&entry_hdr);
    pack_body.extend_from_slice(&zstd_payload);
    pack_body.extend_from_slice(&crc.finalize().to_le_bytes());
    let pack_id = ContentId::for_bytes(&pack_body);
    pack_body.extend_from_slice(&id_bytes(pack_id));

    let mut pidx_body = Vec::new();
    pidx_body.extend_from_slice(b"git2-pidx\0\x01");
    pidx_body.extend_from_slice(&id_bytes(pack_id));
    pidx_body.extend_from_slice(&1_u64.to_le_bytes());
    pidx_body.extend_from_slice(&id_bytes(fake_cid));
    pidx_body.extend_from_slice(&entry_offset.to_le_bytes());
    pidx_body.extend_from_slice(&16_u32.to_le_bytes());
    pidx_body.extend_from_slice(&u32::try_from(zstd_payload.len()).unwrap().to_le_bytes());
    let pidx_id = ContentId::for_bytes(&pidx_body);
    pidx_body.extend_from_slice(&id_bytes(pidx_id));

    use std::os::unix::fs::PermissionsExt;
    let hex = pack_id.to_hex();
    let g2p_path = packs_dir.path().join(format!("pack-{hex}.g2p"));
    let g2i_path = packs_dir.path().join(format!("pack-{hex}.g2i"));
    fs::write(&g2p_path, pack_body).unwrap();
    fs::write(&g2i_path, pidx_body).unwrap();
    fs::set_permissions(&g2p_path, fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(&g2i_path, fs::Permissions::from_mode(0o600)).unwrap();

    let recipe = ChunkRecipe {
        total_size: 16,
        chunks: vec![(fake_cid, 16)],
    };
    let mut reader = open_packed_reader_at(packs_dir.path(), recipe, fake_cid, 1024).unwrap();
    let mut out = Vec::new();
    let err = reader.read_to_end(&mut out).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(
        err.to_string().contains("decompressed to 17 bytes"),
        "expected bounded bomb rejection at 17 bytes, got: {err}"
    );
}

#[test]
fn recovery_store_initializes_format_5_and_serves_loose_and_packed_transparently() {
    let git_dir = tempfile::tempdir().unwrap();
    let store = RecoveryStore::initialize(git_dir.path(), CapturePolicy::default()).unwrap();
    assert_eq!(fs::read(store.root().join("format")).unwrap(), b"5\n");
    assert!(store.root().join("packs").is_dir());
    assert!(store.root().join("recipes").is_dir());

    let small = b"small loose payload".to_vec();
    let large_a = pseudo_random_bytes(0xa11c_e001, 512 * 1024);
    let mut large_b = large_a.clone();
    large_b[12_345] ^= 0x55;

    let id_small = store.put_content(&small).unwrap();
    let id_a = store.put_content(&large_a).unwrap();
    let id_b = store.put_content_from_reader(Cursor::new(&large_b), 1024 * 1024).unwrap();

    let pack_outcome = store.pack_loose_cas(DEFAULT_PACK_THRESHOLD_BYTES).unwrap();
    assert_eq!(pack_outcome.records_packed, 2);
    assert!(pack_outcome.chunks_reused > 0);

    // Small payload stays loose; large payloads moved into recipes/ + packs/ and unlinked from cas/.
    let small_hex = id_small.to_hex();
    let a_hex = id_a.to_hex();
    assert!(store.root().join("cas").join(&small_hex[..2]).join(&small_hex[2..]).is_file());
    assert!(!store.root().join("cas").join(&a_hex[..2]).join(&a_hex[2..]).exists());
    assert!(store.root().join("recipes").join(&a_hex[..2]).join(&a_hex[2..]).is_file());

    // Transparent reads & deduplicating re-puts work identically for both loose and packed.
    assert_eq!(store.read_content(id_small).unwrap(), small);
    assert_eq!(store.read_content(id_a).unwrap(), large_a);
    assert_eq!(store.read_content(id_b).unwrap(), large_b);

    let mut streamed = Vec::new();
    let written = store.read_content_to_writer(id_a, &mut streamed, large_a.len()).unwrap();
    assert_eq!(written, large_a.len() as u64);
    assert_eq!(streamed, large_a);

    assert_eq!(store.put_content(&large_a).unwrap(), id_a);
    assert_eq!(
        store.put_content_from_reader(Cursor::new(&large_b), 1024 * 1024).unwrap(),
        id_b
    );
    // Dedup must NOT recreate loose copies for already-packed payloads.
    assert!(!store.root().join("cas").join(&a_hex[..2]).join(&a_hex[2..]).exists());

    // Corrupt packed chunk -> Read/read_content returns CorruptRecovery.
    let packs_dir = store.root().join("packs");
    let g2p = fs::read_dir(&packs_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().and_then(|s| s.to_str()) == Some("g2p"))
        .unwrap();
    let mut g2p_bytes = fs::read(&g2p).unwrap();
    let mid = g2p_bytes.len() / 2;
    g2p_bytes[mid] ^= 0xff;
    fs::write(&g2p, g2p_bytes).unwrap();
    assert!(matches!(
        store.read_content(id_a),
        Err(Error::CorruptRecovery(_))
    ));
}

#[test]
fn packed_cas_512mib_streaming_stays_under_rss_budget() {
    let git_dir = tempfile::tempdir().unwrap();
    let store = RecoveryStore::initialize(git_dir.path(), CapturePolicy::default()).unwrap();

    struct RepeatedReader {
        remaining: usize,
        pattern: Vec<u8>,
    }
    impl Read for RepeatedReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.remaining == 0 {
                return Ok(0);
            }
            let n = buf.len().min(self.remaining);
            let mut offset = 0;
            while offset < n {
                let take = (n - offset).min(self.pattern.len());
                buf[offset..offset + take].copy_from_slice(&self.pattern[..take]);
                offset += take;
            }
            self.remaining -= n;
            Ok(n)
        }
    }

    let total_bytes = 512 * 1024 * 1024_usize;
    let id = store
        .put_content_from_reader(
            RepeatedReader {
                remaining: total_bytes,
                pattern: vec![0x42_u8; 64 * 1024],
            },
            total_bytes,
        )
        .unwrap();
    let read_rss_kb = || -> Option<u64> {
        let status = fs::read_to_string("/proc/self/status").ok()?;
        status
            .lines()
            .find_map(|line| line.strip_prefix("VmRSS:"))
            .and_then(|val| val.split_whitespace().next())
            .and_then(|num| num.parse::<u64>().ok())
    };
    let before_rss_kb = read_rss_kb().unwrap_or(0);
    let packed = store.pack_loose_cas(DEFAULT_PACK_THRESHOLD_BYTES).unwrap();
    assert_eq!(packed.records_packed, 1);

    let streamed_len = store
        .read_content_to_writer(id, io::sink(), total_bytes)
        .unwrap();
    assert_eq!(streamed_len, total_bytes as u64);

    if let Some(after_rss_kb) = read_rss_kb() {
        let delta_kb = after_rss_kb.saturating_sub(before_rss_kb);
        assert!(
            delta_kb < 64 * 1024,
            "512 MiB packed CAS pack+stream grew RSS by {delta_kb} KiB (before={before_rss_kb}, after={after_rss_kb})"
        );
    }
}
