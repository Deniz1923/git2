//! Regression coverage for the stopped-operation lifecycle: refusal ordering, the `commit`
//! preflight, undo preservation, combined conflict diffs, and Git's branch state wording.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn git2_env(directory: &Path, arguments: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_git2"));
    command
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "R1 Review")
        .env("GIT_AUTHOR_EMAIL", "r1-review@example.invalid")
        .env("GIT_COMMITTER_NAME", "R1 Review")
        .env("GIT_COMMITTER_EMAIL", "r1-review@example.invalid");
    for &(key, value) in extra_env {
        command.env(key, value);
    }
    command.output().expect("run git2")
}

fn git2(directory: &Path, arguments: &[&str]) -> Output {
    git2_env(directory, arguments, &[])
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "R1 Review")
        .env("GIT_AUTHOR_EMAIL", "r1-review@example.invalid")
        .env("GIT_COMMITTER_NAME", "R1 Review")
        .env("GIT_COMMITTER_EMAIL", "r1-review@example.invalid")
        .output()
        .expect("git must be installed");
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
    git(&work, &["config", "user.name", "R1 Review"]);
    git(
        &work,
        &["config", "user.email", "r1-review@example.invalid"],
    );
    fs::write(work.join("base.txt"), b"base\n").unwrap();
    git(&work, &["add", "base.txt"]);
    git(&work, &["commit", "--quiet", "-m", "base"]);
    let adopt = git2(&work, &["adopt"]);
    assert!(
        adopt.status.success(),
        "adopt failed: {}",
        String::from_utf8_lossy(&adopt.stderr)
    );
    work
}

/// Create `f.txt` content conflict with `sides` ("ours"/"theirs") on a `side` branch.
fn make_conflict(work: &Path) {
    git(work, &["checkout", "--quiet", "-b", "side"]);
    fs::write(work.join("f.txt"), b"theirs\n").unwrap();
    git(work, &["add", "f.txt"]);
    git(work, &["commit", "--quiet", "-m", "theirs"]);
    git(work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("f.txt"), b"ours\n").unwrap();
    git(work, &["add", "f.txt"]);
    git(work, &["commit", "--quiet", "-m", "ours"]);
    let merged = git2(work, &["merge", "side"]);
    assert!(
        !merged.status.success(),
        "merge must stop with a conflict: {}",
        String::from_utf8_lossy(&merged.stderr)
    );
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn abort_partial_mutation_when_worktree_entry_is_uncapturable() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "abort-partial");
    make_conflict(&work);
    fs::write(work.join("f.txt"), b"resolved\n").unwrap();
    // A nested repository created while resolving cannot be captured by recovery views.
    git(&work, &["init", "--quiet", "nested"]);

    let abort = git2(&work, &["merge", "--abort"]);
    assert!(
        !abort.status.success(),
        "abort should refuse the nested repo"
    );
    assert!(
        work.join(".git/MERGE_HEAD").exists(),
        "failed `--abort` must leave the merge state intact; it removed MERGE_HEAD"
    );
    let stages = stdout(&work, &["ls-files", "--stage"]);
    assert!(
        stages.contains(" 2\tf.txt") && stages.contains(" 3\tf.txt"),
        "failed `--abort` destroyed the conflict index:\n{stages}"
    );
}

#[test]
fn failed_commit_must_not_create_the_merge_commit() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "commit-partial");
    make_conflict(&work);
    let before = stdout(&work, &["rev-parse", "HEAD"]);
    fs::write(work.join("f.txt"), b"resolved\n").unwrap();
    assert_success(&git2(&work, &["add", "f.txt"]));
    git(&work, &["init", "--quiet", "nested"]);

    let commit = git2(&work, &["commit", "-m", "merged"]);
    if commit.status.success() {
        assert!(
            !work.join(".git/git2/pending/delegated").exists(),
            "successful commit left the delegated record active"
        );
    } else {
        assert_eq!(
            stdout(&work, &["rev-parse", "HEAD"]),
            before,
            "`git2 commit` reported failure but created the merge commit"
        );
    }
}

