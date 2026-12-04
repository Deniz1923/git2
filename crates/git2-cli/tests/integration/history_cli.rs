use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Command, Output};

fn git2(directory: &Path, arguments: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_git2"));
    cmd.args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "History CLI")
        .env("GIT_AUTHOR_EMAIL", "history-cli@example.invalid")
        .env("GIT_COMMITTER_NAME", "History CLI")
        .env("GIT_COMMITTER_EMAIL", "history-cli@example.invalid");
    for &(key, value) in extra_env {
        cmd.env(key, value);
    }
    cmd.output().expect("run git2")
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "History CLI")
        .env("GIT_AUTHOR_EMAIL", "history-cli@example.invalid")
        .env("GIT_COMMITTER_NAME", "History CLI")
        .env("GIT_COMMITTER_EMAIL", "history-cli@example.invalid")
        .output()
        .expect("git must be installed for delegated history CLI tests");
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

fn assert_conflict_stop(output: &Output, kind: &str) {
    assert_eq!(
        output.status.code(),
        Some(1),
        "a conflict stop must exit with status 1: {:?}",
        output.status
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.starts_with("Error:"),
        "conflict report must not have an `Error:` prefix: {stderr}"
    );
    assert!(stderr.contains("stopped with conflicts"), "{stderr}");
    assert!(
        stderr.contains(&format!("git2 {kind} --continue")),
        "{stderr}"
    );
    assert!(stderr.contains(&format!("git2 {kind} --abort")), "{stderr}");
}

fn setup(root: &Path, name: &str) -> std::path::PathBuf {
    let work = root.join(name);
    fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "--quiet", "-b", "main"]);
    git(&work, &["config", "user.name", "History CLI"]);
    git(
        &work,
        &["config", "user.email", "history-cli@example.invalid"],
    );
    fs::write(work.join("base.txt"), b"base\n").unwrap();
    git(&work, &["add", "base.txt"]);
    git(&work, &["commit", "--quiet", "-m", "base"]);
    let adopt = git2(&work, &["adopt"], &[]);
    assert!(
        adopt.status.success(),
        "{}",
        String::from_utf8_lossy(&adopt.stderr)
    );
    work
}

#[test]
fn relative_git_dir_survives_a_delegated_cwd_change() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "relative-git-dir");
    fs::create_dir(work.join("sub")).unwrap();
    fs::write(work.join("sub/s.txt"), b"s\n").unwrap();
    git(&work, &["add", "sub/s.txt"]);
    git(&work, &["commit", "--quiet", "-m", "sub"]);
    git(&work, &["branch", "topic"]);

    let output = git2(
        &work.join("sub"),
        &["merge", "topic"],
        &[("GIT_DIR", "../.git")],
    );
    assert!(
        output.status.success(),
        "git2 merge from sub/ with GIT_DIR=../.git failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn abort_and_rollback_work_with_an_explicit_git_dir() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "explicit-git-dir");
    let git_dir = work.join(".git").to_str().unwrap().to_owned();
    let env = [("GIT_DIR", git_dir.as_str())];

    git(&work, &["checkout", "--quiet", "-b", "side"]);
    fs::write(work.join("base.txt"), b"theirs\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "theirs"]);
    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("base.txt"), b"ours\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "ours"]);
    let before = stdout(&work, &["rev-parse", "HEAD"]);

    let stopped = git2(&work, &["merge", "side"], &env);
    assert_conflict_stop(&stopped, "merge");
    let aborted = git2(&work, &["merge", "--abort"], &env);
    assert!(
        aborted.status.success(),
        "merge --abort with GIT_DIR failed: {}",
        String::from_utf8_lossy(&aborted.stderr)
    );
    assert_eq!(fs::read(work.join("base.txt")).unwrap(), b"ours\n");
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before);

    let stopped = git2(&work, &["merge", "side"], &env);
    assert_conflict_stop(&stopped, "merge");
    let rolled_back = git2(&work, &["recover", "--rollback"], &env);
    assert!(
        rolled_back.status.success(),
        "recover --rollback with GIT_DIR failed: {}",
        String::from_utf8_lossy(&rolled_back.stderr)
    );
    assert_eq!(fs::read(work.join("base.txt")).unwrap(), b"ours\n");
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before);
}

