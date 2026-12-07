use std::ffi::OsStr;
use std::fs;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const PATCH_DATE: &str = "2020-01-02T03:04:05 +0000";

fn base_environment(cmd: &mut Command, extra_env: &[(&str, &str)]) {
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Patch CLI")
        .env("GIT_AUTHOR_EMAIL", "patch-cli@example.invalid")
        .env("GIT_COMMITTER_NAME", "Patch CLI")
        .env("GIT_COMMITTER_EMAIL", "patch-cli@example.invalid");
    for &(key, value) in extra_env {
        cmd.env(key, value);
    }
}

fn git2(directory: &Path, arguments: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_git2"));
    cmd.args(arguments).current_dir(directory);
    base_environment(&mut cmd, extra_env);
    cmd.output().expect("run git2")
}

fn git2_stdin(
    directory: &Path,
    arguments: &[&str],
    input: &[u8],
    extra_env: &[(&str, &str)],
) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_git2"));
    cmd.args(arguments)
        .current_dir(directory)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    base_environment(&mut cmd, extra_env);
    let mut child = cmd.spawn().expect("spawn git2");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(input)
        .expect("write git2 stdin");
    child.wait_with_output().expect("wait for git2")
}

fn git_raw(directory: &Path, arguments: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new("git");
    cmd.args(arguments).current_dir(directory);
    base_environment(&mut cmd, extra_env);
    cmd.output().expect("run git")
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let output = git_raw(directory, arguments, &[]);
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

fn setup(root: &Path, name: &str) -> PathBuf {
    let work = root.join(name);
    fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "--quiet", "-b", "main"]);
    git(&work, &["config", "user.name", "Patch CLI"]);
    git(
        &work,
        &["config", "user.email", "patch-cli@example.invalid"],
    );
    fs::write(work.join("tracked.txt"), b"one\ntwo\n").unwrap();
    git(&work, &["add", "tracked.txt"]);
    git(&work, &["commit", "--quiet", "-m", "base"]);
    work
}

