use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use bstr::BString;
use git2_core::Error;
use git2_core::gc::{self, CollectionFailpoint, Options};
use git2_core::object::GitOid;
use git2_core::object::ObjectFormat;
use git2_core::recovery::{
    CapturePolicy, ContentId, FileKind, FileRecord, Operation, OperationKind, RecoveryStore,
    RetainedObject, View,
};
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::transaction::{self, Failpoint, RecoveryRepository};
use sha2::{Digest as _, Sha256};

fn git(path: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "gc test")
        .env("GIT_AUTHOR_EMAIL", "gc@example.invalid")
        .env("GIT_COMMITTER_NAME", "gc test")
        .env("GIT_COMMITTER_EMAIL", "gc@example.invalid")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn repository() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    git(
        directory.path(),
        &["init", "--quiet", "-b", "main", "--object-format=sha1"],
    );
    // In-process git2 commits read identity from repo config, not the env.
    git(directory.path(), &["config", "user.name", "Test User"]);
    git(
        directory.path(),
        &["config", "user.email", "test@example.invalid"],
    );
    directory
}

fn commit(path: &Path, name: &str, content: &[u8]) {
    fs::write(path.join("file.txt"), content).unwrap();
    git(path, &["add", "file.txt"]);
    git(path, &["commit", "--quiet", "-m", name]);
}

fn record_path(store: &RecoveryStore, namespace: &str, id: ContentId) -> PathBuf {
    let hex = id.to_hex();
    store.root().join(namespace).join(&hex[..2]).join(&hex[2..])
}

fn view_for(content: ContentId, retained: Option<(GitOid, ContentId)>) -> View {
    View {
        head: BString::from(b"ref: refs/heads/main\n".to_vec()),
        refs: Vec::new(),
        index: None,
        files: vec![FileRecord {
            path: BString::from(vec![b'w', 0xff, b'\t', b'\n', b' ', b'-']),
            kind: FileKind::Regular,
            content,
        }],
        object_format: ObjectFormat::Sha1,
        ref_storage: git2_core::recovery::RefStorage::Files,
        retained_objects: retained
            .map(|(oid, content)| vec![RetainedObject { oid, content }])
            .unwrap_or_default(),
        shallow_oids: Vec::new(),
        conflict_pseudo: Vec::new(),
    }
}

struct Fixture {
    _directory: tempfile::TempDir,
    store: RecoveryStore,
    chain: Vec<ContentId>,
    orphan_op: ContentId,
    orphan_view: ContentId,
    orphan_content: ContentId,
    retained_content: ContentId,
}

fn fixture() -> Fixture {
    let directory = tempfile::tempdir().unwrap();
    let store = RecoveryStore::initialize(directory.path(), CapturePolicy::default()).unwrap();
    let retained_content = store.put_content(b"retained object bytes").unwrap();
    let first_content = store.put_content(b"first tracked bytes").unwrap();
    let first_view = store
        .put_view(&view_for(
            first_content,
            Some((GitOid::from_bytes([0x11; 20]), retained_content)),
        ))
        .unwrap();
    let mut parent = None;
    let mut chain = Vec::new();
    for index in 0..4_u8 {
        let view = if index == 0 {
            first_view
        } else {
            let content = store
                .put_content(format!("tracked bytes {index}").as_bytes())
                .unwrap();
            store.put_view(&view_for(content, None)).unwrap()
        };
        let id = store
            .put_operation(&Operation {
                parent,
                before: first_view,
                after: view,
                kind: if index == 0 {
                    OperationKind::Adopt
                } else {
                    OperationKind::Git2(BString::from(b"add".to_vec()))
                },
                timestamp_seconds: i64::from(index),
                message: None,
            })
            .unwrap();
        parent = Some(id);
        chain.push(id);
    }
    chain.reverse();
    store.set_head(chain[0]).unwrap();
    let orphan_content = store.put_content(b"orphan content bytes").unwrap();
    let orphan_view = store.put_view(&view_for(orphan_content, None)).unwrap();
    let orphan_op = store
        .put_operation(&Operation {
            parent: None,
            before: orphan_view,
            after: orphan_view,
            kind: OperationKind::Git2(BString::from(b"checkpoint".to_vec())),
            timestamp_seconds: 99,
            message: None,
        })
        .unwrap();
    Fixture {
        _directory: directory,
        store,
        chain,
        orphan_op,
        orphan_view,
        orphan_content,
        retained_content,
    }
}

