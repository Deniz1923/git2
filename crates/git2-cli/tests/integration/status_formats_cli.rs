//! Differential coverage for Git's long and porcelain-v2 status formats.

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn git2(directory: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_git2"))
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("run git2")
}

fn git_may_fail(directory: &Path, arguments: &[&str]) -> Output {
    Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .output()
        .expect("Git must be installed for CLI tests")
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let output = git_may_fail(directory, arguments);
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn assert_parity(directory: &Path, arguments: &[&str]) {
    let ours = git2(directory, arguments);
    assert!(
        ours.status.success(),
        "git2 {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&ours.stderr)
    );
    let theirs = git(directory, arguments);
    assert_eq!(
        ours.stdout,
        theirs.stdout,
        "git2 {arguments:?} diverged from Git\nours:\n{}\ntheirs:\n{}",
        String::from_utf8_lossy(&ours.stdout),
        String::from_utf8_lossy(&theirs.stdout)
    );
}

fn repository() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    git(directory.path(), &["init", "--quiet", "-b", "main"]);
    git(directory.path(), &["config", "user.name", "git2 test"]);
    git(
        directory.path(),
        &["config", "user.email", "git2@example.invalid"],
    );
    std::fs::write(directory.path().join("a.txt"), b"base\n").unwrap();
    git(directory.path(), &["add", "a.txt"]);
    git(directory.path(), &["commit", "--quiet", "-m", "base"]);
    directory
}

#[test]
fn long_status_matches_git_for_branch_detached_and_unborn_states() {
    let directory = repository();
    assert_parity(directory.path(), &["status"]);

    git(directory.path(), &["tag", "v1"]);
    git(directory.path(), &["checkout", "--quiet", "v1"]);
    assert_parity(directory.path(), &["status"]);
    assert_parity(directory.path(), &["status", "--porcelain=v2", "-b"]);

    std::fs::write(directory.path().join("b.txt"), b"next\n").unwrap();
    git(directory.path(), &["add", "b.txt"]);
    git(directory.path(), &["commit", "--quiet", "-m", "detached"]);
    assert_parity(directory.path(), &["status"]);

    git(directory.path(), &["checkout", "--quiet", "main"]);
    git(
        directory.path(),
        &["checkout", "--quiet", "--orphan", "empty"],
    );
    assert_parity(directory.path(), &["status"]);
    assert_parity(directory.path(), &["status", "--porcelain=v2", "-b"]);
}

#[test]
fn long_sections_ignored_files_and_advice_match_git() {
    let directory = repository();
    std::fs::write(directory.path().join("staged.txt"), b"staged\n").unwrap();
    git(directory.path(), &["add", "staged.txt"]);
    std::fs::write(directory.path().join("tracked.txt"), b"tracked\n").unwrap();
    git(directory.path(), &["add", "tracked.txt"]);
    git(
        directory.path(),
        &["commit", "--quiet", "-m", "tracked file"],
    );
    std::fs::write(directory.path().join("tracked.txt"), b"changed\n").unwrap();
    std::fs::write(directory.path().join("untracked.txt"), b"new\n").unwrap();
    std::fs::write(directory.path().join(".gitignore"), b"*.log\n").unwrap();
    std::fs::write(directory.path().join("ignored.log"), b"ignored\n").unwrap();

    for arguments in [
        &["status"][..],
        &["status", "--ignored"][..],
        &["-c", "advice.statusHints=false", "status"][..],
        &["status", "-uno"][..],
    ] {
        assert_parity(directory.path(), arguments);
    }
}

#[test]
fn long_unmerged_paths_and_summary_match_git() {
    let directory = repository();
    git(directory.path(), &["checkout", "--quiet", "-b", "side"]);
    std::fs::write(directory.path().join("a.txt"), b"side\n").unwrap();
    git(directory.path(), &["commit", "--quiet", "-am", "side"]);
    git(directory.path(), &["checkout", "--quiet", "main"]);
    std::fs::write(directory.path().join("a.txt"), b"main\n").unwrap();
    git(directory.path(), &["commit", "--quiet", "-am", "main"]);
    let _ = git_may_fail(directory.path(), &["merge", "side"]);

    assert_parity(directory.path(), &["status"]);
    assert_parity(directory.path(), &["status", "--porcelain=v2", "-b"]);
    assert_parity(directory.path(), &["status", "--porcelain=v2", "-z", "-b"]);
    assert_parity(
        directory.path(),
        &["-c", "advice.statusHints=false", "status"],
    );
}

