#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn git2_isolated(directory: &Path, arguments: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_git2"));
    command
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    for &(name, value) in envs {
        command.env(name, value);
    }
    command.output().expect("run git2")
}

fn identity_envs() -> [(&'static str, &'static str); 4] {
    [
        ("GIT_AUTHOR_NAME", "Author"),
        ("GIT_AUTHOR_EMAIL", "author@example.invalid"),
        ("GIT_COMMITTER_NAME", "Committer"),
        ("GIT_COMMITTER_EMAIL", "committer@example.invalid"),
    ]
}

fn git2(directory: &Path, arguments: &[&str]) -> Output {
    git2_isolated(directory, arguments, &identity_envs())
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Author")
        .env("GIT_AUTHOR_EMAIL", "author@example.invalid")
        .env("GIT_COMMITTER_NAME", "Committer")
        .env("GIT_COMMITTER_EMAIL", "committer@example.invalid")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .output()
        .expect("Git must be installed for CLI tests");
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn init_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    assert!(git2(dir.path(), &["adopt"]).status.success());
    dir
}

fn committed_history(dir: &Path) {
    fs::write(dir.join("f.txt"), b"one\n").unwrap();
    assert!(git2(dir, &["add", "--all"]).status.success());
    assert!(git2(dir, &["commit", "-m", "base"]).status.success());
    fs::write(dir.join("g.txt"), b"two\n").unwrap();
    assert!(git2(dir, &["add", "--all"]).status.success());
    assert!(git2(dir, &["commit", "-m", "second"]).status.success());
}