fn hash_tree(root: &Path) -> String {
    let mut paths = vec![root.to_path_buf()];
    let mut files = Vec::new();
    while let Some(dir) = paths.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                paths.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files.sort();
    let mut digest = Sha256::new();
    for path in files {
        digest.update(
            path.strip_prefix(root)
                .unwrap()
                .as_os_str()
                .as_encoded_bytes(),
        );
        digest.update(fs::read(&path).unwrap());
    }
    format!("{:x}", digest.finalize())
}

#[test]
fn storage_breakdown_counts_reachable_and_orphan_bytes() {
    let fixture = fixture();
    let report = gc::storage(&fixture.store).unwrap();
    assert_eq!(report.cas_count, 6);
    assert_eq!(report.views_count, 5);
    assert_eq!(report.operations_count, 5);
    assert_eq!(report.retained_objects_count, 1);
    assert_eq!(
        report.retained_objects_bytes,
        fs::metadata(record_path(&fixture.store, "cas", fixture.retained_content))
            .unwrap()
            .len()
    );
    let orphan_bytes = fs::metadata(record_path(&fixture.store, "operations", fixture.orphan_op))
        .unwrap()
        .len()
        + fs::metadata(record_path(&fixture.store, "views", fixture.orphan_view))
            .unwrap()
            .len()
        + fs::metadata(record_path(&fixture.store, "cas", fixture.orphan_content))
            .unwrap()
            .len();
    assert_eq!(report.unreachable_bytes, orphan_bytes);
    assert_eq!(
        report.reachable_bytes + report.unreachable_bytes,
        report.total_bytes
    );
    assert_eq!(
        report.total_bytes,
        report.cas_bytes + report.views_bytes + report.operations_bytes + report.top_bytes
    );
}

#[test]
fn gc_removes_only_orphans_and_keeps_the_chain_readable() {
    let fixture = fixture();
    let before = gc::storage(&fixture.store).unwrap();
    let report = gc::apply(&fixture.store, Options::default()).unwrap();
    assert!(report.horizon.is_none());
    assert_eq!(report.deletions.len(), 3);
    assert_eq!(report.deletions[0].id, Some(fixture.orphan_op));
    assert_eq!(report.before.total_bytes, before.total_bytes);
    assert_eq!(
        report.after.total_bytes,
        report.before.total_bytes - report.before.unreachable_bytes
    );
    assert!(!record_path(&fixture.store, "operations", fixture.orphan_op).exists());
    assert!(!record_path(&fixture.store, "views", fixture.orphan_view).exists());
    assert!(!record_path(&fixture.store, "cas", fixture.orphan_content).exists());
    for id in &fixture.chain {
        fixture.store.read_operation(*id).unwrap();
    }
    assert_eq!(fixture.store.chain().unwrap(), fixture.chain);
    assert_eq!(
        fixture
            .store
            .read_content(fixture.retained_content)
            .unwrap()
            .len(),
        21
    );
}

#[test]
fn dry_run_plan_is_byte_identical_and_previews_the_same_deletions() {
    let fixture = fixture();
    let before = hash_tree(fixture.store.root());
    let plan = gc::plan(
        &fixture.store,
        Options {
            keep_last: Some(2),
            keep_days: None,
        },
    )
    .unwrap();
    assert_eq!(hash_tree(fixture.store.root()), before);
    assert_eq!(plan.horizon, Some(fixture.chain[1]));
    assert_eq!(gc::count_namespace(&plan.deletions, "operations"), 3);
    assert_eq!(fixture.store.horizon().unwrap(), None);
    let applied = gc::apply(
        &fixture.store,
        Options {
            keep_last: Some(2),
            keep_days: None,
        },
    )
    .unwrap();
    assert_eq!(applied.deletions, plan.deletions);
}

#[test]
fn pending_record_refuses_gc_before_any_deletion() {
    let fixture = fixture();
    fs::write(
        fixture.store.root().join("pending/delegated"),
        b"unfinished",
    )
    .unwrap();
    // The core takes the advisory lock before refusing; prime it so the digest
    // comparison below isolates records from the lock file it creates.
    assert!(gc::apply(&fixture.store, Options::default()).is_err());
    let before = hash_tree(fixture.store.root());
    let error = gc::apply(&fixture.store, Options::default()).unwrap_err();
    assert!(
        matches!(&error, Error::PendingTransaction(details) if details.message.contains("pending")),
        "{error}"
    );
    assert_eq!(hash_tree(fixture.store.root()), before);
    assert!(record_path(&fixture.store, "operations", fixture.orphan_op).exists());
}

