//! Panic-free fuzzing entrypoints for every binary and text codec in `git2-core`.
//!
//! Used both by the standalone `fuzz/` crate (`cargo fuzz` / `libfuzzer-sys`)
//! and by deterministic CI smoke tests (`codec_fuzz_smoke`).

use crate::json::{self, JsonValue};
use crate::object::{self, ObjectFormat};

/// Fuzz target 1: decode and round-trip a serialized `View` record.
pub fn fuzz_view_decode(data: &[u8]) {
    #[cfg(unix)]
    if let Ok(view) = crate::recovery::View::decode(data) {
        let encoded = view.encode().expect("decoded View must encode cleanly");
        let reparsed =
            crate::recovery::View::decode(&encoded).expect("re-encoded View must decode cleanly");
        assert_eq!(reparsed, view);
    }
    #[cfg(not(unix))]
    let _ = data;
}

/// Fuzz target 2: decode and round-trip a serialized `Operation` record.
pub fn fuzz_operation_decode(data: &[u8]) {
    #[cfg(unix)]
    if let Ok(op) = crate::recovery::Operation::decode(data) {
        let encoded = op.encode().expect("decoded Operation must encode cleanly");
        let reparsed = crate::recovery::Operation::decode(&encoded)
            .expect("re-encoded Operation must decode cleanly");
        assert_eq!(reparsed, op);
    }
    #[cfg(not(unix))]
    let _ = data;
}

/// Fuzz target 3: parse a sidecar `policy` record.
pub fn fuzz_policy_parse(data: &[u8]) {
    #[cfg(unix)]
    let _ = crate::recovery::parse_policy_for_fuzz(data);
    #[cfg(not(unix))]
    let _ = data;
}

/// Fuzz target 4: decode and round-trip a `PendingRecord`.
pub fn fuzz_pending_record(data: &[u8]) {
    #[cfg(unix)]
    if let Ok(record) = crate::transaction::PendingRecord::decode(data) {
        let encoded = record
            .encode()
            .expect("decoded PendingRecord must encode cleanly");
        let reparsed = crate::transaction::PendingRecord::decode(&encoded)
            .expect("re-encoded PendingRecord must decode cleanly");
        assert_eq!(reparsed, record);
    }
    #[cfg(not(unix))]
    let _ = data;
}

/// Fuzz target 5: decode and round-trip a `DelegatedRecord`.
pub fn fuzz_delegated_record(data: &[u8]) {
    #[cfg(unix)]
    if let Ok(record) = crate::transaction::DelegatedRecord::decode(data) {
        let encoded = record
            .encode()
            .expect("decoded DelegatedRecord must encode cleanly");
        let reparsed = crate::transaction::DelegatedRecord::decode(&encoded)
            .expect("re-encoded DelegatedRecord must decode cleanly");
        assert_eq!(reparsed, record);
    }
    #[cfg(not(unix))]
    let _ = data;
}

/// Fuzz target 6: decode a native `MutationPlan` action list.
pub fn fuzz_mutation_plan(data: &[u8]) {
    #[cfg(unix)]
    let _ = crate::transaction::decode_plan(data);
    #[cfg(not(unix))]
    let _ = data;
}

/// Fuzz target 7: parse a sidecar binary archive in memory.
pub fn fuzz_sidecar_archive(data: &[u8]) {
    #[cfg(unix)]
    let _ = crate::sidecar::decode_archive_bytes_for_fuzz(data);
    #[cfg(not(unix))]
    let _ = data;
}

/// Fuzz target 8: parse Git objects (`blob`/`tree`/`commit`/`tag`) and raw index bytes.
pub fn fuzz_git_objects_and_index(data: &[u8]) {
    let _ = object::parse_canonical_object(data);
    let _ = object::Commit::parse(data);
    let _ = object::Tag::parse(data);
    let _ = object::Tree::parse(data);
    let _ = object::Tree::parse_in(data, ObjectFormat::Sha256);
    #[cfg(unix)]
    {
        let _ = crate::repository::decode_index(data);
        let _ = crate::repository::decode_index_in(data, ObjectFormat::Sha256);
    }
}

/// Fuzz target 10: decode, validate, and expand raw sparse-index bytes.
///
/// Expansion uses an empty tree for every referenced object: the fuzzer cannot provide a
/// real object database, but this still exercises sparse-directory validation and the
/// expansion/reordering path without touching the filesystem.
pub fn fuzz_sparse_index(data: &[u8]) {
    for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
        let Ok(index) = crate::repository::decode_index_in(data, format) else {
            continue;
        };
        let _ = crate::repository::validate_index_with(&index, true);
        let _ = crate::repository::expand_sparse_index_for_fuzz(&index, format);
    }
}