fn adopt(work: &Path) {
    let output = git2(work, &["adopt"], &[]);
    assert!(
        output.status.success(),
        "adopt: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn clone_twin(root: &Path, source: &Path, name: &str) -> PathBuf {
    let dest = root.join(name);
    git(
        root,
        &[
            "clone",
            "--quiet",
            source.to_str().unwrap(),
            dest.to_str().unwrap(),
        ],
    );
    git(&dest, &["config", "user.name", "Patch CLI"]);
    git(
        &dest,
        &["config", "user.email", "patch-cli@example.invalid"],
    );
    dest
}

fn series(root: &Path, work: &Path) -> (PathBuf, String) {
    git(work, &["checkout", "--quiet", "-b", "topic"]);
    fs::write(work.join("tracked.txt"), b"first\n").unwrap();
    git(work, &["commit", "--quiet", "-am", "first"]);
    fs::write(work.join("b.txt"), b"second\n").unwrap();
    git(work, &["add", "b.txt"]);
    git(work, &["commit", "--quiet", "-m", "second"]);
    let tip = stdout(work, &["rev-parse", "HEAD"]);
    git(work, &["checkout", "--quiet", "main"]);
    let mbox = root.join("series.mbox");
    fs::write(
        &mbox,
        git(work, &["format-patch", "--stdout", "-2", "topic"]).stdout,
    )
    .unwrap();
    (mbox, tip)
}

fn edit_patch(root: &Path, work: &Path) -> PathBuf {
    fs::write(work.join("tracked.txt"), b"one\nTWO\n").unwrap();
    let diff = git(work, &["diff"]).stdout;
    git(work, &["checkout", "--quiet", "--", "tracked.txt"]);
    let patch_path = root.join("change.patch");
    fs::write(&patch_path, diff).unwrap();
    patch_path
}

fn assert_failed(output: &Output, label: &str) {
    assert!(
        !output.status.success(),
        "{label} unexpectedly succeeded:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn help_lists_patch_commands_with_git_meanings() {
    let directory = tempfile::tempdir().unwrap();
    let help = git2(directory.path(), &["--help"], &[]);
    assert!(
        help.status.success(),
        "{}",
        String::from_utf8_lossy(&help.stderr)
    );
    let text = String::from_utf8(help.stdout).unwrap();
    assert!(
        text.contains("Apply a patch to files and/or to the index"),
        "{text}"
    );
    assert!(
        text.contains("Prepare patches for e-mail submission"),
        "{text}"
    );
    assert!(
        text.contains("Apply a series of patches from a mailbox"),
        "{text}"
    );
    assert!(text.contains("delegated to Git"), "{text}");
}

#[test]
fn format_patch_output_is_byte_identical_to_git() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "format-patch");

    for args in [
        vec!["format-patch", "--stdout", "-1"],
        vec!["format-patch", "--stdout", "--no-signature", "-1", "HEAD"],
    ] {
        let ours = git2(&work, &args, &[("PATH", "")]);
        assert!(
            ours.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&ours.stderr)
        );
        if args.contains(&"--no-signature") {
            let theirs = git(&work, &args);
            assert_eq!(ours.stdout, theirs.stdout, "{args:?} diverged from git");
        } else {
            let theirs_nosig = git(&work, &["format-patch", "--stdout", "--no-signature", "-1"]);
            let out_str = String::from_utf8_lossy(&ours.stdout);
            let expected_prefix = String::from_utf8_lossy(&theirs_nosig.stdout);
            assert!(out_str.starts_with(expected_prefix.as_ref()), "{out_str}");
            assert!(out_str.contains("-- \ngit2 "), "{out_str}");
        }
        assert!(!work.join(".git/git2").exists() || !work.join(".git/git2/pending").exists());
    }

    // `-o` writes ordinary files, which later appear as untracked worktree entries.
    let out_dir = work.join("patches");
    let formatted = git2(
        &work,
        &["format-patch", "-o", out_dir.to_str().unwrap(), "-1"],
        &[],
    );
    assert!(
        formatted.status.success(),
        "{}",
        String::from_utf8_lossy(&formatted.stderr)
    );
    assert!(
        fs::read_dir(&out_dir)
            .unwrap()
            .any(|entry| entry.unwrap().path().extension() == Some(OsStr::new("patch")))
    );
    let status = git(&work, &["status", "--porcelain=v1", "-z"]).stdout;
    assert!(
        !status.is_empty(),
        "format-patch output should be visible as an untracked change"
    );
}

#[test]
fn apply_from_stdin_records_undoable_operation() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "stdin");
    adopt(&work);
    let patch = edit_patch(root.path(), &work);
    let patch_bytes = fs::read(&patch).unwrap();
    let before = fs::read(work.join("tracked.txt")).unwrap();

    let applied = git2_stdin(&work, &["apply", "-"], &patch_bytes, &[]);
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    assert!(
        String::from_utf8_lossy(&applied.stdout).contains("as operation"),
        "{}",
        String::from_utf8_lossy(&applied.stdout)
    );
    assert_eq!(fs::read(work.join("tracked.txt")).unwrap(), b"one\nTWO\n");
    let oplog = String::from_utf8(git2(&work, &["oplog", "--oneline"], &[]).stdout).unwrap();
    assert!(oplog.contains("git2:apply"), "{oplog}");

    let undone = git2(&work, &["undo"], &[]);
    assert!(
        undone.status.success(),
        "{}",
        String::from_utf8_lossy(&undone.stderr)
    );
    assert_eq!(fs::read(work.join("tracked.txt")).unwrap(), before);
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn apply_check_and_stat_are_read_only_and_need_no_adoption() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "check");
    let patch = edit_patch(root.path(), &work);
    let before = fs::read(work.join("tracked.txt")).unwrap();
    let before_index = fs::read(work.join(".git/index")).unwrap();

    for extra in [
        vec!["--check"],
        vec!["--stat"],
        vec!["--numstat"],
        vec!["--summary"],
    ] {
        let mut args = vec!["apply"];
        args.extend(extra);
        args.push(patch.to_str().unwrap());
        let output = git2(&work, &args, &[]);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert_eq!(fs::read(work.join("tracked.txt")).unwrap(), before);
    assert_eq!(fs::read(work.join(".git/index")).unwrap(), before_index);
    assert!(!work.join(".git/git2").exists());

    for flag in ["--reject", "--unidiff-zero"] {
        let output = git2(&work, &["apply", flag, patch.to_str().unwrap()], &[]);
        assert_failed(&output, flag);
        assert!(String::from_utf8_lossy(&output.stderr).contains("partial"));
        assert!(!work.join(".git/git2").exists());
        assert_eq!(fs::read(work.join("tracked.txt")).unwrap(), before);
    }
}

