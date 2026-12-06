use std::collections::BTreeSet;
use std::io::Cursor;

use git2_core::recovery::ContentId;
use git2_core::recovery_pack_support::{CDC_MAX_SIZE, CDC_MIN_SIZE, FastCdc};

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
