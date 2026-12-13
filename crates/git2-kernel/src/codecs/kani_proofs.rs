//! Kani bounded model-checking harnesses for panic-freedom, overflow-freedom,
//! encode/decode round-trip identity, and strict canonicality across all `git2-kernel` codecs
//! and allocation-free path guards.

use alloc::vec;
use alloc::vec::Vec;

use super::framing::{add_sizes, check_count, checked_field, read_count, take_exact};
use super::pack::{
    decode_pack_entry_header, decode_pack_header, validate_index_entry, KernelChunkRecipe,
    KernelPackIndexBody, KernelPackIndexEntry, CDC_MAX_SIZE, PACK_HEADER_BYTES,
};
use super::recovery::{
    check_view_encoded_size, decode_policy, encode_policy, read_view_header, KernelCapturePolicy,
    KernelOperation, KernelOperationKind, KernelView, MAX_POLICY_FILE_BYTES,
};
use super::transaction::{
    encode_plan, read_delegated_header, read_plan_header, validate_pseudo_file_name,
    KernelPendingRecord, KernelPseudoFile, KernelPseudoState,
};
use super::{KernelObjectFormat, KernelRefStorage};
use crate::journal_fsm::PendingPhase;
use crate::path_guard::{is_unsafe_component, validate_conflict_pseudo_path, validate_tag_bytes};

/// Universal O(1) proof of `[u8; 32]` equality without 32-step `memcmp` loop unwinding.
fn assert_digest_eq(a: [u8; 32], b: [u8; 32]) {
    let k: usize = kani::any();
    kani::assume(k < 32);
    assert_eq!(a[k], b[k]);
}

#[kani::proof]
fn kani_framing_bounds_overflow_and_panic_free() {
    let a: usize = kani::any();
    let b: usize = kani::any();
    let res = add_sizes(a, b);
    if let Ok(sum) = res {
        assert_eq!(sum, a.wrapping_add(b));
        assert!(sum >= a && sum >= b);
    }

    let len: usize = kani::any();
    let _ = checked_field(len, "field");

    let count: usize = kani::any();
    let entry_idx: usize = kani::any();
    kani::assume(entry_idx < 8);
    let entries = [0_usize, 1, 2, 8, 16, 41, 48, 52];
    let entry = entries[entry_idx];
    let rem: usize = kani::any();
    let c_res = check_count(count, entry, rem, "entry");
    if c_res.is_ok() && entry > 0 {
        assert!(count.checked_mul(entry).is_some_and(|req| req <= rem));
    }

    let buf: [u8; 16] = kani::any();
    let take_len: usize = kani::any();
    let mut slice: &[u8] = &buf;
    if let Some(head) = take_exact(&mut slice, take_len) {
        assert_eq!(head.len(), take_len);
        assert_eq!(head.len() + slice.len(), buf.len());
    }
    let mut slice2: &[u8] = &buf;
    let _ = read_count(&mut slice2);
}

#[kani::proof]
fn kani_policy_decode_and_round_trip() {
    let raw: [u8; 24] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());
    let _ = decode_policy(&raw[..len]);

    let limit: u64 = kani::any();
    kani::assume(limit <= MAX_POLICY_FILE_BYTES);
    let policy = KernelCapturePolicy {
        max_file_bytes: limit,
    };
    let encoded = encode_policy(policy);
    assert_eq!(decode_policy(&encoded), Ok(policy));

    let mut with_trailing = encoded;
    with_trailing.push(0);
    assert!(decode_policy(&with_trailing).is_err());
}

#[kani::proof]
#[kani::unwind(4)]
fn kani_operation_decode_panic_free() {
    let raw: [u8; 92] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());
    let _ = KernelOperation::decode(&raw[..len]);
}

