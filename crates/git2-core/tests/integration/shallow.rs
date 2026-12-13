use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::Command;

use bstr::BString;
use git2_core::commit;
use git2_core::log::{self, LogOptions};
use git2_core::object::{GitOid, ObjectFormat};
use git2_core::recovery::{ContentId, FileKind, FileRecord, RecoveryStore, RefStorage, View};
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::shallow::{format_shallow_bytes, parse_shallow_bytes};
use git2_core::{branch, show, stage, verify};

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
        conflict_pseudo: Vec::new(),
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

fn git(directory: &Path, arguments: &[&str]) -> String {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .output()
        .expect("git must be installed");
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn make_shallow_clone(depth: usize, sha256: bool, reftable: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let up = dir.path().join("upstream");
    let clone = dir.path().join("clone");
    let mut init_args = vec!["init", "--quiet", "-b", "main"];
    if sha256 {
        init_args.push("--object-format=sha256");
    }
    fs::create_dir(&up).unwrap();
    git(&up, &init_args);
    for (idx, msg) in ["first", "second", "third"].into_iter().enumerate() {
        fs::write(up.join("f.txt"), format!("v{idx}\n")).unwrap();
        git(&up, &["add", "f.txt"]);
        git(&up, &["commit", "--quiet", "-m", msg]);
    }
    let url = format!("file://{}", up.display());
    let depth_arg = format!("--depth={depth}");
    let mut clone_args = vec!["clone", "--quiet", &depth_arg];
    if reftable {
        clone_args.push("--ref-format=reftable");
    }
    clone_args.push(&url);
    let clone_str = clone.to_string_lossy().into_owned();
    clone_args.push(&clone_str);
    git(dir.path(), &clone_args);
    git(&clone, &["config", "user.name", "git2 test"]);
    git(&clone, &["config", "user.email", "git2@example.invalid"]);
    dir
}

#[test]
fn adopt_shallow_clone_succeeds_and_retains_reachable_objects_stopping_at_graft() {
    for (sha256, reftable) in [(false, false), (true, false), (false, true)] {
        let dir = make_shallow_clone(1, sha256, reftable);
        let clone = dir.path().join("clone");
        let repo = LocalRepository::discover(&clone).unwrap();
        let expected_graft = GitOid::from_hex_for(
            git(&clone, &["rev-parse", "HEAD"]).as_bytes(),
            repo.object_format(),
        )
        .unwrap();

        let adopted = repo.adopt(AdoptOptions::default()).unwrap();
        let store = RecoveryStore::open(repo.git_dir()).unwrap();
        let view = store.read_view(adopted.view_id).unwrap();
        assert_eq!(view.shallow_oids, vec![expected_graft]);

        // Verify passes on the shallow view
        let recovery = git2_core::transaction::RecoveryRepository::open(&clone).unwrap();
        let report = verify::verify(&recovery).unwrap();
        assert!(report.is_ok(), "verify issues: {:?}", report.issues);

        // Read-only commands and native mutations work cleanly on shallow graft
        let entries = log::walk(&repo, LogOptions::default()).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].oid, expected_graft);

        let mut log_out = Vec::new();
        log::run(&repo, &clone, &log::LogQuery::default(), &mut log_out).unwrap();
        assert!(String::from_utf8_lossy(&log_out).contains("third"));

        let show_out = show::show(&repo, Some("HEAD")).unwrap();
        assert!(String::from_utf8_lossy(&show_out).contains("third"));

        fs::write(clone.join("f.txt"), "local-edit\n").unwrap();
        stage::apply(&repo, &clone, false, &[std::ffi::OsString::from("f.txt")]).unwrap();
        commit::apply(&repo, "local on shallow").unwrap();

        // Branch create & safe delete on shallow history
        branch::create(&repo, "side", None).unwrap();
        branch::delete(&repo, "side", false).unwrap();

        // Linked worktree of shallow repo shares common shallow boundary
        if !reftable {
            let wt = dir.path().join("wt");
            git(
                &clone,
                &["worktree", "add", "--quiet", wt.to_str().unwrap()],
            );
            let wt_repo = LocalRepository::discover(&wt).unwrap();
            let wt_adopt = wt_repo.adopt(AdoptOptions::default()).unwrap();
            let wt_store = RecoveryStore::open(wt_repo.git_dir()).unwrap();
            assert_eq!(
                wt_store.read_view(wt_adopt.view_id).unwrap().shallow_oids,
                vec![expected_graft]
            );
        }
    }
}

