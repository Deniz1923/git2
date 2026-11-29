#![cfg(unix)]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use git2_core::Error;
use git2_core::object::{GitOid, ObjectKind};
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::stash::{self, StashOptions};
use git2_core::store::ObjectStore;
use git2_core::transaction::{self, Failpoint, RecoveryRepository};
use git2_core::undo;

const AUTHOR_DATE: &str = "1700000100 +0200";
const COMMITTER_DATE: &str = "1700000200 -0500";

fn run_git(dir: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "A U Thor")
        .env("GIT_AUTHOR_EMAIL", "author@example.invalid")
        .env("GIT_COMMITTER_NAME", "C O Mitter")
        .env("GIT_COMMITTER_EMAIL", "committer@example.invalid")
        .env("GIT_AUTHOR_DATE", AUTHOR_DATE)
        .env("GIT_COMMITTER_DATE", COMMITTER_DATE)
        .output()
        .unwrap()
}

fn git(dir: &Path, args: &[&str]) -> Vec<u8> {
    let output = run_git(dir, args);
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git_text(dir: &Path, args: &[&str]) -> String {
    String::from_utf8(git(dir, args))
        .unwrap()
        .trim_end()
        .to_owned()
}

fn init_repo(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "--quiet", "-b", "main"]);
    git(dir, &["config", "user.name", "A U Thor"]);
    git(dir, &["config", "user.email", "author@example.invalid"]);
    fs::write(dir.join("a.txt"), b"base\n").unwrap();
    git(dir, &["add", "a.txt"]);
    git(dir, &["commit", "--quiet", "-m", "initial commit"]);
}

fn adopt(dir: &Path) {
    let repo = LocalRepository::discover(dir).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
}

fn repo(dir: &Path) -> LocalRepository {
    LocalRepository::discover(dir).unwrap()
}

fn stash_log(dir: &Path) -> Vec<u8> {
    fs::read(dir.join(".git/logs/refs/stash")).unwrap_or_default()
}

fn set_stash_log(dir: &Path, bytes: &[u8]) {
    let path = dir.join(".git/logs/refs/stash");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn cat_commit(dir: &Path, revision: &str) -> Vec<u8> {
    git(dir, &["cat-file", "-p", revision])
}

fn status_z(dir: &Path) -> Vec<u8> {
    git(dir, &["status", "--porcelain=v1", "-z"])
}

fn ls_files_z(dir: &Path) -> Vec<u8> {
    git(dir, &["ls-files", "--stage", "-z"])
}

fn fsck(dir: &Path) {
    git(dir, &["fsck", "--full", "--strict"]);
}

/// Make two identical repositories with staged, unstaged, and untracked changes.
fn prepare_pair(root: &Path) -> (PathBuf, PathBuf) {
    let git_dir = root.join("git");
    let core_dir = root.join("core");
    for dir in [&git_dir, &core_dir] {
        init_repo(dir);
        adopt(dir);
        fs::write(dir.join("a.txt"), b"staged\n").unwrap();
        fs::write(dir.join("new.txt"), b"new staged\n").unwrap();
        git(dir, &["add", "a.txt", "new.txt"]);
        fs::write(dir.join("a.txt"), b"worktree\n").unwrap();
        fs::write(dir.join("untracked.txt"), b"untracked\n").unwrap();
    }
    (git_dir, core_dir)
}

fn identity_from_commit(bytes: &[u8], header: &str) -> (String, String, String) {
    let prefix = format!("{header} ");
    let line = bytes
        .split(|&byte| byte == b'\n')
        .find(|line| line.starts_with(prefix.as_bytes()))
        .unwrap();
    let value = &line[prefix.len()..];
    let email_end = value.iter().rposition(|&byte| byte == b'>').unwrap();
    let email_start = value[..email_end]
        .iter()
        .rposition(|&byte| byte == b'<')
        .unwrap();
    let name = String::from_utf8(value[..email_start].to_vec())
        .unwrap()
        .trim_end()
        .to_owned();
    let email = String::from_utf8(value[email_start + 1..email_end].to_vec()).unwrap();
    let date = String::from_utf8(value[email_end + 1..].to_vec())
        .unwrap()
        .trim()
        .to_owned();
    (name, email, date)
}

/// Run Git with the same identity and timestamps git2 used, so commit and reflog bytes match.
fn git_pinned(dir: &Path, args: &[&str], author_date: &str, committer_date: &str) -> Output {
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "A U Thor")
        .env("GIT_AUTHOR_EMAIL", "author@example.invalid")
        .env("GIT_COMMITTER_NAME", "A U Thor")
        .env("GIT_COMMITTER_EMAIL", "author@example.invalid")
        .env("GIT_AUTHOR_DATE", author_date)
        .env("GIT_COMMITTER_DATE", committer_date)
        .output()
        .unwrap()
}

