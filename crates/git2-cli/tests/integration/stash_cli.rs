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
        .env("GIT_AUTHOR_NAME", "cli test")
        .env("GIT_AUTHOR_EMAIL", "cli@example.invalid")
        .env("GIT_COMMITTER_NAME", "cli test")
        .env("GIT_COMMITTER_EMAIL", "cli@example.invalid");
    if let Some(spec) = failpoint {
        command.env("GIT2_TEST_FAILPOINT", spec);
    }
    command.output().expect("run git2")
}

fn git(directory: &Path, arguments: &[&str]) -> String {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "cli test")
        .env("GIT_AUTHOR_EMAIL", "cli@example.invalid")
        .env("GIT_COMMITTER_NAME", "cli test")
        .env("GIT_COMMITTER_EMAIL", "cli@example.invalid")
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn ok(output: &Output) -> String {
    assert!(
        output.status.success(),
        "command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn init_adopted() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    fs::write(dir.path().join("a.txt"), b"base\n").unwrap();
    git(dir.path(), &["add", "a.txt"]);
    git(dir.path(), &["commit", "-q", "-m", "initial"]);
    ok(&git2(dir.path(), &["adopt"], None));
    dir
}

#[test]
fn push_list_show_apply_pop_and_drop_outputs() {
    let dir = init_adopted();
    assert_eq!(
        ok(&git2(dir.path(), &["stash"], None)),
        "No local changes to save\n"
    );
    fs::write(dir.path().join("a.txt"), b"stashed\n").unwrap();
    fs::write(dir.path().join("new.txt"), b"new\n").unwrap();

    let pushed = ok(&git2(
        dir.path(),
        &["stash", "push", "-u", "-m", "cli message"],
        None,
    ));
    assert_eq!(
        pushed,
        "Saved working directory and index state On main: cli message\n"
    );
    assert_eq!(
        ok(&git2(dir.path(), &["stash", "list"], None)),
        "stash@{0}: On main: cli message\n"
    );
    assert_eq!(
        git(dir.path(), &["stash", "list"]),
        ok(&git2(dir.path(), &["stash", "list"], None))
    );
    let stat = ok(&git2(dir.path(), &["stash", "show"], None));
    assert!(stat.contains("a.txt") && stat.contains("1 file changed"));
    assert!(ok(&git2(dir.path(), &["stash", "show", "-p"], None)).contains("--- a/a.txt"));
    assert_eq!(
        ok(&git2(dir.path(), &["status", "-z"], None)),
        git_bytes_status(dir.path())
    );

    ok(&git2(dir.path(), &["stash", "apply"], None));
    assert!(dir.path().join("new.txt").exists());
    assert_eq!(
        ok(&git2(dir.path(), &["stash", "list"], None)),
        "stash@{0}: On main: cli message\n"
    );
    git(dir.path(), &["reset", "--hard", "-q", "HEAD"]);
    let _ = fs::remove_file(dir.path().join("new.txt"));
    let popped = ok(&git2(dir.path(), &["stash", "pop"], None));
    assert!(popped.starts_with("Dropped refs/stash@{0} ("));
    assert_eq!(ok(&git2(dir.path(), &["stash", "list"], None)), "");
    assert!(dir.path().join("new.txt").exists());

    let empty_drop = git2(dir.path(), &["stash", "drop"], None);
    assert!(!empty_drop.status.success());
    assert!(String::from_utf8_lossy(&empty_drop.stderr).contains("not a stash reference"));
}

fn git_bytes_status(dir: &Path) -> String {
    let output = Command::new("git")
        .args(["status", "--porcelain=v1", "-z"])
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn stash_revisions_and_refusals() {
    let dir = init_adopted();
    fs::write(dir.path().join("a.txt"), b"one\n").unwrap();
    ok(&git2(dir.path(), &["stash", "push", "-m", "one"], None));
    fs::write(dir.path().join("a.txt"), b"two\n").unwrap();
    ok(&git2(dir.path(), &["stash", "push", "-m", "two"], None));
    assert_eq!(
        ok(&git2(dir.path(), &["stash", "list"], None)),
        "stash@{0}: On main: two\nstash@{1}: On main: one\n"
    );
    assert_eq!(
        ok(&git2(dir.path(), &["stash", "show", "stash@{1}"], None)),
        ok(&git2(dir.path(), &["stash", "show", "1"], None))
    );
    let invalid = git2(dir.path(), &["stash", "show", "stash@{9}"], None);
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("not a stash reference"));

    fs::write(dir.path().join("a.txt"), b"local edit\n").unwrap();
    let before = fs::read(dir.path().join("a.txt")).unwrap();
    let refused = git2(dir.path(), &["stash", "apply"], None);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("would be overwritten"));
    assert_eq!(fs::read(dir.path().join("a.txt")).unwrap(), before);

    let unborn = tempfile::tempdir().unwrap();
    git(unborn.path(), &["init", "--quiet", "-b", "main"]);
    ok(&git2(unborn.path(), &["adopt"], None));
    fs::write(unborn.path().join("x.txt"), b"x\n").unwrap();
    let refused = git2(unborn.path(), &["stash", "push"], None);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("initial commit"));
    assert!(unborn.path().join("x.txt").exists());
}