#[test]
fn shallow_graft_commit_itself_missing_is_refused() {
    let dir = make_shallow_clone(1, false, false);
    let clone = dir.path().join("clone");
    let head_hex = git(&clone, &["rev-parse", "HEAD"]);
    // Remove all packs and the loose commit object if present, or unpack + delete
    let obj_path = clone
        .join(".git/objects")
        .join(&head_hex[..2])
        .join(&head_hex[2..]);
    if obj_path.exists() {
        fs::remove_file(obj_path).unwrap();
    } else {
        // Clone packed the single commit: remove pack directory so the graft commit is missing.
        fs::remove_dir_all(clone.join(".git/objects/pack")).unwrap();
    }
    let repo = LocalRepository::discover(&clone).unwrap();
    assert!(repo.adopt(AdoptOptions::default()).is_err());
}

#[test]
fn shallow_depth3_non_graft_parent_missing_is_refused_and_tampered_view_detected() {
    let dir = make_shallow_clone(3, false, false);
    let clone = dir.path().join("clone");
    let middle_hex = git(&clone, &["rev-parse", "HEAD~1"]);
    let packs_dir = clone.join(".git/objects/pack");
    let mut pack_payloads = Vec::new();
    for entry in fs::read_dir(&packs_dir).unwrap() {
        let p = entry.unwrap().path();
        if p.extension().is_some_and(|e| e == "pack") {
            pack_payloads.push(fs::read(&p).unwrap());
        }
    }
    fs::remove_dir_all(&packs_dir).unwrap();
    fs::create_dir(&packs_dir).unwrap();
    for pack_bytes in pack_payloads {
        let mut child = Command::new("git")
            .args(["unpack-objects", "-q"])
            .current_dir(&clone)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(&pack_bytes).unwrap();
        assert!(child.wait().unwrap().success());
    }
    let middle_obj = clone
        .join(".git/objects")
        .join(&middle_hex[..2])
        .join(&middle_hex[2..]);
    fs::remove_file(middle_obj).unwrap();

    let repo = LocalRepository::discover(&clone).unwrap();
    assert!(repo.adopt(AdoptOptions::default()).is_err());

    // Tampered shallow_oids test on a valid depth=1 clone
    let dir1 = make_shallow_clone(1, false, false);
    let clone1 = dir1.path().join("clone");
    let repo1 = LocalRepository::discover(&clone1).unwrap();
    let adopted = repo1.adopt(AdoptOptions::default()).unwrap();
    let store1 = RecoveryStore::open(repo1.git_dir()).unwrap();
    let mut tampered = store1.read_view(adopted.view_id).unwrap();
    tampered.shallow_oids.clear();
    assert!(git2_core::retention::verify(&store1, &tampered).is_err());
}

#[test]
fn undo_after_git_fetch_unshallow_restores_shallow_file_and_redo_removes_it() {
    let dir = make_shallow_clone(1, false, false);
    let clone = dir.path().join("clone");
    let repo = LocalRepository::discover(&clone).unwrap();
    let adopted = repo.adopt(AdoptOptions::default()).unwrap();
    let shallow_path = clone.join(".git/shallow");
    assert!(shallow_path.exists());
    let orig_shallow = fs::read(&shallow_path).unwrap();

    // Unshallow externally via ordinary git fetch --unshallow, then import the
    // external transition and restore back to the shallow view so undo/redo
    // exercise Action::WriteShallow in both directions.
    git(&clone, &["fetch", "--quiet", "--unshallow"]);
    assert!(!shallow_path.exists());
    repo.import_external_changes().unwrap();

    git2_core::restore::apply(&repo, adopted.view_id).unwrap();
    assert!(
        shallow_path.exists(),
        "restore to shallow view after --unshallow must restore .git/shallow"
    );
    assert_eq!(fs::read(&shallow_path).unwrap(), orig_shallow);

    // Undo restores the imported pre-restore (unshallowed) view, removing .git/shallow
    let _undone = git2_core::undo::apply(&repo).unwrap();
    assert!(
        !shallow_path.exists(),
        "undo after restoring shallow view must remove .git/shallow again"
    );

    // Redo restores .git/shallow again
    let _redone = git2_core::redo::apply(&repo).unwrap();
    assert!(
        shallow_path.exists(),
        "redo must restore .git/shallow again"
    );
    assert_eq!(fs::read(&shallow_path).unwrap(), orig_shallow);
    let recovery = git2_core::transaction::RecoveryRepository::open(&clone).unwrap();
    git(&clone, &["fsck", "--full", "--strict"]);
    assert!(verify::verify(&recovery).unwrap().is_ok());
}