#[test]
fn corrupt_record_refuses_gc_before_any_deletion() {
    let fixture = fixture();
    let view = fixture.chain[0];
    let operation = fixture.store.read_operation(view).unwrap();
    let path = record_path(&fixture.store, "views", operation.after);
    fs::write(&path, b"damaged view").unwrap();
    assert!(gc::apply(&fixture.store, Options::default()).is_err());
    let before = hash_tree(fixture.store.root());
    let error = gc::apply(&fixture.store, Options::default()).unwrap_err();
    assert!(matches!(error, Error::CorruptRecovery(_)));
    assert_eq!(hash_tree(fixture.store.root()), before);
}

#[test]
fn keep_last_writes_horizon_before_pruning_and_stops_the_chain() {
    let fixture = fixture();
    let report = gc::apply(
        &fixture.store,
        Options {
            keep_last: Some(2),
            keep_days: None,
        },
    )
    .unwrap();
    assert_eq!(report.horizon, Some(fixture.chain[1]));
    assert_eq!(fixture.store.horizon().unwrap(), Some(fixture.chain[1]));
    assert_eq!(fixture.store.chain().unwrap(), fixture.chain[..2]);
    for id in &fixture.chain[2..] {
        assert!(!record_path(&fixture.store, "operations", *id).exists());
    }
    assert!(record_path(&fixture.store, "operations", fixture.chain[1]).exists());
    assert!(fixture.store.read_operation(fixture.chain[1]).is_ok());
    assert!(
        fixture
            .store
            .read_view(
                fixture
                    .store
                    .read_operation(fixture.chain[1])
                    .unwrap()
                    .after
            )
            .is_ok()
    );
    assert!(
        fs::read(fixture.store.root().join("horizon"))
            .unwrap()
            .ends_with(b"\n")
    );
}

#[test]
fn keep_days_keeps_the_contiguous_recent_prefix_and_never_drops_head() {
    let directory = tempfile::tempdir().unwrap();
    let store = RecoveryStore::initialize(directory.path(), CapturePolicy::default()).unwrap();
    let content = store.put_content(b"shared view bytes").unwrap();
    let view = store.put_view(&view_for(content, None)).unwrap();
    let now = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap();
    let mut parent = None;
    let mut chain = Vec::new();
    for (index, age_days) in [12_i64, 8, 2, 0].into_iter().enumerate() {
        let id = store
            .put_operation(&Operation {
                parent,
                before: view,
                after: view,
                kind: if index == 0 {
                    OperationKind::Adopt
                } else {
                    OperationKind::Git2(BString::from(b"add".to_vec()))
                },
                timestamp_seconds: now - age_days * 86_400,
                message: None,
            })
            .unwrap();
        parent = Some(id);
        chain.push(id);
    }
    chain.reverse();
    store.set_head(chain[0]).unwrap();
    let report = gc::apply(
        &store,
        Options {
            keep_last: None,
            keep_days: Some(5),
        },
    )
    .unwrap();
    assert_eq!(report.horizon, Some(chain[1]));
    assert_eq!(store.chain().unwrap(), chain[..2]);
    assert!(!record_path(&store, "operations", chain[2]).exists());
    assert!(!record_path(&store, "operations", chain[3]).exists());
    assert!(record_path(&store, "operations", chain[0]).exists());

    let single = fixture();
    let all = gc::apply(
        &single.store,
        Options {
            keep_last: None,
            keep_days: Some(0),
        },
    )
    .unwrap();
    assert_eq!(all.horizon, Some(single.chain[0]));
    assert_eq!(single.store.chain().unwrap().len(), 1);
}