fn git_pinned_ok(dir: &Path, args: &[&str], author_date: &str, committer_date: &str) -> Vec<u8> {
    let output = git_pinned(dir, args, author_date, committer_date);
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

/// Create the same stash in both repositories, pinning Git's reflog line to git2's bytes.
fn push_both(git_dir: &Path, core_dir: &Path, include_untracked: bool, message: Option<&str>) {
    let options = StashOptions {
        include_untracked,
        message: message.map(str::to_owned),
    };
    stash::push(&repo(core_dir), &options).unwrap().unwrap();
    let commit_bytes = cat_commit(core_dir, "refs/stash");
    let (_, _, author_date) = identity_from_commit(&commit_bytes, "author");
    let (_, _, committer_date) = identity_from_commit(&commit_bytes, "committer");
    let mut args = vec!["stash", "push"];
    if include_untracked {
        args.push("-u");
    }
    if let Some(message) = message {
        args.extend_from_slice(&["-m", message]);
    }
    git_pinned_ok(git_dir, &args, &author_date, &committer_date);
}

#[test]
fn push_matches_git_object_bytes_reflog_and_clean_state() {
    let temp = tempfile::tempdir().unwrap();
    let (git_dir, core_dir) = prepare_pair(temp.path());

    let options = StashOptions {
        include_untracked: true,
        message: Some("a message".to_owned()),
    };
    let outcome = stash::push(&repo(&core_dir), &options).unwrap().unwrap();
    let core_w = cat_commit(&core_dir, "refs/stash");
    let (author, author_email, author_date) = identity_from_commit(&core_w, "author");
    let (committer, committer_email, committer_date) = identity_from_commit(&core_w, "committer");

    let mut command = Command::new("git");
    command
        .args(["stash", "push", "-u", "-m", "a message"])
        .current_dir(&git_dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", &author)
        .env("GIT_AUTHOR_EMAIL", &author_email)
        .env("GIT_AUTHOR_DATE", &author_date)
        .env("GIT_COMMITTER_NAME", &committer)
        .env("GIT_COMMITTER_EMAIL", &committer_email)
        .env("GIT_COMMITTER_DATE", &committer_date);
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    for revision in ["refs/stash", "refs/stash^2", "refs/stash^3"] {
        assert_eq!(
            cat_commit(&git_dir, revision),
            cat_commit(&core_dir, revision),
            "{revision} bytes differ"
        );
    }
    assert_eq!(
        git_text(&git_dir, &["rev-parse", "refs/stash"]),
        outcome.commit.to_string()
    );
    assert_eq!(
        String::from_utf8(stash_log(&git_dir)).unwrap(),
        String::from_utf8(stash_log(&core_dir)).unwrap()
    );
    assert_eq!(
        git_text(&git_dir, &["stash", "list"]),
        git_text(&core_dir, &["stash", "list"])
    );
    assert_eq!(status_z(&git_dir), status_z(&core_dir));
    assert_eq!(ls_files_z(&git_dir), ls_files_z(&core_dir));
    assert!(
        String::from_utf8_lossy(&outcome.message)
            .contains("Saved working directory and index state")
    );
    fsck(&core_dir);
}

#[test]
fn push_detached_and_no_changes() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("repo");
    init_repo(&dir);
    git(&dir, &["checkout", "--quiet", "--detach", "HEAD"]);
    adopt(&dir);
    fs::write(dir.join("a.txt"), b"stashed\n").unwrap();
    let outcome = stash::push(&repo(&dir), &StashOptions::default())
        .unwrap()
        .unwrap();
    let message = cat_commit(&dir, "refs/stash");
    assert!(message.windows(11).any(|w| w == b"(no branch)"));
    let mut expected = b"WIP on (no branch): ".to_vec();
    expected.extend_from_slice(&git_text(&dir, &["rev-parse", "--short=7", "HEAD~0"]).into_bytes());
    assert!(String::from_utf8_lossy(&message).contains("WIP on (no branch): "));
    assert!(String::from_utf8_lossy(&outcome.message).contains("WIP on (no branch): "));

    assert!(
        stash::push(&repo(&dir), &StashOptions::default())
            .unwrap()
            .is_none()
    );
    fsck(&dir);
}

#[test]
fn show_stat_and_patch_match_git() {
    let temp = tempfile::tempdir().unwrap();
    let (git_dir, core_dir) = prepare_pair(temp.path());
    push_both(&git_dir, &core_dir, true, Some("show me"));

    assert_eq!(
        git(&git_dir, &["stash", "show"]),
        stash::show(&repo(&core_dir), None, false).unwrap()
    );
    assert_eq!(
        git(&git_dir, &["stash", "show", "-p"]),
        stash::show(&repo(&core_dir), None, true).unwrap()
    );
}

#[test]
fn apply_matches_git_index_and_worktree() {
    let temp = tempfile::tempdir().unwrap();
    let (git_dir, core_dir) = prepare_pair(temp.path());
    push_both(&git_dir, &core_dir, true, None);

    git(&git_dir, &["stash", "apply"]);
    stash::apply(&repo(&core_dir), None, false).unwrap();

    assert_eq!(status_z(&git_dir), status_z(&core_dir));
    assert_eq!(ls_files_z(&git_dir), ls_files_z(&core_dir));
    for path in ["a.txt", "new.txt", "untracked.txt"] {
        assert_eq!(
            fs::read(git_dir.join(path)).unwrap(),
            fs::read(core_dir.join(path)).unwrap(),
            "worktree bytes differ for {path}"
        );
    }
    assert_eq!(stash_log(&git_dir), stash_log(&core_dir));
    fsck(&core_dir);
}

#[test]
fn pop_applies_and_drops_like_git() {
    let temp = tempfile::tempdir().unwrap();
    let (git_dir, core_dir) = prepare_pair(temp.path());
    push_both(&git_dir, &core_dir, true, None);

    let git_out = git(&git_dir, &["stash", "pop"]);
    let outcome = stash::apply(&repo(&core_dir), None, true).unwrap();
    let patch = String::from_utf8_lossy(&git_out);
    assert!(patch.contains("Dropped refs/stash@{0}"));
    assert!(String::from_utf8_lossy(&outcome.message).contains("Dropped refs/stash@{0}"));
    assert_eq!(status_z(&git_dir), status_z(&core_dir));
    assert_eq!(ls_files_z(&git_dir), ls_files_z(&core_dir));
    assert!(stash_log(&core_dir).is_empty());
    assert!(!core_dir.join(".git/refs/stash").exists());
    fsck(&core_dir);
}

#[test]
fn drop_rewrites_reflog_like_git() {
    for target in ["stash@{0}", "stash@{1}", "stash@{2}"] {
        let temp = tempfile::tempdir().unwrap();
        let (git_dir, core_dir) = prepare_pair(temp.path());
        for index in 0..3 {
            let value = format!("v{index}\n");
            fs::write(git_dir.join("a.txt"), value.as_bytes()).unwrap();
            fs::write(core_dir.join("a.txt"), value.as_bytes()).unwrap();
            push_both(&git_dir, &core_dir, false, Some(&format!("s{index}")));
        }
        let core_before = stash_log(&core_dir);
        let git_out = git(&git_dir, &["stash", "drop", target]);
        let outcome = stash::drop(&repo(&core_dir), Some(target)).unwrap();
        assert_eq!(
            String::from_utf8_lossy(&outcome.message),
            String::from_utf8_lossy(&git_out).trim_end()
        );
        assert_eq!(
            stash_log(&git_dir),
            stash_log(&core_dir),
            "log after {target}"
        );
        assert_eq!(
            git_text(&git_dir, &["stash", "list"]),
            git_text(&core_dir, &["stash", "list"])
        );
        assert_eq!(
            git(&git_dir, &["rev-parse", "refs/stash"]).is_empty(),
            git(&core_dir, &["rev-parse", "refs/stash"]).is_empty()
        );
        // Undo restores the exact pre-drop file.
        undo::apply(&repo(&core_dir)).unwrap();
        assert_eq!(stash_log(&core_dir), core_before);
    }
}

#[test]
fn apply_refuses_overwrite_before_any_mutation() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("repo");
    init_repo(&dir);
    adopt(&dir);
    fs::write(dir.join("a.txt"), b"stashed\n").unwrap();
    stash::push(&repo(&dir), &StashOptions::default())
        .unwrap()
        .unwrap();
    fs::write(dir.join("a.txt"), b"local edit\n").unwrap();
    let status_before = status_z(&dir);
    let log_before = stash_log(&dir);
    let error = stash::apply(&repo(&dir), None, false).unwrap_err();
    assert!(
        error.to_string().contains("would be overwritten"),
        "{error}"
    );
    assert_eq!(status_before, status_z(&dir));
    assert_eq!(log_before, stash_log(&dir));
    assert!(!git(&dir, &["rev-parse", "refs/stash"]).is_empty());
}

