use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn git2(directory: &Path, arguments: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_git2"));
    cmd.args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Conflict CLI")
        .env("GIT_AUTHOR_EMAIL", "conflict-cli@example.invalid")
        .env("GIT_COMMITTER_NAME", "Conflict CLI")
        .env("GIT_COMMITTER_EMAIL", "conflict-cli@example.invalid");
    for &(key, value) in extra_env {
        cmd.env(key, value);
    }
    cmd.output().expect("run git2")
}

fn git2_os(directory: &Path, arguments: &[OsString]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_git2"))
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Conflict CLI")
        .env("GIT_AUTHOR_EMAIL", "conflict-cli@example.invalid")
        .env("GIT_COMMITTER_NAME", "Conflict CLI")
        .env("GIT_COMMITTER_EMAIL", "conflict-cli@example.invalid")
        .output()
        .expect("run git2")
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Conflict CLI")
        .env("GIT_AUTHOR_EMAIL", "conflict-cli@example.invalid")
        .env("GIT_COMMITTER_NAME", "Conflict CLI")
        .env("GIT_COMMITTER_EMAIL", "conflict-cli@example.invalid")
        .output()
        .expect("git must be installed for conflict CLI tests");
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

fn git_failure(directory: &Path, arguments: &[&str]) -> Output {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Conflict CLI")
        .env("GIT_AUTHOR_EMAIL", "conflict-cli@example.invalid")
        .env("GIT_COMMITTER_NAME", "Conflict CLI")
        .env("GIT_COMMITTER_EMAIL", "conflict-cli@example.invalid")
        .output()
        .expect("git must be installed for conflict CLI tests");
    assert!(
        !output.status.success(),
        "git {arguments:?} unexpectedly succeeded"
    );
    output
}

fn setup(root: &Path, name: &str) -> std::path::PathBuf {
    let work = root.join(name);
    fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "--quiet", "-b", "main"]);
    git(&work, &["config", "user.name", "Conflict CLI"]);
    git(
        &work,
        &["config", "user.email", "conflict-cli@example.invalid"],
    );
    fs::write(work.join("base.txt"), b"base\n").unwrap();
    fs::write(work.join("f.txt"), b"base\n").unwrap();
    git(&work, &["add", "base.txt", "f.txt"]);
    git(&work, &["commit", "--quiet", "-m", "base"]);
    let adopt = git2(&work, &["adopt"], &[]);
    assert!(
        adopt.status.success(),
        "{}",
        String::from_utf8_lossy(&adopt.stderr)
    );
    work
}

/// Create a `f.txt` content conflict on `main` with a `side` branch.
fn make_merge_conflict(work: &Path) -> String {
    git(work, &["checkout", "--quiet", "-b", "side"]);
    fs::write(work.join("f.txt"), b"theirs\n").unwrap();
    git(work, &["add", "f.txt"]);
    git(work, &["commit", "--quiet", "-m", "theirs"]);
    git(work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("f.txt"), b"ours\n").unwrap();
    git(work, &["add", "f.txt"]);
    git(work, &["commit", "--quiet", "-m", "ours"]);
    stdout(work, &["rev-parse", "HEAD"])
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_failure_mentions(output: &Output, needle: &str) {
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(needle), "stderr: {stderr}");
}

