use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::{Command, Output};

fn git2(directory: &Path, arguments: &[&str], failpoint: Option<&str>) -> Output {
    git2_os(
        directory,
        &arguments.iter().map(OsStr::new).collect::<Vec<_>>(),
        failpoint,
    )
}

fn git2_os(directory: &Path, arguments: &[&OsStr], failpoint: Option<&str>) -> Output {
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

fn git_os(directory: &Path, arguments: &[&OsStr]) -> Output {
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

fn git(directory: &Path, arguments: &[&str]) -> String {
    let output = git_os(
        directory,
        &arguments.iter().map(OsStr::new).collect::<Vec<_>>(),
    );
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
    fs::write(directory.path().join("a.txt"), b"alpha\n").unwrap();
    fs::write(directory.path().join(".gitignore"), b"*.log\n").unwrap();
    fs::create_dir_all(directory.path().join("move/sub")).unwrap();
    fs::write(directory.path().join("move/a.txt"), b"move a\n").unwrap();
    fs::write(directory.path().join("move/sub/b.txt"), b"move b\n").unwrap();
    git(directory.path(), &["add", "."]);
    git(directory.path(), &["commit", "-q", "-m", "initial"]);
    assert!(git2(directory.path(), &["adopt"], None).status.success());
    directory
}

fn init_twin() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    git(directory.path(), &["init", "--quiet", "-b", "main"]);
    fs::write(directory.path().join("root.txt"), b"root\n").unwrap();
    fs::write(directory.path().join("a.txt"), b"alpha\n").unwrap();
    fs::write(directory.path().join(".gitignore"), b"*.log\n").unwrap();
    fs::create_dir_all(directory.path().join("move/sub")).unwrap();
    fs::write(directory.path().join("move/a.txt"), b"move a\n").unwrap();
    fs::write(directory.path().join("move/sub/b.txt"), b"move b\n").unwrap();
    git(directory.path(), &["add", "."]);
    git(directory.path(), &["commit", "-q", "-m", "initial"]);
    directory
}

fn status_bytes(directory: &Path) -> Vec<u8> {
    git_os(
        directory,
        &[
            OsStr::new("status"),
            OsStr::new("--porcelain=v1"),
            OsStr::new("-z"),
            OsStr::new("--untracked-files=all"),
        ],
    )
    .stdout
}

#[test]
fn dry_run_and_verbose_output_match_git() {
    let ours = init_adopted();
    let theirs = init_twin();
    for directory in [ours.path(), theirs.path()] {
        fs::create_dir(directory.join("into")).unwrap();
        fs::write(directory.join("into/keep.txt"), b"keep\n").unwrap();
        git(directory, &["add", "into/keep.txt"]);
        git(directory, &["commit", "-q", "-m", "into"]);
        fs::write(directory.join("move/untracked.txt"), b"untracked\n").unwrap();
    }

    let expected = git(theirs.path(), &["mv", "-n", "a.txt", "move", "into"]);
    let planned = git2(ours.path(), &["mv", "-n", "a.txt", "move", "into"], None);
    assert!(planned.status.success());
    assert_eq!(planned.stdout, expected.as_bytes());
    assert_eq!(status_bytes(ours.path()), status_bytes(theirs.path()));

    let expected = git(theirs.path(), &["mv", "-v", "a.txt", "move", "into"]);
    let applied = git2(ours.path(), &["mv", "-v", "a.txt", "move", "into"], None);
    assert_eq!(stdout(&applied), expected);
    assert_eq!(status_bytes(ours.path()), status_bytes(theirs.path()));
    assert!(ours.path().join("into/move/untracked.txt").is_file());
}

#[test]
fn fatal_errors_use_git_wording_and_exit_128() {
    let cases: &[&[&str]] = &[
        &["missing", "x"],
        &["a.txt", "root.txt"],
        &["root.txt", "root.txt"],
        &["move", "move/sub"],
        &["a.txt", "missing/child"],
        &["a.txt", "root.txt/child"],
        &["move/a.txt", "move", "root.txt"],
        &["a.txt", "move/a.txt/child"],
    ];
    for arguments in cases {
        let ours = init_adopted();
        let theirs = init_twin();
        let before = status_bytes(ours.path());
        let mut args = vec!["mv"];
        args.extend_from_slice(arguments);
        let applied = git2(ours.path(), &args, None);
        let oracle = git_os(
            theirs.path(),
            &args.iter().map(OsStr::new).collect::<Vec<_>>(),
        );
        assert_eq!(
            applied.status.code(),
            Some(128),
            "arguments {arguments:?}: {}",
            String::from_utf8_lossy(&applied.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&applied.stderr),
            String::from_utf8_lossy(&oracle.stderr),
            "arguments {arguments:?}"
        );
        assert!(String::from_utf8_lossy(&applied.stderr).starts_with("fatal: "));
        assert_eq!(status_bytes(ours.path()), before);
        assert!(!ours.path().join(".git/git2/pending/active").exists());
    }
}

#[test]
fn keep_going_and_force_behave_like_git() {
    let ours = init_adopted();
    let theirs = init_twin();
    for directory in [ours.path(), theirs.path()] {
        fs::create_dir(directory.join("into")).unwrap();
        fs::write(directory.join("tracked-dest"), b"old tracked\n").unwrap();
        git(directory, &["add", "tracked-dest"]);
        git(directory, &["commit", "-q", "-m", "dest"]);
    }
    let applied = git2(
        ours.path(),
        &["mv", "-k", "a.txt", "missing", "root.txt", "into"],
        None,
    );
    assert!(applied.status.success());
    git(
        theirs.path(),
        &["mv", "-k", "a.txt", "missing", "root.txt", "into"],
    );
    assert_eq!(status_bytes(ours.path()), status_bytes(theirs.path()));

    let applied = git2(
        ours.path(),
        &["mv", "-f", "into/a.txt", "tracked-dest"],
        None,
    );
    assert!(applied.status.success());
    git(theirs.path(), &["mv", "-f", "into/a.txt", "tracked-dest"]);
    assert_eq!(status_bytes(ours.path()), status_bytes(theirs.path()));
    assert_eq!(
        fs::read(ours.path().join("tracked-dest")).unwrap(),
        b"alpha\n"
    );
}

#[test]
fn undo_restores_modes_symlinks_and_non_utf8_names() {
    let directory = init_adopted();
    let weird = OsStr::from_bytes(b"odd_\xff name");
    fs::write(directory.path().join(weird), b"odd\n").unwrap();
    fs::write(directory.path().join("exec.sh"), b"#!/bin/sh\n").unwrap();
    fs::set_permissions(
        directory.path().join("exec.sh"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    symlink("root.txt", directory.path().join("link")).unwrap();
    fs::create_dir(directory.path().join("into")).unwrap();
    fs::write(directory.path().join("into/keep.txt"), b"keep\n").unwrap();
    for path in [
        weird,
        OsStr::new("exec.sh"),
        OsStr::new("link"),
        OsStr::new("into/keep.txt"),
    ] {
        let output = git_os(
            directory.path(),
            &[OsStr::new("add"), OsStr::new("--"), path],
        );
        assert!(output.status.success());
    }
    git(directory.path(), &["commit", "-q", "-m", "modes"]);
    assert!(
        git2(directory.path(), &["checkpoint"], None)
            .status
            .success()
    );

    let output = git2_os(
        directory.path(),
        &[
            OsStr::new("mv"),
            OsStr::new("-v"),
            weird,
            OsStr::new("exec.sh"),
            OsStr::new("link"),
            OsStr::new("into"),
        ],
        None,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let renamed = String::from_utf8_lossy(&output.stdout);
    assert!(renamed.contains("exec.sh to into/exec.sh"), "{renamed}");
    assert_eq!(
        renamed.matches("Renaming ").count(),
        3,
        "untracked files must not print rename lines: {renamed}"
    );
    assert!(directory.path().join("into/exec.sh").is_file());
    assert_eq!(
        fs::read_link(directory.path().join("into/link")).unwrap(),
        Path::new("root.txt")
    );
    assert!(stdout(&git2(directory.path(), &["oplog"], None)).contains("git2:mv"));

    assert!(git2(directory.path(), &["undo"], None).status.success());
    assert_eq!(fs::read(directory.path().join(weird)).unwrap(), b"odd\n");
    assert!(directory.path().join("exec.sh").is_file());
    assert_eq!(
        fs::metadata(directory.path().join("exec.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0o111
    );
    assert_eq!(
        fs::read_link(directory.path().join("link")).unwrap(),
        Path::new("root.txt")
    );
    assert!(!directory.path().join("into/exec.sh").exists());
    git(directory.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn ignored_file_refusal_is_actionable_and_changes_nothing() {
    let directory = init_adopted();
    fs::write(directory.path().join("move/secret.log"), b"ignored\n").unwrap();
    let before = status_bytes(directory.path());
    let refused = git2(directory.path(), &["mv", "move", "moved"], None);
    assert_eq!(refused.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("fatal: ignored file move/secret.log")
            && stderr.contains("does not capture ignored files"),
        "stderr: {stderr}"
    );
    assert_eq!(status_bytes(directory.path()), before);
    assert!(!directory.path().join(".git/git2/pending/active").exists());
}

#[test]
fn child_abort_matrix_recovers_and_rolls_back() {
    let first = init_adopted();
    let crashed = git2(
        first.path(),
        &["mv", "a.txt", "renamed.txt"],
        Some("abort:after_action:0"),
    );
    assert!(!crashed.status.success());
    assert!(first.path().join(".git/git2/pending/active").is_file());

    let status = git2(first.path(), &["recover", "--status"], None);
    assert!(status.status.success());
    assert!(String::from_utf8_lossy(&status.stdout).contains("command: mv a.txt renamed.txt"));
    let recovered = stdout(&git2(first.path(), &["recover"], None));
    assert!(recovered.contains("recovered operation"));
    assert!(first.path().join("renamed.txt").is_file());
    assert!(!first.path().join("a.txt").exists());
    git(first.path(), &["fsck", "--full", "--strict"]);

    let second = init_adopted();
    let crashed = git2(
        second.path(),
        &["mv", "a.txt", "renamed.txt"],
        Some("abort:after_action:0"),
    );
    assert!(!crashed.status.success());
    let rolled_back = stdout(&git2(second.path(), &["recover", "--rollback"], None));
    assert!(rolled_back.contains("rolled back"));
    assert_eq!(fs::read(second.path().join("a.txt")).unwrap(), b"alpha\n");
    assert!(!second.path().join("renamed.txt").exists());
    assert!(!second.path().join(".git/git2/pending/active").exists());
    git(second.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn missing_flag_arguments_and_dry_run_keep_the_worktree_untouched() {
    let directory = init_adopted();
    let before = status_bytes(directory.path());
    let missing = git2(directory.path(), &["mv"], None);
    assert!(!missing.status.success());
    let single = git2(directory.path(), &["mv", "a.txt"], None);
    assert!(!single.status.success());
    assert_eq!(status_bytes(directory.path()), before);
}

#[test]
fn trailing_slash_destination_must_exist_as_a_directory() {
    let ours = tempfile::tempdir().unwrap();
    let theirs = tempfile::tempdir().unwrap();
    for directory in [ours.path(), theirs.path()] {
        git(directory, &["init", "--quiet", "-b", "main"]);
        fs::write(directory.join("f"), b"new\n").unwrap();
        fs::write(directory.join("g"), b"keep\n").unwrap();
        git(directory, &["add", "f", "g"]);
        git(directory, &["commit", "-q", "-m", "initial"]);
    }
    assert!(git2(ours.path(), &["adopt"], None).status.success());

    let our = git2(ours.path(), &["mv", "-f", "f", "g/"], None);
    let their = git_os(
        theirs.path(),
        &[
            OsStr::new("mv"),
            OsStr::new("-f"),
            OsStr::new("f"),
            OsStr::new("g/"),
        ],
    );
    assert_eq!(our.status.code(), their.status.code());
    assert_eq!(
        String::from_utf8_lossy(&our.stderr),
        String::from_utf8_lossy(&their.stderr)
    );
    assert_eq!(fs::read(ours.path().join("f")).unwrap(), b"new\n");
    assert_eq!(fs::read(ours.path().join("g")).unwrap(), b"keep\n");
    assert_eq!(status_bytes(ours.path()), status_bytes(theirs.path()));
}

#[test]
fn move_preserves_source_permission_bits() {
    let directory = tempfile::tempdir().unwrap();
    git(directory.path(), &["init", "--quiet", "-b", "main"]);
    fs::write(directory.path().join("f"), b"secret\n").unwrap();
    fs::create_dir(directory.path().join("secret-dir")).unwrap();
    fs::write(directory.path().join("secret-dir/x"), b"x\n").unwrap();
    fs::set_permissions(
        directory.path().join("f"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    fs::set_permissions(
        directory.path().join("secret-dir"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    git(directory.path(), &["add", "."]);
    git(directory.path(), &["commit", "-q", "-m", "initial"]);
    assert!(git2(directory.path(), &["adopt"], None).status.success());

    assert!(
        git2(directory.path(), &["mv", "f", "g"], None)
            .status
            .success()
    );
    assert_eq!(
        fs::metadata(directory.path().join("g"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(
        git2(directory.path(), &["mv", "secret-dir", "hidden"], None)
            .status
            .success()
    );
    assert_eq!(
        fs::metadata(directory.path().join("hidden"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(directory.path().join("hidden/x"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o644
    );
    git(directory.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn moving_gitignore_adds_newly_unignored_untracked_files_to_the_view() {
    let ours = tempfile::tempdir().unwrap();
    let theirs = tempfile::tempdir().unwrap();
    for directory in [ours.path(), theirs.path()] {
        git(directory, &["init", "--quiet", "-b", "main"]);
        fs::write(directory.join(".gitignore"), b"*.log\n").unwrap();
        fs::write(directory.join("keep.txt"), b"keep\n").unwrap();
        fs::create_dir(directory.join("sub")).unwrap();
        fs::write(directory.join("sub/keep.txt"), b"sub\n").unwrap();
        git(directory, &["add", "."]);
        git(directory, &["commit", "-q", "-m", "initial"]);
        fs::write(directory.join("secret.log"), b"ignored\n").unwrap();
    }
    assert!(git2(ours.path(), &["adopt"], None).status.success());

    let moved = git2(ours.path(), &["mv", ".gitignore", "sub/gi"], None);
    assert!(
        moved.status.success(),
        "{}",
        String::from_utf8_lossy(&moved.stderr)
    );
    git(theirs.path(), &["mv", ".gitignore", "sub/gi"]);
    assert!(ours.path().join("sub/gi").is_file());
    assert_eq!(status_bytes(ours.path()), status_bytes(theirs.path()));

    // The new file is part of the undoable operation, so undo restores the ignore file.
    let undone = git2(ours.path(), &["undo"], None);
    assert!(
        undone.status.success(),
        "{}",
        String::from_utf8_lossy(&undone.stderr)
    );
    assert!(ours.path().join(".gitignore").is_file());
    assert!(!ours.path().join("sub/gi").exists());
    assert_eq!(
        fs::read(ours.path().join("secret.log")).unwrap(),
        b"ignored\n"
    );
    git(ours.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn moving_a_file_onto_gitignore_drops_newly_ignored_untracked_files() {
    let ours = tempfile::tempdir().unwrap();
    let theirs = tempfile::tempdir().unwrap();
    for directory in [ours.path(), theirs.path()] {
        git(directory, &["init", "--quiet", "-b", "main"]);
        fs::write(directory.join("patterns"), b"*.log\n").unwrap();
        git(directory, &["add", "patterns"]);
        git(directory, &["commit", "-q", "-m", "initial"]);
        fs::write(directory.join("secret.log"), b"untracked\n").unwrap();
    }
    assert!(git2(ours.path(), &["adopt"], None).status.success());

    let moved = git2(ours.path(), &["mv", "patterns", ".gitignore"], None);
    assert!(
        moved.status.success(),
        "{}",
        String::from_utf8_lossy(&moved.stderr)
    );
    git(theirs.path(), &["mv", "patterns", ".gitignore"]);
    assert_eq!(status_bytes(ours.path()), status_bytes(theirs.path()));
    assert_eq!(
        fs::read(ours.path().join("secret.log")).unwrap(),
        b"untracked\n"
    );
    git(ours.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn move_can_shadow_a_tracked_directory_missing_from_the_worktree() {
    let ours = tempfile::tempdir().unwrap();
    let theirs = tempfile::tempdir().unwrap();
    for directory in [ours.path(), theirs.path()] {
        git(directory, &["init", "--quiet", "-b", "main"]);
        fs::create_dir(directory.join("dir")).unwrap();
        fs::write(directory.join("dir/x"), b"x\n").unwrap();
        fs::write(directory.join("a"), b"a\n").unwrap();
        git(directory, &["add", "."]);
        git(directory, &["commit", "-q", "-m", "initial"]);
    }
    assert!(git2(ours.path(), &["adopt"], None).status.success());
    fs::remove_dir_all(ours.path().join("dir")).unwrap();
    fs::remove_dir_all(theirs.path().join("dir")).unwrap();

    let moved = git2(ours.path(), &["mv", "a", "dir"], None);
    assert!(
        moved.status.success(),
        "{}",
        String::from_utf8_lossy(&moved.stderr)
    );
    git(theirs.path(), &["mv", "a", "dir"]);
    assert_eq!(fs::read(ours.path().join("dir")).unwrap(), b"a\n");
    assert!(!ours.path().join("a").exists());
    assert_eq!(status_bytes(ours.path()), status_bytes(theirs.path()));
    git(ours.path(), &["fsck", "--full", "--strict"]);
}
