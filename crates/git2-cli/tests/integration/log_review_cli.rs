//! Regression tests for the RV4 review findings (`log -g`, tree-diff ranges, and caches).
//!
//! Every test compares `git2` against real Git and covers a bug that was observed on the
//! reviewed revision.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Command, Output};

fn run(binary: &Path, directory: &Path, arguments: &[OsString]) -> Output {
    Command::new(binary)
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("TZ", "UTC")
        .env("LC_ALL", "C")
        .env("GIT_AUTHOR_NAME", "A U Thor")
        .env("GIT_AUTHOR_EMAIL", "author@example.invalid")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_NAME", "C O Mitter")
        .env("GIT_COMMITTER_EMAIL", "committer@example.invalid")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .output()
        .expect("spawn process")
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let arguments: Vec<OsString> = arguments.iter().map(OsString::from).collect();
    run(Path::new("git"), directory, &arguments)
}

fn git_ok(directory: &Path, arguments: &[&str]) -> Output {
    let output = git(directory, arguments);
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn git2(directory: &Path, arguments: &[&str]) -> Output {
    let arguments: Vec<OsString> = arguments.iter().map(OsString::from).collect();
    run(Path::new(env!("CARGO_BIN_EXE_git2")), directory, &arguments)
}

fn compare(directory: &Path, arguments: &[&str]) {
    let expected = git(directory, arguments);
    assert!(
        expected.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&expected.stderr)
    );
    let actual = git2(directory, arguments);
    assert!(
        actual.status.success(),
        "git2 {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(
        actual.stdout,
        expected.stdout,
        "git2 {arguments:?} differed:\n{}",
        String::from_utf8_lossy(&actual.stdout)
    );
}

fn init(directory: &Path, extra: &[&str]) {
    let mut arguments = vec!["init", "--quiet", "-b", "main"];
    arguments.extend_from_slice(extra);
    git_ok(directory, &arguments);
    git_ok(directory, &["config", "user.name", "A U Thor"]);
    git_ok(
        directory,
        &["config", "user.email", "author@example.invalid"],
    );
}

fn write(directory: &Path, path: &str, contents: &[u8]) {
    let target = directory.join(path);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(target, contents).unwrap();
}

fn commit(directory: &Path, message: &str) -> String {
    git_ok(directory, &["add", "-A"]);
    git_ok(directory, &["commit", "--quiet", "-m", message]);
    String::from_utf8(git_ok(directory, &["rev-parse", "HEAD"]).stdout)
        .unwrap()
        .trim()
        .to_owned()
}

/// A reflog line written by `git update-ref` without `-m` has no message tab.
/// Git prints it with an empty message; git2 refuses the whole walk.
#[test]
fn reflog_walk_accepts_reflog_line_without_message_tab() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init(root, &[]);
    write(root, "a", b"a\n");
    let first = commit(root, "one");
    write(root, "b", b"b\n");
    commit(root, "two");

    git_ok(root, &["update-ref", "HEAD", &first]);
    let line = fs::read(root.join(".git/logs/HEAD")).unwrap();
    assert!(
        line.split(|&byte| byte == b'\n')
            .any(|line| !line.is_empty() && !line.contains(&b'\t')),
        "fixture must contain a reflog line without a message tab"
    );

    compare(root, &["log", "-g", "--oneline"]);
    compare(root, &["log", "-g", "--all", "--oneline"]);
}

/// Git ignores a torn final reflog line; git2 refuses the entire log.
#[test]
fn reflog_walk_ignores_truncated_final_line() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init(root, &[]);
    write(root, "a", b"a\n");
    commit(root, "one");
    write(root, "b", b"b\n");
    commit(root, "two");

    let log = root.join(".git/logs/refs/heads/main");
    let mut bytes = fs::read(&log).unwrap();
    bytes.truncate(bytes.len() - 3);
    fs::write(&log, &bytes).unwrap();

    compare(root, &["log", "-g", "main", "--oneline"]);
}

/// A merge is TREESAME to a parent that contains the path, so Git omits it even
/// when the first parent does not contain that path. git2 checks only the first parent.
#[test]
fn reflog_walk_path_filter_checks_all_merge_parents() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init(root, &[]);
    write(root, "a", b"a\n");
    commit(root, "base");
    git_ok(root, &["checkout", "--quiet", "-b", "side"]);
    write(root, "s", b"s\n");
    commit(root, "side");
    git_ok(root, &["checkout", "--quiet", "main"]);
    write(root, "m", b"m\n");
    commit(root, "main");
    git_ok(
        root,
        &["merge", "--quiet", "--no-ff", "side", "-m", "merge side"],
    );

    let expected = git(root, &["log", "-g", "--oneline", "--", "s"]);
    assert!(expected.status.success());
    assert!(
        !String::from_utf8_lossy(&expected.stdout).contains("merge side"),
        "git must simplify the merge away for -- s: {}",
        String::from_utf8_lossy(&expected.stdout)
    );
    let actual = git2(root, &["log", "-g", "--oneline", "--", "s"]);
    assert!(
        actual.status.success(),
        "git2 failed: {}",
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(
        actual.stdout,
        expected.stdout,
        "git2 kept a merge that is TREESAME to its second parent:\n{}",
        String::from_utf8_lossy(&actual.stdout)
    );
}