fn hash_blob(work: &Path, content: &[u8]) -> String {
    let mut child = Command::new("git")
        .args(["hash-object", "-w", "--stdin"])
        .current_dir(work)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(content).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn update_index_info(work: &Path, lines: &[String]) {
    let mut child = Command::new("git")
        .args(["update-index", "--index-info"])
        .current_dir(work)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = lines.join("\n");
    input.push('\n');
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let status = child.wait().unwrap();
    assert!(status.success());
}

fn assert_git_parity(work: &Path, arguments: &[&str]) {
    let ours = git2(work, arguments, &[]);
    let theirs = git(work, arguments);
    assert!(
        ours.status.success(),
        "git2 {arguments:?} failed: {}",
        String::from_utf8_lossy(&ours.stderr)
    );
    assert_eq!(
        ours.stdout, theirs.stdout,
        "git2 {arguments:?} output differs from Git"
    );
}

#[test]
fn status_and_diff_match_git_for_every_conflict_code() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "codes");
    // A real merge leaves MERGE_HEAD and one UU path.
    make_merge_conflict(&work);
    let merged = git_failure(&work, &["merge", "side"]);
    assert!(!merged.status.success());
    fs::write(
        work.join("f.txt"),
        b"<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> side\n",
    )
    .unwrap();

    let ours = hash_blob(&work, b"ours\n");
    let theirs = hash_blob(&work, b"theirs\n");
    let base = hash_blob(&work, b"base\n");
    update_index_info(
        &work,
        &[
            format!("100644 {ours} 2\taa.txt"),
            format!("100644 {theirs} 3\taa.txt"),
            format!("100644 {base} 1\tdu.txt"),
            format!("100644 {theirs} 3\tdu.txt"),
            format!("100644 {base} 1\tud.txt"),
            format!("100644 {ours} 2\tud.txt"),
            format!("100644 {ours} 2\tau.txt"),
            format!("100644 {theirs} 3\tua.txt"),
            format!("100644 {base} 1\tdd.txt"),
        ],
    );
    fs::write(
        work.join("aa.txt"),
        b"<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> side\n",
    )
    .unwrap();
    fs::write(work.join("du.txt"), b"theirs\n").unwrap();
    fs::write(work.join("ud.txt"), b"unique resolution\n").unwrap();
    fs::write(work.join("ua.txt"), b"theirs\n").unwrap();

    let expected = [
        "AA aa.txt",
        "AU au.txt",
        "DD dd.txt",
        "DU du.txt",
        "UU f.txt",
        "UD ud.txt",
        "UA ua.txt",
    ];
    let status = git2(&work, &["status", "--porcelain=v1"], &[]);
    assert_success(&status);
    let status_text = String::from_utf8(status.stdout).unwrap();
    for line in expected {
        assert!(
            status_text.contains(line),
            "missing {line} in {status_text}"
        );
    }
    assert_git_parity(&work, &["status", "--porcelain=v1", "-z"]);
    for arguments in [
        vec!["diff"],
        vec!["diff", "--staged"],
        vec!["diff", "--name-only"],
        vec!["diff", "--name-status"],
        vec!["diff", "--stat"],
        vec!["diff", "--numstat"],
        vec!["diff", "--staged", "--name-only"],
        vec!["diff", "--staged", "--name-status"],
        vec!["diff", "--staged", "--stat"],
        vec!["diff", "--staged", "--numstat"],
    ] {
        assert_git_parity(&work, &arguments);
    }
    // Path filters keep the same conflict rendering.
    assert_git_parity(&work, &["diff", "--", "aa.txt"]);
    assert_git_parity(&work, &["diff", "--stat", "--", "du.txt", "ud.txt"]);
}

