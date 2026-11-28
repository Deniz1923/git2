#![cfg(all(unix, debug_assertions))]

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn git2(directory: &Path, arguments: &[&str], failpoint: Option<&str>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_git2"));
    command
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid");
    if let Some(tag) = failpoint {
        command.env("GIT2_TEST_FAILPOINT", tag);
    }
    command.output().expect("run git2")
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
        .expect("run git");
    assert!(
        output.status.success(),
        "git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn assert_ok(directory: &Path, arguments: &[&str]) -> Output {
    let output = git2(directory, arguments, None);
    assert!(
        output.status.success(),
        "git2 {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn init_repo() -> (tempfile::TempDir, String) {
    let directory = tempfile::tempdir().unwrap();
    git(directory.path(), &["init", "--quiet", "-b", "main"]);
    fs::write(directory.path().join("file.txt"), b"commit v1\n").unwrap();
    git(directory.path(), &["add", "file.txt"]);
    git(directory.path(), &["commit", "-q", "-m", "c1"]);
    fs::write(directory.path().join("file.txt"), b"dirty v2\n").unwrap();
    fs::write(directory.path().join("untracked.txt"), b"keep\n").unwrap();
    let adopt = assert_ok(directory.path(), &["adopt"]);
    let adopt_text = String::from_utf8(adopt.stdout).unwrap();
    let (_, baseline) = adopt_text
        .trim_end()
        .rsplit_once(" as view ")
        .expect("adopt prints the full baseline view ID");
    (directory, baseline.to_owned())
}

#[test]
fn cli_redo_preview_apply_and_undo_of_redo() {
    let (directory, _) = init_repo();
    assert_ok(directory.path(), &["reset", "--hard", "HEAD"]);
    assert_eq!(
        fs::read(directory.path().join("file.txt")).unwrap(),
        b"commit v1\n"
    );
    assert_ok(directory.path(), &["undo"]);
    assert_eq!(
        fs::read(directory.path().join("file.txt")).unwrap(),
        b"dirty v2\n"
    );

    let dry = assert_ok(directory.path(), &["redo", "--dry-run"]);
    let dry_text = String::from_utf8(dry.stdout).unwrap();
    assert!(dry_text.contains("replace worktree file.txt"), "{dry_text}");
    assert_eq!(
        fs::read(directory.path().join("file.txt")).unwrap(),
        b"dirty v2\n"
    );

    let applied = assert_ok(directory.path(), &["redo"]);
    let applied_text = String::from_utf8(applied.stdout).unwrap();
    assert!(
        applied_text.starts_with("redid operation to view "),
        "{applied_text}"
    );
    assert!(applied_text.contains("as operation "), "{applied_text}");
    assert_eq!(
        fs::read(directory.path().join("file.txt")).unwrap(),
        b"commit v1\n"
    );
    assert_eq!(
        fs::read(directory.path().join("untracked.txt")).unwrap(),
        b"keep\n"
    );

    let oplog = String::from_utf8(assert_ok(directory.path(), &["oplog"]).stdout).unwrap();
    assert!(oplog.contains("git2:redo"), "{oplog}");
    assert!(oplog.contains("summary: files"), "{oplog}");

    assert_ok(directory.path(), &["undo"]);
    assert_eq!(
        fs::read(directory.path().join("file.txt")).unwrap(),
        b"dirty v2\n"
    );
    git(directory.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_redo_refuses_when_there_is_no_undo() {
    let (directory, _) = init_repo();
    let refused = git2(directory.path(), &["redo"], None);
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("nothing to redo"), "{stderr}");
    assert!(
        fs::read(directory.path().join("file.txt")).unwrap() == b"dirty v2\n",
        "a refused redo must not mutate the worktree"
    );
    let oplog = String::from_utf8(assert_ok(directory.path(), &["oplog"]).stdout).unwrap();
    assert!(!oplog.contains("git2:redo"), "{oplog}");
}

#[test]
fn cli_restore_accepts_full_and_abbreviated_view_ids() {
    let (directory, baseline) = init_repo();
    fs::write(directory.path().join("file.txt"), b"checkpoint v3\n").unwrap();
    let checkpoint = assert_ok(directory.path(), &["checkpoint"]);
    let checkpoint_text = String::from_utf8(checkpoint.stdout).unwrap();
    let (_, full_id) = checkpoint_text
        .trim_end()
        .rsplit_once(" as view ")
        .expect("checkpoint prints the full view ID");
    assert_eq!(full_id.len(), 64);

    let dry = assert_ok(
        directory.path(),
        &["restore", "--view", &baseline[..8], "--dry-run"],
    );
    let dry_text = String::from_utf8(dry.stdout).unwrap();
    assert!(dry_text.contains("replace worktree file.txt"), "{dry_text}");
    assert_eq!(
        fs::read(directory.path().join("file.txt")).unwrap(),
        b"checkpoint v3\n"
    );

    let applied = assert_ok(directory.path(), &["restore", "--view", &full_id[..12]]);
    let applied_text = String::from_utf8(applied.stdout).unwrap();
    assert!(applied_text.contains("restored view "), "{applied_text}");
    assert!(applied_text.contains(full_id), "{applied_text}");
    assert_eq!(
        fs::read(directory.path().join("file.txt")).unwrap(),
        b"checkpoint v3\n"
    );
}

#[test]
fn cli_restore_refuses_invalid_prefixes_before_mutating() {
    let (directory, _) = init_repo();
    let before = fs::read(directory.path().join("file.txt")).unwrap();

    for (argument, expected) in [
        ("abcdef12", "unknown view ID prefix"),
        ("short", "between 8 and 64"),
        ("0123456z", "non-hexadecimal byte"),
    ] {
        let output = git2(directory.path(), &["restore", "--view", argument], None);
        assert!(!output.status.success(), "{argument} must be refused");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(expected), "{argument}: {stderr}");
        assert_eq!(fs::read(directory.path().join("file.txt")).unwrap(), before);
    }
    let oplog = String::from_utf8(assert_ok(directory.path(), &["oplog"]).stdout).unwrap();
    assert!(!oplog.contains("git2:restore"), "{oplog}");
}

#[test]
fn cli_oplog_flags_and_errors() {
    let (directory, _) = init_repo();
    assert_ok(directory.path(), &["reset", "--hard", "HEAD"]);
    assert_ok(directory.path(), &["undo"]);

    let default = String::from_utf8(assert_ok(directory.path(), &["oplog"]).stdout).unwrap();
    let record_lines = default
        .lines()
        .filter(|line| !line.starts_with("  summary:"))
        .count();
    assert_eq!(record_lines, 3, "{default}");
    assert_eq!(default.lines().count(), 6, "{default}");
    assert!(default.contains("summary: files"), "{default}");

    let limited =
        String::from_utf8(assert_ok(directory.path(), &["oplog", "-n", "1"]).stdout).unwrap();
    assert_eq!(limited.lines().count(), 2, "{limited}");
    assert!(
        limited.lines().next().unwrap().contains("git2:undo"),
        "{limited}"
    );

    let oneline =
        String::from_utf8(assert_ok(directory.path(), &["oplog", "--oneline"]).stdout).unwrap();
    assert_eq!(oneline.lines().count(), 3, "{oneline}");
    let first = oneline.lines().next().unwrap();
    assert_eq!(first.split_whitespace().count(), 4, "{first}");
    assert!(
        first.split_whitespace().next().unwrap().len() == 12,
        "{first}"
    );

    let by_kind =
        String::from_utf8(assert_ok(directory.path(), &["oplog", "--kind", "git2:undo"]).stdout)
            .unwrap();
    assert_eq!(by_kind.lines().count(), 2, "{by_kind}");
    assert!(by_kind.contains("git2:undo"), "{by_kind}");
    let without_prefix =
        String::from_utf8(assert_ok(directory.path(), &["oplog", "--kind", "undo"]).stdout)
            .unwrap();
    assert_eq!(without_prefix, by_kind);
    let external =
        String::from_utf8(assert_ok(directory.path(), &["oplog", "--kind", "external-git"]).stdout)
            .unwrap();
    assert!(external.is_empty(), "{external}");

    let since_all =
        String::from_utf8(assert_ok(directory.path(), &["oplog", "--since", "0"]).stdout).unwrap();
    assert_eq!(since_all.lines().count(), 6, "{since_all}");
    let since_date =
        String::from_utf8(assert_ok(directory.path(), &["oplog", "--since", "2023-11-14"]).stdout)
            .unwrap();
    assert_eq!(since_date, since_all);
    let since_future =
        String::from_utf8(assert_ok(directory.path(), &["oplog", "--since", "4102444800"]).stdout)
            .unwrap();
    assert!(since_future.is_empty(), "{since_future}");

    for invalid in ["nope", "2023-13-01", "2023-11-14T25:00:00Z"] {
        let output = git2(directory.path(), &["oplog", "--since", invalid], None);
        assert!(!output.status.success(), "{invalid} must be refused");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("invalid --since"),
            "{invalid}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn cli_redo_io_failure_recovers_cleanly() {
    let (directory, _) = init_repo();
    assert_ok(directory.path(), &["reset", "--hard", "HEAD"]);
    assert_ok(directory.path(), &["undo"]);

    let crashed = git2(directory.path(), &["redo"], Some("io:after_action:0"));
    assert!(!crashed.status.success());
    assert!(directory.path().join(".git/git2/pending/active").is_file());
    let recovered = assert_ok(directory.path(), &["recover"]);
    let recovered_text = String::from_utf8(recovered.stdout).unwrap();
    assert!(
        recovered_text.contains("recovered operation"),
        "{recovered_text}"
    );
    assert!(!directory.path().join(".git/git2/pending/active").exists());
    assert_eq!(
        fs::read(directory.path().join("file.txt")).unwrap(),
        b"commit v1\n"
    );
    let oplog = String::from_utf8(assert_ok(directory.path(), &["oplog"]).stdout).unwrap();
    assert!(oplog.contains("git2:redo"), "{oplog}");
    git(directory.path(), &["fsck", "--full", "--strict"]);
}