#[test]
fn shallow_linked_worktree_captures_and_restores_common_shallow_safely() {
    let dir = make_shallow_clone(1, false, false);
    let clone = dir.path().join("clone");
    let wt = dir.path().join("wt");
    git(
        &clone,
        &["worktree", "add", "--quiet", wt.to_str().unwrap()],
    );

    let wt_repo = LocalRepository::discover(&wt).unwrap();
    let adopted = wt_repo.adopt(AdoptOptions::default()).unwrap();
    let shallow_path = clone.join(".git/shallow");
    let orig_shallow = fs::read(&shallow_path).unwrap();

    // External unshallow from main repo
    git(&clone, &["fetch", "--quiet", "--unshallow"]);
    assert!(!shallow_path.exists());

    // Restoring the linked worktree's adopted view restores <common_dir>/shallow!
    let wt_recovery = git2_core::transaction::RecoveryRepository::open(&wt).unwrap();
    git2_core::restore::apply(&wt_repo, adopted.view_id).unwrap();
    assert_eq!(fs::read(&shallow_path).unwrap(), orig_shallow);
    assert!(verify::verify(&wt_recovery).unwrap().is_ok());
    git(&wt, &["fsck", "--full", "--strict"]);
}

#[test]
fn shallow_write_failpoint_crash_recover_and_rollback_matrix() {
    use git2_core::transaction::{Action, Failpoint};

    for fp_kind in 0..7 {
        // Test resume (`recover`) and `rollback` (except AfterHeadSelection which is already committed)
        for do_rollback in [false, true] {
            if do_rollback && fp_kind == 6 {
                continue;
            }
            let dir = make_shallow_clone(1, false, false);
            let clone = dir.path().join("clone");
            let repo = LocalRepository::discover(&clone).unwrap();
            let adopted = repo.adopt(AdoptOptions::default()).unwrap();
            let shallow_path = clone.join(".git/shallow");
            let orig_shallow = fs::read(&shallow_path).unwrap();

            // Unshallow externally, then import external state so we can restore back to shallow
            git(&clone, &["fetch", "--quiet", "--unshallow"]);
            assert!(!shallow_path.exists());
            repo.import_external_changes().unwrap();

            let plan = git2_core::restore::plan(&repo, adopted.view_id).unwrap();
            let shallow_idx = plan
                .actions
                .iter()
                .position(|a| matches!(a, Action::WriteShallow { .. }))
                .expect("plan must contain WriteShallow");
            let fp = match fp_kind {
                0 => Failpoint::AfterPrepare,
                1 => Failpoint::BeforeLockPublish(shallow_idx),
                2 => Failpoint::AfterLockPublish(shallow_idx),
                3 => Failpoint::AfterAction(shallow_idx),
                4 => Failpoint::BeforeFinalize,
                5 => Failpoint::AfterOperationWrite,
                6 => Failpoint::AfterHeadSelection,
                _ => unreachable!(),
            };

            let err = git2_core::restore::apply_with_hook(&repo, adopted.view_id, |seen| {
                if seen == fp {
                    return Err(git2_core::Error::UnsupportedRepository(
                        "injected failpoint".to_owned(),
                    ));
                }
                Ok(())
            })
            .unwrap_err();
            assert!(err.to_string().contains("injected failpoint"));

            let recovery = git2_core::transaction::RecoveryRepository::open(&clone).unwrap();
            if do_rollback {
                git2_core::transaction::rollback(&recovery).unwrap();
                assert!(
                    !shallow_path.exists(),
                    "rollback at {fp:?} must keep unshallow state"
                );
            } else {
                let outcome = git2_core::transaction::recover(&recovery).unwrap();
                if matches!(fp, Failpoint::AfterPrepare) {
                    assert!(
                        matches!(
                            outcome,
                            git2_core::transaction::RecoveryOutcome::Aborted { .. }
                        ),
                        "recover at AfterPrepare must abort cleanly"
                    );
                    assert!(!shallow_path.exists());
                } else {
                    assert!(
                        matches!(
                            outcome,
                            git2_core::transaction::RecoveryOutcome::Finalized { .. }
                        ),
                        "recover at {fp:?} must finalize forward"
                    );
                    assert_eq!(
                        fs::read(&shallow_path).unwrap(),
                        orig_shallow,
                        "recover at {fp:?} must restore .git/shallow"
                    );
                }
            }
            assert!(verify::verify(&recovery).unwrap().is_ok());
            git(&clone, &["fsck", "--full", "--strict"]);
        }
    }
}