#[test]
fn merge_status_add_commit_then_undo_round_trip() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "merge-flow");
    let before = make_merge_conflict(&work);

    assert_failure_mentions(
        &git2(&work, &["merge", "side"], &[]),
        "git2 merge --continue",
    );
    let status = git2(&work, &["status", "--porcelain=v1"], &[]);
    assert_success(&status);
    assert_eq!(String::from_utf8(status.stdout).unwrap(), "UU f.txt\n");

    fs::write(work.join("f.txt"), b"resolved\n").unwrap();
    assert_success(&git2(&work, &["add", "f.txt"], &[]));
    let status = git2(&work, &["status", "--porcelain=v1"], &[]);
    assert_eq!(String::from_utf8(status.stdout).unwrap(), "M  f.txt\n");

    assert_success(&git2(&work, &["commit", "-m", "resolved"], &[]));
    assert_eq!(fs::read(work.join("f.txt")).unwrap(), b"resolved\n");
    assert!(!work.join(".git/MERGE_HEAD").exists());
    let oplog = String::from_utf8(git2(&work, &["oplog", "--oneline"], &[]).stdout).unwrap();
    assert_eq!(oplog.matches("git2:merge side").count(), 1, "{oplog}");

    assert_success(&git2(&work, &["undo"], &[]));
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before);
    assert_eq!(fs::read(work.join("f.txt")).unwrap(), b"ours\n");
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn rebase_conflict_add_continue_then_undo() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "rebase-flow");
    git(&work, &["checkout", "--quiet", "-b", "upstream"]);
    fs::write(work.join("f.txt"), b"upstream\n").unwrap();
    git(&work, &["add", "f.txt"]);
    git(&work, &["commit", "--quiet", "-m", "upstream"]);
    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("f.txt"), b"local\n").unwrap();
    git(&work, &["add", "f.txt"]);
    git(&work, &["commit", "--quiet", "-m", "local"]);
    let before = stdout(&work, &["rev-parse", "HEAD"]);

    assert_failure_mentions(
        &git2(&work, &["rebase", "upstream"], &[]),
        "git2 rebase --continue",
    );
    fs::write(work.join("f.txt"), b"resolved\n").unwrap();
    assert_success(&git2(&work, &["add", "f.txt"], &[]));
    assert_success(&git2(&work, &["rebase", "--continue"], &[]));
    assert_eq!(fs::read(work.join("f.txt")).unwrap(), b"resolved\n");
    assert_success(&git2(&work, &["undo"], &[]));
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before);
    assert_eq!(fs::read(work.join("f.txt")).unwrap(), b"local\n");
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn cherry_pick_and_revert_conflicts_commit_then_undo() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "pick-revert");
    git(&work, &["checkout", "--quiet", "-b", "side"]);
    fs::write(work.join("f.txt"), b"side\n").unwrap();
    git(&work, &["add", "f.txt"]);
    git(&work, &["commit", "--quiet", "-m", "side"]);
    let side = stdout(&work, &["rev-parse", "HEAD"]);
    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("f.txt"), b"ours\n").unwrap();
    git(&work, &["add", "f.txt"]);
    git(&work, &["commit", "--quiet", "-m", "ours"]);
    let before = stdout(&work, &["rev-parse", "HEAD"]);

    assert_failure_mentions(
        &git2(&work, &["cherry-pick", &side], &[]),
        "git2 cherry-pick --continue",
    );
    fs::write(work.join("f.txt"), b"picked\n").unwrap();
    assert_success(&git2(&work, &["add", "f.txt"], &[]));
    assert_success(&git2(&work, &["commit", "-m", "picked"], &[]));
    assert!(!work.join(".git/CHERRY_PICK_HEAD").exists());
    assert_success(&git2(&work, &["undo"], &[]));
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before);
    assert_eq!(fs::read(work.join("f.txt")).unwrap(), b"ours\n");

    // A later conflicting commit makes reverting `before` stop with a conflict.
    fs::write(work.join("f.txt"), b"later\n").unwrap();
    git(&work, &["add", "f.txt"]);
    git(&work, &["commit", "--quiet", "-m", "later"]);
    let later = stdout(&work, &["rev-parse", "HEAD"]);
    assert_failure_mentions(
        &git2(&work, &["revert", &before], &[]),
        "git2 revert --continue",
    );
    fs::write(work.join("f.txt"), b"reverted\n").unwrap();
    assert_success(&git2(&work, &["add", "f.txt"], &[]));
    assert_success(&git2(&work, &["commit", "-m", "reverted"], &[]));
    assert!(!work.join(".git/REVERT_HEAD").exists());
    assert_success(&git2(&work, &["undo"], &[]));
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), later);
    assert_eq!(fs::read(work.join("f.txt")).unwrap(), b"later\n");
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn am_conflict_add_continue_then_undo() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "am-flow");
    git(&work, &["checkout", "--quiet", "-b", "side"]);
    fs::write(work.join("f.txt"), b"side\n").unwrap();
    git(&work, &["add", "f.txt"]);
    git(&work, &["commit", "--quiet", "-m", "side"]);
    let patch = root.path().join("change.patch");
    let formatted = git(&work, &["format-patch", "-1", "--stdout"]);
    fs::write(&patch, &formatted.stdout).unwrap();
    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("f.txt"), b"ours\n").unwrap();
    git(&work, &["add", "f.txt"]);
    git(&work, &["commit", "--quiet", "-m", "ours"]);
    let before = stdout(&work, &["rev-parse", "HEAD"]);

    let patch_arg = patch.to_str().unwrap();
    assert_failure_mentions(&git2(&work, &["am", patch_arg], &[]), "git2 am --continue");
    fs::write(work.join("f.txt"), b"applied\n").unwrap();
    assert_success(&git2(&work, &["add", "f.txt"], &[]));
    assert_success(&git2(&work, &["am", "--continue"], &[]));
    assert_eq!(fs::read(work.join("f.txt")).unwrap(), b"applied\n");
    assert_success(&git2(&work, &["undo"], &[]));
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before);
    assert_eq!(fs::read(work.join("f.txt")).unwrap(), b"ours\n");
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn abort_after_partial_resolution_restores_pre_operation_state() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "abort-flow");
    let before = make_merge_conflict(&work);
    assert_failure_mentions(
        &git2(&work, &["merge", "side"], &[]),
        "git2 merge --continue",
    );

    fs::write(work.join("f.txt"), b"partial\n").unwrap();
    assert_success(&git2(&work, &["add", "f.txt"], &[]));
    assert_success(&git2(&work, &["merge", "--abort"], &[]));
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before);
    assert_eq!(fs::read(work.join("f.txt")).unwrap(), b"ours\n");
    assert!(!work.join(".git/MERGE_HEAD").exists());
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn foreign_git_merge_allows_add_but_refuses_rm_and_commit() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "foreign-flow");
    make_merge_conflict(&work);
    let merged = git_failure(&work, &["merge", "side"]);
    assert!(!merged.status.success());

    fs::write(work.join("f.txt"), b"resolved\n").unwrap();
    assert_success(&git2(&work, &["add", "f.txt"], &[]));
    assert_failure_mentions(
        &git2(&work, &["rm", "f.txt"], &[]),
        "git2 rm` is only supported inside a git2-started operation",
    );
    assert_failure_mentions(
        &git2(&work, &["commit", "-m", "nope"], &[]),
        "git2 commit` is only supported inside a git2-started operation",
    );
    assert_eq!(fs::read(work.join("f.txt")).unwrap(), b"resolved\n");
}