#[kani::proof]
#[kani::unwind(4)]
fn kani_operation_round_trip_and_canonicality() {
    let before: [u8; 32] = kani::any();
    let after: [u8; 32] = kani::any();
    let ts: i64 = kani::any();

    let op_v1 = KernelOperation {
        parent: None,
        before,
        after,
        kind: KernelOperationKind::Adopt,
        timestamp_seconds: ts,
        message: None,
    };
    let enc1 = op_v1.encode().unwrap();
    let dec1 = KernelOperation::decode(&enc1).unwrap();
    assert!(dec1.parent.is_none());
    assert_digest_eq(dec1.before, before);
    assert_digest_eq(dec1.after, after);
    assert_eq!(dec1.timestamp_seconds, ts);
    assert!(matches!(dec1.kind, KernelOperationKind::Adopt));
    assert!(dec1.message.is_none());

    let mut trailing = enc1;
    trailing.push(0xAA);
    assert!(KernelOperation::decode(&trailing).is_err());
}

#[kani::proof]
#[kani::unwind(3)]
fn kani_view_header_and_size_bounds_panic_free() {
    let raw: [u8; 16] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());
    let _ = read_view_header(&raw[..len]);

    let head_len: usize = kani::any();
    let has_index: bool = kani::any();
    let retained_count: usize = kani::any();
    let shallow_count: usize = kani::any();
    let fmt = if kani::any() {
        KernelObjectFormat::Sha1
    } else {
        KernelObjectFormat::Sha256
    };
    let storage = if kani::any() {
        KernelRefStorage::Files
    } else {
        KernelRefStorage::Reftable
    };
    let conflict_len: usize = kani::any();
    let conflict_slice: &[usize] = if kani::any() {
        &[]
    } else {
        core::slice::from_ref(&conflict_len)
    };
    let res = check_view_encoded_size(
        head_len,
        core::iter::empty(),
        has_index,
        core::iter::empty(),
        retained_count,
        fmt,
        storage,
        shallow_count,
        conflict_slice,
    );
    if let Ok(total) = res {
        assert!(total <= super::framing::MAX_VIEW_BYTES);
    }
}

#[kani::proof]
#[kani::unwind(4)]
fn kani_view_encode_header_round_trip() {
    let h: u8 = kani::any();
    let v_sha1 = KernelView {
        head: vec![h],
        refs: Vec::new(),
        index: None,
        files: Vec::new(),
        retained_objects: Vec::new(),
        object_format: KernelObjectFormat::Sha1,
        ref_storage: KernelRefStorage::Files,
        shallow_oids: Vec::new(),
        conflict_pseudo: Vec::new(),
    };
    let enc1 = v_sha1.encode().unwrap();
    let (f1, s1, _, _) = read_view_header(&enc1).unwrap();
    assert_eq!(f1, KernelObjectFormat::Sha1);
    assert_eq!(s1, KernelRefStorage::Files);

    let v_sha256_rt = KernelView {
        head: vec![h],
        refs: Vec::new(),
        index: None,
        files: Vec::new(),
        retained_objects: Vec::new(),
        object_format: KernelObjectFormat::Sha256,
        ref_storage: KernelRefStorage::Reftable,
        shallow_oids: Vec::new(),
        conflict_pseudo: Vec::new(),
    };
    let enc2 = v_sha256_rt.encode().unwrap();
    let (f2, s2, _, _) = read_view_header(&enc2).unwrap();
    assert_eq!(f2, KernelObjectFormat::Sha256);
    assert_eq!(s2, KernelRefStorage::Reftable);
}

#[kani::proof]
#[kani::unwind(4)]
fn kani_pending_decode_panic_free() {
    let raw: [u8; 24] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());
    let _ = KernelPendingRecord::decode(&raw[..len]);
}