#[test]
fn shallow_gc_preserves_graft_bounded_objects_and_passes_verify() {
    let dir = make_shallow_clone(1, false, false);
    let clone = dir.path().join("clone");
    let repo = LocalRepository::discover(&clone).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    for i in 1..=4 {
        fs::write(clone.join("f.txt"), format!("step-{i}\n")).unwrap();
        stage::apply(&repo, &clone, false, &[std::ffi::OsString::from("f.txt")]).unwrap();
        commit::apply(&repo, &format!("local-{i}")).unwrap();
    }

    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    let report = git2_core::gc::apply(
        &store,
        git2_core::gc::Options {
            keep_last: Some(2),
            keep_days: None,
        },
    )
    .unwrap();
    assert!(!report.deletions.is_empty());

    let recovery = git2_core::transaction::RecoveryRepository::open(&clone).unwrap();
    assert!(verify::verify(&recovery).unwrap().is_ok());
    git(&clone, &["fsck", "--full", "--strict"]);
}

#[test]
fn shallow_revision_set_parent_selectors_and_noncanonical_shallow_restore_work() {
    // 1) HEAD^! and HEAD^@ on a depth=1 shallow graft commit must not try to read absent parents.
    let dir = make_shallow_clone(1, false, false);
    let clone = dir.path().join("clone");
    let repo = LocalRepository::discover(&clone).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    for spec in ["HEAD^!", "HEAD^@"] {
        let query = git2_core::log::LogQuery {
            revisions: vec![spec.to_owned()],
            format: git2_core::log::LogFormat::Oneline,
            ..git2_core::log::LogQuery::default()
        };
        let rendered =
            String::from_utf8(git2_core::log::run_to_vec(&repo, &clone, &query).unwrap()).unwrap();
        let expected = git(&clone, &["log", "--oneline", spec]);
        assert_eq!(rendered.trim(), expected.trim(), "log mismatch for {spec}");
    }

    // 2) 0-byte <common_dir>/shallow (after real unshallow) and unsorted <common_dir>/shallow
    // must still match CAS in Action::WriteShallow without spurious divergence errors.
    let dir2 = make_shallow_clone(1, false, false);
    let clone2 = dir2.path().join("clone");
    let shallow_path2 = clone2.join(".git/shallow");
    let orig_shallow = fs::read(&shallow_path2).unwrap();
    let repo2 = LocalRepository::discover(&clone2).unwrap();
    let adopted = repo2.adopt(AdoptOptions::default()).unwrap();

    // Unshallow so parent objects exist locally, leave a 0-byte shallow file, import, then restore.
    git(&clone2, &["fetch", "--quiet", "--unshallow"]);
    let oid_head = git(&clone2, &["rev-parse", "HEAD"]);
    let oid_parent = git(&clone2, &["rev-parse", "HEAD~1"]);
    fs::write(&shallow_path2, b"").unwrap();
    repo2.import_external_changes().unwrap();
    git2_core::restore::apply(&repo2, adopted.view_id).unwrap();
    assert_eq!(fs::read(&shallow_path2).unwrap(), orig_shallow);

    // Also verify unsorted <common_dir>/shallow with 2 grafts still restores back cleanly.
    // Ensure unsorted order relative to ascending hex
    let (first, second) = if oid_head > oid_parent {
        (oid_head, oid_parent)
    } else {
        (oid_parent, oid_head)
    };
    fs::write(&shallow_path2, format!("{first}\n{second}\n")).unwrap();
    repo2.import_external_changes().unwrap();
    git2_core::restore::apply(&repo2, adopted.view_id).unwrap();
    assert_eq!(fs::read(&shallow_path2).unwrap(), orig_shallow);
}