#[test]
fn mutating_commands_stay_refused_with_actionable_hints() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "refusals");
    make_merge_conflict(&work);
    assert_failure_mentions(
        &git2(&work, &["merge", "side"], &[]),
        "git2 merge --continue",
    );
    let before_head = stdout(&work, &["rev-parse", "HEAD"]);
    let before_file = fs::read(work.join("f.txt")).unwrap();

    for arguments in [
        vec!["restore", "--", "f.txt"],
        vec!["checkout", "--", "f.txt"],
        vec!["switch", "side"],
        vec!["reset", "--hard", "HEAD"],
        vec!["stash"],
        vec!["clean", "-f"],
        vec!["mv", "f.txt", "g.txt"],
        vec!["add", "-p", "f.txt"],
    ] {
        let output = git2(&work, &arguments, &[]);
        assert!(!output.status.success(), "{arguments:?} must be refused");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("git2 add")
                || stderr.contains("--continue")
                || stderr.contains("--abort"),
            "{arguments:?} hint: {stderr}"
        );
        assert!(
            !stderr.contains("run `git2 recover`"),
            "{arguments:?} must name the next step: {stderr}"
        );
    }
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before_head);
    assert_eq!(fs::read(work.join("f.txt")).unwrap(), before_file);
    assert!(work.join(".git/MERGE_HEAD").exists());
}

