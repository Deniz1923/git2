use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Cursor, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use git2_core::Error;
use git2_core::gc::{self, CollectionFailpoint, Options as GcOptions};
use git2_core::migrate::{
    MigrateFailpoint, MigrateOptions, migrate_sidecar, migrate_sidecar_with_hook,
    rollback_migration,
};
use git2_core::recovery::{CapturePolicy, ContentId, RecoveryStore};
use git2_core::recovery_pack_support::{
    CDC_MAX_SIZE, CDC_MIN_SIZE, ChunkRecipe, DEFAULT_PACK_THRESHOLD_BYTES, FastCdc, PackCatalog,
    PackIndex, open_packed_reader_at, write_pack_at,
};
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::sidecar;
use git2_core::transaction::RecoveryRepository;
use git2_core::verify;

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
    assert!(
        preserved * 10 > original_chunks.len() * 9,
        "expected >90% chunk preservation after 17-byte insertion at offset 1000, got {preserved}/{}",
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
            *b ^= u8::try_from(((v + 1) * 17) & 0xff).unwrap();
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
    let pack_bytes = fs::metadata(packs_dir.path().join(format!("pack-{hex}.g2p")))
        .unwrap()
        .len();
    let index_bytes = fs::metadata(packs_dir.path().join(format!("pack-{hex}.g2i")))
        .unwrap()
        .len();

    let total_packed_bytes = pack_bytes + index_bytes;
    assert!(
        total_packed_bytes < (base.len() as u64 * 3) / 2,
        "10 versions of 4 MiB file should pack to <1.5x single-version size, got {total_packed_bytes} bytes"
    );

    let catalog = PackCatalog::open_dir(packs_dir.path()).unwrap();
    assert_eq!(catalog.packs().len(), 1);
    let idx_bytes = fs::read(packs_dir.path().join(format!("pack-{hex}.g2i"))).unwrap();
    let decoded_idx = PackIndex::decode(&idx_bytes).unwrap();
    assert_eq!(decoded_idx.encode().unwrap(), idx_bytes);

    for (version, (expected_id, recipe)) in versions.iter().zip(recipes) {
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

    let orig_index = fs::read(&g2i_path).unwrap();
    let mut bad_index = orig_index.clone();
    bad_index[20] ^= 0x01;
    assert!(matches!(
        PackIndex::decode(&bad_index),
        Err(Error::CorruptRecovery(_))
    ));

    // Flip a byte inside the compressed payload of .g2p (after the 19-byte header + 41-byte entry header).
    let orig_pack = fs::read(&g2p_path).unwrap();
    let mut bad_pack = orig_pack.clone();
    bad_pack[19 + 41 + 2] ^= 0xff;
    fs::write(&g2p_path, &bad_pack).unwrap();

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
    fs::write(&g2p_path, &orig_pack).unwrap();
    fs::write(&g2i_path, &bad_index).unwrap();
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
    let id_b = store
        .put_content_from_reader(Cursor::new(&large_b), 1024 * 1024)
        .unwrap();

    let pack_outcome = store.pack_loose_cas(DEFAULT_PACK_THRESHOLD_BYTES).unwrap();
    assert_eq!(pack_outcome.records_packed, 2);
    assert!(pack_outcome.chunks_reused > 0);

    // Small payload stays loose; large payloads moved into recipes/ + packs/ and unlinked from cas/.
    let small_hex = id_small.to_hex();
    let a_hex = id_a.to_hex();
    assert!(
        store
            .root()
            .join("cas")
            .join(&small_hex[..2])
            .join(&small_hex[2..])
            .is_file()
    );
    assert!(
        !store
            .root()
            .join("cas")
            .join(&a_hex[..2])
            .join(&a_hex[2..])
            .exists()
    );
    assert!(
        store
            .root()
            .join("recipes")
            .join(&a_hex[..2])
            .join(&a_hex[2..])
            .is_file()
    );

    // Transparent reads & deduplicating re-puts work identically for both loose and packed.
    assert_eq!(store.read_content(id_small).unwrap(), small);
    assert_eq!(store.read_content(id_a).unwrap(), large_a);
    assert_eq!(store.read_content(id_b).unwrap(), large_b);

    let mut streamed = Vec::new();
    let written = store
        .read_content_to_writer(id_a, &mut streamed, large_a.len())
        .unwrap();
    assert_eq!(written, large_a.len() as u64);
    assert_eq!(streamed, large_a);

    assert_eq!(store.put_content(&large_a).unwrap(), id_a);
    assert_eq!(
        store
            .put_content_from_reader(Cursor::new(&large_b), 1024 * 1024)
            .unwrap(),
        id_b
    );
    // Dedup must NOT recreate loose copies for already-packed payloads.
    assert!(
        !store
            .root()
            .join("cas")
            .join(&a_hex[..2])
            .join(&a_hex[2..])
            .exists()
    );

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

#[test]
fn packed_cas_512mib_streaming_stays_under_rss_budget() {
    if std::env::var_os("GIT2_TEST_RSS_CHILD").is_none() {
        let exe = std::env::current_exe().unwrap();
        let out = Command::new(exe)
            .args([
                "--exact",
                "packed_cas::packed_cas_512mib_streaming_stays_under_rss_budget",
                "--nocapture",
            ])
            .env("GIT2_TEST_RSS_CHILD", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "isolated RSS child failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        return;
    }

    let git_dir = tempfile::tempdir().unwrap();
    let store = RecoveryStore::initialize(git_dir.path(), CapturePolicy::default()).unwrap();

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
    let read_hwm_kb = || -> Option<u64> {
        let status = fs::read_to_string("/proc/self/status").ok()?;
        status
            .lines()
            .find_map(|line| line.strip_prefix("VmHWM:"))
            .and_then(|val| val.split_whitespace().next())
            .and_then(|num| num.parse::<u64>().ok())
    };
    let packed = store.pack_loose_cas(DEFAULT_PACK_THRESHOLD_BYTES).unwrap();
    assert_eq!(packed.records_packed, 1);

    let streamed_len = store
        .read_content_to_writer(id, io::sink(), total_bytes)
        .unwrap();
    assert_eq!(streamed_len, total_bytes as u64);

    if let Some(peak_kb) = read_hwm_kb() {
        assert!(
            peak_kb < 64 * 1024,
            "512 MiB packed CAS pack+stream reached peak RSS {peak_kb} KiB (budget < 65536 KiB)"
        );
    }
}

fn init_git_repo_with_large_versions(versions: usize) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "migrate test")
            .env("GIT_AUTHOR_EMAIL", "migrate@example.invalid")
            .env("GIT_COMMITTER_NAME", "migrate test")
            .env("GIT_COMMITTER_EMAIL", "migrate@example.invalid")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "--quiet", "-b", "main"]);
    git(&["config", "user.name", "Migrate Test"]);
    git(&["config", "user.email", "migrate@example.invalid"]);

    let mut payload = pseudo_random_bytes(0xface_b00c, 512 * 1024);
    fs::write(dir.path().join("small.txt"), b"hello small\n").unwrap();
    fs::write(dir.path().join("big.bin"), &payload).unwrap();
    git(&["add", "small.txt", "big.bin"]);
    git(&["commit", "--quiet", "-m", "v0"]);

    let repo = LocalRepository::discover(dir.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    for i in 1..versions {
        payload[i * 1024] ^= 0x33;
        fs::write(dir.path().join("big.bin"), &payload).unwrap();
        repo.checkpoint_with_options(Some(format!("tag-v{i}").as_bytes()), None, false)
            .unwrap();
    }
    let rec = RecoveryRepository::open(dir.path()).unwrap();
    let head_view = rec.store().current_view().unwrap();
    rec.store().write_tag("keep-v", head_view, false).unwrap();
    dir
}