#[test]
fn every_collection_failpoint_can_be_interrupted_and_retried() {
    let plan = {
        let fixture = fixture();
        gc::plan(
            &fixture.store,
            Options {
                keep_last: Some(2),
                keep_days: None,
            },
        )
        .unwrap()
    };
    let points = plan.deletions.len();
    for target in 0..=points {
        for phase in 0..4 {
            if (phase == 1 || phase == 2) && target == points {
                continue;
            }
            let fixture = fixture();
            let options = Options {
                keep_last: Some(2),
                keep_days: None,
            };
            let hook = |point: CollectionFailpoint| -> Result<(), Error> {
                let hit = match phase {
                    0 => point == CollectionFailpoint::AfterHorizon,
                    1 => point == CollectionFailpoint::BeforeDelete(target),
                    2 => point == CollectionFailpoint::AfterDelete(target),
                    _ => point == CollectionFailpoint::AfterComplete,
                };
                if hit {
                    Err(Error::Io(std::io::Error::other("injected gc crash")))
                } else {
                    Ok(())
                }
            };
            let interrupted = gc::apply_with_hook(&fixture.store, options, hook);
            assert!(interrupted.is_err(), "target {target} phase {phase}");
            let completed = gc::apply(&fixture.store, options).unwrap();
            assert_eq!(completed.horizon, Some(fixture.chain[1]));
            assert!(completed.deletions.len() <= plan.deletions.len());
            assert_eq!(fixture.store.chain().unwrap(), fixture.chain[..2]);
            gc::storage(&fixture.store).unwrap();
            for id in &fixture.chain[..2] {
                let operation = fixture.store.read_operation(*id).unwrap();
                fixture.store.read_view(operation.before).unwrap();
                fixture.store.read_view(operation.after).unwrap();
            }
            assert!(!record_path(&fixture.store, "operations", fixture.orphan_op).exists());
        }
    }
}

#[test]
fn collected_store_keeps_real_history_undo_restore_and_recovery_working() {
    let directory = repository();
    let path = directory.path();
    commit(path, "base", b"base\n");
    let repo = LocalRepository::discover(path).unwrap();
    let adoption = repo.adopt(AdoptOptions::default()).unwrap();

    // An outside-Git change is imported as its own operation.
    commit(path, "external", b"external\n");
    let imported = repo.import_external_changes().unwrap();
    assert!(imported.changed);

    // Byte-unsafe worktree entries become part of a checkpoint view.
    let odd_name = path.join(OsString::from_vec(b"weird \xff\t\n-name".to_vec()));
    fs::write(&odd_name, b"odd bytes\n").unwrap();
    fs::write(path.join("exec.sh"), b"#!/bin/sh\n").unwrap();
    let mut permissions = fs::metadata(path.join("exec.sh")).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path.join("exec.sh"), permissions).unwrap();
    std::os::unix::fs::symlink("file.txt", path.join("link")).unwrap();
    let checkpoint = repo.checkpoint().unwrap();
    assert!(checkpoint.changed);

    // A native mutation and its undo remain in the chain.
    let added = git2_core::stage::apply(&repo, path, true, &[]).unwrap();
    let committed = git2_core::commit::apply(&repo, "native commit").unwrap();
    assert_ne!(added.operation_id, committed.operation_id);
    let undone = git2_core::undo::apply(&repo).unwrap();

    // Leave a pending record behind, then reconcile it before collection.
    let crashed = git2_core::reset::apply_with_hook(
        &repo,
        git2_core::reset::ResetMode::Mixed,
        "HEAD",
        |point| {
            if point == Failpoint::AfterPrepare {
                Err(Error::Io(std::io::Error::other("injected pending record")))
            } else {
                Ok(())
            }
        },
    );
    assert!(crashed.is_err());
    let recovery = RecoveryRepository::open(path).unwrap();
    assert!(transaction::pending(&recovery).unwrap().is_some());
    transaction::recover(&recovery).unwrap();

    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    let chain_before = store.chain().unwrap();
    assert!(chain_before.contains(&adoption.operation_id));
    let views_before: Vec<ContentId> = chain_before
        .iter()
        .map(|id| store.read_operation(*id).unwrap().after)
        .collect();
    let _collected = gc::apply(&store, Options::default()).unwrap();
    assert_eq!(store.chain().unwrap(), chain_before);
    assert!(!fs::read(path.join(".git/HEAD")).unwrap().is_empty());
    for view in views_before {
        git2_core::restore::plan(&repo, view).unwrap_or_else(|error| {
            panic!("kept view {view} must remain restorable after gc: {error}")
        });
    }
    git2_core::undo::plan(&repo).unwrap_or_else(|error| panic!("undo must work after gc: {error}"));
    assert_eq!(
        undone.restored_view,
        store.read_operation(undone.operation_id).unwrap().after
    );
    let undo_after_collection = git2_core::undo::apply(&repo).unwrap();
    let redo_after_collection = git2_core::undo::apply(&repo).unwrap();
    let reopened = RecoveryStore::open(repo.git_dir()).unwrap();
    assert_eq!(reopened.head().unwrap(), redo_after_collection.operation_id);
    assert_eq!(
        reopened
            .read_operation(undo_after_collection.operation_id)
            .unwrap()
            .after,
        undo_after_collection.restored_view
    );
    assert!(
        RecoveryStore::open(repo.git_dir())
            .unwrap()
            .chain()
            .unwrap()
            .len()
            > 1
    );

    // A fresh interrupted transaction still recovers with the collected store.
    fs::write(path.join("file.txt"), b"after collection\n").unwrap();
    let crashed_again = git2_core::stage::apply_with_hook(&repo, path, true, &[], |point| {
        if point == Failpoint::AfterPrepare {
            Err(Error::Io(std::io::Error::other("injected pending record")))
        } else {
            Ok(())
        }
    });
    assert!(crashed_again.is_err());
    transaction::recover(&RecoveryRepository::open(path).unwrap()).unwrap();
    assert!(
        !RecoveryStore::open(repo.git_dir())
            .unwrap()
            .has_pending()
            .unwrap()
    );
    git(path, &["fsck", "--full", "--strict"]);
}

