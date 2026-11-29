#![cfg(unix)]

//! End-to-end CLI behavior and crash recovery for SHA-256 object-format repositories.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn isolated(directory: &Path, arguments: &[&str], environment: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_git2"));
    command
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Author")
        .env("GIT_AUTHOR_EMAIL", "author@example.invalid")
        .env("GIT_COMMITTER_NAME", "Committer")
        .env("GIT_COMMITTER_EMAIL", "committer@example.invalid");
    for (name, value) in environment {
        command.env(name, value);
    }
    command.output().expect("run git2")
}

fn git2(directory: &Path, arguments: &[&str]) -> Output {
    isolated(directory, arguments, &[])
}

fn git2_failpoint(directory: &Path, arguments: &[&str], failpoint: &str) -> Output {
    isolated(directory, arguments, &[("GIT2_TEST_FAILPOINT", failpoint)])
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
        .output()
        .expect("git must be installed");
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn init_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(
        dir.path(),
        &["init", "--quiet", "-b", "main", "--object-format=sha256"],
    );
    git(dir.path(), &["config", "user.name", "Cfg"]);
    git(dir.path(), &["config", "user.email", "cfg@example.invalid"]);
    assert!(git2(dir.path(), &["adopt"]).status.success());
    dir
}

fn commit_one(dir: &Path, message: &str) {
    fs::write(dir.join("a.txt"), format!("{message}\n").into_bytes()).unwrap();
    assert!(git2(dir, &["add", "--all"]).status.success());
    assert!(git2(dir, &["commit", "-m", message]).status.success());
}

fn head(dir: &Path) -> String {
    String::from_utf8(git(dir, &["rev-parse", "HEAD"]).stdout)
        .unwrap()
        .trim()
        .to_owned()
}

fn status_z(dir: &Path) -> Vec<u8> {
    git(dir, &["status", "--porcelain=v1", "-z"]).stdout
}

fn ls_files_z(dir: &Path) -> Vec<u8> {
    git(dir, &["ls-files", "--stage", "-z"]).stdout
}

#[test]
fn cli_sha256_workflow_prints_64_hex_ids_and_matches_git() {
    let dir = init_repo();
    commit_one(dir.path(), "base");
    let output = git2(dir.path(), &["commit", "-m", "base"]);
    assert!(!output.status.success());
    assert_eq!(head(dir.path()).len(), 64);

    let log = git2(dir.path(), &["log", "-n", "5"]);
    assert!(log.status.success());
    let stdout = String::from_utf8(log.stdout).unwrap();
    assert!(stdout.contains(&head(dir.path())));

    let diff = git2(dir.path(), &["diff"]);
    assert!(diff.status.success());
    let shown = git2(dir.path(), &["show", "HEAD"]);
    assert!(shown.status.success());

    let tag = git2(dir.path(), &["tag", "-a", "v1", "-m", "annotated"]);
    assert!(
        tag.status.success(),
        "{}",
        String::from_utf8_lossy(&tag.stderr)
    );
    assert!(
        git2(dir.path(), &["tag", "-l"])
            .stdout
            .windows(2)
            .any(|w| w == b"v1")
    );

    let branch = git2(dir.path(), &["branch", "feature"]);
    assert!(branch.status.success());
    let stdout = String::from_utf8(branch.stdout).unwrap();
    assert!(stdout.contains(&head(dir.path())[..7]));
    assert!(git2(dir.path(), &["switch", "feature"]).status.success());
    assert!(
        git2(dir.path(), &["reset", "--hard", "HEAD~0"])
            .status
            .success()
    );
    assert!(git2(dir.path(), &["undo"]).status.success());
    assert!(git2(dir.path(), &["redo"]).status.success());
    assert!(git2(dir.path(), &["storage"]).status.success());
    assert!(git2(dir.path(), &["gc", "--dry-run"]).status.success());
    assert_eq!(
        status_z(dir.path()),
        git(dir.path(), &["status", "--porcelain=v1", "-z"]).stdout
    );
    assert_eq!(
        ls_files_z(dir.path()),
        git(dir.path(), &["ls-files", "--stage", "-z"]).stdout
    );
    assert!(
        git(dir.path(), &["fsck", "--full", "--strict"])
            .status
            .success()
    );
}