#[test]
fn cli_merge_rebase_cherry_pick_and_revert_emit_undoable_operations() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "all");

    git(&work, &["checkout", "--quiet", "-b", "feature"]);
    fs::write(work.join("feature.txt"), b"feature\n").unwrap();
    git(&work, &["add", "feature.txt"]);
    git(&work, &["commit", "--quiet", "-m", "feature"]);
    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("local.txt"), b"local\n").unwrap();
    git(&work, &["add", "local.txt"]);
    git(&work, &["commit", "--quiet", "-m", "local"]);
    let local = stdout(&work, &["rev-parse", "HEAD"]);
    let feature = stdout(&work, &["rev-parse", "feature"]);

    // --ff-only refuses a divergence without leaving a pending record.
    let refused = git2(&work, &["merge", "--ff-only", "feature"], &[]);
    assert!(!refused.status.success());
    assert!(!work.join(".git/git2/pending/delegated").exists());

    // --no-ff records one undoable merge.
    let merged = git2(
        &work,
        &["merge", "--no-ff", "-m", "merge feature", "feature"],
        &[],
    );
    assert!(
        merged.status.success(),
        "{}",
        String::from_utf8_lossy(&merged.stderr)
    );
    let merged_out = String::from_utf8(merged.stdout).unwrap();
    assert!(merged_out.contains("merge feature"), "{merged_out}");
    assert!(merged_out.contains("as operation"), "{merged_out}");
    assert!(work.join("feature.txt").exists());
    let oplog = String::from_utf8(git2(&work, &["oplog"], &[]).stdout).unwrap();
    assert!(oplog.contains("git2:merge --no-ff"), "{oplog}");
    let undone = git2(&work, &["undo"], &[]);
    assert!(
        undone.status.success(),
        "{}",
        String::from_utf8_lossy(&undone.stderr)
    );
    assert!(!work.join("feature.txt").exists());
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), local);

    // Rebase replays the local commit onto feature; undo restores the branch.
    let rebased = git2(&work, &["rebase", "feature"], &[]);
    assert!(
        rebased.status.success(),
        "{}",
        String::from_utf8_lossy(&rebased.stderr)
    );
    assert!(
        String::from_utf8(rebased.stdout)
            .unwrap()
            .contains("rebase feature")
    );
    assert!(work.join("local.txt").exists());
    assert!(
        String::from_utf8(git2(&work, &["oplog"], &[]).stdout)
            .unwrap()
            .contains("git2:rebase feature")
    );
    assert!(git2(&work, &["undo"], &[]).status.success());
    assert!(work.join("local.txt").exists());
    assert!(!work.join("feature.txt").exists());

    // Cherry-pick the feature commit, then revert the local commit; both are undoable.
    let picked = git2(&work, &["cherry-pick", &feature], &[]);
    assert!(
        picked.status.success(),
        "{}",
        String::from_utf8_lossy(&picked.stderr)
    );
    assert!(
        String::from_utf8(picked.stdout)
            .unwrap()
            .contains("cherry-pick")
    );
    assert!(work.join("feature.txt").exists());
    assert!(git2(&work, &["undo"], &[]).status.success());
    assert!(!work.join("feature.txt").exists());

    let reverted = git2(&work, &["revert", &local], &[]);
    assert!(
        reverted.status.success(),
        "{}",
        String::from_utf8_lossy(&reverted.stderr)
    );
    assert!(
        String::from_utf8(reverted.stdout)
            .unwrap()
            .contains("revert")
    );
    assert!(!work.join("local.txt").exists());
    assert!(
        String::from_utf8(git2(&work, &["oplog"], &[]).stdout)
            .unwrap()
            .contains("git2:revert")
    );
    assert!(git2(&work, &["undo"], &[]).status.success());
    assert!(work.join("local.txt").exists());
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_conflict_reports_raw_byte_paths_and_continue_or_abort() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "bytes");
    let odd = b"odd -\xff name\n.txt".to_vec();
    let odd_os = OsStr::from_bytes(&odd);

    std::fs::write(work.join(odd_os), b"base\n").unwrap();
    // `git add` must receive the raw byte path, not a lossy rendering.
    let mut add = Command::new("git");
    add.arg("add").arg("--").arg(odd_os).current_dir(&work);
    assert!(add.status().unwrap().success());
    git(&work, &["commit", "--quiet", "-m", "add odd"]);

    git(&work, &["checkout", "--quiet", "-b", "side"]);
    fs::write(work.join(odd_os), b"theirs\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "theirs"]);
    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join(odd_os), b"ours\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "ours"]);
    let before = stdout(&work, &["rev-parse", "HEAD"]);

    let stopped = git2(&work, &["merge", "side"], &[]);
    assert_conflict_stop(&stopped, "merge");
    assert!(
        stopped
            .stderr
            .windows(odd.len())
            .any(|window| window == odd)
    );
    let status = git2(&work, &["recover", "--status"], &[]);
    let status_text = String::from_utf8(status.stdout).unwrap();
    assert!(status_text.contains("phase: delegated"));
    assert!(status_text.contains("conflict state: present"));

    let aborted = git2(&work, &["merge", "--abort"], &[]);
    assert!(
        aborted.status.success(),
        "{}",
        String::from_utf8_lossy(&aborted.stderr)
    );
    assert_eq!(fs::read(work.join(odd_os)).unwrap(), b"ours\n");
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before);
    assert!(!work.join(".git/MERGE_HEAD").exists());

    let stopped = git2(&work, &["merge", "side"], &[]);
    assert_conflict_stop(&stopped, "merge");
    fs::write(work.join(odd_os), b"resolved\n").unwrap();
    let mut add = Command::new("git");
    add.arg("add").arg("--").arg(odd_os).current_dir(&work);
    assert!(add.status().unwrap().success());
    let continued = git2(&work, &["merge", "--continue"], &[]);
    assert!(
        continued.status.success(),
        "{}",
        String::from_utf8_lossy(&continued.stderr)
    );
    assert_eq!(fs::read(work.join(odd_os)).unwrap(), b"resolved\n");
    assert!(
        String::from_utf8(git2(&work, &["oplog"], &[]).stdout)
            .unwrap()
            .contains("git2:merge side")
    );
    assert!(git2(&work, &["undo"], &[]).status.success());
    assert_eq!(fs::read(work.join(odd_os)).unwrap(), b"ours\n");
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_abort_after_staging_a_resolution_restores_pre_operation_state() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "staged-abort-cli");

    git(&work, &["checkout", "--quiet", "-b", "side"]);
    fs::write(work.join("base.txt"), b"theirs\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "theirs"]);
    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("base.txt"), b"ours\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "ours"]);

    let orig = b"dddddddddddddddddddddddddddddddddddddddd\n".to_vec();
    let fetch = b"fetch sentinel\n".to_vec();
    fs::write(work.join(".git/ORIG_HEAD"), &orig).unwrap();
    fs::write(work.join(".git/FETCH_HEAD"), &fetch).unwrap();
    let before_head = stdout(&work, &["rev-parse", "HEAD"]);

    assert_conflict_stop(&git2(&work, &["merge", "side"], &[]), "merge");
    fs::write(work.join("base.txt"), b"resolved\n").unwrap();
    git(&work, &["add", "base.txt"]);
    let aborted = git2(&work, &["merge", "--abort"], &[]);
    assert!(
        aborted.status.success(),
        "{}",
        String::from_utf8_lossy(&aborted.stderr)
    );
    let output = String::from_utf8(aborted.stdout).unwrap();
    assert!(
        output.starts_with("aborted merge; restored pre-operation view "),
        "{output}"
    );
    assert_eq!(fs::read(work.join(".git/ORIG_HEAD")).unwrap(), orig);
    assert_eq!(fs::read(work.join(".git/FETCH_HEAD")).unwrap(), fetch);
    assert!(!work.join(".git/git2/pending/delegated").exists());
    assert!(!work.join(".git/MERGE_HEAD").exists());
    assert_eq!(fs::read(work.join("base.txt")).unwrap(), b"ours\n");
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before_head);
    git(&work, &["fsck", "--full", "--strict"]);

    // A rebase conflict leaves REBASE_HEAD; --abort must remove it as Git's own abort does.
    assert_conflict_stop(&git2(&work, &["rebase", "side"], &[]), "rebase");
    assert!(work.join(".git/REBASE_HEAD").exists());
    let aborted = git2(&work, &["rebase", "--abort"], &[]);
    assert!(
        aborted.status.success(),
        "{}",
        String::from_utf8_lossy(&aborted.stderr)
    );
    assert!(!work.join(".git/REBASE_HEAD").exists());
    assert_eq!(fs::read(work.join("base.txt")).unwrap(), b"ours\n");
    assert_eq!(fs::read(work.join(".git/ORIG_HEAD")).unwrap(), orig);
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_argument_and_lifecycle_refusals_are_explicit() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "args");

    for arguments in [
        vec!["merge"],
        vec!["merge", "--ff-only", "--no-ff", "HEAD"],
        vec!["merge", "--continue", "--abort"],
        vec!["rebase", "--onto", "HEAD"],
        vec!["cherry-pick"],
        vec!["revert"],
    ] {
        let output = git2(&work, &arguments, &[]);
        assert!(
            !output.status.success(),
            "{arguments:?} should be rejected: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    for arguments in [
        vec!["merge", "--continue"],
        vec!["merge", "--abort"],
        vec!["rebase", "--continue"],
        vec!["revert", "--abort"],
    ] {
        let output = git2(&work, &arguments, &[]);
        assert!(
            !output.status.success(),
            "{arguments:?} should need a pending record"
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("no pending"),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Wrong-kind continue/abort is refused while a different command is pending.
    git(&work, &["checkout", "--quiet", "-b", "side"]);
    fs::write(work.join("base.txt"), b"theirs\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "theirs"]);
    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("base.txt"), b"ours\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "ours"]);
    assert_conflict_stop(&git2(&work, &["merge", "side"], &[]), "merge");
    let wrong = git2(&work, &["revert", "--continue"], &[]);
    assert!(!wrong.status.success());
    assert!(String::from_utf8_lossy(&wrong.stderr).contains("not a `revert`"));
    let wrong = git2(&work, &["cherry-pick", "--abort"], &[]);
    assert!(!wrong.status.success());
    assert!(String::from_utf8_lossy(&wrong.stderr).contains("not a `cherry-pick`"));
    assert!(git2(&work, &["merge", "--abort"], &[]).status.success());
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_rebase_continue_stops_again_with_exit_one_then_completes_with_zero() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "two-stops");
    fs::write(work.join("second.txt"), b"base\n").unwrap();
    git(&work, &["add", "second.txt"]);
    git(&work, &["commit", "--quiet", "-m", "base second"]);

    git(&work, &["checkout", "--quiet", "-b", "upstream"]);
    fs::write(work.join("base.txt"), b"up-base\n").unwrap();
    fs::write(work.join("second.txt"), b"up-second\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "upstream"]);
    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("base.txt"), b"local-base\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "local base"]);
    fs::write(work.join("second.txt"), b"local-second\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "local second"]);
    let before = stdout(&work, &["rev-parse", "HEAD"]);

    assert_conflict_stop(&git2(&work, &["rebase", "upstream"], &[]), "rebase");
    fs::write(work.join("base.txt"), b"resolved-base\n").unwrap();
    git(&work, &["add", "base.txt"]);
    assert_conflict_stop(&git2(&work, &["rebase", "--continue"], &[]), "rebase");

    fs::write(work.join("second.txt"), b"resolved-second\n").unwrap();
    git(&work, &["add", "second.txt"]);
    let finished = git2(&work, &["rebase", "--continue"], &[]);
    assert!(
        finished.status.success(),
        "{}",
        String::from_utf8_lossy(&finished.stderr)
    );
    assert_eq!(
        fs::read(work.join("second.txt")).unwrap(),
        b"resolved-second\n"
    );
    assert_eq!(
        String::from_utf8(git2(&work, &["oplog"], &[]).stdout)
            .unwrap()
            .matches("git2:rebase upstream")
            .count(),
        1
    );
    assert!(git2(&work, &["undo"], &[]).status.success());
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before);
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_delegated_process_kills_recover_without_duplicating_history() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "crash");
    git(&work, &["checkout", "--quiet", "-b", "topic"]);
    fs::write(work.join("topic.txt"), b"topic\n").unwrap();
    git(&work, &["add", "topic.txt"]);
    git(&work, &["commit", "--quiet", "-m", "topic"]);
    git(&work, &["checkout", "--quiet", "main"]);
    let before = stdout(&work, &["rev-parse", "HEAD"]);

    // Killed after the pending record was persisted but before Git ran: rollback restores the
    // exact pre-command state.
    let killed = git2(
        &work,
        &["merge", "topic"],
        &[("GIT2_TEST_FAILPOINT", "abort:after_prepare")],
    );
    assert!(!killed.status.success());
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
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before);
    assert!(!work.join("topic.txt").exists());

    // Killed after Git completed and recovery HEAD moved: recover finalizes without a duplicate.
    let killed = git2(
        &work,
        &["merge", "topic"],
        &[("GIT2_TEST_FAILPOINT", "abort:after_head_selection")],
    );
    assert!(!killed.status.success());
    assert!(work.join("topic.txt").exists());
    let recovered = git2(&work, &["recover"], &[]);
    assert!(
        recovered.status.success(),
        "{}",
        String::from_utf8_lossy(&recovered.stderr)
    );
    let oplog = String::from_utf8(git2(&work, &["oplog"], &[]).stdout).unwrap();
    assert_eq!(oplog.matches("git2:merge topic").count(), 1, "{oplog}");
    assert!(git2(&work, &["undo"], &[]).status.success());
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before);
    git(&work, &["fsck", "--full", "--strict"]);
}
