//! End-to-end CLI coverage for sparse indexes (`index.sparse` with `sdir` entries).

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn git2(directory: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_git2"))
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .output()
        .expect("run git2")
}

fn git2_failpoint(directory: &Path, arguments: &[&str], failpoint: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_git2"))
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT2_TEST_FAILPOINT", failpoint)
        .output()
        .expect("run git2")
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("run git")
}

fn ok(directory: &Path, arguments: &[&str]) -> Vec<u8> {
    let output = git2(directory, arguments);
    assert!(
        output.status.success(),
        "git2 {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git_ok(directory: &Path, arguments: &[&str]) -> Vec<u8> {
    let output = git(directory, arguments);
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn fixture(sha256: bool) -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    let init: &[&str] = if sha256 {
        &["init", "--quiet", "-b", "main", "--object-format=sha256"]
    } else {
        &["init", "--quiet", "-b", "main"]
    };
    git_ok(directory.path(), init);
    git_ok(directory.path(), &["config", "user.name", "Test User"]);
    git_ok(
        directory.path(),
        &["config", "user.email", "test@example.invalid"],
    );
    for dir in ["kept", "pruned/sub", "other"] {
        fs::create_dir_all(directory.path().join(dir)).unwrap();
    }
    fs::write(directory.path().join("kept/a.txt"), b"a\n").unwrap();
    fs::write(directory.path().join("pruned/b.txt"), b"pruned\n").unwrap();
    fs::write(directory.path().join("pruned/sub/c.txt"), b"nested\n").unwrap();
    fs::write(directory.path().join("other/d.txt"), b"other\n").unwrap();
    fs::write(directory.path().join("root.txt"), b"root\n").unwrap();
    git_ok(directory.path(), &["add", "."]);
    git_ok(directory.path(), &["commit", "--quiet", "-m", "base"]);
    git_ok(
        directory.path(),
        &["sparse-checkout", "set", "--cone", "--sparse-index", "kept"],
    );
    directory
}

fn sparse_ls(directory: &Path) -> Vec<u8> {
    git_ok(directory, &["ls-files", "--sparse", "--stage", "-z"])
}

fn full_ls(directory: &Path) -> Vec<u8> {
    git_ok(directory, &["ls-files", "--stage", "-z"])
}

fn fsck(directory: &Path) {
    git_ok(directory, &["fsck", "--full", "--strict"]);
}

fn assert_sparse(directory: &Path) {
    assert!(
        sparse_ls(directory)
            .windows(7)
            .any(|window| window == b"pruned/"),
        "index is not sparse"
    );
}

fn make_other_branch(directory: &Path) {
    git_ok(directory, &["sparse-checkout", "disable"]);
    git_ok(directory, &["checkout", "--quiet", "-b", "other"]);
    fs::write(directory.join("kept/a.txt"), b"other\n").unwrap();
    fs::write(directory.join("pruned/b.txt"), b"other pruned\n").unwrap();
    git_ok(directory, &["add", "."]);
    git_ok(directory, &["commit", "--quiet", "-m", "other"]);
    git_ok(directory, &["checkout", "--quiet", "main"]);
    git_ok(
        directory,
        &["sparse-checkout", "set", "--cone", "--sparse-index", "kept"],
    );
}

#[test]
fn cli_sparse_add_commit_switch_restore_rm_and_undo_match_git() {
    let core = fixture(false);
    let oracle = fixture(false);
    let core_path = core.path();
    let oracle_path = oracle.path();
    ok(core_path, &["adopt"]);

    assert_eq!(
        ok(core_path, &["status", "-z"]),
        git_ok(oracle_path, &["status", "--porcelain=v1", "-z"])
    );
    assert_sparse(core_path);

    fs::write(core_path.join("kept/a.txt"), b"edited\n").unwrap();
    fs::write(oracle_path.join("kept/a.txt"), b"edited\n").unwrap();
    ok(core_path, &["add", "kept/a.txt"]);
    git_ok(oracle_path, &["add", "kept/a.txt"]);
    assert_eq!(sparse_ls(core_path), sparse_ls(oracle_path));
    assert_eq!(full_ls(core_path), full_ls(oracle_path));
    assert_sparse(core_path);

    ok(core_path, &["commit", "-m", "edit"]);
    git_ok(oracle_path, &["commit", "--quiet", "-m", "edit"]);
    assert_eq!(
        git_ok(core_path, &["rev-parse", "HEAD^{tree}"]),
        git_ok(oracle_path, &["rev-parse", "HEAD^{tree}"])
    );
    assert_sparse(core_path);

    make_other_branch(core_path);
    make_other_branch(oracle_path);
    let before_switch = sparse_ls(core_path);
    ok(core_path, &["switch", "other"]);
    git_ok(oracle_path, &["switch", "--quiet", "other"]);
    assert_eq!(sparse_ls(core_path), sparse_ls(oracle_path));
    assert_eq!(
        ok(core_path, &["status", "-z"]),
        git_ok(oracle_path, &["status", "--porcelain=v1", "-z"])
    );
    assert_sparse(core_path);

    ok(core_path, &["undo"]);
    git_ok(oracle_path, &["switch", "--quiet", "main"]);
    assert_eq!(sparse_ls(core_path), before_switch);
    assert_eq!(
        ok(core_path, &["status", "-z"]),
        git_ok(oracle_path, &["status", "--porcelain=v1", "-z"])
    );

    // Restore and rm operate on the expanded index and keep the collapsed form.
    fs::write(core_path.join("kept/a.txt"), b"local\n").unwrap();
    ok(
        core_path,
        &["restore", "--source", "HEAD", "--", "kept/a.txt"],
    );
    assert_eq!(
        fs::read(core_path.join("kept/a.txt")).unwrap(),
        git_ok(core_path, &["show", "HEAD:kept/a.txt"])
    );
    assert_sparse(core_path);

    ok(core_path, &["rm", "-f", "kept/a.txt"]);
    git_ok(oracle_path, &["rm", "-f", "--quiet", "kept/a.txt"]);
    assert_eq!(sparse_ls(core_path), sparse_ls(oracle_path));
    assert_eq!(
        ok(core_path, &["status", "-z"]),
        git_ok(oracle_path, &["status", "--porcelain=v1", "-z"])
    );
    assert_sparse(core_path);
    // Git only materializes the changed cache-tree objects on commit; fsck of the
    // pre-commit sparse index itself reports them as missing in Git 2.56.
    ok(core_path, &["commit", "-m", "remove"]);
    git_ok(oracle_path, &["commit", "--quiet", "-m", "remove"]);
    fsck(core_path);
}

#[test]
fn cli_sparse_add_crash_recovers_to_a_valid_sparse_index() {
    let directory = fixture(false);
    let path = directory.path();
    ok(path, &["adopt"]);
    fs::write(path.join("kept/a.txt"), b"crashed\n").unwrap();
    fs::write(path.join("kept/new.txt"), b"new\n").unwrap();
    let before = sparse_ls(path);

    let crashed = git2_failpoint(
        path,
        &["add", "kept/a.txt", "kept/new.txt"],
        "abort:before_action:1",
    );
    assert!(!crashed.status.success(), "failpoint must abort the child");
    assert!(path.join(".git/git2/pending/active").is_file());
    assert_eq!(sparse_ls(path), before, "index must not be half-written");

    let recovered = git2(path, &["recover"]);
    assert!(
        recovered.status.success(),
        "recover failed: {}",
        String::from_utf8_lossy(&recovered.stderr)
    );
    assert!(!path.join(".git/git2/pending/active").exists());
    assert_eq!(
        ok(path, &["status", "-z"]),
        git_ok(path, &["status", "--porcelain=v1", "-z"])
    );
    assert_sparse(path);
    ok(path, &["commit", "-m", "recovered"]);
    fsck(path);
}

#[test]
fn cli_sparse_sha256_adopt_status_and_undo() {
    let directory = fixture(true);
    let path = directory.path();
    ok(path, &["adopt"]);
    assert_eq!(
        ok(path, &["status", "-z"]),
        git_ok(path, &["status", "--porcelain=v1", "-z"])
    );
    fs::write(path.join("kept/a.txt"), b"sha\n").unwrap();
    ok(path, &["add", "kept/a.txt"]);
    ok(path, &["commit", "-m", "sha"]);
    ok(path, &["undo"]);
    ok(path, &["redo"]);
    assert_sparse(path);
    fsck(path);
}