#[test]
fn stash_apply_and_pop_index_restore_staged_state_and_undo() {
    for (command, pop) in [("apply", false), ("pop", true)] {
        let dir = init_adopted();
        fs::write(dir.path().join("a.txt"), b"staged\n").unwrap();
        fs::write(dir.path().join("new.txt"), b"new staged\n").unwrap();
        git(dir.path(), &["add", "a.txt", "new.txt"]);
        fs::write(dir.path().join("a.txt"), b"worktree\n").unwrap();
        let staged_status = git_bytes_status(dir.path());
        let staged_index = git(dir.path(), &["ls-files", "--stage", "-z"]);

        ok(&git2(dir.path(), &["stash", "push"], None));
        let before = git_bytes_status(dir.path());
        ok(&git2(dir.path(), &["stash", command, "--index"], None));
        assert_eq!(git_bytes_status(dir.path()), staged_status, "{command}");
        assert_eq!(
            git(dir.path(), &["ls-files", "--stage", "-z"]),
            staged_index,
            "{command}"
        );
        assert_eq!(fs::read(dir.path().join("a.txt")).unwrap(), b"worktree\n");
        assert_eq!(
            fs::read(dir.path().join("new.txt")).unwrap(),
            b"new staged\n"
        );
        if pop {
            assert_eq!(ok(&git2(dir.path(), &["stash", "list"], None)), "");
        } else {
            ok(&git2(dir.path(), &["undo"], None));
            assert_eq!(git_bytes_status(dir.path()), before, "{command} undo");
            assert_eq!(
                ok(&git2(dir.path(), &["stash", "list"], None))
                    .lines()
                    .count(),
                1
            );
        }
        git(dir.path(), &["fsck", "--full", "--strict"]);
    }
}

#[test]
fn push_keeps_staged_add_deleted_from_worktree_and_undo_restores_it() {
    let dir = init_adopted();
    let staged_oid = {
        fs::write(dir.path().join("new.txt"), b"staged content\n").unwrap();
        git(dir.path(), &["add", "new.txt"]);
        git(dir.path(), &["rev-parse", ":new.txt"])
    };
    fs::remove_file(dir.path().join("new.txt")).unwrap();
    let before_status = git_bytes_status(dir.path());
    let before_a = fs::read(dir.path().join("a.txt")).unwrap();

    ok(&git2(dir.path(), &["stash", "push"], None));
    let w_tree = git(dir.path(), &["ls-tree", "-r", "refs/stash"]);
    assert!(
        w_tree.contains(staged_oid.trim()),
        "W tree dropped the staged blob: {w_tree}"
    );
    assert!(!dir.path().join("new.txt").exists());

    // Undo of the push restores the pre-operation state byte for byte.
    ok(&git2(dir.path(), &["undo"], None));
    assert_eq!(git_bytes_status(dir.path()), before_status);
    assert_eq!(fs::read(dir.path().join("a.txt")).unwrap(), before_a);
    assert!(!dir.path().join("new.txt").exists());
    assert_eq!(ok(&git2(dir.path(), &["stash", "list"], None)), "");

    // The staged content is still recoverable from the stash after a fresh push.
    ok(&git2(dir.path(), &["stash", "push"], None));
    ok(&git2(dir.path(), &["stash", "apply"], None));
    assert_eq!(
        fs::read(dir.path().join("new.txt")).unwrap(),
        b"staged content\n"
    );
}