#[kani::proof]
#[kani::unwind(4)]
fn kani_pending_round_trip() {
    let tx_id: [u8; 32] = kani::any();
    let ts: i64 = kani::any();
    let next_action: usize = kani::any();
    kani::assume(next_action <= super::framing::MAX_RECORDS);
    let phase = match kani::any::<u8>() % 4 {
        0 => PendingPhase::Prepared,
        1 => PendingPhase::Applying,
        2 => PendingPhase::Finalizing,
        _ => PendingPhase::Committed,
    };

    let rec = KernelPendingRecord {
        tx_id,
        parent: [0x11; 32],
        before_view: [0x22; 32],
        target_view: [0x33; 32],
        plan_id: [0x44; 32],
        timestamp_seconds: ts,
        command: Vec::new(),
        phase,
        next_action,
        lock_owner: None,
        object_format: KernelObjectFormat::Sha1,
    };
    let enc = rec.encode().unwrap();
    let dec = KernelPendingRecord::decode(&enc).unwrap();
    assert_digest_eq(dec.tx_id, tx_id);
    assert_eq!(dec.phase, phase);
    assert_eq!(dec.next_action, next_action);
    assert_eq!(dec.timestamp_seconds, ts);
}

#[kani::proof]
#[kani::unwind(8)]
fn kani_delegated_header_and_pseudo_name_panic_free() {
    let raw: [u8; 20] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());
    let mut slice = &raw[..len];
    let _ = read_delegated_header(&mut slice);

    let name: [u8; 6] = kani::any();
    let nlen: usize = kani::any();
    kani::assume(nlen <= name.len());
    if validate_pseudo_file_name(&name[..nlen]).is_ok() {
        assert!(nlen > 0);
        assert_ne!(&name[..nlen], b".");
        assert_ne!(&name[..nlen], b"..");
    }
}

#[kani::proof]
#[kani::unwind(4)]
fn kani_pseudo_state_round_trip() {
    let v0: u8 = kani::any();
    let pseudo = KernelPseudoState {
        files: vec![KernelPseudoFile {
            name: vec![b'M'],
            bytes: Some(vec![v0]),
        }],
    };
    let enc_p = pseudo.encode().unwrap();
    let dec_p = KernelPseudoState::decode(&enc_p).unwrap();
    assert_eq!(dec_p.files.len(), 1);
    let decoded_bytes = dec_p.files[0].bytes.as_ref().unwrap();
    assert_eq!(decoded_bytes.len(), 1);
    assert_eq!(decoded_bytes[0], v0);

    let mut trailing = Vec::with_capacity(enc_p.len() + 1);
    trailing.extend_from_slice(&enc_p);
    trailing.push(0);
    assert!(KernelPseudoState::decode(&trailing).is_err());
}

#[kani::proof]
#[kani::unwind(3)]
fn kani_plan_header_and_empty_round_trip() {
    let raw: [u8; 18] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());
    let mut slice = &raw[..len];
    let _ = read_plan_header(&mut slice);

    let fmt = if kani::any() {
        KernelObjectFormat::Sha1
    } else {
        KernelObjectFormat::Sha256
    };
    let encoded = encode_plan(&[], fmt).unwrap();
    let mut dec_slice = encoded.as_slice();
    let dec_fmt = read_plan_header(&mut dec_slice).unwrap();
    assert_eq!(dec_fmt, fmt);
    assert_eq!(read_count(&mut dec_slice).unwrap(), 0);
    assert!(dec_slice.is_empty());
}

#[kani::proof]
#[kani::unwind(3)]
fn kani_recipe_decode_panic_free() {
    let raw: [u8; 28] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());
    let _ = KernelChunkRecipe::decode(&raw[..len]);
}

#[kani::proof]
#[kani::unwind(3)]
fn kani_pack_headers_and_index_decode_panic_free() {
    let raw: [u8; 56] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());
    let _ = KernelPackIndexBody::decode_body(&raw[..len]);
    let mut s1 = &raw[..len];
    let _ = decode_pack_header(&mut s1);
    let mut s2 = &raw[..len];
    let _ = decode_pack_entry_header(&mut s2);

    let offset: u64 = kani::any();
    let raw_len: u32 = kani::any();
    let compressed_len: u32 = kani::any();
    let entry = KernelPackIndexEntry {
        chunk_id: [0; 32],
        offset,
        raw_len,
        compressed_len,
    };
    if validate_index_entry(&entry).is_ok() {
        assert!(offset >= PACK_HEADER_BYTES as u64);
        assert!(raw_len >= 1 && (raw_len as usize) <= CDC_MAX_SIZE);
    }
}

