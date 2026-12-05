//! End-to-end CLI proof for linked worktrees and `gitdir:` files. Local commands must keep
//! working with an empty `PATH`; only explicitly delegated commands need installed Git.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn git2(directory: &Path, arguments: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_git2"));
    cmd.args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "CLI Test")
        .env("GIT_AUTHOR_EMAIL", "cli@example.invalid")
        .env("GIT_COMMITTER_NAME", "CLI Test")
        .env("GIT_COMMITTER_EMAIL", "cli@example.invalid");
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
        .env("GIT_AUTHOR_NAME", "CLI Test")
        .env("GIT_AUTHOR_EMAIL", "cli@example.invalid")
        .env("GIT_COMMITTER_NAME", "CLI Test")
        .env("GIT_COMMITTER_EMAIL", "cli@example.invalid")
        .output()
        .expect("git must be installed for CLI fixtures");
    assert!(
        output.status.success(),
        "git {arguments:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn rev_parse(directory: &Path, rev: &str) -> String {
    String::from_utf8(git(directory, &["rev-parse", rev]).stdout)
        .unwrap()
        .trim()
        .to_owned()
}

struct Fixture {
    _main_dir: tempfile::TempDir,
    _linked_parent: tempfile::TempDir,
    main: std::path::PathBuf,
    linked: std::path::PathBuf,
    base: String,
}

fn fixture() -> Fixture {
    let main_dir = tempfile::tempdir().unwrap();
    let linked_parent = tempfile::tempdir().unwrap();
    let main = main_dir.path();
    let linked = linked_parent.path().join("linked");
    git(main, &["init", "--quiet", "-b", "main"]);
    fs::write(main.join("base.txt"), b"base\n").unwrap();
    git(main, &["add", "base.txt"]);
    git(main, &["commit", "--quiet", "-m", "base"]);
    git(
        main,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "linked-branch",
            linked.to_str().unwrap(),
        ],
    );
    let base = rev_parse(main, "HEAD");
    let main_path = main.to_path_buf();
    Fixture {
        _main_dir: main_dir,
        _linked_parent: linked_parent,
        main: main_path,
        linked,
        base,
    }
}

