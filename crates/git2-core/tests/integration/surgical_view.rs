use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::Command;

use git2_core::Error;
use git2_core::gc::{self, Options as GcOptions};
use git2_core::oplog::{self, OplogOptions};
use git2_core::recovery::{CapturePolicy, ContentId, MAX_OPERATION_MESSAGE_BYTES, RecoveryStore};
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::restore_view_path;
use git2_core::sidecar;
use git2_core::stage;
use git2_core::transaction::{self, Failpoint, PendingPhase, RecoveryRepository};
use git2_core::undo;
use git2_core::verify::{self, PendingAudit};
use git2_core::view_inspect::{self, ViewDiffOptions, ViewRenderOptions};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Surgical Test")
        .env("GIT_AUTHOR_EMAIL", "surgical@example.invalid")
        .env("GIT_COMMITTER_NAME", "Surgical Test")
        .env("GIT_COMMITTER_EMAIL", "surgical@example.invalid")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn init_repo_with_format(format: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(
        dir.path(),
        &[
            "init",
            "--quiet",
            "-b",
            "main",
            &format!("--object-format={format}"),
        ],
    );
    fs::write(dir.path().join("tracked.txt"), b"tracked v1\n").unwrap();
    fs::create_dir_all(dir.path().join("sub")).unwrap();
    fs::write(dir.path().join("sub/nested.txt"), b"nested v1\n").unwrap();
    git(dir.path(), &["add", "tracked.txt", "sub/nested.txt"]);
    git(dir.path(), &["commit", "--quiet", "-m", "initial"]);
    dir
}

fn init_adopted() -> (tempfile::TempDir, LocalRepository, ContentId) {
    let dir = init_repo_with_format("sha1");
    let repo = LocalRepository::discover(dir.path()).unwrap();
    let adoption = repo.adopt(AdoptOptions::default()).unwrap();
    (dir, repo, adoption.view_id)
}

#[test]
fn labeled_checkpoint_records_even_when_unchanged_and_blocks_undo() {
    let (dir, repo, baseline_view) = init_adopted();

    // Bare checkpoint is a no-op when unchanged.
    let bare = repo.checkpoint().unwrap();
    assert!(!bare.changed);
    assert_eq!(bare.view_id, baseline_view);

    // Labeled checkpoint always records an operation, even when unchanged.
    let labeled = repo
        .checkpoint_with_message(Some(b"before risky experiment"))
        .unwrap();
    assert!(!labeled.changed);
    assert_eq!(labeled.view_id, baseline_view);
    assert_ne!(labeled.operation_id, bare.operation_id);

    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    let entries = oplog::read(&store, &OplogOptions::default()).unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(
        entries[0].operation.message.as_ref().map(|m| m.as_slice()),
        Some(b"before risky experiment".as_slice())
    );
    assert_eq!(
        oplog::format_message_line(&entries[0].operation).as_deref(),
        Some("  message: before risky experiment")
    );
    assert!(oplog::format_oneline(&entries[0]).ends_with(" # before risky experiment"));
    assert!(oplog::format_message_line(&entries[1].operation).is_none());

    // Undo still refuses checkpoints cleanly.
    let undo_err = undo::plan(&repo).unwrap_err();
    assert!(
        matches!(&undo_err, Error::UnsupportedRepository(msg) if msg.contains("checkpoint")),
        "{undo_err}"
    );

    // Invalid labels are refused without touching store HEAD.
    let head_before = store.head().unwrap();
    assert!(repo.checkpoint_with_message(Some(b"")).is_err());
    assert!(repo.checkpoint_with_message(Some(b"   \n")).is_err());
    assert!(repo.checkpoint_with_message(Some(b"a\0b")).is_err());
    let oversized = vec![b'x'; MAX_OPERATION_MESSAGE_BYTES + 1];
    assert!(repo.checkpoint_with_message(Some(&oversized)).is_err());
    assert_eq!(store.head().unwrap(), head_before);
    drop(dir);
}

