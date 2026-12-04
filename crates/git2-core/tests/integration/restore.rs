use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use git2_core::Error;
use git2_core::recovery::{ContentId, Operation, RecoveryStore};
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::restore;
use git2_core::restore_path::{self, PathRestoreOptions, PathRestoreOutcome};
use git2_core::store::ObjectStore;
use git2_core::transaction::{
    self, Failpoint, RecoveryRepository, escape_path_bytes, format_change_line,
};
use git2_core::undo;
use git2_core::{commit, stage};

fn git_cmd(path: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .args(args)
        .current_dir(path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .output()
        .unwrap()
}

fn git_bytes(path: &Path, args: &[&OsStr]) -> Output {
    Command::new("git")
        .args(args)
        .current_dir(path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .output()
        .unwrap()
}

fn git(path: &Path, args: &[&str]) -> String {
    let output = git_cmd(path, args);
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn init_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(
        dir.path(),
        &["init", "--quiet", "-b", "main", "--object-format=sha1"],
    );
    // In-process git2 commits read identity from repo config, not the env.
    git(dir.path(), &["config", "user.name", "Test User"]);
    git(
        dir.path(),
        &["config", "user.email", "test@example.invalid"],
    );
    fs::write(dir.path().join("base.txt"), b"base\n").unwrap();
    git(dir.path(), &["add", "base.txt"]);
    git(dir.path(), &["commit", "-q", "-m", "initial"]);
    dir
}

fn oplog_ids(store: &RecoveryStore) -> Vec<(ContentId, Operation)> {
    let mut out = Vec::new();
    let mut cur = Some(store.head().unwrap());
    while let Some(id) = cur {
        let op = store.read_operation(id).unwrap();
        cur = op.parent;
        out.push((id, op));
    }
    out
}

fn snapshot_worktree_state(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.file_name().is_some_and(|n| n == ".git") {
                continue;
            }
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                stack.push(path);
            } else if meta.file_type().is_symlink() {
                let target = fs::read_link(&path).unwrap();
                out.push((
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    target.as_os_str().as_bytes().to_vec(),
                ));
            } else {
                out.push((
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    fs::read(&path).unwrap(),
                ));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

#[test]
fn preview_does_not_move_heads_or_append_history() {
    let dir = init_repo();
    let repo = LocalRepository::discover(dir.path()).unwrap();
    let base_cp = repo.adopt(AdoptOptions::default()).unwrap();

    // Mutate worktree including a filename containing a newline and invalid UTF-8 bytes
    let weird_name = b"dir/bad\nname_\xff.txt";
    fs::create_dir_all(dir.path().join("dir")).unwrap();
    let weird_path = dir.path().join(OsStr::from_bytes(weird_name));
    fs::write(&weird_path, b"weird bytes\n").unwrap();
    fs::write(dir.path().join("base.txt"), b"modified\n").unwrap();

    let next_cp = repo.checkpoint().unwrap();
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    let head_before = store.head().unwrap();
    let view_before = store.current_view().unwrap();
    let ops_before = oplog_ids(&store).len();
    let disk_before = snapshot_worktree_state(dir.path());
    let index_before = fs::read(dir.path().join(".git/index")).unwrap();
    let git_head_before = fs::read(dir.path().join(".git/HEAD")).unwrap();

    let plan = restore::plan(&repo, base_cp.view_id).unwrap();
    assert_eq!(plan.before_view, next_cp.view_id);
    assert_eq!(plan.target_view, base_cp.view_id);
    assert!(!plan.changes().is_empty());

    let lines: Vec<String> = plan.changes().iter().map(format_change_line).collect();
    assert!(
        lines.iter().all(|line| !line.contains('\n')),
        "preview lines must be byte-safe single lines: {lines:#?}"
    );
    let escaped = escape_path_bytes(weird_name);
    assert!(escaped.contains("\\n") && escaped.contains("\\xff"));
    assert!(
        lines
            .iter()
            .any(|line| line.contains(&escaped) && line.starts_with("remove worktree ")),
        "expected escaped removal line in {lines:#?}"
    );

    assert_eq!(store.head().unwrap(), head_before);
    assert_eq!(store.current_view().unwrap(), view_before);
    assert_eq!(oplog_ids(&store).len(), ops_before);
    assert_eq!(snapshot_worktree_state(dir.path()), disk_before);
    assert_eq!(
        fs::read(dir.path().join(".git/index")).unwrap(),
        index_before
    );
    assert_eq!(
        fs::read(dir.path().join(".git/HEAD")).unwrap(),
        git_head_before
    );
}

#[test]
fn ignored_child_blocks_directory_replacement_without_writes() {
    let dir = init_repo();
    fs::write(dir.path().join(".gitignore"), b"*.log\n").unwrap();
    fs::write(dir.path().join("node"), b"i am a regular file\n").unwrap();
    git(dir.path(), &["add", ".gitignore", "node"]);
    git(dir.path(), &["commit", "-q", "-m", "node as file"]);

    let repo = LocalRepository::discover(dir.path()).unwrap();
    let target_cp = repo.adopt(AdoptOptions::default()).unwrap();

    // Replace `node` with a directory holding both tracked and ignored files
    git(dir.path(), &["rm", "-q", "node"]);
    fs::create_dir(dir.path().join("node")).unwrap();
    fs::write(dir.path().join("node/tracked.txt"), b"tracked inside\n").unwrap();
    fs::write(
        dir.path().join("node/secret.log"),
        b"precious ignored data\n",
    )
    .unwrap();
    git(dir.path(), &["add", "node/tracked.txt"]);
    git(dir.path(), &["commit", "-q", "-m", "node as dir"]);
    let before_cp = repo.checkpoint().unwrap();

    let err_plan = restore::plan(&repo, target_cp.view_id).unwrap_err();
    assert!(
        err_plan.to_string().contains("ignored entry") && err_plan.to_string().contains("blocks"),
        "unexpected plan error: {err_plan}"
    );

    let err_apply = restore::apply(&repo, target_cp.view_id).unwrap_err();
    assert!(err_apply.to_string().contains("ignored entry"));

    // Both ignored child and repository state must be completely untouched
    assert_eq!(
        fs::read(dir.path().join("node/secret.log")).unwrap(),
        b"precious ignored data\n"
    );
    assert_eq!(
        fs::read(dir.path().join("node/tracked.txt")).unwrap(),
        b"tracked inside\n"
    );
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    assert_eq!(store.head().unwrap(), before_cp.operation_id);
    assert!(!store.has_pending().unwrap());
}

#[test]
fn uses_both_ignore_profiles_when_gitignore_changes() {
    let dir = init_repo();
    fs::write(dir.path().join(".gitignore"), b"*.tmp\n").unwrap();
    fs::write(dir.path().join("note.txt"), b"visible note\n").unwrap();
    git(dir.path(), &["add", ".gitignore", "note.txt"]);
    git(dir.path(), &["commit", "-q", "-m", "v1"]);

    let repo = LocalRepository::discover(dir.path()).unwrap();
    let v1_cp = repo.adopt(AdoptOptions::default()).unwrap();

    // v2 drops `*.tmp` rule and does NOT capture any `.tmp` files
    fs::write(dir.path().join(".gitignore"), b"").unwrap();
    git(dir.path(), &["add", ".gitignore"]);
    git(dir.path(), &["commit", "-q", "-m", "v2"]);
    let v2_empty_cp = repo.checkpoint().unwrap();

    // v3 adds an untracked non-ignored `target-only.tmp` while in v2's ignore profile
    fs::write(
        dir.path().join("target-only.tmp"),
        b"kept across ignore rule change\n",
    )
    .unwrap();
    repo.checkpoint().unwrap();

    // Case A: restoring to v1 where `target-only.tmp` becomes ignored must keep it without removal
    restore::apply(&repo, v1_cp.view_id).unwrap();
    assert_eq!(
        fs::read(dir.path().join("target-only.tmp")).unwrap(),
        b"kept across ignore rule change\n"
    );
    assert_eq!(fs::read(dir.path().join(".gitignore")).unwrap(), b"*.tmp\n");

    // Case B: restoring to v2 (which does NOT contain `target-only.tmp` and does NOT ignore it)
    // while `target-only.tmp` is currently ignored MUST refuse without writes
    let err = restore::apply(&repo, v2_empty_cp.view_id).unwrap_err();
    assert!(
        err.to_string().contains("non-ignored untracked"),
        "expected ambiguous reclassification error, got: {err}"
    );
    assert_eq!(fs::read(dir.path().join(".gitignore")).unwrap(), b"*.tmp\n");
    assert_eq!(
        fs::read(dir.path().join("target-only.tmp")).unwrap(),
        b"kept across ignore rule change\n"
    );
}

/// A committed `.gitignore` with one populated and one empty ignored directory. Neither is part
/// of any recovery view, so every worktree planner must leave both untouched.
fn init_ignored_dirs_repo(root: &Path) {
    git(
        root,
        &["init", "--quiet", "-b", "main", "--object-format=sha1"],
    );
    // In-process git2 commits read identity from repo config, not the env.
    git(root, &["config", "user.name", "Test User"]);
    git(root, &["config", "user.email", "test@example.invalid"]);
    fs::write(root.join("base.txt"), b"base\n").unwrap();
    fs::write(root.join(".gitignore"), b"ignored/\nempty-ignored/\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "initial"]);
    fs::create_dir_all(root.join("ignored/inner")).unwrap();
    fs::write(root.join("ignored/secret.txt"), b"precious\n").unwrap();
    fs::create_dir(root.join("empty-ignored")).unwrap();
}

fn assert_ignored_dirs_intact(root: &Path) {
    assert_eq!(
        fs::read(root.join("ignored/secret.txt")).unwrap(),
        b"precious\n"
    );
    assert!(root.join("ignored/inner").is_dir());
    assert!(root.join("empty-ignored").is_dir());
}

#[test]
fn restore_to_same_view_keeps_populated_and_empty_ignored_dirs() {
    let dir = tempfile::tempdir().unwrap();
    init_ignored_dirs_repo(dir.path());
    let repo = LocalRepository::discover(dir.path()).unwrap();
    let adoption = repo.adopt(AdoptOptions::default()).unwrap();
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    let current = store.current_view().unwrap();

    let plan = restore::plan(&repo, current).unwrap();
    assert!(
        plan.changes().is_empty(),
        "a no-op restore must not plan work: {:?}",
        plan.changes()
    );

    restore::apply(&repo, current).unwrap();
    assert_ignored_dirs_intact(dir.path());
    let recovery = RecoveryRepository::open(dir.path()).unwrap();
    assert!(
        transaction::pending(&recovery).unwrap().is_none(),
        "restore left a wedged pending transaction"
    );
    assert_eq!(
        store.read_operation(store.head().unwrap()).unwrap().parent,
        Some(adoption.operation_id)
    );
}

#[test]
fn undo_after_commit_keeps_populated_and_empty_ignored_dirs() {
    let dir = tempfile::tempdir().unwrap();
    init_ignored_dirs_repo(dir.path());
    let head_before = git(dir.path(), &["rev-parse", "HEAD"]).trim().to_owned();
    let repo = LocalRepository::discover(dir.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    fs::write(dir.path().join("base.txt"), b"changed\n").unwrap();
    stage::apply(&repo, dir.path(), true, &[]).unwrap();
    commit::apply(&repo, "second").unwrap();
    assert_ne!(git(dir.path(), &["rev-parse", "HEAD"]).trim(), head_before);

    undo::apply(&repo).unwrap();
    // The pre-commit view already contains the staged "changed" content.
    assert_eq!(fs::read(dir.path().join("base.txt")).unwrap(), b"changed\n");
    assert_eq!(
        git(dir.path(), &["rev-parse", "HEAD"]).trim(),
        head_before,
        "undo must restore the pre-commit HEAD"
    );
    assert_ignored_dirs_intact(dir.path());
    let recovery = RecoveryRepository::open(dir.path()).unwrap();
    assert!(transaction::pending(&recovery).unwrap().is_none());
}

#[test]
fn restore_with_ignored_dirs_recovers_across_failpoints() {
    for failpoint in [
        Failpoint::AfterPrepare,
        Failpoint::BeforeAction(0),
        Failpoint::AfterAction(0),
        Failpoint::BeforeFinalize,
    ] {
        let dir = tempfile::tempdir().unwrap();
        init_ignored_dirs_repo(dir.path());
        let repo = LocalRepository::discover(dir.path()).unwrap();
        let adoption = repo.adopt(AdoptOptions::default()).unwrap();
        fs::write(dir.path().join("base.txt"), b"dirty\n").unwrap();

        let err = restore::apply_with_hook(&repo, adoption.view_id, |seen| {
            if seen == failpoint {
                Err(Error::Io(std::io::Error::other("injected failure")))
            } else {
                Ok(())
            }
        })
        .unwrap_err();
        assert!(
            err.to_string().contains("injected failure"),
            "failpoint {failpoint:?}: {err}"
        );

        let recovery = RecoveryRepository::open(dir.path()).unwrap();
        if transaction::pending(&recovery).unwrap().is_some() {
            transaction::recover(&recovery).unwrap();
        }
        assert!(
            transaction::pending(&recovery).unwrap().is_none(),
            "failpoint {failpoint:?} left a wedged transaction"
        );
        assert_ignored_dirs_intact(dir.path());
        git(dir.path(), &["fsck", "--full", "--strict"]);
    }
}

#[test]
fn reclassifies_ignored_tracked_path_only_without_worktree_write() {
    let dir = init_repo();
    fs::write(dir.path().join(".gitignore"), b"secret.cfg\n").unwrap();
    fs::write(dir.path().join("secret.cfg"), b"same-content\n").unwrap();
    git(dir.path(), &["add", ".gitignore"]);
    git(dir.path(), &["add", "-f", "secret.cfg"]);
    git(
        dir.path(),
        &["commit", "-q", "-m", "force tracked ignored file"],
    );

    let repo = LocalRepository::discover(dir.path()).unwrap();
    let tracked_view = repo.adopt(AdoptOptions::default()).unwrap();

    // Untrack `secret.cfg` via rm --cached; file stays on disk as ignored
    git(dir.path(), &["rm", "--cached", "-q", "secret.cfg"]);
    git(dir.path(), &["commit", "-q", "-m", "untrack secret.cfg"]);

    // Case 1: identical on-disk ignored file matches target tracked entry -> allowed with no worktree write
    let plan_same = restore::plan(&repo, tracked_view.view_id).unwrap();
    assert!(
        !plan_same
            .changes()
            .iter()
            .any(|c| c.path.as_slice() == b"secret.cfg"),
        "identical reclassified file should not rewrite worktree: {:?}",
        plan_same.changes()
    );
    let op1 = restore::apply(&repo, tracked_view.view_id).unwrap();
    assert_eq!(
        fs::read(dir.path().join("secret.cfg")).unwrap(),
        b"same-content\n"
    );

    // Case 2: move to untracked commit, edit ignored file, try restoring back -> MUST refuse without overwriting
    git(dir.path(), &["rm", "--cached", "-q", "secret.cfg"]);
    git(dir.path(), &["commit", "-q", "-m", "untrack again"]);
    let untracked_cp = repo.checkpoint().unwrap();
    fs::write(dir.path().join("secret.cfg"), b"user modified ignored\n").unwrap();

    let err = restore::apply(&repo, tracked_view.view_id).unwrap_err();
    assert!(
        err.to_string().contains("conflicts with target path"),
        "expected refusal on differing ignored file, got: {err}"
    );
    assert_eq!(
        fs::read(dir.path().join("secret.cfg")).unwrap(),
        b"user modified ignored\n"
    );

    // Case 3: force-tracked -> ignored (target does not track it; current index does) keeps disk bytes
    fs::write(dir.path().join("secret.cfg"), b"from tracked state\n").unwrap();
    git(dir.path(), &["add", "-f", "secret.cfg"]);
    git(dir.path(), &["commit", "-q", "-m", "track again"]);
    let plan_to_untracked = restore::plan(&repo, untracked_cp.view_id).unwrap();
    assert!(
        !plan_to_untracked
            .changes()
            .iter()
            .any(|c| c.path.as_slice() == b"secret.cfg"),
        "reclassified tracked->ignored file should not remove disk copy: {:?}",
        plan_to_untracked.changes()
    );
    let op3 = restore::apply(&repo, untracked_cp.view_id).unwrap();
    assert_ne!(op1, op3);
    assert_eq!(
        fs::read(dir.path().join("secret.cfg")).unwrap(),
        b"from tracked state\n"
    );
}

#[test]
fn corrupt_or_missing_target_content_refuses_before_writes() {
    let dir = init_repo();
    let repo = LocalRepository::discover(dir.path()).unwrap();
    let v1 = repo.adopt(AdoptOptions::default()).unwrap();

    fs::write(dir.path().join("base.txt"), b"changed\n").unwrap();
    git(dir.path(), &["add", "base.txt"]);
    git(dir.path(), &["commit", "-q", "-m", "v2"]);
    let v2 = repo.checkpoint().unwrap();

    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    let v1_view = store.read_view(v1.view_id).unwrap();
    let base_record = v1_view
        .files
        .iter()
        .find(|f| f.path.as_slice() == b"base.txt")
        .unwrap();

    // Corrupt a CAS payload needed ONLY by v1
    let hex = base_record.content.to_hex();
    let cas_path = dir
        .path()
        .join(".git/git2/cas")
        .join(&hex[..2])
        .join(&hex[2..]);
    let mut perms = fs::metadata(&cas_path).unwrap().permissions();
    perms.set_mode(0o600);
    fs::set_permissions(&cas_path, perms).unwrap();
    fs::write(&cas_path, b"not valid zlib").unwrap();

    assert!(restore::plan(&repo, v1.view_id).is_err());
    assert!(restore::apply(&repo, v1.view_id).is_err());
    assert_eq!(fs::read(dir.path().join("base.txt")).unwrap(), b"changed\n");
    assert_eq!(store.head().unwrap(), v2.operation_id);
    assert!(!store.has_pending().unwrap());
}

fn setup_rich_fixture(root: &Path) {
    fs::write(root.join(".gitignore"), b"*.ignored\n").unwrap();
    fs::write(root.join("keep.ignored"), b"untouched ignored bytes\n").unwrap();
    fs::write(root.join("reg.bin"), b"regular\x00bytes\n").unwrap();

    let exec_path = root.join("script.sh");
    fs::write(&exec_path, b"#!/bin/sh\necho hi\n").unwrap();
    let mut perms = fs::metadata(&exec_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&exec_path, perms).unwrap();

    symlink("reg.bin", root.join("link.sym")).unwrap();

    let non_utf8_name = OsStr::from_bytes(b"raw_\xfe\x80_path");
    fs::write(root.join(non_utf8_name), b"non-utf8 content\n").unwrap();

    git(
        root,
        &["add", ".gitignore", "reg.bin", "script.sh", "link.sym"],
    );
    git_bytes(root, &[OsStr::new("add"), non_utf8_name]);
    git(root, &["commit", "-q", "-m", "rich state"]);
}

fn orphan_and_prune(root: &Path) {
    git(root, &["checkout", "--orphan", "wipe"]);
    git(root, &["rm", "-rfq", "."]);
    fs::write(root.join("clean.txt"), b"only clean\n").unwrap();
    git(root, &["add", "clean.txt"]);
    git(root, &["commit", "-q", "-m", "orphan wipe"]);
    git(root, &["branch", "-D", "main"]);
    git(root, &["branch", "-D", "shadow"]);
    let _ = fs::remove_file(root.join(".git/packed-refs"));
    git(root, &["reflog", "expire", "--expire=now", "--all"]);
    git(root, &["gc", "--prune=now", "--quiet"]);
}

#[test]
fn restore_round_trips_supported_bytes_after_prune() {
    let dir = init_repo();
    setup_rich_fixture(dir.path());
    let exec_path = dir.path().join("script.sh");
    let non_utf8_name = OsStr::from_bytes(b"raw_\xfe\x80_path");

    // Create a branch ref packed and ALSO shadowed by a loose ref
    git(dir.path(), &["checkout", "-q", "-b", "shadow"]);
    git(dir.path(), &["pack-refs", "--all"]);
    let packed_oid = git(dir.path(), &["rev-parse", "main"]).trim().to_owned();
    // Move loose `shadow` forward after packing so packed and loose differ
    fs::write(dir.path().join("extra.txt"), b"advance shadow\n").unwrap();
    git(dir.path(), &["add", "extra.txt"]);
    git(dir.path(), &["commit", "-q", "-m", "shadow target"]);
    let target_head_oid = git(dir.path(), &["rev-parse", "HEAD"]).trim().to_owned();

    // Add staged-only blob (never committed!) and untracked file AFTER branch setup
    fs::write(dir.path().join("staged_only.txt"), b"staged content v1\n").unwrap();
    git(dir.path(), &["add", "staged_only.txt"]);
    let staged_oid_hex = git(dir.path(), &["rev-parse", ":staged_only.txt"])
        .trim()
        .to_owned();
    // Overwrite worktree copy while leaving index at `staged content v1\n`
    fs::write(dir.path().join("staged_only.txt"), b"worktree edited v2\n").unwrap();
    fs::write(dir.path().join("untracked.txt"), b"untracked bytes\n").unwrap();

    let repo = LocalRepository::discover(dir.path()).unwrap();
    let rich_cp = repo.adopt(AdoptOptions::default()).unwrap();
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    let rich_view = store.read_view(rich_cp.view_id).unwrap();
    let rich_index_bytes = fs::read(dir.path().join(".git/index")).unwrap();
    let rich_head_bytes = fs::read(dir.path().join(".git/HEAD")).unwrap();
    let rich_packed_refs = fs::read(dir.path().join(".git/packed-refs")).unwrap();

    // Move to a totally unrelated orphan commit and prune EVERYTHING reachable only from rich_view
    orphan_and_prune(dir.path());

    // Verify staged-only blob AND target commit are GONE from ordinary `.git/objects/`
    let objects = ObjectStore::open(repo.git_dir()).unwrap();
    let staged_oid = staged_oid_hex.parse().unwrap();
    let target_commit_oid = target_head_oid.parse().unwrap();
    let packed_commit_oid = packed_oid.parse().unwrap();
    assert!(
        objects.read(staged_oid).is_err(),
        "staged-only blob must be pruned"
    );
    assert!(
        objects.read(target_commit_oid).is_err(),
        "shadow commit must be pruned"
    );
    assert!(
        objects.read(packed_commit_oid).is_err(),
        "packed ref target commit must be pruned"
    );

    // Restore back to `rich_cp.view_id`
    let restore_op = restore::apply(&repo, rich_cp.view_id).unwrap();
    let applied_op = store.read_operation(restore_op).unwrap();
    assert_eq!(applied_op.after, rich_cp.view_id);

    // Every byte, kind, staged blob, packed/loose ref, non-UTF8 path, symlink, and ignored file matches
    assert_eq!(
        fs::read(dir.path().join(".git/HEAD")).unwrap(),
        rich_head_bytes
    );
    assert_eq!(
        fs::read(dir.path().join(".git/index")).unwrap(),
        rich_index_bytes
    );
    assert_eq!(
        fs::read(dir.path().join(".git/packed-refs")).unwrap(),
        rich_packed_refs
    );
    assert_eq!(
        fs::read(dir.path().join("reg.bin")).unwrap(),
        b"regular\x00bytes\n"
    );
    assert_eq!(
        fs::symlink_metadata(&exec_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0o111
    );
    assert_eq!(
        fs::read_link(dir.path().join("link.sym")).unwrap(),
        Path::new("reg.bin")
    );
    assert_eq!(
        fs::read(dir.path().join(non_utf8_name)).unwrap(),
        b"non-utf8 content\n"
    );
    assert_eq!(
        fs::read(dir.path().join("staged_only.txt")).unwrap(),
        b"worktree edited v2\n"
    );
    assert_eq!(
        fs::read(dir.path().join("untracked.txt")).unwrap(),
        b"untracked bytes\n"
    );
    assert_eq!(
        fs::read(dir.path().join("keep.ignored")).unwrap(),
        b"untouched ignored bytes\n"
    );
    assert!(!dir.path().join("clean.txt").exists());
    assert_eq!(
        objects.read(staged_oid).unwrap().data,
        b"staged content v1\n"
    );
    assert_eq!(store.current_view().unwrap(), rich_cp.view_id);
    assert_eq!(rich_view.head.as_slice(), rich_head_bytes.as_slice());

    git(dir.path(), &["fsck", "--full"]);
}

#[test]
fn restore_swaps_file_and_directory_and_df_refs() {
    let dir = init_repo();
    fs::write(dir.path().join("swap"), b"swap as file\n").unwrap();
    git(dir.path(), &["add", "swap"]);
    git(dir.path(), &["commit", "-q", "-m", "file swap"]);
    git(dir.path(), &["branch", "topic"]);

    let repo = LocalRepository::discover(dir.path()).unwrap();
    let v_file = repo.adopt(AdoptOptions::default()).unwrap();

    git(dir.path(), &["rm", "-q", "swap"]);
    fs::create_dir(dir.path().join("swap")).unwrap();
    fs::write(dir.path().join("swap/nested.txt"), b"nested child\n").unwrap();
    git(dir.path(), &["add", "swap/nested.txt"]);
    git(dir.path(), &["commit", "-q", "-m", "dir swap"]);
    git(dir.path(), &["branch", "-D", "topic"]);
    git(dir.path(), &["branch", "topic/sub"]);
    let v_dir = repo.checkpoint().unwrap();

    // Dir -> File + `topic/sub` -> `topic`
    restore::apply(&repo, v_file.view_id).unwrap();
    assert!(
        fs::symlink_metadata(dir.path().join("swap"))
            .unwrap()
            .is_file()
    );
    assert_eq!(
        fs::read(dir.path().join("swap")).unwrap(),
        b"swap as file\n"
    );
    assert!(dir.path().join(".git/refs/heads/topic").is_file());
    assert!(!dir.path().join(".git/refs/heads/topic/sub").exists());
    git(dir.path(), &["fsck", "--full"]);

    // File -> Dir + `topic` -> `topic/sub`
    restore::apply(&repo, v_dir.view_id).unwrap();
    assert!(
        fs::symlink_metadata(dir.path().join("swap"))
            .unwrap()
            .is_dir()
    );
    assert_eq!(
        fs::read(dir.path().join("swap/nested.txt")).unwrap(),
        b"nested child\n"
    );
    assert!(dir.path().join(".git/refs/heads/topic/sub").is_file());
    git(dir.path(), &["fsck", "--full"]);

    // Verify recovery handles no pending left behind
    let rec = transaction::RecoveryRepository::open(dir.path()).unwrap();
    assert!(transaction::pending(&rec).unwrap().is_none());
}

// ---- Path-scoped `git2 restore` (Milestone 12) ----

fn git_output(path: &Path, args: &[&str]) -> Vec<u8> {
    let output = git_cmd(path, args);
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn durable_state(path: &Path) -> (Vec<u8>, Vec<u8>) {
    // First status refreshes stat-cache data after a worktree rewrite; compare the settled view.
    let _ = git_cmd(path, &["status", "--porcelain=v1", "-z"]);
    (
        git_output(path, &["status", "--porcelain=v1", "-z"]),
        git_output(path, &["ls-files", "--stage", "-z"]),
    )
}

fn init_twin() -> (tempfile::TempDir, tempfile::TempDir) {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    for dir in [first.path(), second.path()] {
        git(
            dir,
            &["init", "--quiet", "-b", "main", "--object-format=sha1"],
        );
        // In-process git2 commits read identity from repo config, not the env.
        git(dir, &["config", "user.name", "Test User"]);
        git(dir, &["config", "user.email", "test@example.invalid"]);
        fs::create_dir_all(dir.join("dir/sub")).unwrap();
        fs::write(dir.join("base.txt"), b"base\n").unwrap();
        fs::write(dir.join("dir/a.txt"), b"a\n").unwrap();
        fs::write(dir.join("dir/sub/b.txt"), b"b\n").unwrap();
        git(dir, &["add", "base.txt", "dir"]);
        git(dir, &["commit", "-q", "-m", "initial"]);
    }
    (first, second)
}

fn path_options(staged: bool, worktree: bool, source: Option<&str>) -> PathRestoreOptions {
    PathRestoreOptions {
        staged,
        worktree,
        source: source.map(ToOwned::to_owned),
        source_only: false,
    }
}

fn apply_paths(
    dir: &Path,
    repo: &LocalRepository,
    paths: &[OsString],
    staged: bool,
    worktree: bool,
    source: Option<&str>,
) -> git2_core::Result<PathRestoreOutcome> {
    restore_path::apply(repo, dir, &path_options(staged, worktree, source), paths)
}

fn str_paths(paths: &[&str]) -> Vec<OsString> {
    paths.iter().map(OsString::from).collect()
}

#[test]
fn path_restore_worktree_from_index_matches_git() {
    let (git2_dir, oracle_dir) = init_twin();
    let repo = LocalRepository::discover(git2_dir.path()).unwrap();
    let adoption = repo.adopt(AdoptOptions::default()).unwrap();
    assert_eq!(adoption.view_id, store_view(&repo));

    for dir in [git2_dir.path(), oracle_dir.path()] {
        fs::write(dir.join("base.txt"), b"dirty base\n").unwrap();
        fs::remove_file(dir.join("dir/sub/b.txt")).unwrap();
    }
    let before = durable_state(git2_dir.path());

    let plan = restore_path::plan(
        &repo,
        git2_dir.path(),
        &path_options(false, true, None),
        &str_paths(&["base.txt", "dir/sub/b.txt"]),
    )
    .unwrap();
    assert!(!plan.changes().is_empty());
    assert_eq!(durable_state(git2_dir.path()), before);
    assert_eq!(
        fs::read(git2_dir.path().join("base.txt")).unwrap(),
        b"dirty base\n"
    );

    apply_paths(
        git2_dir.path(),
        &repo,
        &str_paths(&["base.txt", "dir/sub/b.txt"]),
        false,
        true,
        None,
    )
    .unwrap();
    git(
        oracle_dir.path(),
        &["restore", "--", "base.txt", "dir/sub/b.txt"],
    );

    assert_eq!(
        durable_state(git2_dir.path()),
        durable_state(oracle_dir.path())
    );
    assert_eq!(
        fs::read(git2_dir.path().join("base.txt")).unwrap(),
        fs::read(oracle_dir.path().join("base.txt")).unwrap()
    );
    assert_eq!(
        fs::read(git2_dir.path().join("dir/sub/b.txt")).unwrap(),
        b"b\n"
    );
    git(git2_dir.path(), &["fsck", "--full", "--strict"]);
}

fn store_view(repo: &LocalRepository) -> ContentId {
    RecoveryStore::open(repo.git_dir())
        .unwrap()
        .current_view()
        .unwrap()
}

#[test]
fn path_restore_staged_and_both_modes_match_git() {
    let (git2_dir, oracle_dir) = init_twin();
    let repo = LocalRepository::discover(git2_dir.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    for dir in [git2_dir.path(), oracle_dir.path()] {
        fs::write(dir.join("base.txt"), b"staged change\n").unwrap();
        git(dir, &["add", "base.txt"]);
    }

    apply_paths(
        git2_dir.path(),
        &repo,
        &str_paths(&["base.txt"]),
        true,
        false,
        None,
    )
    .unwrap();
    git(
        oracle_dir.path(),
        &["restore", "--staged", "--", "base.txt"],
    );
    assert_eq!(
        durable_state(git2_dir.path()),
        durable_state(oracle_dir.path())
    );
    assert_eq!(
        fs::read(git2_dir.path().join("base.txt")).unwrap(),
        b"staged change\n"
    );

    // Both modes: index and worktree return to HEAD while an extra unstaged edit is discarded.
    for dir in [git2_dir.path(), oracle_dir.path()] {
        fs::write(dir.join("base.txt"), b"staged again\n").unwrap();
        git(dir, &["add", "base.txt"]);
        fs::write(dir.join("base.txt"), b"unstaged again\n").unwrap();
    }
    apply_paths(
        git2_dir.path(),
        &repo,
        &str_paths(&["base.txt"]),
        true,
        true,
        None,
    )
    .unwrap();
    git(
        oracle_dir.path(),
        &["restore", "--staged", "--worktree", "--", "base.txt"],
    );
    assert_eq!(
        durable_state(git2_dir.path()),
        durable_state(oracle_dir.path())
    );
    assert_eq!(
        fs::read(git2_dir.path().join("base.txt")).unwrap(),
        b"base\n"
    );
    git(git2_dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn path_restore_source_absent_file_directory_and_dash_paths_match_git() {
    let (git2_dir, oracle_dir) = init_twin();
    let repo = LocalRepository::discover(git2_dir.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    for dir in [git2_dir.path(), oracle_dir.path()] {
        fs::write(dir.join("gone.txt"), b"only in first commit\n").unwrap();
        fs::write(dir.join("-dash.txt"), b"dash\n").unwrap();
        git(dir, &["add", "--", "gone.txt", "-dash.txt"]);
        git(dir, &["commit", "-q", "-m", "extra files"]);
        git(dir, &["rm", "-q", "gone.txt"]);
        git(dir, &["commit", "-q", "-m", "remove gone"]);
        git(dir, &["branch", "with-gone", "HEAD~1"]);
        git(dir, &["checkout", "-q", "--detach", "HEAD~1"]);
        fs::write(dir.join("dir/a.txt"), b"dirty a\n").unwrap();
        fs::write(dir.join("dir/sub/b.txt"), b"dirty b\n").unwrap();
        fs::write(dir.join("-dash.txt"), b"dirty dash\n").unwrap();
    }

    let paths = str_paths(&["gone.txt", "dir", "-dash.txt"]);
    let source = Some("with-gone");
    apply_paths(git2_dir.path(), &repo, &paths, true, true, source).unwrap();
    git(
        oracle_dir.path(),
        &[
            "restore",
            "--staged",
            "--worktree",
            "--source=with-gone",
            "--",
            "gone.txt",
            "dir",
            "-dash.txt",
        ],
    );

    // `with-gone` contains gone.txt, so this source restores it in both repos. To exercise an
    // absent source path, restore from `main` (which lacks gone.txt) afterwards.
    assert_eq!(
        durable_state(git2_dir.path()),
        durable_state(oracle_dir.path())
    );
    assert_eq!(
        fs::read(git2_dir.path().join("gone.txt")).unwrap(),
        b"only in first commit\n"
    );

    apply_paths(
        git2_dir.path(),
        &repo,
        &str_paths(&["gone.txt"]),
        true,
        true,
        Some("main"),
    )
    .unwrap();
    git(
        oracle_dir.path(),
        &[
            "restore",
            "--staged",
            "--worktree",
            "--source=main",
            "--",
            "gone.txt",
        ],
    );
    assert_eq!(
        durable_state(git2_dir.path()),
        durable_state(oracle_dir.path())
    );
    assert!(!git2_dir.path().join("gone.txt").exists());
    assert_eq!(fs::read(git2_dir.path().join("dir/a.txt")).unwrap(), b"a\n");
    assert_eq!(
        fs::read(git2_dir.path().join("-dash.txt")).unwrap(),
        b"dash\n"
    );
    git(git2_dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn path_restore_modes_autocrlf_and_non_utf8_match_git() {
    let (git2_dir, oracle_dir) = init_twin();
    let non_utf8 = OsStr::from_bytes(b"raw_\xfe\x80.txt");
    for dir in [git2_dir.path(), oracle_dir.path()] {
        git(dir, &["config", "core.autocrlf", "true"]);
        fs::write(dir.join("dos.txt"), b"line1\r\nline2\r\n").unwrap();
        fs::write(dir.join("script.sh"), b"#!/bin/sh\necho hi\n").unwrap();
        let mut perms = fs::metadata(dir.join("script.sh")).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(dir.join("script.sh"), perms).unwrap();
        symlink("base.txt", dir.join("link.txt")).unwrap();
        fs::write(dir.join(non_utf8), b"non-utf8 bytes\n").unwrap();
        git(dir, &["add", "dos.txt", "script.sh", "link.txt"]);
        let status = Command::new("git")
            .args([OsStr::new("add"), non_utf8])
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "git2 test")
            .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
            .env("GIT_COMMITTER_NAME", "git2 test")
            .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
            .status()
            .unwrap();
        assert!(status.success());
        git(dir, &["commit", "-q", "-m", "modes"]);
        fs::write(dir.join("dos.txt"), b"line1\nline2\n").unwrap();
        fs::write(dir.join("script.sh"), b"#!/bin/sh\necho changed\n").unwrap();
        fs::remove_file(dir.join("link.txt")).unwrap();
        symlink("base.txt", dir.join("link.txt")).unwrap();
        fs::write(dir.join(non_utf8), b"dirty non-utf8\n").unwrap();
    }
    let repo = LocalRepository::discover(git2_dir.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    let paths = vec![
        OsString::from("dos.txt"),
        OsString::from("script.sh"),
        OsString::from("link.txt"),
        OsString::from(non_utf8),
    ];
    apply_paths(git2_dir.path(), &repo, &paths, false, true, None).unwrap();
    let git_args: Vec<&OsStr> = vec![
        OsStr::new("restore"),
        OsStr::new("--"),
        OsStr::new("dos.txt"),
        OsStr::new("script.sh"),
        OsStr::new("link.txt"),
        non_utf8,
    ];
    let out = git_bytes_raw(oracle_dir.path(), &git_args);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    assert_eq!(
        durable_state(git2_dir.path()),
        durable_state(oracle_dir.path())
    );
    assert_eq!(
        snapshot_worktree_state(git2_dir.path()),
        snapshot_worktree_state(oracle_dir.path())
    );
    assert_eq!(
        fs::read(git2_dir.path().join("dos.txt")).unwrap(),
        b"line1\r\nline2\r\n"
    );
    assert_eq!(
        fs::symlink_metadata(git2_dir.path().join("script.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0o111
    );
    assert_eq!(
        fs::read_link(git2_dir.path().join("link.txt")).unwrap(),
        Path::new("base.txt")
    );
    git(git2_dir.path(), &["fsck", "--full", "--strict"]);
}

fn git_bytes_raw(path: &Path, args: &[&OsStr]) -> Output {
    Command::new("git")
        .args(args)
        .current_dir(path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .output()
        .unwrap()
}

#[test]
fn path_restore_refuses_unmatched_pathspec_without_writes() {
    let dir = init_repo();
    let repo = LocalRepository::discover(dir.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    fs::write(dir.path().join("base.txt"), b"dirty\n").unwrap();
    let before = durable_state(dir.path());
    let index_before = fs::read(dir.path().join(".git/index")).unwrap();

    let err = apply_paths(
        dir.path(),
        &repo,
        &str_paths(&["no/such/path"]),
        false,
        true,
        None,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("did not match"),
        "unexpected error: {err}"
    );
    assert_eq!(durable_state(dir.path()), before);
    assert_eq!(
        fs::read(dir.path().join(".git/index")).unwrap(),
        index_before
    );
    assert_eq!(fs::read(dir.path().join("base.txt")).unwrap(), b"dirty\n");
    assert!(
        !RecoveryStore::open(repo.git_dir())
            .unwrap()
            .has_pending()
            .unwrap()
    );
}

#[test]
fn path_restore_refuses_unmerged_entry_without_writes() {
    let dir = init_repo();
    git(dir.path(), &["checkout", "-q", "-b", "other"]);
    fs::write(dir.path().join("base.txt"), b"other\n").unwrap();
    git(dir.path(), &["commit", "-q", "-am", "other edit"]);
    git(dir.path(), &["checkout", "-q", "main"]);
    fs::write(dir.path().join("base.txt"), b"main\n").unwrap();
    git(dir.path(), &["commit", "-q", "-am", "main edit"]);
    let repo = LocalRepository::discover(dir.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let _ = git_cmd(dir.path(), &["merge", "other"]);
    let dirty = fs::read(dir.path().join("base.txt")).unwrap();

    let err = apply_paths(
        dir.path(),
        &repo,
        &str_paths(&["base.txt"]),
        false,
        true,
        None,
    )
    .unwrap_err();
    let text = err.to_string().to_lowercase();
    assert!(
        text.contains("conflict") || text.contains("unmerged"),
        "unexpected error: {err}"
    );
    assert_eq!(fs::read(dir.path().join("base.txt")).unwrap(), dirty);
    assert!(
        !RecoveryStore::open(repo.git_dir())
            .unwrap()
            .has_pending()
            .unwrap()
    );
}

#[test]
fn path_restore_refuses_pending_transaction() {
    let dir = init_repo();
    let repo = LocalRepository::discover(dir.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    fs::write(dir.path().join("base.txt"), b"dirty\n").unwrap();

    let crashed = restore_path::apply_with_hook(
        &repo,
        dir.path(),
        &path_options(false, true, None),
        &str_paths(&["base.txt"]),
        |fp| {
            if fp == Failpoint::AfterPrepare {
                Err(Error::UnsupportedRepository("injected stop".to_owned()))
            } else {
                Ok(())
            }
        },
    );
    assert!(crashed.is_err());
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    assert!(store.has_pending().unwrap());

    let err = apply_paths(
        dir.path(),
        &repo,
        &str_paths(&["base.txt"]),
        false,
        true,
        None,
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("pending transaction"),
        "unexpected error: {err}"
    );
    let recovery = transaction::RecoveryRepository::open(dir.path()).unwrap();
    transaction::rollback(&recovery).unwrap();
    assert_eq!(fs::read(dir.path().join("base.txt")).unwrap(), b"dirty\n");
    assert!(
        !RecoveryStore::open(repo.git_dir())
            .unwrap()
            .has_pending()
            .unwrap()
    );
}

#[test]
fn path_restore_failpoints_recover_or_roll_back() {
    let failpoints = [
        Failpoint::AfterPrepare,
        Failpoint::BeforeAction(0),
        Failpoint::AfterAction(0),
        Failpoint::BeforeFinalize,
        Failpoint::AfterOperationWrite,
        Failpoint::AfterHeadSelection,
        Failpoint::BeforePendingCleanup,
    ];
    for failpoint in failpoints {
        let dir = init_repo();
        let repo = LocalRepository::discover(dir.path()).unwrap();
        repo.adopt(AdoptOptions::default()).unwrap();
        fs::write(dir.path().join("base.txt"), b"dirty before restore\n").unwrap();
        let err = restore_path::apply_with_hook(
            &repo,
            dir.path(),
            &path_options(false, true, None),
            &str_paths(&["base.txt"]),
            |fp| {
                if fp == failpoint {
                    Err(Error::UnsupportedRepository("injected stop".to_owned()))
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("injected stop"));
        let store = RecoveryStore::open(repo.git_dir()).unwrap();
        assert!(store.has_pending().unwrap(), "failpoint {failpoint:?}");

        let recovery = transaction::RecoveryRepository::open(dir.path()).unwrap();
        transaction::recover(&recovery).unwrap();
        assert!(
            !RecoveryStore::open(repo.git_dir())
                .unwrap()
                .has_pending()
                .unwrap(),
            "failpoint {failpoint:?} left pending state"
        );
        let expected = if failpoint == Failpoint::AfterPrepare {
            b"dirty before restore\n".as_slice()
        } else {
            b"base\n".as_slice()
        };
        assert_eq!(fs::read(dir.path().join("base.txt")).unwrap(), expected);
        git(dir.path(), &["fsck", "--full", "--strict"]);
    }
}

#[test]
fn path_restore_undo_restores_exact_dirty_pre_state() {
    let dir = init_repo();
    let repo = LocalRepository::discover(dir.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    fs::write(dir.path().join("base.txt"), b"precious dirty bytes\n").unwrap();
    let dirty = fs::read(dir.path().join("base.txt")).unwrap();
    let index_before = fs::read(dir.path().join(".git/index")).unwrap();
    let status_before = durable_state(dir.path());

    let outcome = apply_paths(
        dir.path(),
        &repo,
        &str_paths(&["base.txt"]),
        false,
        true,
        None,
    )
    .unwrap();
    assert_eq!(outcome.matched_paths, 1);
    assert_eq!(fs::read(dir.path().join("base.txt")).unwrap(), b"base\n");
    let op = RecoveryStore::open(repo.git_dir())
        .unwrap()
        .read_operation(outcome.operation_id)
        .unwrap();
    assert!(
        matches!(op.kind, git2_core::recovery::OperationKind::Git2(ref command) if command.starts_with(b"restore")),
        "unexpected operation kind: {:?}",
        op.kind
    );

    undo::apply(&repo).unwrap();
    assert_eq!(fs::read(dir.path().join("base.txt")).unwrap(), dirty);
    assert_eq!(
        fs::read(dir.path().join(".git/index")).unwrap(),
        index_before
    );
    assert_eq!(durable_state(dir.path()), status_before);
    assert!(
        !RecoveryStore::open(repo.git_dir())
            .unwrap()
            .has_pending()
            .unwrap()
    );
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn path_restore_preserves_untracked_ignored_and_swaps_file_directory() {
    let (git2_dir, oracle_dir) = init_twin();
    for dir in [git2_dir.path(), oracle_dir.path()] {
        fs::write(dir.join("swap"), b"file form\n").unwrap();
        fs::write(dir.join(".gitignore"), b"*.log\n").unwrap();
        git(dir, &["add", "--", "swap", ".gitignore"]);
        git(dir, &["commit", "-q", "-m", "file form"]);
        fs::remove_file(dir.join("swap")).unwrap();
        fs::create_dir(dir.join("swap")).unwrap();
        fs::write(dir.join("swap/nested.txt"), b"dir form\n").unwrap();
        git(dir, &["add", "--", "swap/nested.txt"]);
        git(dir, &["commit", "-q", "-m", "dir form"]);
        fs::write(dir.join("untracked.txt"), b"leave me\n").unwrap();
        fs::write(dir.join("secret.log"), b"ignored secret\n").unwrap();
    }
    let repo = LocalRepository::discover(git2_dir.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    apply_paths(
        git2_dir.path(),
        &repo,
        &str_paths(&["swap"]),
        true,
        true,
        Some("HEAD~1"),
    )
    .unwrap();
    git(
        oracle_dir.path(),
        &[
            "restore",
            "--staged",
            "--worktree",
            "--source=HEAD~1",
            "--",
            "swap",
        ],
    );
    assert_eq!(
        durable_state(git2_dir.path()),
        durable_state(oracle_dir.path())
    );
    assert_eq!(
        fs::read(git2_dir.path().join("swap")).unwrap(),
        b"file form\n"
    );
    assert_eq!(
        fs::read(git2_dir.path().join("untracked.txt")).unwrap(),
        b"leave me\n"
    );
    assert_eq!(
        fs::read(git2_dir.path().join("secret.log")).unwrap(),
        b"ignored secret\n"
    );
    git(git2_dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn path_restore_accepts_annotated_tag_source_and_dry_run_writes_nothing() {
    let dir = init_repo();
    git(
        dir.path(),
        &["tag", "-a", "-m", "old tree", "old", "HEAD~0"],
    );
    let repo = LocalRepository::discover(dir.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    fs::write(dir.path().join("base.txt"), b"dirty\n").unwrap();

    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    let head_before = store.head().unwrap();
    let view_before = store.current_view().unwrap();
    let index_before = fs::read(dir.path().join(".git/index")).unwrap();
    let ops_before = oplog_ids(&store).len();
    let plan = restore_path::plan(
        &repo,
        dir.path(),
        &path_options(false, true, Some("old")),
        &str_paths(&["base.txt"]),
    )
    .unwrap();
    assert!(
        plan.changes()
            .iter()
            .any(|change| format_change_line(change).contains("base.txt"))
    );
    assert_eq!(store.head().unwrap(), head_before);
    assert_eq!(store.current_view().unwrap(), view_before);
    assert_eq!(oplog_ids(&store).len(), ops_before);
    assert_eq!(
        fs::read(dir.path().join(".git/index")).unwrap(),
        index_before
    );
    assert_eq!(fs::read(dir.path().join("base.txt")).unwrap(), b"dirty\n");

    let outcome = apply_paths(
        dir.path(),
        &repo,
        &str_paths(&["base.txt"]),
        false,
        true,
        Some("old"),
    )
    .unwrap();
    assert_eq!(outcome.matched_paths, 1);
    assert_eq!(fs::read(dir.path().join("base.txt")).unwrap(), b"base\n");
    git(dir.path(), &["fsck", "--full", "--strict"]);
}