#[test]
fn child_abort_during_push_recovers_and_undoes() {
    let dir = init_adopted();
    fs::write(dir.path().join("a.txt"), b"crash change\n").unwrap();
    let aborted = git2(
        dir.path(),
        &["stash", "push", "-m", "crash"],
        Some("abort:after_action:0"),
    );
    assert!(!aborted.status.success());
    let status = ok(&git2(dir.path(), &["recover", "--status"], None));
    assert!(
        status.contains("applying") || status.contains("finalizing"),
        "{status}"
    );

    ok(&git2(dir.path(), &["recover"], None));
    assert_eq!(
        ok(&git2(dir.path(), &["stash", "list"], None)),
        "stash@{0}: On main: crash\n"
    );
    ok(&git2(dir.path(), &["undo"], None));
    assert_eq!(ok(&git2(dir.path(), &["stash", "list"], None)), "");
    assert_eq!(
        fs::read(dir.path().join("a.txt")).unwrap(),
        b"crash change\n"
    );
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn child_abort_during_drop_recovers_byte_identical_reflog() {
    let dir = init_adopted();
    fs::write(dir.path().join("a.txt"), b"stashed\n").unwrap();
    ok(&git2(dir.path(), &["stash", "push", "-m", "keep"], None));
    let before = fs::read(dir.path().join(".git/logs/refs/stash")).unwrap();
    let aborted = git2(
        dir.path(),
        &["stash", "drop"],
        Some("abort:before_finalize"),
    );
    assert!(!aborted.status.success());
    ok(&git2(dir.path(), &["recover"], None));
    ok(&git2(dir.path(), &["undo"], None));
    assert_eq!(
        fs::read(dir.path().join(".git/logs/refs/stash")).unwrap(),
        before
    );
    assert_eq!(
        ok(&git2(dir.path(), &["stash", "list"], None)),
        "stash@{0}: On main: keep\n"
    );
}

#[test]
fn stash_push_apply_and_pop_reconcile_gitignore_visibility() {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    fs::write(dir.path().join(".gitignore"), b"*.log\nbuild/\n").unwrap();
    fs::write(dir.path().join("tracked.log"), b"tracked\n").unwrap();
    fs::write(dir.path().join("f"), b"f\n").unwrap();
    git(dir.path(), &["add", "-f", ".gitignore", "tracked.log", "f"]);
    git(dir.path(), &["commit", "-q", "-m", "initial"]);
    fs::write(dir.path().join("secret.log"), b"secret\n").unwrap();
    fs::create_dir(dir.path().join("build")).unwrap();
    fs::write(dir.path().join("build/o"), b"object\n").unwrap();
    fs::write(dir.path().join("x.tmp"), b"temporary\n").unwrap();
    ok(&git2(dir.path(), &["adopt"], None));

    fs::write(dir.path().join(".gitignore"), b"*.tmp\n").unwrap();
    ok(&git2(dir.path(), &["stash", "push"], None));
    assert_eq!(
        fs::read(dir.path().join(".gitignore")).unwrap(),
        b"*.log\nbuild/\n"
    );
    for path in ["secret.log", "build/o", "x.tmp"] {
        assert!(dir.path().join(path).is_file(), "push removed {path}");
    }
    assert!(!dir.path().join(".git/git2/pending/active").exists());

    ok(&git2(dir.path(), &["stash", "apply"], None));
    assert_eq!(fs::read(dir.path().join(".gitignore")).unwrap(), b"*.tmp\n");
    for path in ["secret.log", "build/o", "x.tmp"] {
        assert!(dir.path().join(path).is_file(), "apply removed {path}");
    }
    assert!(!dir.path().join(".git/git2/pending/active").exists());
    ok(&git2(dir.path(), &["undo"], None));
    assert_eq!(
        fs::read(dir.path().join(".gitignore")).unwrap(),
        b"*.log\nbuild/\n"
    );

    ok(&git2(dir.path(), &["stash", "pop"], None));
    assert_eq!(fs::read(dir.path().join(".gitignore")).unwrap(), b"*.tmp\n");
    for path in ["secret.log", "build/o", "x.tmp"] {
        assert!(dir.path().join(path).is_file(), "pop removed {path}");
    }
    assert!(!dir.path().join(".git/git2/pending/active").exists());
    ok(&git2(dir.path(), &["undo"], None));
    assert_eq!(
        fs::read(dir.path().join(".gitignore")).unwrap(),
        b"*.log\nbuild/\n"
    );
    for path in ["secret.log", "build/o", "x.tmp"] {
        assert!(dir.path().join(path).is_file(), "undo removed {path}");
    }
    assert!(git2(dir.path(), &["status"], None).status.success());
    git(dir.path(), &["fsck", "--full", "--strict"]);
}