#[test]
fn undo_after_drop_restores_log_and_retains_dropped_commit() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("repo");
    init_repo(&dir);
    adopt(&dir);
    fs::write(dir.join("a.txt"), b"stashed\n").unwrap();
    stash::push(&repo(&dir), &StashOptions::default())
        .unwrap()
        .unwrap();
    let dropped = git_text(&dir, &["rev-parse", "refs/stash"]);
    let log_before = stash_log(&dir);
    stash::drop(&repo(&dir), None).unwrap();
    assert!(stash_log(&dir).is_empty());
    undo::apply(&repo(&dir)).unwrap();
    assert_eq!(stash_log(&dir), log_before);
    assert_eq!(
        git_text(&dir, &["stash", "list"]),
        format!(
            "stash@{{0}}: WIP on main: {} initial commit",
            git_text(&dir, &["rev-parse", "--short=7", "HEAD"])
        )
    );

    git(&dir, &["reflog", "expire", "--expire=now", "--all"]);
    git(&dir, &["gc", "--prune=now"]);
    let object = ObjectStore::discover(&dir).unwrap();
    let parsed = GitOid::from_hex(dropped.as_bytes()).unwrap();
    assert_eq!(object.read(parsed).unwrap().kind, ObjectKind::Commit);
    fsck(&dir);
}