#[test]
fn cli_linked_worktree_full_workflow_and_refusals() {
    let fix = fixture();
    let linked = &fix.linked;
    let main_path = &fix.main;

    let adopt = git2(linked, &["adopt"], &[]);
    assert!(
        adopt.status.success(),
        "{}",
        String::from_utf8_lossy(&adopt.stderr)
    );
    assert!(
        String::from_utf8(adopt.stdout)
            .unwrap()
            .contains(" as view ")
    );
    assert!(linked.join(".git").is_file());
    assert!(main_path.join(".git/worktrees/linked/git2").exists());
    assert!(!main_path.join(".git/git2").exists());

    // Local-only commands work without git on PATH.
    assert!(
        git2(linked, &["status", "-z"], &[("PATH", "")])
            .status
            .success()
    );

    fs::write(linked.join("cli.txt"), b"cli\n").unwrap();
    assert!(git2(linked, &["add", "cli.txt"], &[]).status.success());
    let commit = git2(linked, &["commit", "-m", "cli commit"], &[]);
    assert!(
        commit.status.success(),
        "{}",
        String::from_utf8_lossy(&commit.stderr)
    );
    let tip = rev_parse(main_path, "linked-branch");
    assert_eq!(rev_parse(linked, "HEAD"), tip);

    // The main worktree's own branch cannot be touched from this worktree.
    let refused = git2(linked, &["switch", "main"], &[]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("checked out in another worktree"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert_eq!(rev_parse(linked, "HEAD"), tip);
    assert_eq!(rev_parse(main_path, "HEAD"), rev_parse(main_path, "main"));

    // Undo/redo through the CLI keeps both worktrees consistent.
    let undo = git2(linked, &["undo"], &[("PATH", "")]);
    assert!(
        undo.status.success(),
        "{}",
        String::from_utf8_lossy(&undo.stderr)
    );
    assert_eq!(rev_parse(linked, "HEAD"), fix.base);
    assert!(linked.join("cli.txt").exists());

    let redo = git2(linked, &["undo"], &[("PATH", "")]);
    assert!(
        redo.status.success(),
        "{}",
        String::from_utf8_lossy(&redo.stderr)
    );
    assert_eq!(rev_parse(linked, "HEAD"), tip);

    let oplog = git2(linked, &["oplog"], &[("PATH", "")]);
    assert!(oplog.status.success());
    let log = String::from_utf8(oplog.stdout).unwrap();
    assert!(log.contains("git2:adopt") || log.contains("adopt"));
    assert!(log.contains("git2:commit"));
    assert!(log.contains("git2:undo"));

    let recovered = git2(linked, &["recover"], &[]);
    assert!(
        recovered.status.success(),
        "{}",
        String::from_utf8_lossy(&recovered.stderr)
    );
}

#[test]
fn cli_separate_git_dir_adopts_and_mutates() {
    let root = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let work = root.path().join("separate");
    git(
        root.path(),
        &[
            "init",
            "--quiet",
            "-b",
            "main",
            "--separate-git-dir",
            storage.path().to_str().unwrap(),
            work.to_str().unwrap(),
        ],
    );
    fs::write(work.join("f.txt"), b"f\n").unwrap();
    git(&work, &["add", "f.txt"]);
    git(&work, &["commit", "--quiet", "-m", "base"]);

    let adopt = git2(&work, &["adopt"], &[]);
    assert!(
        adopt.status.success(),
        "{}",
        String::from_utf8_lossy(&adopt.stderr)
    );
    assert!(storage.path().join("git2").exists());

    fs::write(work.join("g.txt"), b"g\n").unwrap();
    assert!(git2(&work, &["add", "g.txt"], &[]).status.success());
    assert!(git2(&work, &["commit", "-m", "g"], &[]).status.success());
    let tip = rev_parse(&work, "HEAD");
    assert!(git2(&work, &["undo"], &[("PATH", "")]).status.success());
    assert!(git2(&work, &["undo"], &[("PATH", "")]).status.success());
    assert_eq!(rev_parse(&work, "HEAD"), tip);
    assert!(
        git2(&work, &["status", "-z"], &[("PATH", "")])
            .status
            .success()
    );
}

#[test]
fn cli_delegated_fetch_works_from_a_linked_worktree() {
    let fix = fixture();
    let remote_root = tempfile::tempdir().unwrap();
    let root = remote_root.path();
    let bare = root.join("remote.git");
    git(
        root,
        &[
            "init",
            "--quiet",
            "--bare",
            "-b",
            "main",
            bare.to_str().unwrap(),
        ],
    );
    git(
        &fix.main,
        &["remote", "add", "origin", bare.to_str().unwrap()],
    );
    git(&fix.main, &["push", "--quiet", "origin", "main"]);
    assert!(git2(&fix.linked, &["adopt"], &[]).status.success());

    let before = rev_parse(&fix.main, "refs/remotes/origin/main");
    // Create a new upstream commit in another clone and fetch it from the linked worktree.
    let seed = root.join("seed");
    git(
        root,
        &[
            "clone",
            "--quiet",
            bare.to_str().unwrap(),
            seed.to_str().unwrap(),
        ],
    );
    fs::write(seed.join("upstream.txt"), b"upstream\n").unwrap();
    git(&seed, &["add", "upstream.txt"]);
    git(
        &seed,
        &[
            "-c",
            "user.name=CLI Test",
            "-c",
            "user.email=cli@example.invalid",
            "commit",
            "--quiet",
            "-m",
            "upstream",
        ],
    );
    git(&seed, &["push", "--quiet", "origin", "main"]);

    let fetched = git2(&fix.linked, &["fetch", "origin"], &[]);
    assert!(
        fetched.status.success(),
        "{}",
        String::from_utf8_lossy(&fetched.stderr)
    );
    let after = rev_parse(&fix.main, "refs/remotes/origin/main");
    assert_ne!(before, after);
    assert_eq!(
        after,
        rev_parse(&seed, "HEAD"),
        "tracking ref must land in the shared common dir"
    );
    assert!(
        git2(&fix.linked, &["status", "-z"], &[("PATH", "")])
            .status
            .success()
    );
}

#[test]
fn cli_linked_worktree_discovery_from_subdirectory_and_status_parity() {
    let fix = fixture();
    let linked = &fix.linked;
    assert!(git2(linked, &["adopt"], &[]).status.success());
    fs::create_dir_all(linked.join("nested/deep")).unwrap();
    fs::write(linked.join("nested/deep/u.txt"), b"untracked\n").unwrap();

    let direct = git2(
        linked,
        &["status", "-z", "--untracked-files=all"],
        &[("PATH", "")],
    );
    let nested = git2(
        &linked.join("nested/deep"),
        &["status", "-z", "--untracked-files=all"],
        &[("PATH", "")],
    );
    assert!(direct.status.success() && nested.status.success());
    assert_eq!(direct.stdout, nested.stdout);
    assert!(
        direct
            .stdout
            .windows(b"nested/deep/u.txt".len())
            .any(|w| w == b"nested/deep/u.txt")
    );

    let from_git = git(
        linked,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    );
    assert_eq!(direct.stdout, from_git.stdout);
}