#[test]
fn apply_three_way_conflict_reports_recover_steps_and_rolls_back() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "three-way");
    adopt(&work);
    let patch = edit_patch(root.path(), &work);
    fs::write(work.join("tracked.txt"), b"one\nTHREE\n").unwrap();
    git(&work, &["add", "tracked.txt"]);
    let before = fs::read(work.join("tracked.txt")).unwrap();
    let before_index = fs::read(work.join(".git/index")).unwrap();

    let stopped = git2(
        &work,
        &["apply", "--3way", "--", patch.to_str().unwrap()],
        &[],
    );
    assert_eq!(stopped.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&stopped.stderr);
    assert!(!stderr.starts_with("Error:"), "{stderr}");
    assert!(stderr.contains("stopped with conflicts"), "{stderr}");
    assert!(stderr.contains("git2 recover --rollback"), "{stderr}");
    assert!(stderr.contains("git2 recover"), "{stderr}");
    assert!(!stderr.contains("git2 apply --continue"), "{stderr}");
    assert!(work.join(".git/git2/pending/delegated").exists());

    let rolled = git2(&work, &["recover", "--rollback"], &[]);
    assert!(
        rolled.status.success(),
        "{}",
        String::from_utf8_lossy(&rolled.stderr)
    );
    assert_eq!(fs::read(work.join("tracked.txt")).unwrap(), before);
    assert_eq!(fs::read(work.join(".git/index")).unwrap(), before_index);
    assert!(!work.join(".git/git2/pending/delegated").exists());
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn apply_three_way_conflict_recover_finalizes_after_resolution() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "three-way-recover");
    adopt(&work);
    let patch = edit_patch(root.path(), &work);
    fs::write(work.join("tracked.txt"), b"one\nTHREE\n").unwrap();
    git(&work, &["add", "tracked.txt"]);
    let before = fs::read(work.join("tracked.txt")).unwrap();
    let before_index = fs::read(work.join(".git/index")).unwrap();

    let stopped = git2(
        &work,
        &["apply", "--3way", "--", patch.to_str().unwrap()],
        &[],
    );
    assert_eq!(stopped.status.code(), Some(1));
    fs::write(work.join("tracked.txt"), b"one\nresolved\n").unwrap();
    git(&work, &["add", "tracked.txt"]);

    let recovered = git2(&work, &["recover"], &[]);
    assert!(
        recovered.status.success(),
        "{}",
        String::from_utf8_lossy(&recovered.stderr)
    );
    assert!(!work.join(".git/git2/pending/delegated").exists());
    assert_eq!(
        fs::read(work.join("tracked.txt")).unwrap(),
        b"one\nresolved\n"
    );
    let oplog = String::from_utf8(git2(&work, &["oplog", "--oneline"], &[]).stdout).unwrap();
    assert_eq!(oplog.matches("git2:apply").count(), 1, "{oplog}");

    let undone = git2(&work, &["undo"], &[]);
    assert!(
        undone.status.success(),
        "{}",
        String::from_utf8_lossy(&undone.stderr)
    );
    assert_eq!(fs::read(work.join("tracked.txt")).unwrap(), before);
    assert_eq!(fs::read(work.join(".git/index")).unwrap(), before_index);
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn failing_apply_leaves_no_pending_record_or_operation() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "failure");
    adopt(&work);
    let patch = edit_patch(root.path(), &work);
    fs::write(work.join("tracked.txt"), b"different\n").unwrap();
    let before = fs::read(work.join("tracked.txt")).unwrap();

    let failed = git2(&work, &["apply", "--", patch.to_str().unwrap()], &[]);
    assert_failed(&failed, "apply");
    assert!(!work.join(".git/git2/pending/delegated").exists());
    assert_eq!(fs::read(work.join("tracked.txt")).unwrap(), before);
    let status = git2(&work, &["recover", "--status"], &[]);
    assert_eq!(
        String::from_utf8(status.stdout).unwrap().trim(),
        "no pending transaction"
    );
    let oplog = String::from_utf8(git2(&work, &["oplog", "--oneline"], &[]).stdout).unwrap();
    assert!(!oplog.contains("git2:apply"), "{oplog}");
}