#[kani::proof]
#[kani::unwind(3)]
fn kani_recipe_round_trip() {
    let chunk_id: [u8; 32] = kani::any();
    let chunk_len: u32 = kani::any();
    kani::assume(chunk_len >= 1 && (chunk_len as usize) <= CDC_MAX_SIZE);
    let recipe = KernelChunkRecipe {
        total_size: u64::from(chunk_len),
        chunks: vec![(chunk_id, chunk_len)],
    };
    let enc_r = recipe.encode().unwrap();
    let dec_r = KernelChunkRecipe::decode(&enc_r).unwrap();
    assert_eq!(dec_r.total_size, u64::from(chunk_len));
    assert_eq!(dec_r.chunks.len(), 1);
    assert_digest_eq(dec_r.chunks[0].0, chunk_id);
    assert_eq!(dec_r.chunks[0].1, chunk_len);
}

#[kani::proof]
#[kani::unwind(3)]
fn kani_pack_index_round_trip() {
    let chunk_id: [u8; 32] = kani::any();
    let offset: u64 = kani::any();
    kani::assume(offset >= PACK_HEADER_BYTES as u64 && offset <= 1_000_000);
    let chunk_len: u32 = kani::any();
    kani::assume(chunk_len >= 1 && (chunk_len as usize) <= CDC_MAX_SIZE);
    let idx = KernelPackIndexBody {
        pack_id: [0x5A; 32],
        entries: vec![KernelPackIndexEntry {
            chunk_id,
            offset,
            raw_len: chunk_len,
            compressed_len: chunk_len,
        }],
    };
    let enc_idx = idx.encode_body().unwrap();
    let dec_idx = KernelPackIndexBody::decode_body(&enc_idx).unwrap();
    assert_eq!(dec_idx.entries.len(), 1);
    assert_digest_eq(dec_idx.entries[0].chunk_id, chunk_id);
    assert_eq!(dec_idx.entries[0].offset, offset);
    assert_eq!(dec_idx.entries[0].raw_len, chunk_len);
}

#[kani::proof]
#[kani::unwind(4)]
fn kani_pack_index_rejects_unsorted() {
    let b1: u8 = kani::any();
    let b2: u8 = kani::any();
    kani::assume(b1 < b2);
    let mut id1 = [0_u8; 32];
    let mut id2 = [0_u8; 32];
    id1[0] = b1;
    id2[0] = b2;
    let bad_idx = KernelPackIndexBody {
        pack_id: [0; 32],
        entries: vec![
            KernelPackIndexEntry {
                chunk_id: id2,
                offset: PACK_HEADER_BYTES as u64,
                raw_len: 16,
                compressed_len: 16,
            },
            KernelPackIndexEntry {
                chunk_id: id1,
                offset: (PACK_HEADER_BYTES as u64) + 100,
                raw_len: 16,
                compressed_len: 16,
            },
        ],
    };
    assert!(bad_idx.encode_body().is_err());
}

#[kani::proof]
#[kani::unwind(8)]
fn kani_path_component_and_tag_guards_panic_free() {
    let raw: [u8; 6] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());
    let slice = &raw[..len];
    let unsafe_comp = is_unsafe_component(slice);
    if !unsafe_comp {
        assert!(!slice.is_empty());
        assert_ne!(slice, b".");
        assert_ne!(slice, b"..");
        assert_ne!(slice, b".git");
    }
    let _ = validate_tag_bytes(slice);
}

#[kani::proof]
#[kani::unwind(18)]
fn kani_conflict_pseudo_path_guard_panic_free() {
    let raw: [u8; 12] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= raw.len());
    let slice = &raw[..len];
    if validate_conflict_pseudo_path(slice).is_ok() {
        assert!(!slice.is_empty());
        assert_ne!(slice[0], b'/');
        assert_ne!(slice[slice.len() - 1], b'/');
    }
}