#[test]
fn porcelain_v2_covers_renames_ignored_and_byte_unsafe_paths() {
    let directory = tempfile::tempdir().unwrap();
    git(directory.path(), &["init", "--quiet", "-b", "main"]);
    git(directory.path(), &["config", "user.name", "git2 test"]);
    git(
        directory.path(),
        &["config", "user.email", "git2@example.invalid"],
    );
    let mut content = String::new();
    for index in 0..100 {
        use std::fmt::Write as _;
        writeln!(content, "line {index}").unwrap();
    }
    std::fs::write(directory.path().join("a.txt"), content).unwrap();
    git(directory.path(), &["add", "."]);
    git(directory.path(), &["commit", "--quiet", "-m", "base"]);

    git(directory.path(), &["mv", "a.txt", "renamed.txt"]);
    let text = (0..100)
        .map(|index| {
            if index == 50 {
                "changed 50\n".to_owned()
            } else {
                format!("line {index}\n")
            }
        })
        .collect::<String>();
    std::fs::write(directory.path().join("renamed.txt"), text).unwrap();
    git(directory.path(), &["add", "renamed.txt"]);

    for (name, bytes) in [
        (OsString::from("space name"), b"space\n".as_slice()),
        (OsString::from_vec(b"tab\tname".to_vec()), b"tab\n"),
        (OsString::from_vec(b"new\nline".to_vec()), b"newline\n"),
        (OsString::from_vec(b"bad\xffutf".to_vec()), b"bytes\n"),
        (OsString::from("-dash"), b"dash\n"),
    ] {
        std::fs::write(directory.path().join(name), bytes).unwrap();
    }
    std::fs::write(directory.path().join(".gitignore"), b"*.log\n").unwrap();
    std::fs::write(directory.path().join("ignored.log"), b"ignored\n").unwrap();

    for arguments in [
        &["status", "--porcelain=v2", "-b"][..],
        &["status", "--porcelain=v2", "-z", "-b"][..],
        &["status", "--porcelain=v2", "--ignored"][..],
        &["status", "--porcelain=v2", "-z", "--ignored"][..],
        &["-c", "core.quotePath=false", "status", "--porcelain=v2"][..],
        &["-c", "core.quotePath=false", "status"][..],
    ] {
        assert_parity(directory.path(), arguments);
    }
}

#[test]
fn porcelain_v2_uses_the_repository_object_format() {
    let directory = tempfile::tempdir().unwrap();
    git(
        directory.path(),
        &["init", "--quiet", "--object-format=sha256", "-b", "main"],
    );
    git(directory.path(), &["config", "user.name", "git2 test"]);
    git(
        directory.path(),
        &["config", "user.email", "git2@example.invalid"],
    );
    std::fs::write(directory.path().join("a.txt"), b"base\n").unwrap();
    git(directory.path(), &["add", "a.txt"]);
    git(directory.path(), &["commit", "--quiet", "-m", "base"]);
    std::fs::write(directory.path().join("a.txt"), b"changed\n").unwrap();
    std::fs::write(directory.path().join("new.txt"), b"new\n").unwrap();
    assert_parity(directory.path(), &["status"]);
    assert_parity(directory.path(), &["status", "--porcelain=v2", "-b"]);
    assert_parity(directory.path(), &["status", "--porcelain=v2", "-z"]);
}