#[test]
fn apply_merges_staged_changes_and_refuses_conflicts_without_mutation() {
    let temp = tempfile::tempdir().unwrap();
    let (git_dir, core_dir) = prepare_pair(temp.path());
    for dir in [&git_dir, &core_dir] {
        fs::remove_file(dir.join("a.txt")).unwrap();
        fs::remove_file(dir.join("new.txt")).unwrap();
        fs::remove_file(dir.join("untracked.txt")).unwrap();
        fs::write(dir.join("a.txt"), b"line1\nline2\nline3\n").unwrap();
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "-m", "base lines"]);
    }

    // A stash that changes the first line.
    for dir in [&git_dir, &core_dir] {
        fs::write(dir.join("a.txt"), b"stashed1\nline2\nline3\n").unwrap();
    }
    push_both(&git_dir, &core_dir, false, Some("first line"));

    // A staged, non-overlapping local change: the merge must succeed and unstage it.
    for dir in [&git_dir, &core_dir] {
        fs::write(dir.join("a.txt"), b"line1\nline2\nlocal3\n").unwrap();
        git(dir, &["add", "a.txt"]);
    }
    git(&git_dir, &["stash", "apply"]);
    stash::apply(&repo(&core_dir), None, false).unwrap();
    assert_eq!(status_z(&git_dir), status_z(&core_dir));
    assert_eq!(ls_files_z(&git_dir), ls_files_z(&core_dir));
    assert_eq!(
        fs::read(git_dir.join("a.txt")).unwrap(),
        fs::read(core_dir.join("a.txt")).unwrap()
    );

    // Now a conflicting staged change must be refused before any write.
    for dir in [&git_dir, &core_dir] {
        git(dir, &["reset", "--hard", "-q", "HEAD"]);
        fs::write(dir.join("a.txt"), b"local1\nline2\nline3\n").unwrap();
        git(dir, &["add", "a.txt"]);
    }
    let status_before = status_z(&core_dir);
    let log_before = stash_log(&core_dir);
    let error = stash::apply(&repo(&core_dir), None, false).unwrap_err();
    assert!(error.to_string().contains("conflict"), "{error}");
    assert_eq!(status_before, status_z(&core_dir));
    assert_eq!(log_before, stash_log(&core_dir));
    fsck(&core_dir);
}

#[test]
fn byte_unsafe_paths_round_trip() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("repo");
    init_repo(&dir);
    adopt(&dir);
    let names: Vec<&[u8]> = [
        b"space name.txt".as_slice(),
        b"tab\tname.txt",
        b"new\nline.txt",
        b"-leading.txt",
        b"\xff\xfe-nonutf8.txt",
    ]
    .to_vec();
    for name in &names {
        let path = dir.join(OsStr::from_bytes(name));
        fs::write(&path, b"untracked payload\n").unwrap();
    }
    let link_path = dir.join("link");
    symlink("a.txt", &link_path).unwrap();
    let exec_path = dir.join("run.sh");
    fs::write(&exec_path, b"#!/bin/sh\n").unwrap();
    let mut permissions = fs::metadata(&exec_path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&exec_path, permissions).unwrap();

    let outcome = stash::push(
        &repo(&dir),
        &StashOptions {
            include_untracked: true,
            ..StashOptions::default()
        },
    )
    .unwrap()
    .unwrap();
    assert!(outcome.has_untracked);
    assert!(status_z(&dir).is_empty());
    stash::apply(&repo(&dir), None, false).unwrap();
    let restored = status_z(&dir);
    assert!(restored.windows(names[4].len()).any(|w| w == names[4]));
    assert!(restored.windows(6).any(|w| w == b"run.sh"));
    assert_eq!(fs::read_link(&link_path).unwrap(), PathBuf::from("a.txt"));
    fsck(&dir);
}