#[test]
fn killed_add_then_recover_rollback_restores_pre_merge_state() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "killed-add");
    let before = make_merge_conflict(&work);
    assert_failure_mentions(
        &git2(&work, &["merge", "side"], &[]),
        "git2 merge --continue",
    );
    fs::write(work.join("f.txt"), b"resolved\n").unwrap();

    let killed = git2(
        &work,
        &["add", "f.txt"],
        &[("GIT2_TEST_FAILPOINT", "abort:after_prepare")],
    );
    assert!(!killed.status.success());
    let rolled = git2(&work, &["recover", "--rollback"], &[]);
    assert_success(&rolled);
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before);
    assert_eq!(fs::read(work.join("f.txt")).unwrap(), b"ours\n");
    assert!(!work.join(".git/MERGE_HEAD").exists());
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn conflict_paths_are_relative_to_the_callers_directory() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "subdir");
    fs::create_dir(work.join("sub")).unwrap();
    git(&work, &["checkout", "--quiet", "-b", "side"]);
    fs::write(work.join("sub/f.txt"), b"theirs\n").unwrap();
    git(&work, &["add", "sub/f.txt"]);
    git(&work, &["commit", "--quiet", "-m", "theirs"]);
    git(&work, &["checkout", "--quiet", "main"]);
    fs::create_dir_all(work.join("sub")).unwrap();
    fs::write(work.join("sub/f.txt"), b"ours\n").unwrap();
    git(&work, &["add", "sub/f.txt"]);
    git(&work, &["commit", "--quiet", "-m", "ours"]);

    assert_failure_mentions(
        &git2(&work, &["merge", "side"], &[]),
        "git2 merge --continue",
    );
    fs::write(work.join("sub/f.txt"), b"resolved\n").unwrap();
    let sub = work.join("sub");
    assert_success(&git2(&sub, &["add", "f.txt"], &[]));
    assert_success(&git2(&sub, &["commit", "-m", "resolved"], &[]));
    assert_eq!(fs::read(work.join("sub/f.txt")).unwrap(), b"resolved\n");
    assert_success(&git2(&work, &["undo"], &[]));
    assert_eq!(fs::read(work.join("sub/f.txt")).unwrap(), b"ours\n");
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn non_utf8_conflict_path_add_commit_and_undo() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "non-utf8");
    let odd = b"odd -\xff name\n.txt".to_vec();
    let odd_os = OsStr::from_bytes(&odd);

    git(&work, &["checkout", "--quiet", "-b", "side"]);
    fs::write(work.join(odd_os), b"theirs\n").unwrap();
    let mut add = Command::new("git");
    add.arg("add").arg("--").arg(odd_os).current_dir(&work);
    assert!(add.status().unwrap().success());
    git(&work, &["commit", "--quiet", "-m", "theirs"]);
    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join(odd_os), b"ours\n").unwrap();
    let mut add = Command::new("git");
    add.arg("add").arg("--").arg(odd_os).current_dir(&work);
    assert!(add.status().unwrap().success());
    git(&work, &["commit", "--quiet", "-m", "ours"]);

    assert_failure_mentions(
        &git2(&work, &["merge", "side"], &[]),
        "git2 merge --continue",
    );
    fs::write(work.join(odd_os), b"resolved\n").unwrap();
    assert_success(&git2_os(
        &work,
        &[
            OsString::from("add"),
            OsString::from("--"),
            OsString::from(odd_os),
        ],
    ));
    assert_success(&git2(&work, &["commit", "-m", "resolved"], &[]));
    assert_eq!(fs::read(work.join(odd_os)).unwrap(), b"resolved\n");
    assert_success(&git2(&work, &["undo"], &[]));
    assert_eq!(fs::read(work.join(odd_os)).unwrap(), b"ours\n");
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn rm_refuses_to_destroy_unique_resolution_edits() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "rm-safety");
    fs::write(work.join("other.txt"), b"other\n").unwrap();
    git(&work, &["add", "other.txt"]);
    git(&work, &["commit", "--quiet", "-m", "other"]);
    make_merge_conflict(&work);
    assert_failure_mentions(
        &git2(&work, &["merge", "side"], &[]),
        "git2 merge --continue",
    );

    fs::write(work.join("f.txt"), b"unique edit\n").unwrap();
    assert_failure_mentions(
        &git2(&work, &["rm", "f.txt"], &[]),
        "would delete unsaved edits",
    );
    assert_eq!(fs::read(work.join("f.txt")).unwrap(), b"unique edit\n");

    // `-f` skips Git's own local-change check, also for files without a conflict.
    fs::write(work.join("other.txt"), b"only copy\n").unwrap();
    assert_failure_mentions(
        &git2(&work, &["rm", "-f", "other.txt"], &[]),
        "would delete unsaved edits",
    );
    assert_eq!(fs::read(work.join("other.txt")).unwrap(), b"only copy\n");

    // `--cached` only touches the index, so it is always safe.
    assert_success(&git2(&work, &["rm", "--cached", "f.txt"], &[]));
    assert_eq!(fs::read(work.join("f.txt")).unwrap(), b"unique edit\n");
}