#[test]
fn sparse_index_and_linked_worktree_status_match_git() {
    let directory = tempfile::tempdir().unwrap();
    git(directory.path(), &["init", "--quiet", "-b", "main"]);
    git(directory.path(), &["config", "user.name", "git2 test"]);
    git(
        directory.path(),
        &["config", "user.email", "git2@example.invalid"],
    );
    std::fs::create_dir_all(directory.path().join("kept")).unwrap();
    std::fs::create_dir_all(directory.path().join("pruned")).unwrap();
    std::fs::write(directory.path().join("kept/k.txt"), b"kept\n").unwrap();
    std::fs::write(directory.path().join("pruned/p.txt"), b"pruned\n").unwrap();
    git(directory.path(), &["add", "."]);
    git(directory.path(), &["commit", "--quiet", "-m", "base"]);
    git(
        directory.path(),
        &["sparse-checkout", "set", "--cone", "--sparse-index", "kept"],
    );
    assert_parity(directory.path(), &["status"]);
    assert_parity(directory.path(), &["status", "--porcelain=v2", "-b"]);

    std::fs::write(directory.path().join("kept/k.txt"), b"changed\n").unwrap();
    std::fs::write(directory.path().join("kept/new.txt"), b"new\n").unwrap();
    std::fs::create_dir_all(directory.path().join("pruned")).unwrap();
    std::fs::write(directory.path().join("pruned/extra.txt"), b"extra\n").unwrap();
    assert_parity(directory.path(), &["status"]);
    assert_parity(directory.path(), &["status", "--porcelain=v2", "-b"]);

    let linked = tempfile::tempdir().unwrap();
    git(linked.path(), &["init", "--quiet", "-b", "main"]);
    git(linked.path(), &["config", "user.name", "git2 test"]);
    git(
        linked.path(),
        &["config", "user.email", "git2@example.invalid"],
    );
    std::fs::write(linked.path().join("l.txt"), b"linked\n").unwrap();
    git(linked.path(), &["add", "l.txt"]);
    git(linked.path(), &["commit", "--quiet", "-m", "linked"]);
    let worktree = tempfile::tempdir().unwrap();
    let worktree_path = worktree.path().join("wt");
    git(
        linked.path(),
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "side",
            worktree_path.to_str().unwrap(),
        ],
    );
    std::fs::write(worktree_path.join("l.txt"), b"changed\n").unwrap();
    assert_parity(&worktree_path, &["status"]);
    assert_parity(&worktree_path, &["status", "--porcelain=v2", "-b"]);
}

fn submodule_fixture(super_ref: &str, sub_ref: &str) -> (tempfile::TempDir, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source");
    std::fs::create_dir(&source).unwrap();
    git(
        &source,
        &["init", "--quiet", "--ref-format", sub_ref, "-b", "main"],
    );
    git(&source, &["config", "user.name", "git2 test"]);
    git(&source, &["config", "user.email", "git2@example.invalid"]);
    std::fs::write(source.join("inside.txt"), b"one\n").unwrap();
    git(&source, &["add", "inside.txt"]);
    git(&source, &["commit", "--quiet", "-m", "one"]);

    let superproject = directory.path().join("super");
    std::fs::create_dir(&superproject).unwrap();
    git(
        &superproject,
        &["init", "--quiet", "--ref-format", super_ref, "-b", "main"],
    );
    git(&superproject, &["config", "user.name", "git2 test"]);
    git(
        &superproject,
        &["config", "user.email", "git2@example.invalid"],
    );
    std::fs::write(superproject.join("root.txt"), b"root\n").unwrap();
    git(&superproject, &["add", "root.txt"]);
    git(&superproject, &["commit", "--quiet", "-m", "base"]);
    git(
        &superproject,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--quiet",
            source.to_str().unwrap(),
            "sub",
        ],
    );
    git(&superproject, &["commit", "--quiet", "-m", "submodule"]);
    (directory, superproject)
}

#[test]
fn reftable_submodule_content_status_matches_git() {
    for (super_ref, sub_ref) in [
        ("files", "reftable"),
        ("reftable", "files"),
        ("reftable", "reftable"),
    ] {
        let (_directory, superproject) = submodule_fixture(super_ref, sub_ref);
        std::fs::write(superproject.join("sub/inside.txt"), b"changed\n").unwrap();
        std::fs::write(superproject.join("sub/untracked.txt"), b"new\n").unwrap();

        assert_parity(&superproject, &["status"]);
        assert_parity(&superproject, &["status", "-s"]);
        assert_parity(&superproject, &["status", "--porcelain=v2", "-b"]);
        assert_parity(&superproject, &["status", "--porcelain=v2", "-z"]);
    }
}

#[test]
fn long_color_matches_git() {
    let directory = repository();
    std::fs::write(directory.path().join("a.txt"), b"changed\n").unwrap();
    std::fs::write(directory.path().join("untracked.txt"), b"new\n").unwrap();
    let ours = git2(directory.path(), &["status", "--color=always"]);
    assert!(ours.status.success());
    let theirs = git(directory.path(), &["-c", "color.status=always", "status"]);
    assert_eq!(ours.stdout, theirs.stdout);
}

#[test]
fn invalid_porcelain_version_is_refused_before_reading() {
    let directory = repository();
    let output = git2(directory.path(), &["status", "--porcelain=v3"]);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
}