#[test]
fn am_two_patch_series_matches_git_am_with_fixed_dates() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "series");
    let (mbox, _tip) = series(root.path(), &work);
    let twin = clone_twin(root.path(), &work, "series-twin");
    adopt(&work);
    let before = stdout(&work, &["rev-parse", "HEAD"]);
    let env = [
        ("GIT_AUTHOR_DATE", PATCH_DATE),
        ("GIT_COMMITTER_DATE", PATCH_DATE),
    ];

    let ours = git2(
        &work,
        &[
            "am",
            "--committer-date-is-author-date",
            mbox.to_str().unwrap(),
        ],
        &env,
    );
    assert!(
        ours.status.success(),
        "{}",
        String::from_utf8_lossy(&ours.stderr)
    );
    assert!(
        String::from_utf8_lossy(&ours.stdout).contains("as operation"),
        "{}",
        String::from_utf8_lossy(&ours.stdout)
    );
    let theirs = git_raw(
        &twin,
        &[
            "am",
            "--committer-date-is-author-date",
            mbox.to_str().unwrap(),
        ],
        &env,
    );
    assert!(
        theirs.status.success(),
        "{}",
        String::from_utf8_lossy(&theirs.stderr)
    );

    assert_eq!(
        stdout(&work, &["rev-parse", "HEAD"]),
        stdout(&twin, &["rev-parse", "HEAD"])
    );
    assert_eq!(
        git(&work, &["cat-file", "-p", "HEAD"]).stdout,
        git(&twin, &["cat-file", "-p", "HEAD"]).stdout
    );
    assert_eq!(
        git(&work, &["log", "--format=%H%n%s"]).stdout,
        git(&twin, &["log", "--format=%H%n%s"]).stdout
    );
    assert_eq!(fs::read(work.join("b.txt")).unwrap(), b"second\n");
    let oplog = String::from_utf8(git2(&work, &["oplog", "--oneline"], &[]).stdout).unwrap();
    assert!(oplog.contains("git2:am"), "{oplog}");

    let undone = git2(&work, &["undo"], &[]);
    assert!(
        undone.status.success(),
        "{}",
        String::from_utf8_lossy(&undone.stderr)
    );
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before);
    assert!(!work.join("b.txt").exists());
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn am_conflict_skip_continues_with_the_second_patch() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "skip");
    let (mbox, _tip) = series(root.path(), &work);
    fs::write(work.join("tracked.txt"), b"main change\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "main change"]);
    adopt(&work);
    let before = fs::read(work.join("tracked.txt")).unwrap();

    let stopped = git2(&work, &["am", mbox.to_str().unwrap()], &[]);
    assert_eq!(stopped.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&stopped.stderr);
    assert!(!stderr.starts_with("Error:"), "{stderr}");
    assert!(stderr.contains("git2 am --continue"), "{stderr}");
    assert!(stderr.contains("git2 am --skip"), "{stderr}");
    assert!(stderr.contains("git2 am --abort"), "{stderr}");
    assert!(work.join(".git/rebase-apply").exists());
    assert!(work.join(".git/git2/pending/delegated").exists());

    let skipped = git2(&work, &["am", "--skip"], &[]);
    assert!(
        skipped.status.success(),
        "{}",
        String::from_utf8_lossy(&skipped.stderr)
    );
    assert_eq!(fs::read(work.join("tracked.txt")).unwrap(), before);
    assert_eq!(fs::read(work.join("b.txt")).unwrap(), b"second\n");
    assert_eq!(stdout(&work, &["log", "-1", "--format=%s"]), "second");
    let oplog = String::from_utf8(git2(&work, &["oplog", "--oneline"], &[]).stdout).unwrap();
    assert_eq!(oplog.matches("git2:am").count(), 1, "{oplog}");

    let undone = git2(&work, &["undo"], &[]);
    assert!(
        undone.status.success(),
        "{}",
        String::from_utf8_lossy(&undone.stderr)
    );
    assert!(!work.join("b.txt").exists());
    assert_eq!(fs::read(work.join("tracked.txt")).unwrap(), before);
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn am_continue_after_resolution_finishes_one_undoable_operation() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "continue");
    let (mbox, _tip) = series(root.path(), &work);
    fs::write(work.join("tracked.txt"), b"main change\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "main change"]);
    adopt(&work);
    let before = fs::read(work.join("tracked.txt")).unwrap();

    let stopped = git2(&work, &["am", mbox.to_str().unwrap()], &[]);
    assert_eq!(stopped.status.code(), Some(1));
    fs::write(work.join("tracked.txt"), b"resolved\n").unwrap();
    git(&work, &["add", "tracked.txt"]);
    let continued = git2(&work, &["am", "--continue"], &[]);
    assert!(
        continued.status.success(),
        "{}",
        String::from_utf8_lossy(&continued.stderr)
    );
    assert_eq!(fs::read(work.join("tracked.txt")).unwrap(), b"resolved\n");
    assert_eq!(fs::read(work.join("b.txt")).unwrap(), b"second\n");
    let oplog = String::from_utf8(git2(&work, &["oplog", "--oneline"], &[]).stdout).unwrap();
    assert_eq!(oplog.matches("git2:am").count(), 1, "{oplog}");

    let undone = git2(&work, &["undo"], &[]);
    assert!(
        undone.status.success(),
        "{}",
        String::from_utf8_lossy(&undone.stderr)
    );
    assert!(!work.join("b.txt").exists());
    assert_eq!(fs::read(work.join("tracked.txt")).unwrap(), before);
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn am_abort_restores_the_before_view_without_git_am_abort() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "abort");
    let (mbox, _tip) = series(root.path(), &work);
    fs::write(work.join("tracked.txt"), b"main change\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "main change"]);
    adopt(&work);
    let before = fs::read(work.join("tracked.txt")).unwrap();
    let before_head = stdout(&work, &["rev-parse", "HEAD"]);
    let before_index = fs::read(work.join(".git/index")).unwrap();

    let stopped = git2(&work, &["am", mbox.to_str().unwrap()], &[]);
    assert_eq!(stopped.status.code(), Some(1));
    let aborted = git2(&work, &["am", "--abort"], &[]);
    assert!(
        aborted.status.success(),
        "{}",
        String::from_utf8_lossy(&aborted.stderr)
    );
    assert!(
        String::from_utf8_lossy(&aborted.stdout).contains("aborted am"),
        "{}",
        String::from_utf8_lossy(&aborted.stdout)
    );
    assert_eq!(fs::read(work.join("tracked.txt")).unwrap(), before);
    assert_eq!(fs::read(work.join(".git/index")).unwrap(), before_index);
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before_head);
    assert!(!work.join(".git/rebase-apply").exists());
    assert!(!work.join(".git/git2/pending/delegated").exists());
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn am_quit_and_interactive_are_refused_before_mutation() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "refusals");
    adopt(&work);

    for args in [
        vec!["am", "--quit"],
        vec!["am", "-i"],
        vec!["am", "--interactive"],
    ] {
        let output = git2(&work, &args, &[]);
        assert_failed(&output, &format!("{args:?}"));
        assert!(!work.join(".git/git2/pending/delegated").exists());
    }
}

