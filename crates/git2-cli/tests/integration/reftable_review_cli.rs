//! Permanent CLI regressions for the R3 reftable review.
//!
//! Each case covers a bug that the review proved with a failing test.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn git2(directory: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_git2"))
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Reftable Test")
        .env("GIT_AUTHOR_EMAIL", "reftable@example.invalid")
        .env("GIT_COMMITTER_NAME", "Reftable Test")
        .env("GIT_COMMITTER_EMAIL", "reftable@example.invalid")
        .output()
        .expect("run git2")
}

fn git2_ok(directory: &Path, arguments: &[&str]) -> Vec<u8> {
    let output = git2(directory, arguments);
    assert!(
        output.status.success(),
        "git2 {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Reftable Test")
        .env("GIT_AUTHOR_EMAIL", "reftable@example.invalid")
        .env("GIT_COMMITTER_NAME", "Reftable Test")
        .env("GIT_COMMITTER_EMAIL", "reftable@example.invalid")
        .output()
        .expect("run git")
}

fn git_ok(directory: &Path, arguments: &[&str]) -> Vec<u8> {
    let output = git(directory, arguments);
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git_text(directory: &Path, arguments: &[&str]) -> String {
    String::from_utf8(git_ok(directory, arguments)).unwrap()
}

/// `HEAD@{N}` must use the HEAD reflog. The reftable resolver follows HEAD to the checked-out
/// branch and then reads the branch reflog, so the second-newest HEAD position is missing.
#[test]
fn reftable_log_head_reflog_selector_uses_head_history() {
    let directory = tempfile::tempdir().unwrap();
    let repo = directory.path();
    git_ok(
        repo,
        &["init", "--quiet", "-b", "main", "--ref-format=reftable"],
    );
    git_ok(repo, &["config", "user.name", "Reftable Test"]);
    git_ok(repo, &["config", "user.email", "reftable@example.invalid"]);
    fs::write(repo.join("file.txt"), b"one\n").unwrap();
    git_ok(repo, &["add", "file.txt"]);
    git_ok(repo, &["commit", "--quiet", "-m", "one"]);
    fs::write(repo.join("file.txt"), b"two\n").unwrap();
    git_ok(repo, &["add", "file.txt"]);
    git_ok(repo, &["commit", "--quiet", "-m", "two"]);
    git_ok(repo, &["branch", "side", "HEAD~1"]);
    git_ok(repo, &["switch", "--quiet", "side"]);
    git2_ok(repo, &["adopt"]);

    let expected = git_text(repo, &["rev-parse", "--verify", "HEAD@{1}"]);
    let ours = git2(repo, &["log", "-n1", "--format=%H", "HEAD@{1}"]);
    assert!(
        ours.status.success(),
        "Git resolves HEAD@{{1}} to {}; git2 failed:\n{}",
        expected.trim(),
        String::from_utf8_lossy(&ours.stderr)
    );
    assert_eq!(String::from_utf8(ours.stdout).unwrap(), expected);
}

/// `@{-1}` is resolved from the HEAD reflog by Git. The reftable resolver only understands
/// numeric `@{N}` selectors and then falls through to gix, which cannot read reftable logs.
#[test]
fn reftable_log_previous_branch_selector_resolves() {
    let directory = tempfile::tempdir().unwrap();
    let repo = directory.path();
    git_ok(
        repo,
        &["init", "--quiet", "-b", "main", "--ref-format=reftable"],
    );
    git_ok(repo, &["config", "user.name", "Reftable Test"]);
    git_ok(repo, &["config", "user.email", "reftable@example.invalid"]);
    fs::write(repo.join("file.txt"), b"one\n").unwrap();
    git_ok(repo, &["add", "file.txt"]);
    git_ok(repo, &["commit", "--quiet", "-m", "one"]);
    git_ok(repo, &["switch", "--quiet", "-c", "side"]);
    git_ok(repo, &["switch", "--quiet", "main"]);
    git2_ok(repo, &["adopt"]);

    let expected = git_text(repo, &["rev-parse", "--verify", "@{-1}"]);
    let ours = git2(repo, &["log", "-n1", "--format=%H", "@{-1}"]);
    assert!(
        ours.status.success(),
        "Git resolves @{{-1}} to {}; git2 failed:\n{}",
        expected.trim(),
        String::from_utf8_lossy(&ours.stderr)
    );
    assert_eq!(String::from_utf8(ours.stdout).unwrap(), expected);
}

/// Git encodes a reftable rename as a log deletion plus a creation under the new name. git2
/// only copies the old entries, so the reflog selector numbering differs from Git.
#[test]
fn reftable_branch_rename_keeps_git_reflog_selectors() {
    let directory = tempfile::tempdir().unwrap();
    let repo = directory.path();
    git_ok(
        repo,
        &["init", "--quiet", "-b", "main", "--ref-format=reftable"],
    );
    git_ok(repo, &["config", "user.name", "Reftable Test"]);
    git_ok(repo, &["config", "user.email", "reftable@example.invalid"]);
    fs::write(repo.join("file.txt"), b"one\n").unwrap();
    git_ok(repo, &["add", "file.txt"]);
    git_ok(repo, &["commit", "--quiet", "-m", "one"]);
    git_ok(repo, &["branch", "old"]);
    git_ok(repo, &["switch", "--quiet", "old"]);
    fs::write(repo.join("file.txt"), b"two\n").unwrap();
    git_ok(repo, &["add", "file.txt"]);
    git_ok(repo, &["commit", "--quiet", "-m", "two"]);
    let two = git_text(repo, &["rev-parse", "HEAD"]);
    let one = git_text(repo, &["rev-parse", "HEAD~1"]);
    git_ok(repo, &["switch", "--quiet", "main"]);
    git2_ok(repo, &["adopt"]);

    git2_ok(repo, &["branch", "-m", "old", "renamed"]);

    // Git encodes the rename as deletion+creation, so @{2} is the moved branch tip.
    let selector = git(repo, &["rev-parse", "--verify", "refs/heads/renamed@{2}"]);
    assert!(
        selector.status.success(),
        "Git's reftable rename leaves refs/heads/renamed@{{2}} resolvable, git2 wrote:\n{}",
        String::from_utf8_lossy(&selector.stderr)
    );
    assert_eq!(
        String::from_utf8(selector.stdout).unwrap(),
        two,
        "@{{2}} must be the renamed branch tip, not the creation entry"
    );
    // The creation and zero-new-oid deletion precede the copied history, and @{3} is the old
    // creation entry, exactly like Git's own `git branch -m`.
    for index in 0..=2 {
        assert_eq!(
            git_text(
                repo,
                &["rev-parse", &format!("refs/heads/renamed@{{{index}}}")]
            ),
            two,
            "@{{{index}}} must be the renamed tip"
        );
    }
    assert_eq!(
        git_text(repo, &["rev-parse", "refs/heads/renamed@{3}"]),
        one,
        "@{{3}} must be the copied creation entry"
    );
    let reflog = git_text(
        repo,
        &["reflog", "show", "--format=%H %gs", "refs/heads/renamed"],
    );
    assert_eq!(
        reflog,
        format!(
            "{} Branch: renamed refs/heads/old to refs/heads/renamed\n{} commit: two\n{} branch: Created from main\n",
            two.trim_end(),
            two.trim_end(),
            one.trim_end()
        ),
        "git2's rename reflog must match Git's hidden-deletion view"
    );
}

/// Git writes a rename log deletion entry (old id set, new id zero) under the new ref.
/// `prepare_reftable_anchor` treats it as a normal entry and returns the zero object id.
#[test]
fn reftable_log_reads_git_rename_deletion_entry() {
    let directory = tempfile::tempdir().unwrap();
    let repo = directory.path();
    git_ok(
        repo,
        &["init", "--quiet", "-b", "main", "--ref-format=reftable"],
    );
    git_ok(repo, &["config", "user.name", "Reftable Test"]);
    git_ok(repo, &["config", "user.email", "reftable@example.invalid"]);
    fs::write(repo.join("file.txt"), b"one\n").unwrap();
    git_ok(repo, &["add", "file.txt"]);
    git_ok(repo, &["commit", "--quiet", "-m", "one"]);
    git_ok(repo, &["branch", "old"]);
    git_ok(repo, &["switch", "--quiet", "old"]);
    fs::write(repo.join("file.txt"), b"two\n").unwrap();
    git_ok(repo, &["add", "file.txt"]);
    git_ok(repo, &["commit", "--quiet", "-m", "two"]);
    git_ok(repo, &["switch", "--quiet", "main"]);
    // Real Git writes the deletion/creation rename records that git2 must decode.
    git_ok(repo, &["branch", "-m", "old", "new"]);
    git2_ok(repo, &["adopt"]);

    let expected = git_text(repo, &["rev-parse", "refs/heads/new@{1}"]);
    let ours = git2(repo, &["log", "-n1", "--format=%H", "refs/heads/new@{1}"]);
    assert!(
        ours.status.success(),
        "Git resolves refs/heads/new@{{1}} to {}; git2 failed:\n{}",
        expected.trim(),
        String::from_utf8_lossy(&ours.stderr)
    );
    assert_eq!(String::from_utf8(ours.stdout).unwrap(), expected);
}

/// On an unborn branch there is no HEAD commit, so `reftable_head_tree` returns `None` and
/// the index-vs-empty-tree side of status is skipped. Staged files disappear from output.
#[test]
fn reftable_status_reports_staged_files_on_unborn_branch() {
    let directory = tempfile::tempdir().unwrap();
    let repo = directory.path();
    git_ok(
        repo,
        &["init", "--quiet", "-b", "main", "--ref-format=reftable"],
    );
    git_ok(repo, &["config", "user.name", "Reftable Test"]);
    git_ok(repo, &["config", "user.email", "reftable@example.invalid"]);
    git2_ok(repo, &["adopt"]);
    fs::write(repo.join("file.txt"), b"new\n").unwrap();
    git_ok(repo, &["add", "file.txt"]);

    let ours = git2_ok(repo, &["status", "--porcelain=v1"]);
    let theirs = git_ok(repo, &["status", "--porcelain=v1"]);
    assert_eq!(
        String::from_utf8_lossy(&ours),
        String::from_utf8_lossy(&theirs),
        "a staged file on an unborn branch must be reported"
    );
}

/// `status` in a reftable repository uses a no-op submodule resolver, so a checked-out
/// submodule that points at a different commit than the gitlink is reported as clean.
#[test]
fn reftable_status_reports_modified_submodule() {
    let outer = tempfile::tempdir().unwrap();
    let sub = outer.path().join("sub");
    git_ok(
        outer.path(),
        &["init", "--quiet", "-b", "main", sub.to_str().unwrap()],
    );
    git_ok(&sub, &["config", "user.name", "Reftable Test"]);
    git_ok(&sub, &["config", "user.email", "reftable@example.invalid"]);
    fs::write(sub.join("file.txt"), b"one\n").unwrap();
    git_ok(&sub, &["add", "file.txt"]);
    git_ok(&sub, &["commit", "--quiet", "-m", "one"]);
    fs::write(sub.join("file.txt"), b"two\n").unwrap();
    git_ok(&sub, &["add", "file.txt"]);
    git_ok(&sub, &["commit", "--quiet", "-m", "two"]);

    let parent = outer.path().join("parent");
    git_ok(
        outer.path(),
        &[
            "init",
            "--quiet",
            "-b",
            "main",
            "--ref-format=reftable",
            parent.to_str().unwrap(),
        ],
    );
    git_ok(&parent, &["config", "user.name", "Reftable Test"]);
    git_ok(
        &parent,
        &["config", "user.email", "reftable@example.invalid"],
    );
    fs::write(parent.join("root.txt"), b"root\n").unwrap();
    git_ok(&parent, &["add", "root.txt"]);
    git_ok(&parent, &["commit", "--quiet", "-m", "root"]);
    git_ok(
        &parent,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--quiet",
            "../sub",
            "sub",
        ],
    );
    git_ok(&parent, &["commit", "--quiet", "-m", "add submodule"]);
    git2_ok(&parent, &["adopt"]);

    git_ok(&parent.join("sub"), &["checkout", "--quiet", "HEAD~1"]);

    let ours = git2_ok(&parent, &["status", "--porcelain=v1"]);
    let theirs = git_ok(&parent, &["status", "--porcelain=v1"]);
    assert_eq!(
        String::from_utf8_lossy(&ours),
        String::from_utf8_lossy(&theirs),
        "a checked-out commit that differs from the gitlink must be reported"
    );
}