#[test]
fn undo_refuses_to_cross_the_collection_horizon() {
    let directory = repository();
    let path = directory.path();
    commit(path, "base", b"base\n");
    let repo = LocalRepository::discover(path).unwrap();
    let adoption = repo.adopt(AdoptOptions::default()).unwrap();
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    let view = store.current_view().unwrap();
    let stat_only = store
        .put_operation(&Operation {
            parent: Some(adoption.operation_id),
            before: view,
            after: view,
            kind: OperationKind::ExternalGit,
            timestamp_seconds: 1,
            message: None,
        })
        .unwrap();
    store.set_head(stat_only).unwrap();
    gc::apply(
        &store,
        Options {
            keep_last: Some(1),
            keep_days: None,
        },
    )
    .unwrap();
    let error = git2_core::undo::plan(&repo).unwrap_err();
    assert!(
        matches!(&error, Error::HorizonReached(details) if details.message.contains("horizon")),
        "{error}"
    );
}

#[test]
fn gc_apply_refuses_while_another_writer_holds_the_lock() {
    let fixture = fixture();
    let held = fixture.store.try_lock().unwrap();
    let before = hash_tree(fixture.store.root());
    let error = gc::apply(&fixture.store, Options::default()).unwrap_err();
    assert!(
        matches!(&error, Error::Io(cause) if cause.kind() == std::io::ErrorKind::WouldBlock),
        "{error}"
    );
    assert!(
        error
            .to_string()
            .contains("recovery lock is held by another git2 process")
    );
    assert!(gc::storage(&fixture.store).is_err());
    assert_eq!(hash_tree(fixture.store.root()), before);
    drop(held);
    let report = gc::apply(&fixture.store, Options::default()).unwrap();
    assert_eq!(report.deletions.len(), 3);
}

#[test]
fn keep_flags_are_validated_before_writing() {
    let fixture = fixture();
    let invalid = Options {
        keep_last: Some(2),
        keep_days: Some(1),
    };
    assert!(gc::apply(&fixture.store, invalid).is_err());
    let before = hash_tree(fixture.store.root());
    assert!(
        gc::apply(
            &fixture.store,
            Options {
                keep_last: Some(2),
                keep_days: Some(1),
            },
        )
        .is_err()
    );
    assert!(
        gc::apply(
            &fixture.store,
            Options {
                keep_last: Some(0),
                keep_days: None,
            },
        )
        .is_err()
    );
    assert_eq!(hash_tree(fixture.store.root()), before);
}

#[test]
fn horizon_must_be_a_record_on_the_current_chain() {
    let fixture = fixture();
    let orphan = fixture.orphan_op;
    let horizon_path = fixture.store.root().join("horizon");
    fs::write(&horizon_path, format!("{orphan}\n")).unwrap();
    fs::set_permissions(&horizon_path, fs::Permissions::from_mode(0o600)).unwrap();
    let error = gc::storage(&fixture.store).unwrap_err();
    assert!(matches!(error, Error::CorruptRecovery(_)), "{error}");
}
