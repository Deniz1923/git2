#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const IDENTITY: [(&str, &str); 6] = [
    ("GIT_AUTHOR_NAME", "A U Thor"),
    ("GIT_AUTHOR_EMAIL", "author@example.invalid"),
    ("GIT_AUTHOR_DATE", "1700000100 +0000"),
    ("GIT_COMMITTER_NAME", "C O Mitter"),
    ("GIT_COMMITTER_EMAIL", "committer@example.invalid"),
    ("GIT_COMMITTER_DATE", "1700000101 +0000"),
];

fn pinned(cmd: &mut Command) -> &mut Command {
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    for &(key, value) in &IDENTITY {
        cmd.env(key, value);
    }
    cmd
}

fn git2(directory: &Path, arguments: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_git2"));
    cmd.args(arguments).current_dir(directory);
    let output = pinned(&mut cmd).output().expect("run git2");
    assert!(
        output.status.success(),
        "git2 {arguments:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let mut cmd = Command::new("git");
    cmd.args(arguments).current_dir(directory);
    let output = pinned(&mut cmd).output().expect("run git");
    assert!(
        output.status.success(),
        "git {arguments:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn init_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    git(dir.path(), &["config", "user.name", "C O Mitter"]);
    git(
        dir.path(),
        &["config", "user.email", "committer@example.invalid"],
    );
    fs::write(dir.path().join("base.txt"), b"base\n").unwrap();
    git(dir.path(), &["add", "base.txt"]);
    git(dir.path(), &["commit", "--quiet", "-m", "initial subject"]);
    dir
}

fn log_snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let logs = root.join(".git/logs");
    if !logs.exists() {
        return BTreeMap::new();
    }
    let mut out = BTreeMap::new();
    let mut pending = vec![logs.clone()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                out.insert(
                    path.strip_prefix(&logs).unwrap().to_path_buf(),
                    fs::read(&path).unwrap(),
                );
            }
        }
    }
    out
}

fn line_count(bytes: &[u8]) -> usize {
    if bytes.is_empty() {
        return 0;
    }
    bytes.split(|&byte| byte == b'\n').count() - usize::from(bytes.ends_with(b"\n"))
}