/// In a linked worktree Git still enumerates branch reflogs for `--branches`.
/// git2's enumeration starts at `refs`, which the metadata router keeps per-worktree.
#[test]
fn reflog_walk_branch_sources_in_linked_worktree() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repository = root.join("repo");
    fs::create_dir(&repository).unwrap();
    init(&repository, &[]);
    write(&repository, "a", b"a\n");
    commit(&repository, "one");
    git_ok(&repository, &["branch", "side"]);
    let linked = root.join("linked");
    git_ok(
        &repository,
        &[
            "worktree",
            "add",
            "--quiet",
            linked.to_str().unwrap(),
            "side",
        ],
    );

    compare(&linked, &["log", "-g", "--branches", "--oneline"]);
}

/// `@{N}` without a ref names the current branch's reflog, not HEAD's.
#[test]
fn reflog_at_selector_uses_current_branch() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init(root, &[]);
    write(root, "a", b"a\n");
    commit(root, "one");
    git_ok(root, &["branch", "topic"]);
    write(root, "b", b"b\n");
    commit(root, "two");
    git_ok(root, &["checkout", "--quiet", "topic"]);
    write(root, "c", b"c\n");
    commit(root, "three");

    compare(root, &["log", "-g", "@{1}", "--oneline"]);
    compare(root, &["log", "-g", "@{0}", "--format=%gd|%gD|%gs"]);
}

/// Git's `%gN`/`%gE` are the mailmap-aware reflog identity placeholders.
#[test]
fn reflog_format_supports_uppercase_identity_placeholders() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init(root, &[]);
    write(root, "a", b"a\n");
    commit(root, "one");

    compare(root, &["log", "-g", "-n", "1", "--format=%gN|%gE|%gn|%ge"]);
}

/// Uppercase `%gN`/`%gE` apply `.mailmap`, lowercase `%gn`/`%ge` keep the raw reflog identity.
#[test]
fn reflog_format_uppercase_identity_applies_mailmap() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init(root, &[]);
    write(root, "a", b"a\n");
    commit(root, "one");
    write(
        root,
        ".mailmap",
        b"Proper Name <proper@example.invalid> C O Mitter <committer@example.invalid>\n",
    );

    compare(root, &["log", "-g", "-n", "1", "--format=%gN|%gE|%gn|%ge"]);
}

/// A rename in reftable is stored as a zero-new-oid deletion plus a zero-old-oid
/// creation. Git keeps the deletion as a reflog slot; git2 drops it and renumbers.
#[test]
fn reflog_walk_reftable_renamed_branch_preserves_selector_indices() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init(root, &["--ref-format=reftable"]);
    write(root, "a", b"a\n");
    commit(root, "one");
    git_ok(root, &["branch", "old"]);
    git_ok(root, &["branch", "-m", "old", "new"]);

    let expected = git(root, &["log", "-g", "new", "--oneline"]);
    assert!(expected.status.success());
    assert!(
        String::from_utf8_lossy(&expected.stdout).contains("new@{2}"),
        "fixture must have a reflog index gap: {}",
        String::from_utf8_lossy(&expected.stdout)
    );
    compare(root, &["log", "-g", "new", "--oneline"]);
}

/// Git emits duplicate reflog entries for a duplicate ref argument; git2 deduplicates.
#[test]
fn reflog_walk_keeps_duplicate_revision_arguments() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init(root, &[]);
    write(root, "a", b"a\n");
    commit(root, "one");

    compare(root, &["log", "-g", "main", "main", "--oneline"]);
}

/// `git diff --raw <commit> <commit>` prints both object ids; git2 treats the second
/// side as a worktree and prints all-zero new ids.
#[test]
fn diff_raw_commit_range_prints_new_object_ids() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init(root, &[]);
    write(root, "a", b"one\n");
    commit(root, "one");
    write(root, "a", b"two\n");
    write(root, "b", b"b\n");
    commit(root, "two");

    compare(root, &["diff", "--raw", "HEAD~1", "HEAD"]);
}

/// `--find-copies-harder` loads old content for unchanged files but leaves the new
/// side empty, so `prepare_patches` mistakes them for modifications.
#[test]
fn diff_copies_harder_skips_unchanged_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init(root, &[]);
    write(root, "keep", b"keep\n");
    write(root, "changed", b"v1\n");
    commit(root, "base");
    write(root, "changed", b"v2\n");
    write(root, "added", b"new\n");
    commit(root, "second");

    let expected = git(
        root,
        &[
            "diff",
            "--name-status",
            "--find-copies-harder",
            "HEAD~1",
            "HEAD",
        ],
    );
    assert!(expected.status.success());
    assert!(
        !String::from_utf8_lossy(&expected.stdout).contains("keep"),
        "git must not report an unchanged file: {}",
        String::from_utf8_lossy(&expected.stdout)
    );
    compare(
        root,
        &[
            "diff",
            "--name-status",
            "--find-copies-harder",
            "HEAD~1",
            "HEAD",
        ],
    );
}