#[test]
fn combined_diff_keeps_trailing_deletion_hunks() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("diff-trailing");
    fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "--quiet", "-b", "main"]);
    git(&work, &["config", "user.name", "R1 Review"]);
    git(
        &work,
        &["config", "user.email", "r1-review@example.invalid"],
    );
    fs::write(work.join("f.txt"), b"a\n").unwrap();
    git(&work, &["add", "f.txt"]);
    git(&work, &["commit", "--quiet", "-m", "base"]);
    assert_success(&git2(&work, &["adopt"]));
    git(&work, &["checkout", "--quiet", "-b", "side"]);
    fs::write(work.join("f.txt"), b"a\nb\n").unwrap();
    git(&work, &["add", "f.txt"]);
    git(&work, &["commit", "--quiet", "-m", "side"]);
    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("f.txt"), b"a\nc\n").unwrap();
    git(&work, &["add", "f.txt"]);
    git(&work, &["commit", "--quiet", "-m", "main"]);
    let merged = git2(&work, &["merge", "side"]);
    assert!(!merged.status.success());

    // The worktree ends after `a`; both parents delete a trailing line.
    fs::write(work.join("f.txt"), b"a\n").unwrap();
    let ours = git2(&work, &["diff"]);
    let theirs = git(&work, &["diff"]);
    assert_eq!(
        String::from_utf8_lossy(&ours.stdout),
        String::from_utf8_lossy(&theirs.stdout),
        "combined conflict diff dropped the trailing-deletion hunk"
    );
}

#[test]
fn combined_diff_reports_binary_conflicts_like_git() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("diff-binary");
    fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "--quiet", "-b", "main"]);
    git(&work, &["config", "user.name", "R1 Review"]);
    git(
        &work,
        &["config", "user.email", "r1-review@example.invalid"],
    );
    fs::write(work.join("b.bin"), b"base\0x\n").unwrap();
    git(&work, &["add", "b.bin"]);
    git(&work, &["commit", "--quiet", "-m", "base"]);
    assert_success(&git2(&work, &["adopt"]));
    git(&work, &["checkout", "--quiet", "-b", "side"]);
    fs::write(work.join("b.bin"), b"theirs\0y\n").unwrap();
    git(&work, &["add", "b.bin"]);
    git(&work, &["commit", "--quiet", "-m", "side"]);
    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("b.bin"), b"ours\0z\n").unwrap();
    git(&work, &["add", "b.bin"]);
    git(&work, &["commit", "--quiet", "-m", "main"]);
    let merged = git2(&work, &["merge", "side"]);
    assert!(!merged.status.success());

    let ours = git2(&work, &["diff"]);
    let theirs = git(&work, &["diff"]);
    assert_eq!(
        String::from_utf8_lossy(&ours.stdout),
        String::from_utf8_lossy(&theirs.stdout),
        "combined conflict diff did not print `Binary files differ`"
    );
}

#[test]
fn combined_diff_quotes_path_prefix_like_git() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("diff-quote");
    fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "--quiet", "-b", "main"]);
    git(&work, &["config", "user.name", "R1 Review"]);
    git(
        &work,
        &["config", "user.email", "r1-review@example.invalid"],
    );
    let name = "a\tb.txt";
    fs::write(work.join(name), b"base\n").unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "--quiet", "-m", "base"]);
    assert_success(&git2(&work, &["adopt"]));
    git(&work, &["checkout", "--quiet", "-b", "side"]);
    fs::write(work.join(name), b"theirs\n").unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "--quiet", "-m", "side"]);
    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join(name), b"ours\n").unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "--quiet", "-m", "main"]);
    let merged = git2(&work, &["merge", "side"]);
    assert!(!merged.status.success());

    let ours = git2(&work, &["diff"]);
    let theirs = git(&work, &["diff"]);
    assert_eq!(
        String::from_utf8_lossy(&ours.stdout),
        String::from_utf8_lossy(&theirs.stdout),
        "combined conflict diff quoted the path prefix incompatibly with Git"
    );
}

