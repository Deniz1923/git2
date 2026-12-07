use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn run(program: &str, directory: &Path, arguments: &[&OsStr]) -> Output {
    Command::new(program)
        .args(arguments.iter().copied())
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Range Diff")
        .env("GIT_AUTHOR_EMAIL", "range-diff@example.invalid")
        .env("GIT_COMMITTER_NAME", "Range Diff")
        .env("GIT_COMMITTER_EMAIL", "range-diff@example.invalid")
        .output()
        .expect("run command")
}

fn git2_os(directory: &Path, arguments: &[&OsStr]) -> Output {
    run(env!("CARGO_BIN_EXE_git2"), directory, arguments)
}

fn git2(directory: &Path, arguments: &[&str]) -> Output {
    let arguments: Vec<&OsStr> = arguments
        .iter()
        .map(|argument| OsStr::new(*argument))
        .collect();
    git2_os(directory, &arguments)
}

fn git_os(directory: &Path, arguments: &[&OsStr]) -> Output {
    run("git", directory, arguments)
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let arguments: Vec<&OsStr> = arguments
        .iter()
        .map(|argument| OsStr::new(*argument))
        .collect();
    let output = git_os(directory, &arguments);
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn stdout(directory: &Path, arguments: &[&str]) -> String {
    String::from_utf8(git(directory, arguments).stdout)
        .unwrap()
        .trim()
        .to_owned()
}

fn init_work(root: &Path, name: &str) -> PathBuf {
    let work = root.join(name);
    fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "--quiet", "-b", "main"]);
    git(&work, &["config", "user.name", "Range Diff"]);
    git(
        &work,
        &["config", "user.email", "range-diff@example.invalid"],
    );
    fs::write(work.join("base.txt"), b"base\n").unwrap();
    git(&work, &["add", "base.txt"]);
    git(&work, &["commit", "--quiet", "-m", "base"]);
    work
}