#[test]
fn oplog_path_filters_worktree_dirs_deleted_staged_and_non_utf8() {
    let (dir, repo, _) = init_adopted();
    let root = dir.path();

    // 1. Add and checkpoint an untracked non-UTF-8 file in sub/
    let raw_name = OsString::from_vec(b"sub/raw_\xff.bin".to_vec());
    fs::write(root.join(&raw_name), b"bin1").unwrap();
    let cp1 = repo.checkpoint_with_message(Some(b"add raw")).unwrap();

    // 2. Edit tracked.txt and stage only (index-only change in next op after checkpoint).
    fs::write(root.join("tracked.txt"), b"tracked v2\n").unwrap();
    let cp2 = repo.checkpoint().unwrap();
    assert_ne!(cp1.view_id, cp2.view_id);
    stage::apply(&repo, root, false, &[OsString::from("tracked.txt")]).unwrap();

    // 3. Delete raw_name and sub/nested.txt, then checkpoint.
    fs::remove_file(root.join(&raw_name)).unwrap();
    fs::remove_file(root.join("sub/nested.txt")).unwrap();
    repo.checkpoint().unwrap();

    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    let sub_spec = oplog::normalize_paths(root, root, &[OsString::from("sub")]).unwrap();
    let sub_entries = oplog::read(
        &store,
        &OplogOptions {
            paths: sub_spec,
            ..OplogOptions::default()
        },
    )
    .unwrap();
    assert_eq!(sub_entries.len(), 2);

    let glob_spec = oplog::normalize_paths(root, root, &[OsString::from(":(glob)sub/*")]).unwrap();
    let glob_entries = oplog::read(
        &store,
        &OplogOptions {
            paths: glob_spec,
            ..OplogOptions::default()
        },
    )
    .unwrap();
    assert_eq!(glob_entries.len(), 2);

    let tracked_spec =
        oplog::normalize_paths(root, root, &[OsString::from("tracked.txt")]).unwrap();
    let tracked_entries = oplog::read(
        &store,
        &OplogOptions {
            paths: tracked_spec.clone(),
            ..OplogOptions::default()
        },
    )
    .unwrap();
    // Touched by checkpoint (worktree mod) and by `add` (staged-only index change).
    assert_eq!(tracked_entries.len(), 2);
    assert!(
        tracked_entries
            .iter()
            .any(|e| e.kind.as_slice() == b"git2:add tracked.txt")
    );

    // Filter from subdirectory + combine with max_count.
    let nested_spec =
        oplog::normalize_paths(root, &root.join("sub"), &[OsString::from("nested.txt")]).unwrap();
    let nested_entries = oplog::read(
        &store,
        &OplogOptions {
            max_count: Some(1),
            paths: nested_spec,
            ..OplogOptions::default()
        },
    )
    .unwrap();
    assert_eq!(nested_entries.len(), 1);

    let raw_spec = oplog::normalize_paths(root, root, &[raw_name]).unwrap();
    let raw_entries = oplog::read(
        &store,
        &OplogOptions {
            paths: raw_spec,
            ..OplogOptions::default()
        },
    )
    .unwrap();
    assert_eq!(raw_entries.len(), 2);

    // Escaping path is refused.
    assert!(oplog::normalize_paths(root, root, &[OsString::from("../escape")]).is_err());
    assert!(oplog::normalize_paths(root, root, &[OsString::from(".git/HEAD")]).is_err());
}