#[test]
fn undo_after_stopped_operation_keeps_created_untracked_file() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "undo-untracked");
    make_conflict(&work);
    fs::write(work.join("f.txt"), b"resolved\n").unwrap();
    assert_success(&git2(&work, &["add", "f.txt"]));
    fs::write(work.join("note.txt"), b"keep me\n").unwrap();
    assert_success(&git2(&work, &["commit", "-m", "merged"]));
    let merged_head = stdout(&work, &["rev-parse", "HEAD"]);

    let undo = git2(&work, &["undo"]);
    assert_success(&undo);
    assert!(
        work.join("note.txt").exists(),
        "`git2 undo` deleted an untracked file created during the stopped merge"
    );

    let redo = git2(&work, &["redo"]);
    assert_success(&redo);
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), merged_head);
    assert_eq!(fs::read(work.join("note.txt")).unwrap(), b"keep me\n");
    git(&work, &["fsck", "--full", "--strict"]);
}

#[cfg(debug_assertions)]
#[test]
fn read_only_diff_and_show_refuse_a_native_pending_journal() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "native-pending");
    fs::write(work.join("a.txt"), b"a\n").unwrap();
    git(&work, &["add", "a.txt"]);
    git(&work, &["commit", "--quiet", "-m", "a"]);
    let moved = git2_env(
        &work,
        &["mv", "a.txt", "b.txt"],
        &[("GIT2_TEST_FAILPOINT", "abort:after_action:0")],
    );
    assert!(!moved.status.success());
    assert!(
        work.join(".git/git2/pending/active").exists(),
        "failpoint did not leave a native pending journal"
    );

    let diff = git2(&work, &["diff"]);
    let show = git2(&work, &["show", "--stat", "HEAD"]);
    assert!(
        !diff.status.success(),
        "`git2 diff` must refuse a native pending journal; stdout: {}",
        String::from_utf8_lossy(&diff.stdout)
    );
    assert!(
        !show.status.success(),
        "`git2 show` must refuse a native pending journal; stdout: {}",
        String::from_utf8_lossy(&show.stdout)
    );
}

#[test]
fn branch_listing_reports_rebase_state_like_git() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "branch-rebase");
    git(&work, &["checkout", "--quiet", "-b", "upstream"]);
    fs::write(work.join("f.txt"), b"upstream\n").unwrap();
    git(&work, &["add", "f.txt"]);
    git(&work, &["commit", "--quiet", "-m", "upstream"]);
    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("f.txt"), b"local\n").unwrap();
    git(&work, &["add", "f.txt"]);
    git(&work, &["commit", "--quiet", "-m", "local"]);
    let rebase = git2(&work, &["rebase", "upstream"]);
    assert!(!rebase.status.success());

    let ours = git2(&work, &["branch"]);
    let theirs = git(&work, &["branch"]);
    assert_eq!(
        String::from_utf8_lossy(&ours.stdout),
        String::from_utf8_lossy(&theirs.stdout),
        "`git2 branch` does not show Git's rebase state"
    );
}

#[test]
fn branch_listing_reports_bisect_state_like_git() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "branch-bisect");
    for index in 1..=5 {
        fs::write(work.join(format!("f{index}.txt")), format!("{index}\n")).unwrap();
        git(&work, &["add", "."]);
        git(
            &work,
            &["commit", "--quiet", "-m", &format!("commit {index}")],
        );
    }
    git(&work, &["bisect", "start"]);
    git(&work, &["bisect", "bad"]);
    git(&work, &["bisect", "good", "HEAD~4"]);

    let ours = git2(&work, &["branch"]);
    let theirs = git(&work, &["branch"]);
    assert_eq!(
        String::from_utf8_lossy(&ours.stdout),
        String::from_utf8_lossy(&theirs.stdout),
        "`git2 branch` does not show Git's bisect state"
    );
    git(&work, &["bisect", "reset"]);
}