fn compare_with_stderr(directory: &Path, arguments: &[&str]) {
    let expected = git(directory, arguments);
    assert!(
        expected.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&expected.stderr)
    );
    let actual = git2(directory, arguments);
    assert!(
        actual.status.success(),
        "git2 {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(
        actual.stdout,
        expected.stdout,
        "git2 {arguments:?} stdout differed:\n{}",
        String::from_utf8_lossy(&actual.stdout)
    );
    assert_eq!(
        actual.stderr,
        expected.stderr,
        "git2 {arguments:?} stderr differed:\n{}",
        String::from_utf8_lossy(&actual.stderr)
    );
}

/// `@{-1}` names the branch that was checked out before, and `@{u}`/`@{upstream}` name the
/// current branch's tracking ref; both must select that ref's reflog for `-g`.
#[test]
fn reflog_walk_resolves_previous_branch_and_upstream() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init(root, &[]);
    write(root, "a", b"a\n");
    commit(root, "one");
    git_ok(root, &["branch", "topic"]);
    write(root, "b", b"b\n");
    commit(root, "two");
    git_ok(root, &["checkout", "--quiet", "topic"]);
    write(root, "c", b"c\n");
    commit(root, "three");
    git_ok(root, &["checkout", "--quiet", "main"]);

    compare(root, &["log", "-g", "@{-1}", "--oneline"]);

    git_ok(root, &["remote", "add", "origin", "."]);
    git_ok(root, &["fetch", "--quiet", "origin"]);
    git_ok(root, &["config", "branch.main.remote", "origin"]);
    git_ok(root, &["config", "branch.main.merge", "refs/heads/main"]);
    for revision in ["@{u}", "@{upstream}", "main@{upstream}"] {
        compare(root, &["log", "-g", revision, "--oneline"]);
    }
}

/// A date selector older than the oldest reflog entry makes Git print a warning and no entries.
#[test]
fn reflog_walk_warns_when_date_predates_oldest_entry() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init(root, &[]);
    write(root, "a", b"a\n");
    commit(root, "one");
    write(root, "b", b"b\n");
    commit(root, "two");

    compare_with_stderr(root, &["log", "-g", "@{2001-01-01}", "--oneline"]);
    compare_with_stderr(root, &["log", "-g", "HEAD@{2001-01-01}", "--oneline"]);
    compare_with_stderr(root, &["log", "-g", "main@{2001-01-01}", "--oneline"]);
}

/// `log` accepts the raw/numstat formats and copy detection that the shared diff engine renders.
#[test]
fn log_supports_raw_numstat_and_copy_detection() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init(root, &[]);
    write(root, "keep", b"keep\n");
    write(root, "changed", b"v1\n");
    write(root, "source", b"copied content\n");
    commit(root, "base");
    write(root, "changed", b"v2\n");
    write(root, "added", b"new\n");
    write(root, "copy", b"copied content\n");
    commit(root, "second");

    for arguments in [
        &["log", "--raw", "-n", "2"][..],
        &["log", "--numstat", "-n", "2"],
        &["log", "-C", "--name-status", "-n", "2"],
        &["log", "--find-copies-harder", "--name-status", "-n", "2"],
        &["log", "--raw", "-n", "1", "--", "added"],
    ] {
        compare(root, arguments);
    }
}

/// `--all` includes every worktree's HEAD reflog, named like Git does, from any worktree.
#[test]
fn reflog_walk_all_includes_other_worktree_heads() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repository = root.join("repo");
    fs::create_dir(&repository).unwrap();
    init(&repository, &[]);
    write(&repository, "a", b"a\n");
    commit(&repository, "one");
    git_ok(&repository, &["branch", "side"]);
    let linked = root.join("linked");
    git_ok(
        &repository,
        &[
            "worktree",
            "add",
            "--quiet",
            linked.to_str().unwrap(),
            "side",
        ],
    );
    let linked2 = root.join("linked2");
    git_ok(
        &repository,
        &[
            "worktree",
            "add",
            "--quiet",
            linked2.to_str().unwrap(),
            "-b",
            "other",
            "main",
        ],
    );

    compare(&repository, &["log", "-g", "--all", "--format=%gd %gs"]);
    compare(&linked, &["log", "-g", "--all", "--format=%gd %gs"]);
    compare(&linked2, &["log", "-g", "--all", "--format=%gd %gs"]);
}

/// Keep the byte-oriented helper referenced so future byte-path checks can reuse it.
#[allow(dead_code)]
fn os_bytes(value: &[u8]) -> &OsStr {
    OsStr::from_bytes(value)
}