#[test]
fn cli_reflogs_match_git_byte_for_byte_under_pinned_identity_and_date() {
    let oracle = init_repo();
    let native = init_repo();
    git2(native.path(), &["adopt"]);

    // commit, amend, reset, branch create/rename/delete, switch, switch -c, detach, tag.
    for dir in [oracle.path(), native.path()] {
        fs::write(dir.join("one.txt"), b"one\n").unwrap();
    }
    git(oracle.path(), &["add", "one.txt"]);
    git(oracle.path(), &["commit", "-m", "second subject"]);
    git2(native.path(), &["add", "--all"]);
    git2(native.path(), &["commit", "-m", "second subject"]);

    git(
        oracle.path(),
        &["commit", "--amend", "-m", "amended subject"],
    );
    git2(
        native.path(),
        &["commit", "--amend", "-m", "amended subject"],
    );

    git(oracle.path(), &["reset", "--hard", "HEAD~1"]);
    git2(native.path(), &["reset", "--hard", "HEAD~1"]);

    git(oracle.path(), &["branch", "feature", "HEAD"]);
    git2(native.path(), &["branch", "feature", "HEAD"]);
    git(oracle.path(), &["branch", "-m", "feature", "renamed"]);
    git2(native.path(), &["branch", "-m", "feature", "renamed"]);

    git(oracle.path(), &["switch", "-c", "topic"]);
    git2(native.path(), &["switch", "-c", "topic"]);
    git(oracle.path(), &["switch", "main"]);
    git2(native.path(), &["switch", "main"]);
    git(oracle.path(), &["switch", "--detach", "HEAD"]);
    git2(native.path(), &["switch", "--detach", "HEAD"]);

    git(oracle.path(), &["branch", "-D", "renamed"]);
    git2(native.path(), &["branch", "-D", "renamed"]);

    for dir in [oracle.path(), native.path()] {
        git(dir, &["config", "core.logAllRefUpdates", "always"]);
        fs::write(dir.join("tag.txt"), b"tag target\n").unwrap();
    }
    git(oracle.path(), &["add", "tag.txt"]);
    git(oracle.path(), &["commit", "-m", "tagged state"]);
    git2(native.path(), &["add", "--all"]);
    git2(native.path(), &["commit", "-m", "tagged state"]);
    git(oracle.path(), &["tag", "v1", "HEAD"]);
    git2(native.path(), &["tag", "v1", "HEAD"]);

    let oracle_logs = log_snapshot(oracle.path());
    let native_logs = log_snapshot(native.path());
    assert_eq!(
        oracle_logs.keys().collect::<Vec<_>>(),
        native_logs.keys().collect::<Vec<_>>(),
        "reflog file set differs"
    );
    for (path, expected) in &oracle_logs {
        assert_eq!(
            native_logs.get(path),
            Some(expected),
            "reflog {} differs",
            path.display()
        );
    }
    assert!(
        oracle_logs[Path::new("HEAD")]
            .windows(b"commit: ".len())
            .any(|w| w == b"commit: ")
    );
    assert!(
        oracle_logs[Path::new("refs/heads/topic")]
            .windows(b"branch: Created from HEAD".len())
            .any(|w| w == b"branch: Created from HEAD")
    );
    assert!(oracle_logs.contains_key(Path::new("refs/tags/v1")));
    git(native.path(), &["reflog", "show"]);
    git(native.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_log_all_ref_updates_false_writes_nothing_new_and_undo_appends() {
    let dir = init_repo();
    git(dir.path(), &["config", "core.logAllRefUpdates", "false"]);
    fs::remove_dir_all(dir.path().join(".git/logs")).unwrap();
    git2(dir.path(), &["adopt"]);
    assert!(log_snapshot(dir.path()).is_empty());

    fs::write(dir.path().join("first.txt"), b"first\n").unwrap();
    git2(dir.path(), &["add", "--all"]);
    git2(dir.path(), &["commit", "-m", "silent commit"]);
    assert!(
        log_snapshot(dir.path()).is_empty(),
        "logAllRefUpdates=false must not create reflogs"
    );

    git(dir.path(), &["config", "core.logAllRefUpdates", "true"]);
    fs::write(dir.path().join("second.txt"), b"second\n").unwrap();
    git2(dir.path(), &["add", "--all"]);
    git2(dir.path(), &["commit", "-m", "logged commit"]);
    let head = log_snapshot(dir.path())[Path::new("HEAD")].clone();
    assert_eq!(line_count(&head), 1);
    assert!(head.ends_with(b"\tcommit: logged commit\n"));

    git2(dir.path(), &["undo"]);
    let undone = log_snapshot(dir.path())[Path::new("HEAD")].clone();
    assert_eq!(line_count(&undone), 2);
    let tail = &undone[head.len()..];
    assert_eq!(line_count(tail), 1);
    assert!(
        tail.ends_with(b"\tgit2: undo 0123456789ab\n") || {
            let separator = tail.iter().position(|&byte| byte == b'\t').unwrap();
            let message = &tail[separator + 1..tail.len() - 1];
            message.len() == b"git2: undo ".len() + 12
                && message.starts_with(b"git2: undo ")
                && message[b"git2: undo ".len()..]
                    .iter()
                    .all(u8::is_ascii_hexdigit)
        }
    );
    let output = git(dir.path(), &["reflog", "show"]);
    assert!(String::from_utf8_lossy(&output.stdout).contains("git2: undo "));
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[cfg(debug_assertions)]
#[test]
fn cli_reflog_failpoint_recover_does_not_duplicate_lines() {
    let dir = init_repo();
    git2(dir.path(), &["adopt"]);
    let head_before = log_snapshot(dir.path())[Path::new("HEAD")].clone();
    fs::write(dir.path().join("crash.txt"), b"crash\n").unwrap();
    git2(dir.path(), &["add", "--all"]);

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_git2"));
    cmd.args(["commit", "-m", "crash commit"])
        .current_dir(dir.path())
        .env("GIT2_TEST_FAILPOINT", "io:before_finalize");
    let failed = pinned(&mut cmd).output().expect("run git2 with failpoint");
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("injected failpoint"));

    git2(dir.path(), &["recover"]);
    let head_after = log_snapshot(dir.path())[Path::new("HEAD")].clone();
    assert!(head_after.starts_with(&head_before));
    assert_eq!(line_count(&head_after) - line_count(&head_before), 1);
    assert!(head_after.ends_with(b"\tcommit: crash commit\n"));
    git(dir.path(), &["reflog", "show"]);
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_repeated_identical_reset_lines_match_git() {
    let oracle = init_repo();
    let native = init_repo();
    git2(native.path(), &["adopt"]);
    let baseline = log_snapshot(native.path())[Path::new("HEAD")].clone();

    // Both repos use the pinned identity and date, so every reset produces byte-identical
    // lines. Ordinary Git appends both; git2 must not mistake the second for a crash replay.
    for _ in 0..2 {
        git(oracle.path(), &["reset", "--soft", "HEAD"]);
        git2(native.path(), &["reset", "--soft", "HEAD"]);
    }

    let oracle_log = &log_snapshot(oracle.path())[Path::new("HEAD")];
    let native_log = &log_snapshot(native.path())[Path::new("HEAD")];
    assert_eq!(
        oracle_log, native_log,
        "repeated reset reflog differs from Git"
    );
    assert_eq!(line_count(native_log) - line_count(&baseline), 2);
    assert!(native_log.starts_with(&baseline));
    git(native.path(), &["reflog", "show"]);
    git(native.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_reflog_rejects_malformed_committer_identity_before_mutation() {
    let dir = init_repo();
    git2(dir.path(), &["adopt"]);
    fs::write(dir.path().join("x.txt"), b"x\n").unwrap();
    git2(dir.path(), &["add", "--all"]);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_git2"));
    cmd.args(["commit", "-m", "bad ident"])
        .current_dir(dir.path());
    pinned(&mut cmd).env("GIT_COMMITTER_NAME", "bad\nname");
    let output = cmd.output().expect("run git2");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("forbidden header characters"));
    assert_eq!(line_count(&log_snapshot(dir.path())[Path::new("HEAD")]), 1);
}