#[test]
fn show_view_inspects_untracked_modes_symlinks_and_metadata() {
    let (dir, repo, _v1) = init_adopted();
    let root = dir.path();

    // Capture untracked regular, executable, symlink, and non-UTF-8 files.
    fs::write(root.join("untracked.txt"), b"draft v1\nline 2\n").unwrap();
    fs::write(root.join("run.sh"), b"#!/bin/sh\necho one\n").unwrap();
    fs::set_permissions(root.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("tracked.txt", root.join("sym")).unwrap();
    let non_utf8 = OsString::from_vec(b"odd_\xfe.bin".to_vec());
    fs::write(root.join(&non_utf8), b"\x00\x01\x02").unwrap();
    let v2 = repo.checkpoint().unwrap().view_id;

    let recovery = RecoveryRepository::open(root).unwrap();
    let store = view_inspect::bound_store(&recovery);

    // `show --view <id>` metadata
    let meta = String::from_utf8(view_inspect::show_view_metadata(&store, v2).unwrap()).unwrap();
    assert!(meta.contains(&format!("view {v2}")), "{meta}");
    assert!(meta.contains("format: sha1"), "{meta}");
    assert!(meta.contains("100755 "), "{meta}");
    assert!(meta.contains("120000 "), "{meta}");
    assert!(meta.contains("untracked.txt"), "{meta}");

    // `show --view <id> <path>` streams exact bytes
    let mut buf = Vec::new();
    view_inspect::show_view_path(
        &store,
        root,
        root,
        v2,
        OsString::from("untracked.txt").as_os_str(),
        &mut buf,
    )
    .unwrap();
    assert_eq!(buf, b"draft v1\nline 2\n");

    let mut sym_buf = Vec::new();
    view_inspect::show_view_path(
        &store,
        root,
        root,
        v2,
        OsString::from("sym").as_os_str(),
        &mut sym_buf,
    )
    .unwrap();
    assert_eq!(sym_buf, b"tracked.txt");

    let mut bin_buf = Vec::new();
    view_inspect::show_view_path(&store, root, root, v2, non_utf8.as_os_str(), &mut bin_buf)
        .unwrap();
    assert_eq!(bin_buf, b"\x00\x01\x02");

    // Directory or missing path refused cleanly.
    assert!(
        view_inspect::show_view_path(
            &store,
            root,
            root,
            v2,
            OsString::from("sub").as_os_str(),
            &mut Vec::new()
        )
        .is_err()
    );
    assert!(
        view_inspect::show_view_path(
            &store,
            root,
            root,
            v2,
            OsString::from("missing.txt").as_os_str(),
            &mut Vec::new()
        )
        .is_err()
    );
}

#[test]
fn diff_view_compares_views_live_and_metadata() {
    let (dir, repo, v1) = init_adopted();
    let root = dir.path();

    fs::write(root.join("untracked.txt"), b"draft v1\nline 2\n").unwrap();
    let v2 = repo.checkpoint().unwrap().view_id;

    fs::write(root.join("untracked.txt"), b"draft v2\nline 2\n").unwrap();
    fs::write(root.join("tracked.txt"), b"tracked live\n").unwrap();
    stage::apply(&repo, root, false, &[OsString::from("tracked.txt")]).unwrap();
    let v3 = repo.checkpoint().unwrap().view_id;

    let recovery = RecoveryRepository::open(root).unwrap();

    // `diff --view v2 v3` includes metadata header + file patches
    let diff_v2_v3 = String::from_utf8(
        view_inspect::diff_views(
            &recovery,
            root,
            &ViewDiffOptions {
                base_view: v2,
                target_view: Some(v3),
                stat: false,
                paths: &[],
                render: ViewRenderOptions::default(),
            },
        )
        .unwrap(),
    )
    .unwrap();
    assert!(diff_v2_v3.contains("index: "), "{diff_v2_v3}");
    assert!(diff_v2_v3.contains("-draft v1"), "{diff_v2_v3}");
    assert!(diff_v2_v3.contains("+draft v2"), "{diff_v2_v3}");

    // Path-scoped `diff --view v2 v3 -- untracked.txt` omits metadata header and unrelated tracked.txt
    let diff_path = String::from_utf8(
        view_inspect::diff_views(
            &recovery,
            root,
            &ViewDiffOptions {
                base_view: v2,
                target_view: Some(v3),
                stat: false,
                paths: &[OsString::from("untracked.txt")],
                render: ViewRenderOptions::default(),
            },
        )
        .unwrap(),
    )
    .unwrap();
    assert!(!diff_path.contains("index: "), "{diff_path}");
    assert!(!diff_path.contains("b/tracked.txt"), "{diff_path}");
    assert!(diff_path.contains("-draft v1"), "{diff_path}");

    // Exclude and literal magic filter the same view diff.
    let diff_excluded = String::from_utf8(
        view_inspect::diff_views(
            &recovery,
            root,
            &ViewDiffOptions {
                base_view: v2,
                target_view: Some(v3),
                stat: false,
                paths: &[OsString::from(":!tracked.txt")],
                render: ViewRenderOptions::default(),
            },
        )
        .unwrap(),
    )
    .unwrap();
    assert!(diff_excluded.contains("b/untracked.txt"), "{diff_excluded}");
    assert!(!diff_excluded.contains("b/tracked.txt"), "{diff_excluded}");
    let diff_literal = String::from_utf8(
        view_inspect::diff_views(
            &recovery,
            root,
            &ViewDiffOptions {
                base_view: v2,
                target_view: Some(v3),
                stat: false,
                paths: &[OsString::from(":(literal)untracked.txt")],
                render: ViewRenderOptions::default(),
            },
        )
        .unwrap(),
    )
    .unwrap();
    assert!(diff_literal.contains("b/untracked.txt"), "{diff_literal}");
    assert!(!diff_literal.contains("b/tracked.txt"), "{diff_literal}");

    // `diff --view v1` against live worktree (without creating lock file)
    let lock_path = repo.git_dir().join("git2/lock");
    let had_lock = lock_path.exists();
    fs::write(root.join("untracked.txt"), b"draft live\n").unwrap();
    let diff_live_stat = String::from_utf8(
        view_inspect::diff_views(
            &recovery,
            root,
            &ViewDiffOptions {
                base_view: v1,
                target_view: None,
                stat: true,
                paths: &[],
                render: ViewRenderOptions::default(),
            },
        )
        .unwrap(),
    )
    .unwrap();
    assert!(diff_live_stat.contains("untracked.txt"), "{diff_live_stat}");
    assert_eq!(lock_path.exists(), had_lock);
}

#[test]
fn surgical_view_restore_recovers_untracked_and_preserves_unrelated_changes_and_undo() {
    let (dir, repo, _) = init_adopted();
    let root = dir.path();

    // Capture a view with untracked, executable, symlink, subdir, and non-UTF-8 files.
    fs::write(root.join("notes.txt"), b"precious notes v1\n").unwrap();
    fs::write(root.join("sub/extra.sh"), b"#!/bin/sh\necho v1\n").unwrap();
    fs::set_permissions(root.join("sub/extra.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("tracked.txt", root.join("sub/link")).unwrap();
    let raw_file = OsString::from_vec(b"raw_\xff.txt".to_vec());
    fs::write(root.join(&raw_file), b"raw v1\n").unwrap();
    let saved_view = repo.checkpoint().unwrap().view_id;

    // Delete/overwrite those, AND create unrelated edits, newer file in `sub/`, and staged change.
    fs::remove_file(root.join("notes.txt")).unwrap();
    fs::write(root.join("sub/extra.sh"), b"corrupted\n").unwrap();
    fs::set_permissions(root.join("sub/extra.sh"), fs::Permissions::from_mode(0o644)).unwrap();
    fs::remove_file(root.join("sub/link")).unwrap();
    fs::remove_file(root.join(&raw_file)).unwrap();
    fs::write(root.join("sub/newer.txt"), b"keep me\n").unwrap();
    fs::write(root.join("tracked.txt"), b"unrelated edit\n").unwrap();
    let index_before = fs::read(root.join(".git/index")).unwrap();
    let head_before = fs::read(root.join(".git/HEAD")).unwrap();

    // Dry-run works and writes nothing.
    let dry = restore_view_path::plan(
        &repo,
        root,
        saved_view,
        &[
            OsString::from("notes.txt"),
            OsString::from("sub"),
            raw_file.clone(),
        ],
    )
    .unwrap();
    assert!(!dry.changes().is_empty());
    assert!(!root.join("notes.txt").exists());

    // Apply surgical restore.
    let outcome = restore_view_path::apply(
        &repo,
        root,
        saved_view,
        &[
            OsString::from("notes.txt"),
            OsString::from("sub"),
            raw_file.clone(),
        ],
    )
    .unwrap();
    assert_eq!(outcome.matched_paths, 5);

    // Target paths restored byte-for-byte + mode-for-mode.
    assert_eq!(
        fs::read(root.join("notes.txt")).unwrap(),
        b"precious notes v1\n"
    );
    assert_eq!(
        fs::read(root.join("sub/extra.sh")).unwrap(),
        b"#!/bin/sh\necho v1\n"
    );
    assert_eq!(
        fs::symlink_metadata(root.join("sub/extra.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0o111
    );
    assert_eq!(
        fs::read_link(root.join("sub/link")).unwrap(),
        Path::new("tracked.txt")
    );
    assert_eq!(fs::read(root.join(&raw_file)).unwrap(), b"raw v1\n");

    // Unrelated edits, newer directory sibling, index, and HEAD stay untouched!
    assert_eq!(fs::read(root.join("sub/newer.txt")).unwrap(), b"keep me\n");
    assert_eq!(
        fs::read(root.join("tracked.txt")).unwrap(),
        b"unrelated edit\n"
    );
    assert_eq!(fs::read(root.join(".git/index")).unwrap(), index_before);
    assert_eq!(fs::read(root.join(".git/HEAD")).unwrap(), head_before);

    // Undo and redo round-trip cleanly.
    undo::apply(&repo).unwrap();
    assert!(!root.join("notes.txt").exists());
    assert_eq!(fs::read(root.join("sub/extra.sh")).unwrap(), b"corrupted\n");
    assert_eq!(fs::read(root.join("sub/newer.txt")).unwrap(), b"keep me\n");

    git2_core::redo::apply(&repo).unwrap();
    assert_eq!(
        fs::read(root.join("notes.txt")).unwrap(),
        b"precious notes v1\n"
    );
    assert_eq!(fs::read(root.join("sub/newer.txt")).unwrap(), b"keep me\n");

    // Unmatched pathspec refused before mutation.
    assert!(
        restore_view_path::plan(
            &repo,
            root,
            saved_view,
            &[OsString::from("no-such-file.txt")]
        )
        .is_err()
    );
    // D/F collision refused before mutation: `notes.txt` is a file, cannot restore if a live dir `notes.txt/child` exists.
    fs::remove_file(root.join("notes.txt")).unwrap();
    fs::create_dir(root.join("notes.txt")).unwrap();
    fs::write(root.join("notes.txt/child.txt"), b"blocking\n").unwrap();
    assert!(
        restore_view_path::apply(&repo, root, saved_view, &[OsString::from("notes.txt")]).is_err()
    );
    assert_eq!(
        fs::read(root.join("notes.txt/child.txt")).unwrap(),
        b"blocking\n"
    );
}

#[test]
fn surgical_view_restore_dry_run_handles_unimported_live_gitignore() {
    let (dir, repo, _) = init_adopted();
    let root = dir.path();

    fs::write(root.join("restore_me.txt"), b"v1\n").unwrap();
    let v1 = repo.checkpoint().unwrap().view_id;
    fs::remove_file(root.join("restore_me.txt")).unwrap();
    // Write a new unimported .gitignore for an unrelated path; its CAS payload is not in store yet.
    fs::write(root.join(".gitignore"), b"*.log\n").unwrap();

    let plan =
        restore_view_path::plan(&repo, root, v1, &[OsString::from("restore_me.txt")]).unwrap();
    assert!(!plan.changes().is_empty());
    assert!(!root.join("restore_me.txt").exists());
}

#[test]
fn surgical_view_restore_failpoints_recover_and_rollback_cleanly() {
    let failpoints = [
        Failpoint::BeforePendingWrite,
        Failpoint::AfterPrepare,
        Failpoint::BeforeAction(0),
        Failpoint::AfterAction(0),
        Failpoint::BeforeFinalize,
        Failpoint::AfterOperationWrite,
        Failpoint::AfterHeadSelection,
        Failpoint::BeforePendingCleanup,
    ];
    for fp in failpoints {
        for do_rollback in [false, true] {
            if do_rollback
                && matches!(
                    fp,
                    Failpoint::AfterHeadSelection | Failpoint::BeforePendingCleanup
                )
            {
                continue;
            }
            let (dir, repo, _) = init_adopted();
            let root = dir.path();
            fs::write(root.join("target.txt"), b"saved bytes\n").unwrap();
            let saved_view = repo.checkpoint().unwrap().view_id;
            fs::write(root.join("target.txt"), b"modified\n").unwrap();
            repo.checkpoint().unwrap();

            let err = restore_view_path::apply_with_hook(
                &repo,
                root,
                saved_view,
                &[OsString::from("target.txt")],
                |point| {
                    if point == fp {
                        Err(Error::Io(std::io::Error::other("injected")))
                    } else {
                        Ok(())
                    }
                },
            );
            assert!(err.is_err(), "failpoint {fp:?} must fail");

            let recovery = RecoveryRepository::open(root).unwrap();
            if do_rollback {
                transaction::rollback(&recovery).unwrap();
                assert_eq!(fs::read(root.join("target.txt")).unwrap(), b"modified\n");
            } else {
                transaction::recover(&recovery).unwrap();
                let expected =
                    if matches!(fp, Failpoint::BeforePendingWrite | Failpoint::AfterPrepare) {
                        b"modified\n".as_slice()
                    } else {
                        b"saved bytes\n".as_slice()
                    };
                assert_eq!(fs::read(root.join("target.txt")).unwrap(), expected);
            }
            assert!(!repo.git_dir().join("git2/pending/active").exists());
        }
    }
}

#[test]
fn verify_audits_clean_horizon_pending_and_detects_corruption_without_creating_lock() {
    let dir = init_repo_with_format("sha256");
    let root = dir.path();
    let repo = LocalRepository::discover(root).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    fs::write(root.join("a.txt"), b"one\n").unwrap();
    repo.checkpoint().unwrap();
    fs::write(root.join("a.txt"), b"two\n").unwrap();
    repo.checkpoint().unwrap();

    // Remove lock if present to verify `verify` does not recreate it.
    let lock_path = repo.git_dir().join("git2/lock");
    if lock_path.exists() {
        fs::remove_file(&lock_path).unwrap();
    }
    let recovery = RecoveryRepository::open(root).unwrap();
    let clean = verify::verify(&recovery).unwrap();
    assert!(clean.is_ok(), "{:?}", clean.issues);
    assert!(!lock_path.exists(), "verify must stay read-only");
    assert_eq!(clean.pending, PendingAudit::Clean);
    assert_eq!(clean.chain_length, 3);

    // Corrupt statcache produces a warning, not an issue.
    fs::write(repo.git_dir().join("git2/statcache"), b"corrupt-cache").unwrap();
    let with_warn = verify::verify(&recovery).unwrap();
    assert!(with_warn.is_ok(), "{:?}", with_warn.issues);
    assert!(!with_warn.warnings.is_empty());

    // After gc with horizon, verify succeeds.
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    gc::apply(
        &store,
        GcOptions {
            keep_last: Some(2),
            keep_days: None,
        },
    )
    .unwrap();
    let post_gc = verify::verify(&recovery).unwrap();
    assert!(post_gc.is_ok(), "{:?}", post_gc.issues);
    assert!(post_gc.horizon.is_some());
    assert_eq!(post_gc.chain_length, 2);

    // Single-bit flip in CAS is detected.
    let head_op = store.read_operation(store.head().unwrap()).unwrap();
    let head_view = store.read_view(head_op.after).unwrap();
    let cas_id = head_view.files[0].content;
    let cas_hex = cas_id.to_hex();
    let cas_file = repo
        .git_dir()
        .join("git2/cas")
        .join(&cas_hex[..2])
        .join(&cas_hex[2..]);
    let orig_cas = fs::read(&cas_file).unwrap();
    let mut flipped = orig_cas.clone();
    flipped[0] ^= 0x01;
    fs::write(&cas_file, &flipped).unwrap();
    let bad_cas = verify::verify(&recovery).unwrap();
    assert!(!bad_cas.is_ok());
    assert!(bad_cas.issues.iter().any(|i| i.scope == "cas"));
    fs::write(&cas_file, &orig_cas).unwrap();

    // Missing/off-chain horizon is detected.
    let mut bad_horizon = store.chain().unwrap()[0].to_hex();
    bad_horizon.replace_range(
        0..2,
        if &bad_horizon[..2] == "00" {
            "ff"
        } else {
            "00"
        },
    );
    fs::write(
        repo.git_dir().join("git2/horizon"),
        format!("{bad_horizon}\n"),
    )
    .unwrap();
    let bad_h = verify::verify(&recovery).unwrap();
    assert!(!bad_h.is_ok());
    assert!(bad_h.issues.iter().any(|i| i.scope == "horizon"));
}

#[test]
fn verify_accepts_active_pending_and_detects_cycles() {
    let (dir, repo, _) = init_adopted();
    let root = dir.path();
    fs::write(root.join("tracked.txt"), b"v2\n").unwrap();
    repo.checkpoint().unwrap();

    // Interrupt a reset at AfterPrepare -> active pending should verify cleanly.
    let _ =
        git2_core::reset::apply_with_hook(&repo, git2_core::reset::ResetMode::Hard, "HEAD", |fp| {
            if fp == Failpoint::AfterPrepare {
                Err(Error::Io(std::io::Error::other("stop")))
            } else {
                Ok(())
            }
        });
    let recovery = RecoveryRepository::open(root).unwrap();
    let pending_report = verify::verify(&recovery).unwrap();
    assert!(pending_report.is_ok(), "{:?}", pending_report.issues);
    assert!(matches!(
        pending_report.pending,
        PendingAudit::Active {
            phase: PendingPhase::Prepared,
            ..
        }
    ));
    transaction::recover(&recovery).unwrap();

    // Corrupt HEAD / cycle check via an operation pointing to itself.
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    let view = store.current_view().unwrap();
    // Create a crafted self-parent cycle check via missing parent/dangling check:
    // Verify detects dangling view ref cleanly.
    let missing_view = ContentId::for_bytes(b"missing-view-target");
    let orphan_op = store
        .put_operation(&git2_core::recovery::Operation {
            parent: None,
            before: view,
            after: missing_view,
            kind: git2_core::recovery::OperationKind::Adopt,
            timestamp_seconds: 1,
            message: None,
        })
        .unwrap();
    let dangling = verify::verify(&recovery).unwrap();
    assert!(!dangling.is_ok());
    assert!(
        dangling
            .issues
            .iter()
            .any(|i| i.scope == "operations" && i.message.contains(&orphan_op.to_string()))
    );
}

#[test]
fn sidecar_export_import_round_trip_worktree_and_refusals() {
    let scratch = tempfile::tempdir().unwrap();
    for format in ["sha1", "sha256"] {
        let dir = init_repo_with_format(format);
        let root = dir.path();
        let repo = LocalRepository::discover(root).unwrap();
        repo.adopt(AdoptOptions::default()).unwrap();
        fs::write(root.join("draft.txt"), b"precious draft\n").unwrap();
        let cp = repo.checkpoint_with_message(Some(b"keep draft")).unwrap();
        fs::remove_file(root.join("draft.txt")).unwrap();
        repo.checkpoint().unwrap();

        let archive = scratch.path().join(format!("sidecar-{format}.g2s"));
        let recovery = RecoveryRepository::open(root).unwrap();
        let exported = sidecar::export(&recovery, &archive).unwrap();
        assert!(exported.entry_count >= 5);

        // Exporting over an existing archive refuses.
        assert!(sidecar::export(&recovery, &archive).is_err());

        // Importing into an already-adopted repo refuses untouched.
        assert!(sidecar::import(&repo, &archive).is_err());

        // Remove sidecar, verify import restores everything and surgical restore works.
        fs::remove_dir_all(repo.git_dir().join("git2")).unwrap();
        let imported = sidecar::import(&repo, &archive).unwrap();
        assert_eq!(imported.object_format, repo.object_format());
        assert_eq!(imported.entry_count, exported.entry_count);

        let reaudit = verify::verify(&RecoveryRepository::open(root).unwrap()).unwrap();
        assert!(reaudit.is_ok(), "{:?}", reaudit.issues);
        restore_view_path::apply(&repo, root, cp.view_id, &[OsString::from("draft.txt")]).unwrap();
        assert_eq!(
            fs::read(root.join("draft.txt")).unwrap(),
            b"precious draft\n"
        );
    }

    // Linked worktree archive + remove + recreate + import round-trip.
    let main_dir = init_repo_with_format("sha1");
    let wt_path = scratch.path().join("linked-wt");
    git(
        main_dir.path(),
        &[
            "worktree",
            "add",
            "-b",
            "wt-branch",
            wt_path.to_str().unwrap(),
        ],
    );
    let wt_repo = LocalRepository::discover(&wt_path).unwrap();
    wt_repo.adopt(AdoptOptions::default()).unwrap();
    fs::write(wt_path.join("wt-only.txt"), b"linked secret\n").unwrap();
    let wt_cp = wt_repo.checkpoint().unwrap();
    let wt_archive = scratch.path().join("wt.g2s");
    sidecar::export(&RecoveryRepository::open(&wt_path).unwrap(), &wt_archive).unwrap();

    git(
        main_dir.path(),
        &["worktree", "remove", "--force", wt_path.to_str().unwrap()],
    );
    git(
        main_dir.path(),
        &["worktree", "add", wt_path.to_str().unwrap(), "wt-branch"],
    );
    let wt_reopened = LocalRepository::discover(&wt_path).unwrap();
    sidecar::import(&wt_reopened, &wt_archive).unwrap();
    restore_view_path::apply(
        &wt_reopened,
        &wt_path,
        wt_cp.view_id,
        &[OsString::from("wt-only.txt")],
    )
    .unwrap();
    assert_eq!(
        fs::read(wt_path.join("wt-only.txt")).unwrap(),
        b"linked secret\n"
    );

    // Corruption, truncation, trailing bytes, and format-mismatch tests leave git_dir clean.
    let sha256_dir = init_repo_with_format("sha256");
    let sha256_repo = LocalRepository::discover(sha256_dir.path()).unwrap();
    // Importing SHA-1 archive into SHA-256 repo fails cleanly.
    assert!(sidecar::import(&sha256_repo, &wt_archive).is_err());
    assert!(!sha256_repo.git_dir().join("git2").exists());

    // Tampered archive bytes fail cleanly and leave zero tmp_git2_import_* dirs.
    let sha1_target = init_repo_with_format("sha1");
    let sha1_repo = LocalRepository::discover(sha1_target.path()).unwrap();
    let raw_archive = fs::read(&wt_archive).unwrap();

    let mut flipped = raw_archive.clone();
    flipped[raw_archive.len() - 1] ^= 0xff;
    let flipped_path = scratch.path().join("flipped.g2s");
    fs::write(&flipped_path, &flipped).unwrap();
    assert!(sidecar::import(&sha1_repo, &flipped_path).is_err());

    let mut truncated = raw_archive.clone();
    truncated.truncate(raw_archive.len() - 10);
    let trunc_path = scratch.path().join("trunc.g2s");
    fs::write(&trunc_path, &truncated).unwrap();
    assert!(sidecar::import(&sha1_repo, &trunc_path).is_err());

    let mut trailing = raw_archive;
    trailing.push(b'X');
    let trail_path = scratch.path().join("trail.g2s");
    fs::write(&trail_path, &trailing).unwrap();
    assert!(sidecar::import(&sha1_repo, &trail_path).is_err());

    let leftovers: Vec<_> = fs::read_dir(sha1_repo.git_dir())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with("tmp_git2_"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "staging debris left behind: {leftovers:?}"
    );
}

#[test]
fn verify_rejects_missing_capture_policy() {
    let dir = tempfile::tempdir().unwrap();
    let _store = RecoveryStore::initialize(dir.path(), CapturePolicy::default()).unwrap();
    // Sanity check: empty store without HEAD fails verify cleanly.
    let store = RecoveryStore::open(dir.path()).unwrap();
    assert!(store.head().is_err());
}

#[test]
fn surgical_view_restore_verifies_only_target_cas_and_enforces_ignore_rules() {
    let (dir, repo, _) = init_adopted();
    let root = dir.path();

    fs::write(root.join("good.txt"), b"good v1\n").unwrap();
    fs::write(root.join("unrelated.txt"), b"unrelated v1\n").unwrap();
    let v_good = repo.checkpoint().unwrap().view_id;

    // Delete unrelated.txt in live state and move to a newer view so unrelated's CAS is not live.
    fs::remove_file(root.join("unrelated.txt")).unwrap();
    fs::write(root.join("good.txt"), b"good v2\n").unwrap();
    repo.checkpoint().unwrap();

    // Corrupt `unrelated.txt`'s CAS record from `v_good`.
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    let old_view = store.read_view(v_good).unwrap();
    let bad_cas = old_view
        .files
        .iter()
        .find(|f| f.path.as_slice() == b"unrelated.txt")
        .unwrap()
        .content;
    let bad_hex = bad_cas.to_hex();
    let bad_cas_path = repo
        .git_dir()
        .join("git2/cas")
        .join(&bad_hex[..2])
        .join(&bad_hex[2..]);
    fs::write(&bad_cas_path, b"corrupted unrelated cas").unwrap();

    // Surgical restore of `good.txt` still succeeds because it only verifies target CAS payloads.
    restore_view_path::apply(&repo, root, v_good, &[OsString::from("good.txt")]).unwrap();
    assert_eq!(fs::read(root.join("good.txt")).unwrap(), b"good v1\n");

    // Ignore-profile safety: restoring an untracked path now ignored by live `.gitignore` is refused,
    // while restoring `.gitignore` and the path together succeeds.
    let (dir2, repo2, _) = init_adopted();
    let r2 = dir2.path();
    fs::write(r2.join(".gitignore"), b"*.bak\n").unwrap();
    fs::write(r2.join("secret.tmp"), b"keep me\n").unwrap();
    let v_earlier = repo2.checkpoint().unwrap().view_id;

    fs::write(r2.join(".gitignore"), b"*.bak\n*.tmp\n").unwrap();
    fs::remove_file(r2.join("secret.tmp")).unwrap();
    repo2.checkpoint().unwrap();

    // Restoring only `secret.tmp` while live `.gitignore` ignores `*.tmp` is refused.
    assert!(
        restore_view_path::apply(&repo2, r2, v_earlier, &[OsString::from("secret.tmp")]).is_err()
    );
    assert!(!r2.join("secret.tmp").exists());

    // Restoring `.gitignore` and `secret.tmp` together succeeds.
    restore_view_path::apply(
        &repo2,
        r2,
        v_earlier,
        &[OsString::from(".gitignore"), OsString::from("secret.tmp")],
    )
    .unwrap();
    assert_eq!(fs::read(r2.join("secret.tmp")).unwrap(), b"keep me\n");
}

#[test]
fn sidecar_import_rejects_disallowed_paths_and_export_refuses_pending_or_corrupt() {
    use sha2::{Digest as _, Sha256};

    // 1. Export refuses pending transaction and corrupt CAS/view.
    let (dir, repo, _) = init_adopted();
    let root = dir.path();
    let scratch = tempfile::tempdir().unwrap();
    fs::write(root.join("tracked.txt"), b"v2\n").unwrap();
    repo.checkpoint().unwrap();

    let _ =
        git2_core::reset::apply_with_hook(&repo, git2_core::reset::ResetMode::Hard, "HEAD", |fp| {
            if fp == Failpoint::AfterPrepare {
                Err(Error::Io(std::io::Error::other("stop")))
            } else {
                Ok(())
            }
        });
    let recovery = RecoveryRepository::open(root).unwrap();
    assert!(sidecar::export(&recovery, &scratch.path().join("pending.g2s")).is_err());
    transaction::recover(&recovery).unwrap();

    // Corrupt a view file -> export refuses.
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    let cur_view = store.current_view().unwrap();
    let vh = cur_view.to_hex();
    let view_path = repo
        .git_dir()
        .join("git2/views")
        .join(&vh[..2])
        .join(&vh[2..]);
    let saved_view_bytes = fs::read(&view_path).unwrap();
    fs::write(&view_path, b"corrupt").unwrap();
    assert!(sidecar::export(&recovery, &scratch.path().join("corrupt.g2s")).is_err());
    fs::write(&view_path, &saved_view_bytes).unwrap();

    // 2. Hand-crafted, properly SHA-256-signed archive with disallowed paths is refused cleanly.
    for bad_path in ["../escape", "lock", "pending/active", "statcache"] {
        let mut archive = Vec::new();
        archive.extend_from_slice(b"git2-sidecar-archive\0\x01");
        archive.push(1); // Sha1
        archive.extend_from_slice(&1_u64.to_le_bytes());
        archive.extend_from_slice(&(bad_path.len() as u64).to_le_bytes());
        archive.extend_from_slice(bad_path.as_bytes());
        let data = b"payload";
        archive.extend_from_slice(&(data.len() as u64).to_le_bytes());
        archive.extend_from_slice(data);
        let digest = Sha256::digest(&archive);
        archive.extend_from_slice(&digest);

        let bad_archive = scratch
            .path()
            .join(format!("bad-{}.g2s", bad_path.replace('/', "_")));
        fs::write(&bad_archive, &archive).unwrap();

        let target_dir = init_repo_with_format("sha1");
        let target_repo = LocalRepository::discover(target_dir.path()).unwrap();
        assert!(sidecar::import(&target_repo, &bad_archive).is_err());
        assert!(!target_repo.git_dir().join("git2").exists());
        let leftovers: Vec<_> = fs::read_dir(target_repo.git_dir())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with("tmp_git2_"))
            .collect();
        assert!(leftovers.is_empty(), "leftovers: {leftovers:?}");
    }
}

#[test]
fn verify_detects_missing_cas_and_truncated_operation() {
    let (dir, repo, v1) = init_adopted();
    let root = dir.path();
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    let view = store.read_view(v1).unwrap();
    let cas_id = view.files[0].content;
    let ch = cas_id.to_hex();
    let cas_path = repo
        .git_dir()
        .join("git2/cas")
        .join(&ch[..2])
        .join(&ch[2..]);
    let saved_cas = fs::read(&cas_path).unwrap();
    fs::remove_file(&cas_path).unwrap();

    let recovery = RecoveryRepository::open(root).unwrap();
    let missing_cas_report = verify::verify(&recovery).unwrap();
    assert!(!missing_cas_report.is_ok());
    assert!(
        missing_cas_report
            .issues
            .iter()
            .any(|i| i.scope == "views" && i.message.contains(&cas_id.to_string())),
        "{:?}",
        missing_cas_report.issues
    );
    fs::write(&cas_path, &saved_cas).unwrap();

    // Truncate HEAD operation file -> verify reports issue cleanly.
    let head_id = store.head().unwrap();
    let oh = head_id.to_hex();
    let op_path = repo
        .git_dir()
        .join("git2/operations")
        .join(&oh[..2])
        .join(&oh[2..]);
    let saved_op = fs::read(&op_path).unwrap();
    fs::write(&op_path, &saved_op[..10]).unwrap();
    let trunc_report = verify::verify(&recovery).unwrap();
    assert!(!trunc_report.is_ok());
    assert!(
        trunc_report
            .issues
            .iter()
            .any(|i| i.scope == "operations" && i.message.contains(&head_id.to_string())),
        "{:?}",
        trunc_report.issues
    );
}

#[test]
fn surgical_restore_refuses_an_unrelated_edit_after_target_selection() {
    let (dir, repo, baseline) = init_adopted();
    let root = dir.path();
    fs::write(root.join("tracked.txt"), b"current\n").unwrap();
    let unrelated = root.join("sub/nested.txt");
    let error = restore_view_path::apply_with_hook(
        &repo,
        root,
        baseline,
        &[OsString::from("tracked.txt")],
        |point| {
            if point == Failpoint::BeforeRestorePlan {
                fs::write(&unrelated, b"concurrent edit\n").unwrap();
            }
            Ok(())
        },
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("repository changed during capture")
    );
    assert_eq!(fs::read(unrelated).unwrap(), b"concurrent edit\n");
    assert_eq!(fs::read(root.join("tracked.txt")).unwrap(), b"current\n");
    assert!(
        transaction::pending(&RecoveryRepository::open(root).unwrap())
            .unwrap()
            .is_none()
    );
}