#[test]
fn stopped_add_refuses_private_git_paths_before_mutation() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "conflict-add-private");
    make_conflict(&work);
    let before = stdout(&work, &["ls-files", "--stage"]);

    for path in [".git/config", ".git/git2/HEAD"] {
        let refused = git2(&work, &["add", path]);
        assert!(
            !refused.status.success(),
            "`git2 add {path}` accepted private Git metadata during a stopped operation"
        );
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains("internal Git metadata"),
            "unexpected refusal for {path}: {}",
            String::from_utf8_lossy(&refused.stderr)
        );
    }
    assert_eq!(stdout(&work, &["ls-files", "--stage"]), before);
    assert_success(&git2(&work, &["add", "f.txt"]));
}

#[test]
fn sidecar_import_refuses_a_stopped_operation() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "sidecar-pending");
    let archive = root.path().join("sidecar.git2a");
    assert_success(&git2(
        &work,
        &["sidecar", "export", archive.to_str().unwrap()],
    ));
    make_conflict(&work);

    let before = stdout(&work, &["ls-files", "--stage"]);
    let imported = git2(&work, &["sidecar", "import", archive.to_str().unwrap()]);
    assert!(!imported.status.success());
    assert!(
        String::from_utf8_lossy(&imported.stderr).contains("stopped"),
        "sidecar import did not name the stopped operation: {}",
        String::from_utf8_lossy(&imported.stderr)
    );
    assert_eq!(stdout(&work, &["ls-files", "--stage"]), before);
    assert!(work.join(".git/MERGE_HEAD").exists());
}

fn setup_pull_remote(root: &Path, name: &str) -> (PathBuf, PathBuf) {
    let bare = root.join(format!("{name}.git"));
    fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "--bare", "--quiet", "-b", "main"]);
    let seed = root.join(format!("{name}-seed"));
    fs::create_dir_all(&seed).unwrap();
    git(&seed, &["init", "--quiet", "-b", "main"]);
    fs::write(seed.join("app.txt"), b"v1\n").unwrap();
    git(&seed, &["add", "app.txt"]);
    git(&seed, &["commit", "--quiet", "-m", "v1"]);
    git(&seed, &["push", "--quiet", bare.to_str().unwrap(), "main"]);
    let work = root.join(format!("{name}-work"));
    let cloned = git2(
        root,
        &["clone", bare.to_str().unwrap(), work.to_str().unwrap()],
    );
    assert_success(&cloned);
    (bare, work)
}

#[test]
fn pull_conflicts_only_accept_their_own_continue_command() {
    for (mode, wrong, right) in [("merge", "rebase", "merge"), ("rebase", "merge", "rebase")] {
        let root = tempfile::tempdir().unwrap();
        let (bare, work) = setup_pull_remote(root.path(), &format!("pull-{mode}"));
        let seed = root.path().join(format!("pull-{mode}-seed"));
        fs::write(seed.join("app.txt"), b"remote\n").unwrap();
        git(&seed, &["add", "app.txt"]);
        git(&seed, &["commit", "--quiet", "-m", "remote"]);
        git(&seed, &["push", "--quiet", bare.to_str().unwrap(), "main"]);

        fs::write(work.join("app.txt"), b"local\n").unwrap();
        assert_success(&git2(&work, &["add", "app.txt"]));
        assert_success(&git2(&work, &["commit", "-m", "local"]));

        let pulled = git2(&work, &["pull", &format!("--{mode}"), "origin", "main"]);
        assert!(
            !pulled.status.success(),
            "pull --{mode} should stop with a conflict"
        );
        let before = stdout(&work, &["status", "--porcelain"]);

        let refused = git2(&work, &[wrong, "--continue"]);
        assert!(
            !refused.status.success(),
            "`git2 {wrong} --continue` accepted a pull --{mode} record"
        );
        assert!(
            String::from_utf8_lossy(&refused.stderr).contains("pending transaction is `pull"),
            "wrong continue did not name the pull record: {}",
            String::from_utf8_lossy(&refused.stderr)
        );
        assert_eq!(stdout(&work, &["status", "--porcelain"]), before);

        fs::write(work.join("app.txt"), b"resolved\n").unwrap();
        assert_success(&git2(&work, &["add", "app.txt"]));
        assert_success(&git2(&work, &[right, "--continue"]));
        git(&work, &["fsck", "--full", "--strict"]);
    }
}