/// Downgrade a newly adopted Format 5 store without packs/recipes back into a clean Format 4
/// store so migration tests exercise real Format 4 -> 5 transitions.
fn convert_clean_store_to_format_4(git_dir: &Path) {
    let sidecar = git_dir.join("git2");
    fs::remove_dir_all(sidecar.join("packs")).unwrap();
    fs::remove_dir_all(sidecar.join("recipes")).unwrap();
    fs::write(sidecar.join("format"), b"4\n").unwrap();
    fs::set_permissions(sidecar.join("format"), fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn migrate_handles_failpoints_resumes_and_verifies_format_4_to_5() {
    for failpoint in [
        MigrateFailpoint::AfterVerifyFormat4,
        MigrateFailpoint::AfterCreateDirs,
        MigrateFailpoint::AfterPackCas,
        MigrateFailpoint::AfterWriteFormat5,
        MigrateFailpoint::AfterCleanupMarker,
    ] {
        let dir = init_git_repo_with_large_versions(4);
        let git_dir = dir.path().join(".git");
        convert_clean_store_to_format_4(&git_dir);

        // Format 4 store is refused by normal open() until migrated.
        assert!(matches!(
            RecoveryStore::open(&git_dir),
            Err(Error::UnsupportedRepository(msg)) if msg.contains("git2 sidecar migrate")
        ));

        // Dry run checks without modifying disk or creating lock/packs/recipes.
        let _ = fs::remove_file(git_dir.join("git2/lock"));
        let dry = migrate_sidecar(
            &git_dir,
            MigrateOptions {
                dry_run: true,
                pack_existing: true,
            },
        )
        .unwrap();
        assert_eq!(dry.from_format, 4);
        assert_eq!(dry.to_format, 5);
        assert!(!dry.already_migrated);
        assert!(dry.packed_records >= 4);
        assert!(!git_dir.join("git2/lock").exists());
        assert!(!git_dir.join("git2/packs").exists());
        assert_eq!(fs::read(git_dir.join("git2/format")).unwrap(), b"4\n");

        // Inject crash at failpoint.
        let err = migrate_sidecar_with_hook(
            &git_dir,
            MigrateOptions {
                dry_run: false,
                pack_existing: true,
            },
            |fp| {
                if fp == failpoint {
                    Err(Error::UnsupportedRepository("simulated crash".to_owned()))
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("simulated crash"));

        // Before AfterWriteFormat5, format must remain 4\n and rollback_migration succeeds.
        if matches!(
            failpoint,
            MigrateFailpoint::AfterVerifyFormat4
                | MigrateFailpoint::AfterCreateDirs
                | MigrateFailpoint::AfterPackCas
        ) {
            assert_eq!(fs::read(git_dir.join("git2/format")).unwrap(), b"4\n");
            assert!(git_dir.join("git2/pending/migrate").exists());
        } else {
            assert_eq!(fs::read(git_dir.join("git2/format")).unwrap(), b"5\n");
        }

        // Re-running migrate_sidecar resumes cleanly and finishes Format 5 migration.
        let outcome = migrate_sidecar(
            &git_dir,
            MigrateOptions {
                dry_run: false,
                pack_existing: true,
            },
        )
        .unwrap();
        if failpoint == MigrateFailpoint::AfterCleanupMarker {
            assert_eq!(outcome.from_format, 5);
            assert_eq!(outcome.to_format, 5);
            assert!(outcome.already_migrated);
        } else {
            assert_eq!(outcome.from_format, 4);
            assert_eq!(outcome.to_format, 5);
            assert!(!outcome.already_migrated);
            assert!(outcome.packed_records >= 4);
        }
        assert!(!git_dir.join("git2/pending/migrate").exists());
        assert_eq!(fs::read(git_dir.join("git2/format")).unwrap(), b"5\n");

        let rec = RecoveryRepository::open(dir.path()).unwrap();
        let audit = verify::verify(&rec).unwrap();
        assert!(
            audit.is_ok(),
            "verify issues after {failpoint:?}: {:?}",
            audit.issues
        );
        assert_eq!(rec.store().chain().unwrap().len(), 4);
        assert!(rec.store().read_tag("keep-v").unwrap().is_some());

        // Re-running migrate on Format 5 is an idempotent no-op.
        let repeat = migrate_sidecar(&git_dir, MigrateOptions::default()).unwrap();
        assert!(repeat.already_migrated);
        assert_eq!(repeat.from_format, 5);
        assert_eq!(repeat.to_format, 5);
    }
}

#[test]
fn migrate_refuses_pending_and_legacy_and_supports_pre_flip_rollback() {
    let dir = init_git_repo_with_large_versions(2);
    let git_dir = dir.path().join(".git");
    convert_clean_store_to_format_4(&git_dir);

    // Active pending transaction refuses migration.
    let active = git_dir.join("git2/pending/active");
    fs::write(&active, b"pending").unwrap();
    fs::set_permissions(&active, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(matches!(
        migrate_sidecar(&git_dir, MigrateOptions::default()),
        Err(Error::PendingTransaction(_))
    ));
    fs::remove_file(&active).unwrap();

    // Crash at AfterPackCas then roll back cleanly to untouched Format 4.
    let _ = migrate_sidecar_with_hook(
        &git_dir,
        MigrateOptions {
            dry_run: false,
            pack_existing: true,
        },
        |fp| {
            if fp == MigrateFailpoint::AfterPackCas {
                Err(Error::UnsupportedRepository("stop".to_owned()))
            } else {
                Ok(())
            }
        },
    );
    assert!(rollback_migration(&git_dir).unwrap());
    assert_eq!(fs::read(git_dir.join("git2/format")).unwrap(), b"4\n");
    assert!(!git_dir.join("git2/packs").exists());
    assert!(!git_dir.join("git2/recipes").exists());
    assert!(!git_dir.join("git2/pending/migrate").exists());

    // Legacy formats 1-3 remain refused.
    for marker in [b"1\n", b"2\n", b"3\n"] {
        fs::write(git_dir.join("git2/format"), marker).unwrap();
        assert!(matches!(
            migrate_sidecar(&git_dir, MigrateOptions::default()),
            Err(Error::UnsupportedRepository(_))
        ));
    }
}

#[test]
fn packed_gc_preserves_shared_chunks_compacts_packs_and_recovers_failpoints() {
    for failpoint in [
        None,
        Some(CollectionFailpoint::AfterNewPackWritten),
        Some(CollectionFailpoint::AfterOldPackRemoved),
    ] {
        let dir = init_git_repo_with_large_versions(3);
        let rec = RecoveryRepository::open(dir.path()).unwrap();
        let store = rec.store();

        // Pack all 3 large versions into one packfile.
        let packed = store.pack_loose_cas(DEFAULT_PACK_THRESHOLD_BYTES).unwrap();
        assert!(packed.records_packed >= 3);

        let before_storage = gc::storage(store).unwrap();
        assert_eq!(before_storage.pack_count, 1);
        assert!(before_storage.recipe_count >= 3);
        assert!(before_storage.packed_cas_bytes > 0);
        assert!(before_storage.dedup_logical_bytes >= 3 * 512 * 1024);

        let gc_opts = GcOptions {
            keep_last: Some(1),
            keep_days: None,
        };
        if let Some(fp) = failpoint {
            let err = gc::apply_packed_with_hook(store, gc_opts, false, |point| {
                if point == fp {
                    Err(Error::Io(io::Error::other("injected pack gc crash")))
                } else {
                    Ok(())
                }
            })
            .unwrap_err();
            assert!(err.to_string().contains("injected pack gc crash"));

            // Store must still pass full verify at the crash point before resuming gc!
            let mid_audit = verify::verify(&rec).unwrap();
            assert!(
                mid_audit.is_ok(),
                "verify failed at {fp:?}: {:?}",
                mid_audit.issues
            );
        }

        let report = gc::apply_packed(store, gc_opts, true).unwrap();
        assert_eq!(report.after.pack_count, 1);
        assert!(report.after.recipe_count < before_storage.recipe_count);
        assert!(report.after.packed_cas_bytes < before_storage.packed_cas_bytes);

        let post_audit = verify::verify(&rec).unwrap();
        assert!(
            post_audit.is_ok(),
            "verify failed after packed gc: {:?}",
            post_audit.issues
        );
        assert_eq!(post_audit.packs_checked, 1);
        assert!(post_audit.recipes_checked >= 1);

        // The retained operation's large file must still read byte-for-byte (shared chunks survived!).
        let head_view_id = store.current_view().unwrap();
        let head_view = store.read_view(head_view_id).unwrap();
        let big = head_view
            .files
            .iter()
            .find(|f| f.path.as_slice() == b"big.bin")
            .unwrap();
        let bytes = store.read_content(big.content).unwrap();
        assert_eq!(bytes.len(), 512 * 1024);
    }
}

#[test]
fn sidecar_export_import_round_trips_format_5_packed_store() {
    let src_dir = init_git_repo_with_large_versions(3);
    let src_rec = RecoveryRepository::open(src_dir.path()).unwrap();
    let packed = src_rec
        .store()
        .pack_loose_cas(DEFAULT_PACK_THRESHOLD_BYTES)
        .unwrap();
    assert!(packed.records_packed >= 3);

    let archive = src_dir.path().join("packed-f5.git2sidecar");
    let exported = sidecar::export(&src_rec, &archive).unwrap();
    assert!(exported.entry_count >= 10);

    // Clone worktree/git state into a fresh repo without sidecar, then import the Format 5 archive.
    let dst_dir = tempfile::tempdir().unwrap();
    let clone_out = Command::new("git")
        .args([
            "clone",
            "--quiet",
            src_dir.path().to_str().unwrap(),
            dst_dir.path().to_str().unwrap(),
        ])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(clone_out.status.success());

    let dst_repo = LocalRepository::discover(dst_dir.path()).unwrap();
    let imported = sidecar::import(&dst_repo, &archive).unwrap();
    assert_eq!(imported.operations, 3);
    assert!(imported.cas >= 4);

    let dst_rec = RecoveryRepository::open(dst_dir.path()).unwrap();
    let audit = verify::verify(&dst_rec).unwrap();
    assert!(
        audit.is_ok(),
        "imported packed store verify: {:?}",
        audit.issues
    );
    assert_eq!(audit.packs_checked, 1);
    assert!(audit.recipes_checked >= 3);

    // Verify all historical views in the imported store can read their packed big.bin!
    for op_id in dst_rec.store().chain().unwrap() {
        let op = dst_rec.store().read_operation(op_id).unwrap();
        let view = dst_rec.store().read_view(op.after).unwrap();
        let big = view
            .files
            .iter()
            .find(|f| f.path.as_slice() == b"big.bin")
            .unwrap();
        assert_eq!(
            dst_rec.store().read_content(big.content).unwrap().len(),
            512 * 1024
        );
    }
}