#[test]
fn cli_amend_flags_output_and_oplog() {
    let dir = init_repo();

    // Unborn HEAD refuses to amend.
    let unborn = git2(dir.path(), &["commit", "--amend", "-m", "nothing"]);
    assert!(!unborn.status.success());
    assert!(
        String::from_utf8_lossy(&unborn.stderr).contains("nothing to amend"),
        "{}",
        String::from_utf8_lossy(&unborn.stderr)
    );

    committed_history(dir.path());
    let before = String::from_utf8(git(dir.path(), &["rev-parse", "HEAD"]).stdout)
        .unwrap()
        .trim()
        .to_owned();

    // Exactly one of -m or --no-edit is required.
    for (args, expected) in [
        (
            vec!["commit", "--amend"],
            "requires exactly one of -m <message> or --no-edit",
        ),
        (
            vec!["commit", "--amend", "-m", "both", "--no-edit"],
            "requires exactly one of -m <message> or --no-edit",
        ),
        (vec!["commit", "--no-edit"], "--no-edit requires --amend"),
    ] {
        let result = git2(dir.path(), &args);
        assert!(!result.status.success(), "{args:?} should fail");
        assert!(
            String::from_utf8_lossy(&result.stderr).contains(expected),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(
            String::from_utf8(git(dir.path(), &["rev-parse", "HEAD"]).stdout)
                .unwrap()
                .trim(),
            before.as_str()
        );
    }

    // --no-edit keeps the original message and author line.
    let no_edit = git2(dir.path(), &["commit", "--amend", "--no-edit"]);
    assert!(
        no_edit.status.success(),
        "{}",
        String::from_utf8_lossy(&no_edit.stderr)
    );
    let line = String::from_utf8_lossy(&no_edit.stdout).into_owned();
    assert!(line.starts_with("amended "), "{line}");
    assert!(
        line.contains(" (tree ") && line.contains(" at view ") && line.contains(" as operation ")
    );
    let cat = String::from_utf8(git(dir.path(), &["cat-file", "commit", "HEAD"]).stdout).unwrap();
    assert!(cat.contains("author Author <author@example.invalid> "));
    assert!(cat.ends_with("\n\nsecond\n"));

    // -m changes the message and prints the same style.
    let with_message = git2(dir.path(), &["commit", "--amend", "-m", "cli amended"]);
    assert!(
        with_message.status.success(),
        "{}",
        String::from_utf8_lossy(&with_message.stderr)
    );
    assert!(String::from_utf8_lossy(&with_message.stdout).starts_with("amended "));
    let cat = String::from_utf8(git(dir.path(), &["cat-file", "commit", "HEAD"]).stdout).unwrap();
    assert!(cat.ends_with("\n\ncli amended\n"));

    // Plain `commit -m` remains unchanged.
    fs::write(dir.path().join("h.txt"), b"three\n").unwrap();
    assert!(git2(dir.path(), &["add", "--all"]).status.success());
    let plain = git2(dir.path(), &["commit", "-m", "plain commit"]);
    assert!(
        plain.status.success(),
        "{}",
        String::from_utf8_lossy(&plain.stderr)
    );
    assert!(String::from_utf8_lossy(&plain.stdout).starts_with("committed "));

    let oplog = String::from_utf8(git2(dir.path(), &["oplog"]).stdout).unwrap();
    assert!(oplog.contains("git2:commit --amend"), "{oplog}");
    assert!(oplog.contains(" git2:commit "), "{oplog}");
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_amend_resolves_committer_environment_and_runs_offline() {
    let dir = init_repo();
    fs::write(dir.path().join("f.txt"), b"one\n").unwrap();
    assert!(git2(dir.path(), &["add", "--all"]).status.success());
    assert!(
        git2_isolated(
            dir.path(),
            &["commit", "-m", "base"],
            &[
                ("GIT_AUTHOR_NAME", "Author"),
                ("GIT_AUTHOR_EMAIL", "author@example.invalid"),
                ("GIT_AUTHOR_DATE", "1700000000 +0000"),
                ("GIT_COMMITTER_NAME", "Committer"),
                ("GIT_COMMITTER_EMAIL", "committer@example.invalid"),
                ("GIT_COMMITTER_DATE", "1700000000 +0000"),
            ],
        )
        .status
        .success()
    );

    fs::write(dir.path().join("g.txt"), b"two\n").unwrap();
    assert!(git2(dir.path(), &["add", "--all"]).status.success());
    let amended = git2_isolated(
        dir.path(),
        &["commit", "--amend", "-m", "offline amend"],
        &[
            ("GIT_AUTHOR_NAME", "Ignored Author"),
            ("GIT_AUTHOR_EMAIL", "ignored@example.invalid"),
            ("GIT_AUTHOR_DATE", "1600000000 +0000"),
            ("GIT_COMMITTER_NAME", "New Committer"),
            ("GIT_COMMITTER_EMAIL", "new@example.invalid"),
            ("GIT_COMMITTER_DATE", "1800000000 -0730"),
            ("PATH", ""),
        ],
    );
    assert!(
        amended.status.success(),
        "{}",
        String::from_utf8_lossy(&amended.stderr)
    );
    let cat = String::from_utf8(git(dir.path(), &["cat-file", "commit", "HEAD"]).stdout).unwrap();
    assert!(cat.contains("author Author <author@example.invalid> 1700000000 +0000\n"));
    assert!(cat.contains("committer New Committer <new@example.invalid> 1800000000 -0730\n"));
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_amend_abort_failpoints_recover_rollback_and_undo() {
    for failpoint in [
        "abort:after_prepare",
        "abort:before_action:0",
        "abort:after_action:0",
        "abort:before_finalize",
        "abort:after_operation_write",
        "abort:after_head_selection",
        "abort:before_pending_cleanup",
    ] {
        let dir = init_repo();
        committed_history(dir.path());
        fs::write(dir.path().join("h.txt"), b"three\n").unwrap();
        assert!(git2(dir.path(), &["add", "--all"]).status.success());

        let killed = git2_isolated(
            dir.path(),
            &["commit", "--amend", "-m", "crash amend"],
            &[
                ("GIT_AUTHOR_NAME", "Author"),
                ("GIT_AUTHOR_EMAIL", "author@example.invalid"),
                ("GIT_COMMITTER_NAME", "Committer"),
                ("GIT_COMMITTER_EMAIL", "committer@example.invalid"),
                ("GIT2_TEST_FAILPOINT", failpoint),
            ],
        );
        assert!(
            !killed.status.success(),
            "{failpoint} should abort the amend process"
        );
        assert!(!git2(dir.path(), &["log"]).status.success());
        let status = git2(dir.path(), &["recover", "--status"]);
        assert!(status.status.success());
        assert!(
            String::from_utf8_lossy(&status.stdout).contains("command: commit --amend"),
            "{}",
            String::from_utf8_lossy(&status.stdout)
        );

        if failpoint == "abort:after_prepare" {
            let rollback = git2(dir.path(), &["recover", "--rollback"]);
            assert!(
                rollback.status.success(),
                "{}",
                String::from_utf8_lossy(&rollback.stderr)
            );
            let log = String::from_utf8(git2(dir.path(), &["log"]).stdout).unwrap();
            assert!(!log.contains("crash amend"));
            assert!(log.contains("second"));
        } else {
            let recovered = git2(dir.path(), &["recover"]);
            assert!(
                recovered.status.success(),
                "{}",
                String::from_utf8_lossy(&recovered.stderr)
            );
            let log = String::from_utf8(git2(dir.path(), &["log"]).stdout).unwrap();
            assert!(log.contains("crash amend"));
            let undone = git2(dir.path(), &["undo"]);
            assert!(
                undone.status.success(),
                "{}",
                String::from_utf8_lossy(&undone.stderr)
            );
            let log = String::from_utf8(git2(dir.path(), &["log"]).stdout).unwrap();
            assert!(!log.contains("crash amend"));
            assert!(log.contains("second"));
        }
        git(dir.path(), &["fsck", "--full", "--strict"]);
    }
}
