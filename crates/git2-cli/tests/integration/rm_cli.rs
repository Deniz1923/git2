use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Command, Output};

fn git2(directory: &Path, arguments: &[&OsStr], failpoint: Option<&str>) -> Output {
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

fn git2_str(directory: &Path, arguments: &[&str]) -> Output {
    git2(
        directory,
        &arguments.iter().map(OsStr::new).collect::<Vec<_>>(),
        None,
    )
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

fn stdout(output: &Output) -> String {
    assert!(
        output.status.success(),
        "command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn init_adopted() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    git(directory.path(), &["init", "--quiet", "-b", "main"]);
    fs::write(directory.path().join("root.txt"), b"root\n").unwrap();
    fs::create_dir_all(directory.path().join("tree/sub")).unwrap();
    fs::write(directory.path().join("tree/a.txt"), b"a\n").unwrap();
    fs::write(directory.path().join("tree/sub/b.txt"), b"b\n").unwrap();
    git(directory.path(), &["add", "."]);
    git(directory.path(), &["commit", "-q", "-m", "initial"]);
    assert!(git2_str(directory.path(), &["adopt"]).status.success());
    directory
}

#[test]
fn dry_run_recursive_cached_and_quiet_output_match_git() {
    let directory = init_adopted();
    let twin = init_adopted();

    assert_eq!(
        stdout(&git2_str(directory.path(), &["rm", "-n", "--", "root.txt"])),
        git(twin.path(), &["rm", "-n", "--", "root.txt"])
    );
    assert_eq!(
        fs::read(directory.path().join("root.txt")).unwrap(),
        b"root\n"
    );
    assert_eq!(
        stdout(&git2_str(
            directory.path(),
            &["rm", "-n", "-r", "--", "tree"]
        )),
        git(twin.path(), &["rm", "-n", "-r", "--", "tree"])
    );

    assert_eq!(
        stdout(&git2_str(directory.path(), &["rm", "-q", "--", "root.txt"])),
        git(twin.path(), &["rm", "-q", "--", "root.txt"])
    );
    assert!(!directory.path().join("root.txt").exists());
    assert!(!twin.path().join("root.txt").exists());

    assert_eq!(
        stdout(&git2_str(
            directory.path(),
            &["rm", "--cached", "--", "tree/a.txt"]
        )),
        git(twin.path(), &["rm", "--cached", "--", "tree/a.txt"])
    );
    assert_eq!(
        fs::read(directory.path().join("tree/a.txt")).unwrap(),
        b"a\n"
    );

    assert_eq!(
        stdout(&git2_str(directory.path(), &["rm", "-r", "--", "tree"])),
        git(twin.path(), &["rm", "-r", "--", "tree"])
    );
    assert!(!directory.path().join("tree/sub").exists());
    assert_eq!(
        fs::read(directory.path().join("tree/a.txt")).unwrap(),
        b"a\n",
        "an untracked worktree file keeps its directory"
    );
    assert!(stdout(&git2_str(directory.path(), &["oplog"])).contains("git2:rm"));
}

#[test]
fn refusal_exit_codes_and_messages_match_git() {
    let directory = init_adopted();

    fs::write(directory.path().join("root.txt"), b"modified\n").unwrap();
    let refused = git2_str(directory.path(), &["rm", "--", "root.txt"]);
    assert_eq!(refused.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert_eq!(
        stderr.trim_end(),
        "error: the following file has local modifications:\n    root.txt\n(use --cached to keep the file, or -f to force removal)"
    );
    assert_eq!(
        fs::read(directory.path().join("root.txt")).unwrap(),
        b"modified\n"
    );

    let forced = git2_str(directory.path(), &["rm", "-f", "--", "root.txt"]);
    assert!(
        forced.status.success(),
        "{}",
        String::from_utf8_lossy(&forced.stderr)
    );
    assert_eq!(stdout(&forced), "rm 'root.txt'\n");

    let recursive = git2_str(directory.path(), &["rm", "--", "tree"]);
    assert_eq!(recursive.status.code(), Some(128));
    assert_eq!(
        String::from_utf8_lossy(&recursive.stderr).trim_end(),
        "fatal: not removing 'tree' recursively without -r"
    );

    let unmatched = git2_str(directory.path(), &["rm", "--", "not-there"]);
    assert_eq!(unmatched.status.code(), Some(128));
    assert_eq!(
        String::from_utf8_lossy(&unmatched.stderr).trim_end(),
        "fatal: pathspec 'not-there' did not match any files"
    );
    assert!(
        git2_str(
            directory.path(),
            &["rm", "--ignore-unmatch", "--", "not-there"]
        )
        .status
        .success()
    );
    assert!(!directory.path().join(".git/git2/pending/active").exists());
}

#[test]
fn byte_unsafe_output_and_undo_round_trip() {
    let directory = tempfile::tempdir().unwrap();
    git(directory.path(), &["init", "--quiet", "-b", "main"]);
    let weird = OsStr::from_bytes(b"odd_\xff name");
    let tabbed = OsStr::from_bytes(b"tab\tname");
    let dash = OsStr::new("-dash");
    for path in [weird, tabbed, dash, OsStr::new("plain.txt")] {
        fs::write(directory.path().join(path), b"bytes\n").unwrap();
    }
    let output = Command::new("git")
        .args([OsStr::new("add"), OsStr::new("--")])
        .args([weird, tabbed, dash, OsStr::new("plain.txt")])
        .current_dir(directory.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(output.status.success());
    git(directory.path(), &["commit", "-q", "-m", "weird"]);
    assert!(git2_str(directory.path(), &["adopt"]).status.success());

    let removed = git2(
        directory.path(),
        &[OsStr::new("rm"), OsStr::new("--"), weird, tabbed, dash],
        None,
    );
    assert!(removed.status.success());
    assert_eq!(
        removed.stdout,
        [
            b"rm '-dash'\n".as_slice(),
            b"rm 'odd_\xff name'\n".as_slice(),
            b"rm 'tab\tname'\n".as_slice(),
        ]
        .concat()
    );
    assert!(!directory.path().join(weird).exists());

    let undone = git2_str(directory.path(), &["undo"]);
    assert!(
        undone.status.success(),
        "{}",
        String::from_utf8_lossy(&undone.stderr)
    );
    assert_eq!(fs::read(directory.path().join(weird)).unwrap(), b"bytes\n");
    assert_eq!(fs::read(directory.path().join(tabbed)).unwrap(), b"bytes\n");
    assert_eq!(fs::read(directory.path().join(dash)).unwrap(), b"bytes\n");
    git(directory.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn child_abort_matrix_recovers_and_rolls_back() {
    let first = init_adopted();
    let crashed = git2(
        first.path(),
        &[OsStr::new("rm"), OsStr::new("--"), OsStr::new("root.txt")],
        Some("abort:after_action:0"),
    );
    assert!(!crashed.status.success());
    assert!(first.path().join(".git/git2/pending/active").is_file());
    assert!(!first.path().join("root.txt").exists());

    let status = git2_str(first.path(), &["recover", "--status"]);
    assert!(status.status.success());
    assert!(
        String::from_utf8_lossy(&status.stdout).contains("command: rm root.txt"),
        "{}",
        String::from_utf8_lossy(&status.stdout)
    );
    let recovered = stdout(&git2_str(first.path(), &["recover"]));
    assert!(recovered.contains("recovered operation"));
    assert!(!first.path().join(".git/git2/pending/active").exists());
    assert!(!first.path().join("root.txt").exists());
    git(first.path(), &["fsck", "--full", "--strict"]);

    let second = init_adopted();
    let crashed = git2(
        second.path(),
        &[OsStr::new("rm"), OsStr::new("--"), OsStr::new("root.txt")],
        Some("abort:after_action:0"),
    );
    assert!(!crashed.status.success());
    let rolled_back = stdout(&git2_str(second.path(), &["recover", "--rollback"]));
    assert!(rolled_back.contains("rolled back"));
    assert_eq!(fs::read(second.path().join("root.txt")).unwrap(), b"root\n");
    assert!(!second.path().join(".git/git2/pending/active").exists());
    git(second.path(), &["fsck", "--full", "--strict"]);
}

fn git_raw(directory: &Path, arguments: &[&str]) -> Output {
    Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "cli test")
        .env("GIT_AUTHOR_EMAIL", "cli@example.invalid")
        .env("GIT_COMMITTER_NAME", "cli test")
        .env("GIT_COMMITTER_EMAIL", "cli@example.invalid")
        .output()
        .expect("run git")
}

fn status_bytes(directory: &Path) -> Vec<u8> {
    git_raw(
        directory,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )
    .stdout
}

#[test]
fn removing_gitignore_unignores_untracked_files_in_the_target_view() {
    let ours = tempfile::tempdir().unwrap();
    let theirs = tempfile::tempdir().unwrap();
    for directory in [ours.path(), theirs.path()] {
        git(directory, &["init", "--quiet", "-b", "main"]);
        fs::write(directory.join(".gitignore"), b"*.log\n").unwrap();
        fs::write(directory.join("keep.txt"), b"keep\n").unwrap();
        git(directory, &["add", "."]);
        git(directory, &["commit", "-q", "-m", "initial"]);
        fs::write(directory.join("secret.log"), b"ignored\n").unwrap();
    }
    assert!(git2_str(ours.path(), &["adopt"]).status.success());

    let removed = git2_str(ours.path(), &["rm", ".gitignore"]);
    assert!(
        removed.status.success(),
        "{}",
        String::from_utf8_lossy(&removed.stderr)
    );
    assert_eq!(stdout(&removed), git(theirs.path(), &["rm", ".gitignore"]));
    assert!(!ours.path().join(".gitignore").exists());
    assert_eq!(status_bytes(ours.path()), status_bytes(theirs.path()));
    assert!(!ours.path().join(".git/git2/pending/active").exists());

    let undone = git2_str(ours.path(), &["undo"]);
    assert!(
        undone.status.success(),
        "{}",
        String::from_utf8_lossy(&undone.stderr)
    );
    assert_eq!(
        fs::read(ours.path().join(".gitignore")).unwrap(),
        b"*.log\n"
    );
    git(ours.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn exclude_only_pathspec_requires_recursive_like_git() {
    let ours = tempfile::tempdir().unwrap();
    let theirs = tempfile::tempdir().unwrap();
    for directory in [ours.path(), theirs.path()] {
        git(directory, &["init", "--quiet", "-b", "main"]);
        fs::create_dir(directory.join("d")).unwrap();
        fs::write(directory.join("d/x"), b"x\n").unwrap();
        fs::write(directory.join("a"), b"a\n").unwrap();
        git(directory, &["add", "."]);
        git(directory, &["commit", "-q", "-m", "initial"]);
    }
    assert!(git2_str(ours.path(), &["adopt"]).status.success());

    let our = git2_str(ours.path(), &["rm", ":(exclude)a"]);
    let their = git_raw(theirs.path(), &["rm", ":(exclude)a"]);
    assert_eq!(our.status.code(), their.status.code());
    assert_eq!(
        String::from_utf8_lossy(&our.stderr),
        String::from_utf8_lossy(&their.stderr)
    );
    assert!(ours.path().join("d/x").is_file());
    assert!(ours.path().join("a").is_file());
    assert_eq!(status_bytes(ours.path()), status_bytes(theirs.path()));
    assert!(!ours.path().join(".git/git2/pending/active").exists());
}

#[test]
fn assume_unchanged_file_is_removed_without_a_local_change_check() {
    let ours = tempfile::tempdir().unwrap();
    let theirs = tempfile::tempdir().unwrap();
    for directory in [ours.path(), theirs.path()] {
        git(directory, &["init", "--quiet", "-b", "main"]);
        fs::write(directory.join("f"), b"original\n").unwrap();
        git(directory, &["add", "f"]);
        git(directory, &["commit", "-q", "-m", "initial"]);
    }
    assert!(git2_str(ours.path(), &["adopt"]).status.success());
    for directory in [ours.path(), theirs.path()] {
        git(directory, &["update-index", "--assume-unchanged", "f"]);
        fs::write(directory.join("f"), b"modified\n").unwrap();
    }

    let removed = git2_str(ours.path(), &["rm", "f"]);
    assert!(
        removed.status.success(),
        "{}",
        String::from_utf8_lossy(&removed.stderr)
    );
    assert_eq!(stdout(&removed), git(theirs.path(), &["rm", "f"]));
    assert!(!ours.path().join("f").exists());
    assert_eq!(status_bytes(ours.path()), status_bytes(theirs.path()));
    git(ours.path(), &["fsck", "--full", "--strict"]);
}
