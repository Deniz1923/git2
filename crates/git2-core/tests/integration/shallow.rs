use bstr::BString;
use git2_core::object::{GitOid, ObjectFormat};
use git2_core::recovery::{ContentId, FileKind, FileRecord, RefStorage, View};
use git2_core::shallow::{format_shallow_bytes, parse_shallow_bytes};

fn sample_view(format: ObjectFormat, ref_storage: RefStorage, shallow_oids: Vec<GitOid>) -> View {
    let content = ContentId::for_bytes(b"shallow-sample");
    View {
        head: BString::from(b"ref: refs/heads/main\n".to_vec()),
        refs: vec![(
            BString::from(b"refs/heads/main".to_vec()),
            BString::from(format!("{}\n", format.zero()).into_bytes()),
        )],
        index: Some(content),
        files: vec![FileRecord {
            path: BString::from(b"README.md".to_vec()),
            kind: FileKind::Regular,
            content,
        }],
        retained_objects: Vec::new(),
        object_format: format,
        ref_storage,
        shallow_oids,
    }
}

#[test]
fn shallow_parse_and_format_rejects_corrupt_and_duplicate_entries() {
    let oid_a = GitOid::from_hex_for(
        b"1111111111111111111111111111111111111111",
        ObjectFormat::Sha1,
    )
    .unwrap();
    let oid_b = GitOid::from_hex_for(
        b"2222222222222222222222222222222222222222",
        ObjectFormat::Sha1,
    )
    .unwrap();

    // Unsorted input is returned canonically sorted
    let raw = format!("{oid_b}\n{oid_a}\n");
    let parsed = parse_shallow_bytes(raw.as_bytes(), ObjectFormat::Sha1).unwrap();
    assert_eq!(parsed, vec![oid_a, oid_b]);
    assert_eq!(
        format_shallow_bytes(&parsed),
        format!("{oid_a}\n{oid_b}\n").into_bytes()
    );

    // Empty shallow file parses to empty vec
    assert!(
        parse_shallow_bytes(b"", ObjectFormat::Sha1)
            .unwrap()
            .is_empty()
    );

    // Duplicates rejected
    let dup = format!("{oid_a}\n{oid_a}\n");
    assert!(parse_shallow_bytes(dup.as_bytes(), ObjectFormat::Sha1).is_err());

    // Wrong hash width rejected
    assert!(parse_shallow_bytes(raw.as_bytes(), ObjectFormat::Sha256).is_err());

    // Missing trailing LF rejected
    let no_lf = oid_a.to_hex();
    assert!(parse_shallow_bytes(no_lf.as_bytes(), ObjectFormat::Sha1).is_err());

    // Blank line rejected
    let blank = format!("{oid_a}\n\n");
    assert!(parse_shallow_bytes(blank.as_bytes(), ObjectFormat::Sha1).is_err());

    // All-zero OID rejected
    let zero = format!("{}\n", ObjectFormat::Sha1.zero());
    assert!(parse_shallow_bytes(zero.as_bytes(), ObjectFormat::Sha1).is_err());

    // SHA-256 works cleanly
    let oid_256 = GitOid::from_hex_for(&[b'a'; 64], ObjectFormat::Sha256).unwrap();
    let raw_256 = format!("{oid_256}\n");
    assert_eq!(
        parse_shallow_bytes(raw_256.as_bytes(), ObjectFormat::Sha256).unwrap(),
        vec![oid_256]
    );
}

#[test]
fn view_v5_round_trip_and_canonical_rejection() {
    let oid1 = GitOid::from_hex_for(
        b"1111111111111111111111111111111111111111",
        ObjectFormat::Sha1,
    )
    .unwrap();
    let oid2 = GitOid::from_hex_for(
        b"2222222222222222222222222222222222222222",
        ObjectFormat::Sha1,
    )
    .unwrap();

    // Non-shallow views keep emitting v2/v3/v4 magic byte-for-byte
    let non_shallow_sha1 = sample_view(ObjectFormat::Sha1, RefStorage::Files, Vec::new());
    let encoded_v2 = non_shallow_sha1.encode().unwrap();
    assert!(encoded_v2.starts_with(b"git2-view\0\x02"));
    assert_eq!(View::decode(&encoded_v2).unwrap(), non_shallow_sha1);

    let non_shallow_sha256 = sample_view(ObjectFormat::Sha256, RefStorage::Files, Vec::new());
    let encoded_v3 = non_shallow_sha256.encode().unwrap();
    assert!(encoded_v3.starts_with(b"git2-view\0\x03"));
    assert_eq!(View::decode(&encoded_v3).unwrap(), non_shallow_sha256);

    let non_shallow_reftable = sample_view(ObjectFormat::Sha1, RefStorage::Reftable, Vec::new());
    let encoded_v4 = non_shallow_reftable.encode().unwrap();
    assert!(encoded_v4.starts_with(b"git2-view\0\x04"));
    assert_eq!(View::decode(&encoded_v4).unwrap(), non_shallow_reftable);

    // Shallow views encode with v5 for SHA-1, SHA-256, Files, and Reftable
    for (format, storage, oids) in [
        (ObjectFormat::Sha1, RefStorage::Files, vec![oid1, oid2]),
        (ObjectFormat::Sha1, RefStorage::Reftable, vec![oid1]),
        (
            ObjectFormat::Sha256,
            RefStorage::Files,
            vec![GitOid::from_hex_for(&[b'c'; 64], ObjectFormat::Sha256).unwrap()],
        ),
        (
            ObjectFormat::Sha256,
            RefStorage::Reftable,
            vec![GitOid::from_hex_for(&[b'd'; 64], ObjectFormat::Sha256).unwrap()],
        ),
    ] {
        let view = sample_view(format, storage, oids);
        let encoded = view.encode().unwrap();
        assert!(encoded.starts_with(b"git2-view\0\x05"));
        assert_eq!(View::decode_for(&encoded, format).unwrap(), view);
    }

    // Unsorted shallow_oids in encode is rejected
    let unsorted = sample_view(ObjectFormat::Sha1, RefStorage::Files, vec![oid2, oid1]);
    assert!(unsorted.encode().is_err());

    // Hand-crafted v5 with shallow_count == 0 is rejected
    let mut bad_zero = sample_view(ObjectFormat::Sha1, RefStorage::Files, vec![oid1])
        .encode()
        .unwrap();
    // Bytes 0..11 = magic, 11 = format, 12 = ref_storage, 13..21 = shallow_count (1u64.to_le_bytes)
    bad_zero[13..21].copy_from_slice(&0_u64.to_le_bytes());
    // Also remove the 20-byte oid at 21..41
    bad_zero.drain(21..41);
    assert!(View::decode(&bad_zero).is_err());

    // Hand-crafted v5 with unsorted shallow_oids is rejected
    let mut bad_order = sample_view(ObjectFormat::Sha1, RefStorage::Files, vec![oid1, oid2])
        .encode()
        .unwrap();
    bad_order[21..41].copy_from_slice(oid2.as_slice());
    bad_order[41..61].copy_from_slice(oid1.as_slice());
    assert!(View::decode(&bad_order).is_err());
}