#[test]
fn malformed_stash_log_is_refused_before_mutation() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("repo");
    init_repo(&dir);
    adopt(&dir);
    let bad = b"0000000000000000000000000000000000000000 abcdef\n";
    set_stash_log(&dir, bad);
    let repo = repo(&dir);
    let error = repo.checkpoint().unwrap_err();
    assert!(matches!(error, Error::CorruptRecovery(_)), "{error}");
    let error = stash::list(&repo).unwrap_err();
    assert!(matches!(error, Error::CorruptRecovery(_)), "{error}");
    assert_eq!(stash_log(&dir), bad);
}

fn failpoint_push(dir: &Path, target: Failpoint) -> Result<(), Error> {
    let repo = repo(dir);
    // Start from dirty state so push has work to do.
    fs::write(dir.join("a.txt"), b"failpoint change\n").unwrap();
    stash::push_with_hook(&repo, &StashOptions::default(), |fp| {
        if fp == target {
            Err(Error::Io(std::io::Error::other("injected failpoint")))
        } else {
            Ok(())
        }
    })
    .map(|_| ())
}

#[test]
fn failpoints_on_push_recover_and_undo_restore_everything() {
    let targets = [
        Failpoint::AfterPrepare,
        Failpoint::BeforeAction(0),
        Failpoint::AfterAction(0),
        Failpoint::BeforeFinalize,
        Failpoint::AfterOperationWrite,
        Failpoint::AfterHeadSelection,
        Failpoint::BeforePendingCleanup,
    ];
    for target in targets {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("repo");
        init_repo(&dir);
        adopt(&dir);
        let before_log = stash_log(&dir);
        let before_bytes = b"failpoint change\n".to_vec();
        let error = failpoint_push(&dir, target);
        assert!(error.is_err(), "failpoint {target:?} did not fire");
        let recovery = RecoveryRepository::open(&dir).unwrap();
        let outcome = transaction::recover(&recovery).unwrap();
        assert!(
            matches!(
                outcome,
                transaction::RecoveryOutcome::Finalized { .. }
                    | transaction::RecoveryOutcome::Aborted { .. }
            ),
            "{target:?}: {outcome:?}"
        );
        assert!(!recovery.store().has_pending().unwrap());
        // Undo the completed push (an aborted operation leaves nothing to undo).
        if matches!(outcome, transaction::RecoveryOutcome::Finalized { .. }) {
            undo::apply(&repo(&dir)).unwrap();
            assert_eq!(
                fs::read(dir.join("a.txt")).unwrap(),
                before_bytes,
                "failpoint {target:?}, outcome {outcome:?}"
            );
            assert_eq!(stash_log(&dir), before_log, "failpoint {target:?}");
        }
    }
}

#[test]
fn failpoints_on_drop_recover_and_undo_restore_reflog() {
    let targets = [
        Failpoint::AfterPrepare,
        Failpoint::AfterAction(0),
        Failpoint::BeforeFinalize,
        Failpoint::AfterHeadSelection,
    ];
    for target in targets {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("repo");
        init_repo(&dir);
        adopt(&dir);
        fs::write(dir.join("a.txt"), b"one\n").unwrap();
        stash::push(&repo(&dir), &StashOptions::default())
            .unwrap()
            .unwrap();
        let before_log = stash_log(&dir);
        let error = stash::drop_with_hook(&repo(&dir), None, |fp| {
            if fp == target {
                Err(Error::Io(std::io::Error::other("injected failpoint")))
            } else {
                Ok(())
            }
        });
        assert!(error.is_err(), "failpoint {target:?} did not fire");
        let recovery = RecoveryRepository::open(&dir).unwrap();
        let outcome = transaction::recover(&recovery).unwrap();
        assert!(!recovery.store().has_pending().unwrap(), "{target:?}");
        if matches!(outcome, transaction::RecoveryOutcome::Finalized { .. }) {
            undo::apply(&repo(&dir)).unwrap();
            assert_eq!(stash_log(&dir), before_log, "undo after {target:?}");
        }
    }
}