fn adopt(work: &Path) {
    let output = git2(work, &["adopt"]);
    assert!(
        output.status.success(),
        "adopt: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn newest_operation(work: &Path) -> String {
    let output = git2(work, &["oplog", "-n", "1"]);
    assert!(
        output.status.success(),
        "oplog: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    let id = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().next())
        .expect("oplog must print a record line")
        .to_owned();
    assert_eq!(id.len(), 64, "operation IDs are full SHA-256 hashes: {id}");
    id
}

#[test]
fn passthrough_matches_git_range_diff_byte_for_byte() {
    let root = tempfile::tempdir().unwrap();
    let work = init_work(root.path(), "plain");

    git(&work, &["checkout", "--quiet", "-b", "topic"]);
    fs::write(work.join("topic.txt"), b"one\n").unwrap();
    git(&work, &["add", "topic.txt"]);
    git(&work, &["commit", "--quiet", "-m", "topic one"]);
    fs::write(work.join("topic.txt"), b"one two\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "topic two"]);
    let old_tip = stdout(&work, &["rev-parse", "HEAD"]);

    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("main.txt"), b"main\n").unwrap();
    git(&work, &["add", "main.txt"]);
    git(&work, &["commit", "--quiet", "-m", "main one"]);
    git(&work, &["checkout", "--quiet", "topic"]);
    git(&work, &["rebase", "--quiet", "main"]);
    let new_tip = stdout(&work, &["rev-parse", "HEAD"]);
    let base = stdout(&work, &["merge-base", &old_tip, &new_tip]);

    let old_range = format!("{base}..{old_tip}");
    let new_range = format!("{base}..{new_tip}");
    let args = ["range-diff", &old_range, &new_range];
    let expected = git(&work, &args);
    let actual = git2(&work, &args);
    assert!(
        actual.status.success(),
        "git2 range-diff: {}",
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(actual.stdout, expected.stdout, "plain passthrough output");
    assert_eq!(actual.stderr, expected.stderr);
    assert!(
        !work.join(".git/git2").exists(),
        "plain passthrough must work without adoption"
    );
}

#[test]
fn passthrough_forwards_git_exit_code_on_bad_arguments() {
    let root = tempfile::tempdir().unwrap();
    let work = init_work(root.path(), "bad-args");
    let args = [OsStr::new("range-diff"), OsStr::new("--not-a-real-option")];
    let expected = git_os(&work, &args);
    let actual = git2_os(&work, &args);
    assert!(!expected.status.success());
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "the child exit code must be forwarded"
    );
    assert!(
        String::from_utf8_lossy(&actual.stderr).contains("usage:"),
        "{}",
        String::from_utf8_lossy(&actual.stderr)
    );
}

#[test]
fn op_after_rebase_matches_git_for_expected_ranges() {
    let root = tempfile::tempdir().unwrap();
    let work = init_work(root.path(), "rebase-op");
    adopt(&work);

    git(&work, &["checkout", "--quiet", "-b", "topic"]);
    fs::write(work.join("topic.txt"), b"one\n").unwrap();
    git(&work, &["add", "topic.txt"]);
    git(&work, &["commit", "--quiet", "-m", "topic one"]);
    fs::write(work.join("topic.txt"), b"one two\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "topic two"]);
    let old_tip = stdout(&work, &["rev-parse", "HEAD"]);

    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("main.txt"), b"main\n").unwrap();
    git(&work, &["add", "main.txt"]);
    git(&work, &["commit", "--quiet", "-m", "main one"]);
    git(&work, &["checkout", "--quiet", "topic"]);

    let rebased = git2(&work, &["rebase", "main"]);
    assert!(
        rebased.status.success(),
        "git2 rebase: {}",
        String::from_utf8_lossy(&rebased.stderr)
    );
    let new_tip = stdout(&work, &["rev-parse", "HEAD"]);
    let base = stdout(&work, &["merge-base", &old_tip, &new_tip]);
    let old_range = format!("{base}..{old_tip}");
    let new_range = format!("{base}..{new_tip}");
    let expected = git(&work, &["range-diff", &old_range, &new_range]);
    let operation = newest_operation(&work);

    let actual = git2(&work, &["range-diff", "--op", &operation]);
    assert!(
        actual.status.success(),
        "git2 range-diff --op: {}",
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(actual.stdout, expected.stdout);

    for reference in ["topic", "refs/heads/topic"] {
        let explicit = git2(&work, &["range-diff", "--op", &operation, reference]);
        assert!(
            explicit.status.success(),
            "--op {reference}: {}",
            String::from_utf8_lossy(&explicit.stderr)
        );
        assert_eq!(explicit.stdout, expected.stdout, "--op {reference}");
    }
}

#[test]
fn op_after_amend_matches_git_for_expected_ranges() {
    let root = tempfile::tempdir().unwrap();
    let work = init_work(root.path(), "amend-op");
    adopt(&work);

    fs::write(work.join("file.txt"), b"one\n").unwrap();
    git(&work, &["add", "file.txt"]);
    git(&work, &["commit", "--quiet", "-m", "second"]);
    let old_tip = stdout(&work, &["rev-parse", "HEAD"]);
    let parent = stdout(&work, &["rev-parse", "HEAD~1"]);

    let amended = git2(&work, &["commit", "--amend", "-m", "amended"]);
    assert!(
        amended.status.success(),
        "git2 commit --amend: {}",
        String::from_utf8_lossy(&amended.stderr)
    );
    let new_tip = stdout(&work, &["rev-parse", "HEAD"]);
    let base = stdout(&work, &["merge-base", &old_tip, &new_tip]);
    assert_eq!(base, parent);
    let old_range = format!("{base}..{old_tip}");
    let new_range = format!("{base}..{new_tip}");
    let expected = git(&work, &["range-diff", &old_range, &new_range]);
    let operation = newest_operation(&work);

    let actual = git2(&work, &["range-diff", "--op", &operation]);
    assert!(
        actual.status.success(),
        "git2 range-diff --op: {}",
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(actual.stdout, expected.stdout);
}

#[test]
fn op_errors_are_refused_before_delegation() {
    let root = tempfile::tempdir().unwrap();
    let work = init_work(root.path(), "errors");
    adopt(&work);

    let unknown = git2(&work, &["range-diff", "--op", "00000000"]);
    assert!(!unknown.status.success());
    assert!(
        String::from_utf8_lossy(&unknown.stderr).contains("unknown operation ID prefix 00000000"),
        "{}",
        String::from_utf8_lossy(&unknown.stderr)
    );

    let branch = git2(&work, &["branch", "made"]); // op does not move HEAD's branch
    assert!(
        branch.status.success(),
        "branch: {}",
        String::from_utf8_lossy(&branch.stderr)
    );
    let unchanged = newest_operation(&work);

    let identical = git2(&work, &["range-diff", "--op", &unchanged]);
    assert!(!identical.status.success());
    assert!(
        String::from_utf8_lossy(&identical.stderr)
            .contains("operation did not change refs/heads/main"),
        "{}",
        String::from_utf8_lossy(&identical.stderr)
    );

    let missing_before = git2(&work, &["range-diff", "--op", &unchanged, "made"]);
    assert!(!missing_before.status.success());
    assert!(
        String::from_utf8_lossy(&missing_before.stderr)
            .contains("absent from the operation's before view"),
        "{}",
        String::from_utf8_lossy(&missing_before.stderr)
    );

    let deleted = git2(&work, &["branch", "-d", "made"]);
    assert!(
        deleted.status.success(),
        "branch -d: {}",
        String::from_utf8_lossy(&deleted.stderr)
    );
    let deletion = newest_operation(&work);
    let missing_after = git2(&work, &["range-diff", "--op", &deletion, "made"]);
    assert!(!missing_after.status.success());
    assert!(
        String::from_utf8_lossy(&missing_after.stderr)
            .contains("absent from the operation's after view"),
        "{}",
        String::from_utf8_lossy(&missing_after.stderr)
    );

    let too_many = git2(&work, &["range-diff", "--op", &unchanged, "main", "made"]);
    assert!(!too_many.status.success());
    assert!(
        String::from_utf8_lossy(&too_many.stderr).contains("accepts at most one <ref> argument"),
        "{}",
        String::from_utf8_lossy(&too_many.stderr)
    );

    let unadopted_root = tempfile::tempdir().unwrap();
    let unadopted = init_work(unadopted_root.path(), "unadopted");
    let unadopted_error = git2(&unadopted, &["range-diff", "--op", "00000000"]);
    assert!(!unadopted_error.status.success());
    assert!(
        String::from_utf8_lossy(&unadopted_error.stderr).contains("adopted repository"),
        "{}",
        String::from_utf8_lossy(&unadopted_error.stderr)
    );
    assert!(!unadopted.join(".git/git2").exists());
}

#[test]
fn op_reference_resolution_is_byte_safe() {
    let root = tempfile::tempdir().unwrap();
    let work = init_work(root.path(), "byte-ref");
    adopt(&work);

    let branch = OsStr::from_bytes(b"weird-\xff");
    let checkout = git_os(
        &work,
        &[
            OsStr::new("checkout"),
            OsStr::new("--quiet"),
            OsStr::new("-b"),
            branch,
        ],
    );
    assert!(
        checkout.status.success(),
        "{}",
        String::from_utf8_lossy(&checkout.stderr)
    );
    fs::write(work.join("topic.txt"), b"one\n").unwrap();
    git(&work, &["add", "topic.txt"]);
    git(&work, &["commit", "--quiet", "-m", "topic one"]);
    let old_tip = stdout(&work, &["rev-parse", "HEAD"]);

    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("main.txt"), b"main\n").unwrap();
    git(&work, &["add", "main.txt"]);
    git(&work, &["commit", "--quiet", "-m", "main one"]);
    let checkout = git_os(
        &work,
        &[OsStr::new("checkout"), OsStr::new("--quiet"), branch],
    );
    assert!(checkout.status.success());

    let rebased = git2(&work, &["rebase", "main"]);
    assert!(
        rebased.status.success(),
        "git2 rebase: {}",
        String::from_utf8_lossy(&rebased.stderr)
    );
    let new_tip = stdout(&work, &["rev-parse", "HEAD"]);
    let base = stdout(&work, &["merge-base", &old_tip, &new_tip]);
    let old_range = format!("{base}..{old_tip}");
    let new_range = format!("{base}..{new_tip}");
    let expected = git(&work, &["range-diff", &old_range, &new_range]);
    let operation = newest_operation(&work);

    let default_ref = git2(&work, &["range-diff", "--op", &operation]);
    assert!(
        default_ref.status.success(),
        "default byte ref: {}",
        String::from_utf8_lossy(&default_ref.stderr)
    );
    assert_eq!(default_ref.stdout, expected.stdout);

    let named = OsString::from("--op");
    let op_arg = OsString::from(operation.as_str());
    let mut full_ref = b"refs/heads/".to_vec();
    full_ref.extend_from_slice(branch.as_bytes());
    let explicit = git2_os(
        &work,
        &[
            OsStr::new("range-diff"),
            named.as_os_str(),
            op_arg.as_os_str(),
            OsStr::from_bytes(&full_ref),
        ],
    );
    assert!(
        explicit.status.success(),
        "explicit byte ref: {}",
        String::from_utf8_lossy(&explicit.stderr)
    );
    assert_eq!(explicit.stdout, expected.stdout);
}

#[test]
fn range_diff_runs_with_empty_path() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().to_path_buf();
    git(&work, &["init", "--quiet", "-b", "main"]);
    git(&work, &["config", "user.name", "Range Diff"]);
    git(
        &work,
        &["config", "user.email", "range-diff@example.invalid"],
    );
    fs::write(work.join("base.txt"), b"base\n").unwrap();
    git(&work, &["add", "base.txt"]);
    git(&work, &["commit", "--quiet", "-m", "base"]);
    fs::write(work.join("note.txt"), b"initial\n").unwrap();
    git(&work, &["add", "note.txt"]);
    git(&work, &["commit", "--quiet", "-m", "note"]);
    git(&work, &["branch", "before"]);
    fs::write(work.join("note.txt"), b"amended\n").unwrap();
    git(&work, &["add", "note.txt"]);
    git(&work, &["commit", "--quiet", "--amend", "-m", "amended"]);

    let out = Command::new(env!("CARGO_BIN_EXE_git2"))
        .args(["range-diff", "HEAD~1..before", "HEAD~1..HEAD"])
        .current_dir(&work)
        .env("PATH", "")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "range-diff under PATH=\"\" failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("note.txt"));
}