/// Fuzz target 9: parse JSON inputs, round-trip valid trees, and verify byte-field encoding.
pub fn fuzz_json_codec(data: &[u8]) {
    if let Ok(parsed) = json::parse(data) {
        let encoded = parsed.to_json_string();
        if encoded.len() <= json::MAX_JSON_BYTES {
            let reparsed = json::parse(encoded.as_bytes())
                .expect("canonical JSON encoding must re-parse cleanly");
            assert_eq!(reparsed, parsed);
        }
    }
    let wrapped = JsonValue::bytes_field(data).to_json_string();
    if wrapped.len() <= json::MAX_JSON_BYTES {
        assert!(json::parse(wrapped.as_bytes()).is_ok());
    }
}

/// Fuzz target 10: decode and round-trip a reftable file.
pub fn fuzz_reftable(data: &[u8]) {
    #[cfg(unix)]
    if let Ok(table) = crate::reftable::decode_table(data) {
        let encoded =
            crate::reftable::encode_table(&table).expect("decoded reftable must encode cleanly");
        let reparsed = crate::reftable::decode_table(&encoded)
            .expect("re-encoded reftable must decode cleanly");
        assert_eq!(reparsed, table);
    }
    #[cfg(not(unix))]
    let _ = data;
}

/// Fuzz target 11: parse shallow boundaries, filter policy strings, and `pkt-line` frames.
pub fn fuzz_shallow_and_filter_pktline(data: &[u8]) {
    #[cfg(unix)]
    crate::filter::fuzz_shallow_and_pktline(data);
    #[cfg(not(unix))]
    let _ = data;
}

/// Fuzz target 12: decode and round-trip Format 5 recipes, `.g2i` pack indexes, and `.g2p` packs.
pub fn fuzz_cas_pack_and_recipe(data: &[u8]) {
    #[cfg(unix)]
    {
        if let Ok(recipe) = crate::recovery::pack::ChunkRecipe::decode(data) {
            let encoded = recipe.encode().expect("decoded ChunkRecipe must encode");
            let reparsed = crate::recovery::pack::ChunkRecipe::decode(&encoded)
                .expect("re-encoded ChunkRecipe must decode");
            assert_eq!(reparsed, recipe);
        }
        if let Ok(index) = crate::recovery::pack::PackIndex::decode(data) {
            let encoded = index.encode().expect("decoded PackIndex must encode");
            let reparsed = crate::recovery::pack::PackIndex::decode(&encoded)
                .expect("re-encoded PackIndex must decode");
            assert_eq!(reparsed, index);
        }
        let _ = crate::recovery::pack::decode_pack_bytes_for_fuzz(data);
    }
    #[cfg(not(unix))]
    let _ = data;
}

/// Fuzz target 13: exercise Git delta round-trip and `.pack` header/varint decoders.
pub fn fuzz_git_pack_writer(data: &[u8]) {
    #[cfg(unix)]
    crate::repack::fuzz_pack_writer_inputs(data);
    #[cfg(not(unix))]
    let _ = data;
}

/// Fuzz target 15: parse unified/binary patches, delta payloads, and RFC 2822 mbox streams.
pub fn fuzz_patch_apply_and_mbox(data: &[u8]) {
    #[cfg(unix)]
    crate::patch_codec::fuzz_bytes(data);
    #[cfg(not(unix))]
    let _ = data;
}

/// Fuzz target 16: decode and round-trip `git2-view\0\x06` multi-stage conflict views and validate
/// conflict pseudo-file path allowlists.
pub fn fuzz_view_v6_conflict(data: &[u8]) {
    #[cfg(unix)]
    {
        if let Ok(view) = crate::recovery::View::decode(data) {
            let encoded = view.encode().expect("decoded v6 View must encode cleanly");
            let reparsed =
                crate::recovery::View::decode(&encoded).expect("re-encoded v6 View must decode");
            assert_eq!(reparsed, view);
            for (path, _) in &view.conflict_pseudo {
                crate::recovery::validate_conflict_pseudo_path(path.as_slice())
                    .expect("decoded conflict pseudo-file path must pass validation");
            }
        }
        let _ = crate::recovery::validate_conflict_pseudo_path(data);
    }
    #[cfg(not(unix))]
    let _ = data;
}

/// Fuzz target 17: parse/format/autosquash rebase todo lists and exercise three-way blob merging.
pub fn fuzz_rebase_todo_and_merge(data: &[u8]) {
    #[cfg(unix)]
    {
        crate::rebase::fuzz_rebase_todo_bytes(data);
        // Split input into three slices to exercise `merge_engine::merge_blobs` across all styles.
        let third = data.len() / 3;
        let base = &data[..third];
        let ours = &data[third..third * 2];
        let theirs = &data[third * 2..];
        for style in [
            crate::merge_engine::ConflictStyle::Merge,
            crate::merge_engine::ConflictStyle::Diff3,
            crate::merge_engine::ConflictStyle::Zdiff3,
        ] {
            let _ = crate::merge_engine::merge_blobs(
                base,
                ours,
                theirs,
                ("base", "ours", "theirs"),
                style,
                None,
            );
        }
    }
    #[cfg(not(unix))]
    let _ = data;
}