#[test]
fn native_git_can_apply_git2_stash_and_vice_versa() {
    let temp = tempfile::tempdir().unwrap();
    let (git_dir, core_dir) = prepare_pair(temp.path());
    stash::push(&repo(&core_dir), &StashOptions::default())
        .unwrap()
        .unwrap();
    // Copy the git2 stash objects into a clean clone-like repo and apply with git.
    let oracle_dir = temp.path().join("oracle");
    init_repo(&oracle_dir);
    let w_commit = git_text(&core_dir, &["rev-parse", "refs/stash"]);
    // Copy the whole object database so Git can read git2's stash commits and trees.
    fs::remove_dir_all(oracle_dir.join(".git/objects")).unwrap();
    copy_dir(
        &core_dir.join(".git/objects"),
        &oracle_dir.join(".git/objects"),
    );
    fs::write(oracle_dir.join("a.txt"), b"base\n").unwrap();
    let out = git(
        &oracle_dir,
        &["stash", "store", "-m", "imported", &w_commit],
    );
    assert!(out.is_empty());
    git(&oracle_dir, &["stash", "apply"]);
    assert_eq!(fs::read(oracle_dir.join("a.txt")).unwrap(), b"worktree\n");

    // And a Git-created stash applies with git2.
    git(&git_dir, &["stash", "push"]);
    stash::apply(&repo(&git_dir), None, false).unwrap();
    assert_eq!(fs::read(git_dir.join("a.txt")).unwrap(), b"worktree\n");
    fsck(&core_dir);
    fsck(&git_dir);
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let destination = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &destination);
        } else {
            fs::copy(entry.path(), destination).unwrap();
        }
    }
}

// ---------------------------------------------------------------------------
// Submodules, sparse checkouts and linked worktrees
// ---------------------------------------------------------------------------