#[test]
fn apply_conflicts_are_staged_one_file_at_a_time() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "apply");
    let content = |middle: &str| format!("1\n2\n3\n{middle}\n5\n6\n7\n");
    let write = |middle: &str| {
        for name in ["a.txt", "b.txt"] {
            fs::write(work.join(name), content(middle)).unwrap();
        }
    };
    write("4");
    git(&work, &["add", "a.txt", "b.txt"]);
    git(&work, &["commit", "--quiet", "-m", "apply base"]);
    write("patched");
    let patch = root.path().join("change.patch");
    fs::write(&patch, git(&work, &["diff"]).stdout).unwrap();
    write("ours");
    git(&work, &["commit", "--quiet", "-am", "ours"]);
    git2(&work, &["adopt"], &[]);

    let patch = patch.to_str().unwrap();
    assert!(
        !git2(&work, &["apply", "--3way", patch], &[])
            .status
            .success()
    );
    write("resolved");
    assert_success(&git2(&work, &["add", "a.txt"], &[]));
    assert_eq!(stdout(&work, &["ls-files", "-u", "--", "a.txt"]), "");
    assert_ne!(stdout(&work, &["ls-files", "-u", "--", "b.txt"]), "");
    assert!(work.join(".git/git2/pending/delegated").exists());
    assert_success(&git2(&work, &["add", "b.txt"], &[]));
    assert!(!work.join(".git/git2/pending/delegated").exists());
    assert_success(&git2(&work, &["undo"], &[]));
    assert_eq!(
        fs::read_to_string(work.join("a.txt")).unwrap(),
        content("ours")
    );
}

#[test]
fn conflicted_pull_finishes_with_git2_alone() {
    for mode in ["--merge", "--rebase"] {
        let root = tempfile::tempdir().unwrap();
        let upstream = setup(root.path(), "upstream");
        fs::write(upstream.join("p.txt"), b"base\n").unwrap();
        git(&upstream, &["add", "p.txt"]);
        git(&upstream, &["commit", "--quiet", "-m", "base"]);
        git(root.path(), &["clone", "--quiet", "upstream", "work"]);
        let work = root.path().join("work");
        fs::write(upstream.join("p.txt"), b"theirs\n").unwrap();
        git(&upstream, &["commit", "--quiet", "-am", "theirs"]);
        fs::write(work.join("p.txt"), b"ours\n").unwrap();
        git(&work, &["commit", "--quiet", "-am", "ours"]);
        let before = stdout(&work, &["rev-parse", "HEAD"]);
        assert_success(&git2(&work, &["adopt"], &[]));

        assert!(!git2(&work, &["pull", mode], &[]).status.success());
        let finish = format!("git2 {} --continue", &mode[2..]);
        assert_failure_mentions(&git2(&work, &["switch", "-c", "x"], &[]), &finish);
        fs::write(work.join("p.txt"), b"both\n").unwrap();
        assert_success(&git2(&work, &["add", "p.txt"], &[]));
        assert_success(&git2(&work, &[&mode[2..], "--continue"], &[]));
        assert!(!work.join(".git/git2/pending/delegated").exists());
        assert_eq!(stdout(&work, &["status", "--porcelain"]), "");
        assert_eq!(fs::read(work.join("p.txt")).unwrap(), b"both\n");

        assert_success(&git2(&work, &["undo"], &[]));
        assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before);
    }
}