#[test]
fn am_show_current_patch_is_read_only() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "show-patch");
    let (mbox, _tip) = series(root.path(), &work);
    fs::write(work.join("tracked.txt"), b"main change\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "main change"]);
    adopt(&work);

    let stopped = git2(&work, &["am", mbox.to_str().unwrap()], &[]);
    assert_eq!(stopped.status.code(), Some(1));
    let shown = git2(&work, &["am", "--show-current-patch"], &[]);
    assert!(
        shown.status.success(),
        "{}",
        String::from_utf8_lossy(&shown.stderr)
    );
    assert!(
        String::from_utf8_lossy(&shown.stdout).contains("tracked.txt"),
        "{}",
        String::from_utf8_lossy(&shown.stdout)
    );
    assert!(work.join(".git/git2/pending/delegated").exists());
    assert!(git2(&work, &["am", "--abort"], &[]).status.success());
}

#[cfg(debug_assertions)]
#[test]
fn am_child_abort_recovers_with_rollback() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "crash");
    let (mbox, _tip) = series(root.path(), &work);
    adopt(&work);
    let before = fs::read(work.join("tracked.txt")).unwrap();
    let before_head = stdout(&work, &["rev-parse", "HEAD"]);

    let killed = git2(
        &work,
        &["am", mbox.to_str().unwrap()],
        &[("GIT2_TEST_FAILPOINT", "abort:before_finalize")],
    );
    assert_failed(&killed, "am abort failpoint");
    assert!(work.join(".git/git2/pending/delegated").exists());
    let status = git2(&work, &["recover", "--status"], &[]);
    assert!(
        String::from_utf8(status.stdout)
            .unwrap()
            .contains("phase: delegated")
    );

    let rolled = git2(&work, &["recover", "--rollback"], &[]);
    assert!(
        rolled.status.success(),
        "{}",
        String::from_utf8_lossy(&rolled.stderr)
    );
    assert_eq!(fs::read(work.join("tracked.txt")).unwrap(), before);
    assert!(!work.join("b.txt").exists());
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before_head);
    assert!(!work.join(".git/git2/pending/delegated").exists());
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn patch_commands_run_natively_without_git_on_path() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "no-git");
    let patch = edit_patch(root.path(), &work);
    let (mbox, _) = series(root.path(), &work);
    adopt(&work);
    let no_path = [("PATH", "")];

    for args in [
        vec!["format-patch", "--stdout", "-1"],
        vec!["apply", "--check", patch.to_str().unwrap()],
        vec!["apply", "--", patch.to_str().unwrap()],
    ] {
        let output = git2(&work, &args, &no_path);
        assert!(
            output.status.success(),
            "{args:?} failed with PATH=\"\": {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!work.join(".git/git2/pending/delegated").exists());
        assert!(!work.join(".git/git2/pending/active").exists());
    }
    assert_eq!(fs::read(work.join("tracked.txt")).unwrap(), b"one\nTWO\n");

    // Conflicting `am`, `--show-current-patch`, and `--abort` all run with PATH="".
    let conflict = git2(&work, &["am", mbox.to_str().unwrap()], &no_path);
    assert_eq!(conflict.status.code(), Some(1));
    let show = git2(&work, &["am", "--show-current-patch=diff"], &no_path);
    assert!(
        show.status.success(),
        "{}",
        String::from_utf8_lossy(&show.stderr)
    );
    let aborted = git2(&work, &["am", "--abort"], &no_path);
    assert!(
        aborted.status.success(),
        "{}",
        String::from_utf8_lossy(&aborted.stderr)
    );

    // Clean `am` series on a reset tree runs natively with PATH="".
    assert!(git2(&work, &["undo"], &no_path).status.success());
    assert_eq!(fs::read(work.join("tracked.txt")).unwrap(), b"one\ntwo\n");
    let applied = git2(&work, &["am", mbox.to_str().unwrap()], &no_path);
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    assert_eq!(fs::read(work.join("b.txt")).unwrap(), b"second\n");
}

#[test]
fn apply_handles_non_utf8_patch_path() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "odd-patch");
    adopt(&work);
    let patch = edit_patch(root.path(), &work);
    let patch_name = OsStr::from_bytes(b"patch \xff\tfile");
    let odd_patch = root.path().join(patch_name);
    fs::copy(&patch, &odd_patch).unwrap();
    let before = fs::read(work.join("tracked.txt")).unwrap();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_git2"));
    base_environment(&mut cmd, &[]);
    let output = cmd
        .arg("apply")
        .arg("--")
        .arg(&odd_patch)
        .current_dir(&work)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(work.join("tracked.txt")).unwrap(), b"one\nTWO\n");

    assert!(git2(&work, &["undo"], &[]).status.success());
    assert_eq!(fs::read(work.join("tracked.txt")).unwrap(), before);
}