#[test]
fn cli_compat_object_format_is_refused_without_writes() {
    let dir = tempfile::tempdir().unwrap();
    git(
        dir.path(),
        &["init", "--quiet", "-b", "main", "--object-format=sha256"],
    );
    git(
        dir.path(),
        &["config", "extensions.compatObjectFormat", "sha1"],
    );
    let output = git2(dir.path(), &["adopt"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("compatObjectFormat"), "stderr: {stderr}");
    assert!(!dir.path().join(".git/git2").exists());
}

#[cfg(debug_assertions)]
#[test]
fn cli_sha256_commit_failpoints_recover_or_roll_back() {
    for failpoint in [
        "abort:after_prepare",
        "abort:before_action:0",
        "abort:after_action:0",
        "abort:before_finalize",
        "abort:after_head_selection",
    ] {
        let dir = init_repo();
        commit_one(dir.path(), "base");
        let before_head = head(dir.path());
        let before_status = status_z(dir.path());
        let before_index = ls_files_z(dir.path());
        fs::write(dir.path().join("a.txt"), b"crashed\n").unwrap();
        assert!(git2(dir.path(), &["add", "--all"]).status.success());

        let crashed = git2_failpoint(dir.path(), &["commit", "-m", "crashed"], failpoint);
        assert!(
            !crashed.status.success(),
            "{failpoint} should abort the commit"
        );
        let status = git2(dir.path(), &["recover", "--status"]);
        assert!(
            status.status.success(),
            "{failpoint}: recover --status failed"
        );

        if failpoint == "abort:after_prepare" {
            let rolled = git2(dir.path(), &["recover", "--rollback"]);
            assert!(rolled.status.success(), "{failpoint}: rollback failed");
            assert_eq!(head(dir.path()), before_head);
        } else {
            let recovered = git2(dir.path(), &["recover"]);
            assert!(
                recovered.status.success(),
                "{failpoint}: recover failed: {}",
                String::from_utf8_lossy(&recovered.stderr)
            );
            assert_eq!(head(dir.path()).len(), 64);
        }
        assert!(!dir.path().join(".git/git2/pending/active").exists());
        assert!(
            git(dir.path(), &["fsck", "--full", "--strict"])
                .status
                .success()
        );
        assert_eq!(
            status_z(dir.path()),
            git(dir.path(), &["status", "--porcelain=v1", "-z"]).stdout
        );
        assert_eq!(
            ls_files_z(dir.path()),
            git(dir.path(), &["ls-files", "--stage", "-z"]).stdout
        );
        let _ = (before_status, before_index);
    }
}

#[cfg(debug_assertions)]
#[test]
fn cli_sha256_switch_failpoints_recover_or_roll_back() {
    for failpoint in [
        "abort:after_prepare",
        "abort:before_action:0",
        "abort:after_action:0",
        "abort:before_finalize",
        "abort:after_head_selection",
    ] {
        let dir = init_repo();
        commit_one(dir.path(), "base");
        let before_head = head(dir.path());
        assert!(git2(dir.path(), &["branch", "feature"]).status.success());

        let crashed = git2_failpoint(dir.path(), &["switch", "feature"], failpoint);
        assert!(
            !crashed.status.success(),
            "{failpoint} should abort the switch"
        );
        let status = git2(dir.path(), &["recover", "--status"]);
        assert!(
            status.status.success(),
            "{failpoint}: recover --status failed"
        );

        if failpoint == "abort:after_prepare" {
            let rolled = git2(dir.path(), &["recover", "--rollback"]);
            assert!(rolled.status.success(), "{failpoint}: rollback failed");
        } else {
            let recovered = git2(dir.path(), &["recover"]);
            assert!(
                recovered.status.success(),
                "{failpoint}: recover failed: {}",
                String::from_utf8_lossy(&recovered.stderr)
            );
        }
        assert!(!dir.path().join(".git/git2/pending/active").exists());
        assert_eq!(head(dir.path()).len(), 64);
        if failpoint == "abort:after_prepare" {
            assert_eq!(head(dir.path()), before_head);
        }
        assert!(
            git(dir.path(), &["fsck", "--full", "--strict"])
                .status
                .success()
        );
        assert_eq!(
            status_z(dir.path()),
            git(dir.path(), &["status", "--porcelain=v1", "-z"]).stdout
        );
        assert_eq!(
            ls_files_z(dir.path()),
            git(dir.path(), &["ls-files", "--stage", "-z"]).stdout
        );
    }
}