/// Digest every file under a submodule checkout, excluding its internal `.git` directory.
fn submodule_digest(path: &Path) -> BTreeMap<Vec<u8>, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<Vec<u8>, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_name().as_bytes() == b".git" && entry.file_type().unwrap().is_dir() {
                continue;
            }
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                walk(root, &path, out);
            } else {
                let relative = path
                    .strip_prefix(root)
                    .unwrap()
                    .as_os_str()
                    .as_bytes()
                    .to_vec();
                out.insert(relative, fs::read(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(path, path, &mut out);
    out
}

fn submodule_source(root: &Path) -> PathBuf {
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    git(&source, &["init", "--quiet", "-b", "main"]);
    fs::write(source.join("inside.txt"), b"first\n").unwrap();
    git(&source, &["add", "inside.txt"]);
    git(&source, &["commit", "--quiet", "-m", "first"]);
    source
}

fn superproject_with_submodule(dir: &Path, source: &Path) {
    init_repo(dir);
    let source_path = source.to_string_lossy();
    git(
        dir,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--quiet",
            source_path.as_ref(),
            "sub",
        ],
    );
    git(dir, &["commit", "--quiet", "-m", "add submodule"]);
    adopt(dir);
}

fn bump_submodule(dir: &Path, second: &str) {
    let sub = dir.join("sub");
    git(
        &sub,
        &[
            "-c",
            "protocol.file.allow=always",
            "fetch",
            "--quiet",
            "origin",
            "main",
        ],
    );
    git(&sub, &["checkout", "--quiet", second]);
    git(dir, &["add", "sub"]);
    fs::write(dir.join("a.txt"), b"worktree\n").unwrap();
}

#[test]
fn stash_with_gitlink_bump_matches_git() {
    let temp = tempfile::tempdir().unwrap();
    let source = submodule_source(temp.path());
    let git_dir = temp.path().join("git");
    let core_dir = temp.path().join("core");
    for dir in [&git_dir, &core_dir] {
        superproject_with_submodule(dir, &source);
    }
    fs::write(source.join("inside.txt"), b"second\n").unwrap();
    git(&source, &["add", "inside.txt"]);
    git(&source, &["commit", "--quiet", "-m", "second"]);
    let second = git_text(&source, &["rev-parse", "HEAD"]);
    for dir in [&git_dir, &core_dir] {
        bump_submodule(dir, &second);
    }
    let before = submodule_digest(&git_dir.join("sub"));

    push_both(&git_dir, &core_dir, false, Some("gitlink bump"));

    // Both I and W trees pin the staged gitlink exactly as Git writes them.
    for revision in ["refs/stash", "refs/stash^2"] {
        assert_eq!(
            cat_commit(&git_dir, revision),
            cat_commit(&core_dir, revision),
            "{revision} commit bytes differ"
        );
        let theirs = git_text(&git_dir, &["ls-tree", "-r", revision]);
        let ours = git_text(&core_dir, &["ls-tree", "-r", revision]);
        assert_eq!(theirs, ours, "{revision} trees differ");
        assert!(
            theirs.contains(&format!("160000 commit {second}\tsub")),
            "bumped gitlink missing from {revision}: {theirs}"
        );
    }
    // Push restores HEAD's gitlink in the index only; the submodule checkout is untouched.
    let head_link = git_text(&core_dir, &["ls-tree", "HEAD", "sub"]);
    let head_oid = head_link.split_whitespace().nth(2).unwrap();
    assert!(!head_link.contains(&second));
    assert!(git_text(&core_dir, &["ls-files", "--stage", "sub"]).contains(head_oid));
    assert_eq!(
        git_text(&core_dir.join("sub"), &["rev-parse", "HEAD"]),
        second
    );
    assert_eq!(submodule_digest(&git_dir.join("sub")), before);
    assert_eq!(submodule_digest(&core_dir.join("sub")), before);
    assert_eq!(status_z(&git_dir), status_z(&core_dir));
    assert_eq!(ls_files_z(&git_dir), ls_files_z(&core_dir));
    assert_eq!(stash_log(&git_dir), stash_log(&core_dir));
    assert_eq!(
        git(&git_dir, &["stash", "show", "-p"]),
        stash::show(&repo(&core_dir), None, true).unwrap(),
        "gitlink diff must match Git byte for byte"
    );

    git(&git_dir, &["stash", "apply"]);
    stash::apply(&repo(&core_dir), None, false).unwrap();
    assert_eq!(status_z(&git_dir), status_z(&core_dir));
    assert_eq!(ls_files_z(&git_dir), ls_files_z(&core_dir));
    assert_eq!(submodule_digest(&core_dir.join("sub")), before);
    assert_eq!(
        git_text(&core_dir.join("sub"), &["rev-parse", "HEAD"]),
        second
    );

    git(&git_dir, &["stash", "drop"]);
    stash::drop(&repo(&core_dir), None).unwrap();
    assert_eq!(stash_log(&git_dir), stash_log(&core_dir));
    assert!(stash_log(&core_dir).is_empty());

    // A second stash exercises pop with a gitlink present in HEAD and in the index.
    for dir in [&git_dir, &core_dir] {
        fs::write(dir.join("a.txt"), b"another edit\n").unwrap();
    }
    push_both(&git_dir, &core_dir, false, Some("second"));
    let git_out = git(&git_dir, &["stash", "pop"]);
    let outcome = stash::apply(&repo(&core_dir), None, true).unwrap();
    assert!(String::from_utf8_lossy(&git_out).contains("Dropped refs/stash@{0}"));
    assert!(String::from_utf8_lossy(&outcome.message).contains("Dropped refs/stash@{0}"));
    assert_eq!(status_z(&git_dir), status_z(&core_dir));
    assert_eq!(ls_files_z(&git_dir), ls_files_z(&core_dir));
    assert_eq!(submodule_digest(&core_dir.join("sub")), before);
    assert!(stash_log(&core_dir).is_empty());
    fsck(&core_dir);
}

fn sparse_pair(root: &Path) -> (PathBuf, PathBuf) {
    let git_dir = root.join("git");
    let core_dir = root.join("core");
    for dir in [&git_dir, &core_dir] {
        init_repo(dir);
        fs::create_dir(dir.join("kept")).unwrap();
        fs::create_dir(dir.join("pruned")).unwrap();
        fs::write(dir.join("kept/file.txt"), b"kept\n").unwrap();
        fs::write(dir.join("pruned/file.txt"), b"pruned\n").unwrap();
        git(dir, &["add", "."]);
        git(dir, &["commit", "--quiet", "-m", "sparse files"]);
        git(
            dir,
            &[
                "sparse-checkout",
                "set",
                "--cone",
                "--no-sparse-index",
                "kept",
            ],
        );
        adopt(dir);
    }
    (git_dir, core_dir)
}

fn skip_worktree_flags(dir: &Path) -> Vec<(String, bool)> {
    let output = String::from_utf8(git(dir, &["ls-files", "-v"])).unwrap();
    output
        .lines()
        .map(|line| (line[2..].to_owned(), line.as_bytes()[0] == b'S'))
        .collect()
}

#[test]
fn stash_in_sparse_checkout_keeps_skipped_paths_absent() {
    let temp = tempfile::tempdir().unwrap();
    let (git_dir, core_dir) = sparse_pair(temp.path());
    let flags = skip_worktree_flags(&git_dir);
    assert!(
        flags
            .iter()
            .any(|(path, skipped)| path == "pruned/file.txt" && *skipped)
    );
    for dir in [&git_dir, &core_dir] {
        fs::write(dir.join("kept/file.txt"), b"edited\n").unwrap();
    }

    push_both(&git_dir, &core_dir, false, Some("sparse"));

    assert_eq!(
        cat_commit(&git_dir, "refs/stash"),
        cat_commit(&core_dir, "refs/stash")
    );
    for revision in ["refs/stash", "refs/stash^2"] {
        let theirs = git_text(&git_dir, &["ls-tree", "-r", revision]);
        let ours = git_text(&core_dir, &["ls-tree", "-r", revision]);
        assert_eq!(theirs, ours, "{revision} trees differ");
        assert!(
            theirs.contains("pruned/file.txt"),
            "{revision} lost skipped entry"
        );
    }
    assert!(!git_dir.join("pruned/file.txt").exists());
    assert!(!core_dir.join("pruned/file.txt").exists());
    assert_eq!(skip_worktree_flags(&git_dir), flags);
    assert_eq!(skip_worktree_flags(&core_dir), flags);
    assert_eq!(status_z(&git_dir), status_z(&core_dir));
    assert_eq!(ls_files_z(&git_dir), ls_files_z(&core_dir));

    git(&git_dir, &["stash", "apply"]);
    stash::apply(&repo(&core_dir), None, false).unwrap();
    assert_eq!(skip_worktree_flags(&git_dir), flags);
    assert_eq!(skip_worktree_flags(&core_dir), flags);
    assert!(!core_dir.join("pruned/file.txt").exists());
    assert_eq!(status_z(&git_dir), status_z(&core_dir));
    assert_eq!(ls_files_z(&git_dir), ls_files_z(&core_dir));

    git(&git_dir, &["stash", "drop"]);
    stash::drop(&repo(&core_dir), None).unwrap();
    assert!(stash_log(&core_dir).is_empty());
    assert_eq!(stash_log(&git_dir), stash_log(&core_dir));
    assert_eq!(skip_worktree_flags(&git_dir), flags);
    assert_eq!(skip_worktree_flags(&core_dir), flags);
    assert!(!core_dir.join("pruned/file.txt").exists());
    assert_eq!(status_z(&git_dir), status_z(&core_dir));
    fsck(&core_dir);
}

#[test]
fn stash_push_and_pop_in_linked_worktree_share_common_refs() {
    let temp = tempfile::tempdir().unwrap();
    let main = temp.path().join("main");
    init_repo(&main);
    let linked = temp.path().join("linked-parent/linked");
    fs::create_dir_all(linked.parent().unwrap()).unwrap();
    git(
        &main,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "linked-branch",
            linked.to_str().unwrap(),
        ],
    );
    let linked_git = main.join(".git/worktrees/linked");
    let repo = repo(&linked);
    repo.adopt(AdoptOptions::default()).unwrap();
    fs::write(linked.join("a.txt"), b"linked edit\n").unwrap();

    let common_log = main.join(".git/logs/refs/stash");
    let private_log = linked_git.join("logs/refs/stash");
    let outcome = stash::push_with_hook(&repo, &StashOptions::default(), |point| {
        // All plan actions have been applied at this point: the reflog write must already
        // be visible in the common dir, never in the linked worktree's private git dir.
        if point == Failpoint::BeforeFinalize {
            assert!(
                common_log.exists(),
                "stash reflog was not written to the common dir"
            );
            assert!(
                !private_log.exists(),
                "stash reflog leaked into the per-worktree git dir"
            );
        }
        Ok(())
    })
    .unwrap()
    .unwrap();
    assert!(String::from_utf8_lossy(&outcome.message).contains("WIP on linked-branch"));

    // `refs/stash` and its reflog are shared: both worktrees see the same entry.
    assert!(main.join(".git/refs/stash").exists());
    assert!(!linked_git.join("refs/stash").exists());
    let listed = git_text(&main, &["stash", "list"]);
    assert!(listed.contains("WIP on linked-branch"), "{listed}");
    assert_eq!(git_text(&linked, &["stash", "list"]), listed);
    assert_eq!(stash::list(&repo).unwrap().len(), 1);
    assert!(!fs::read(&common_log).unwrap().is_empty());

    stash::apply(&repo, None, true).unwrap();
    assert_eq!(fs::read(linked.join("a.txt")).unwrap(), b"linked edit\n");
    assert!(git_text(&main, &["stash", "list"]).is_empty());
    assert!(!main.join(".git/refs/stash").exists());
    assert!(!common_log.exists());
    assert!(!private_log.exists());
    assert!(stash::list(&repo).unwrap().is_empty());
    fsck(&main);
    fsck(&linked);
}