/// Git accepts a reflog message larger than 4 KiB; the fixed 4 KiB `BlockWriter` cap rejects
/// the same commit, after the pending journal has already been written.
#[test]
fn reftable_commit_accepts_long_commit_subject() {
    let directory = tempfile::tempdir().unwrap();
    let repo = directory.path();
    git_ok(
        repo,
        &["init", "--quiet", "-b", "main", "--ref-format=reftable"],
    );
    git_ok(repo, &["config", "user.name", "Reftable Test"]);
    git_ok(repo, &["config", "user.email", "reftable@example.invalid"]);
    fs::write(repo.join("file.txt"), b"base\n").unwrap();
    git_ok(repo, &["add", "file.txt"]);
    git_ok(repo, &["commit", "--quiet", "-m", "initial"]);
    git2_ok(repo, &["adopt"]);
    fs::write(repo.join("file.txt"), b"changed\n").unwrap();
    git_ok(repo, &["add", "file.txt"]);

    let subject = "x".repeat(5_000);
    let commit = git2(repo, &["commit", "-m", subject.as_str()]);
    assert!(
        commit.status.success(),
        "git2 rejected a long commit subject that Git accepts:\n{}",
        String::from_utf8_lossy(&commit.stderr)
    );
    let logged = git_text(repo, &["log", "-1", "--format=%s"]);
    assert_eq!(logged.trim_end().len(), subject.len());
}
