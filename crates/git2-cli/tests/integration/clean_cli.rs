use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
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
    fs::write(directory.path().join(".gitignore"), b"*.log\n").unwrap();
    git(directory.path(), &["add", "."]);
    git(directory.path(), &["commit", "-q", "-m", "initial"]);
    assert!(git2(directory.path(), &["adopt"], None).status.success());
    directory
}

#[test]
fn exclude_all_pathspec_matches_nothing() {
    let directory = init_adopted();
    fs::write(directory.path().join("u1.txt"), b"u1\n").unwrap();
    fs::create_dir(directory.path().join("ud")).unwrap();
    fs::write(directory.path().join("ud/u2.txt"), b"u2\n").unwrap();

    let expected = git(
        directory.path(),
        &["clean", "-n", "-d", "--", ":(exclude)."],
    );
    assert_eq!(
        stdout(&git2(
            directory.path(),
            &["clean", "-n", "-d", "--", ":(exclude)."],
            None
        )),
        expected
    );

    let applied = git2(
        directory.path(),
        &["clean", "-f", "-d", "--", ":(exclude)."],
        None,
    );
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    assert!(String::from_utf8_lossy(&applied.stderr).is_empty());
    assert!(directory.path().join("u1.txt").exists());
    assert!(directory.path().join("ud/u2.txt").exists());
}

#[test]
fn without_d_never_targets_an_untracked_directory_by_wildcard() {
    let directory = init_adopted();
    fs::create_dir(directory.path().join("logs.txt")).unwrap();
    fs::write(directory.path().join("logs.txt/keep.me"), b"keep\n").unwrap();
    fs::write(directory.path().join("u.txt"), b"u\n").unwrap();

    let expected = git(directory.path(), &["clean", "-n", "--", "*.txt"]);
    let actual = stdout(&git2(
        directory.path(),
        &["clean", "-n", "--", "*.txt"],
        None,
    ));
    assert_eq!(actual, expected);
    assert!(!actual.contains("logs.txt/"), "{actual:?}");

    let applied = git2(directory.path(), &["clean", "-f", "--", "*.txt"], None);
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    assert!(directory.path().join("logs.txt/keep.me").exists());
    assert!(!directory.path().join("u.txt").exists());
}

#[test]
fn pathspec_inside_an_untracked_directory_targets_it_like_git() {
    let directory = init_adopted();
    fs::create_dir(directory.path().join("logs.txt")).unwrap();
    fs::write(directory.path().join("logs.txt/keep.me"), b"keep\n").unwrap();

    let expected = git(directory.path(), &["clean", "-n", "--", "logs.txt/*"]);
    let actual = stdout(&git2(
        directory.path(),
        &["clean", "-n", "--", "logs.txt/*"],
        None,
    ));
    assert_eq!(actual, expected);
}

#[test]
fn dry_run_is_the_default_and_f_switches_to_removal() {
    let directory = init_adopted();
    fs::write(directory.path().join("loose.txt"), b"loose\n").unwrap();

    assert_eq!(
        stdout(&git2(directory.path(), &["clean"], None)),
        "Would remove loose.txt\n"
    );
    assert_eq!(
        fs::read(directory.path().join("loose.txt")).unwrap(),
        b"loose\n"
    );
    assert_eq!(
        stdout(&git2(directory.path(), &["clean", "-n", "-f"], None)),
        "Would remove loose.txt\n"
    );
    assert_eq!(
        fs::read(directory.path().join("loose.txt")).unwrap(),
        b"loose\n"
    );

    assert_eq!(
        stdout(&git2(directory.path(), &["clean", "-f"], None)),
        "Removing loose.txt\n"
    );
    assert!(!directory.path().join("loose.txt").exists());
    assert_eq!(stdout(&git2(directory.path(), &["clean", "-f"], None)), "");
}

#[test]
fn dirs_flag_and_pathspecs_match_git_output() {
    let directory = init_adopted();
    let twin = tempfile::tempdir().unwrap();
    git(twin.path(), &["init", "--quiet", "-b", "main"]);
    fs::write(twin.path().join("root.txt"), b"root\n").unwrap();
    fs::write(twin.path().join(".gitignore"), b"*.log\n").unwrap();
    git(twin.path(), &["add", "."]);
    git(twin.path(), &["commit", "-q", "-m", "initial"]);

    for repo in [directory.path(), twin.path()] {
        fs::create_dir_all(repo.join("untracked/sub")).unwrap();
        fs::write(repo.join("untracked/a.txt"), b"a\n").unwrap();
        fs::write(repo.join("untracked/sub/b.txt"), b"b\n").unwrap();
        fs::write(repo.join("untracked/secret.log"), b"ignored\n").unwrap();
        fs::write(repo.join("loose.txt"), b"loose\n").unwrap();
    }

    assert_eq!(
        stdout(&git2(directory.path(), &["clean", "-n"], None)),
        git(twin.path(), &["clean", "-n"])
    );
    assert_eq!(
        stdout(&git2(directory.path(), &["clean", "-nd"], None)),
        git(twin.path(), &["clean", "-nd"])
    );
    assert_eq!(
        stdout(&git2(
            directory.path(),
            &["clean", "-n", "untracked/sub"],
            None
        )),
        git(twin.path(), &["clean", "-n", "untracked/sub"])
    );

    assert_eq!(
        stdout(&git2(directory.path(), &["clean", "-fd"], None)),
        git(twin.path(), &["clean", "-fd"])
    );
    assert_eq!(
        fs::read(directory.path().join("untracked/secret.log")).unwrap(),
        b"ignored\n"
    );
    assert!(!directory.path().join("untracked/sub").exists());
}

#[test]
fn subdirectory_output_is_relative_to_the_current_directory() {
    let directory = init_adopted();
    let sub = directory.path().join("sub");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join("keep.txt"), b"keep\n").unwrap();
    fs::write(directory.path().join("tracked.txt"), b"tracked\n").unwrap();
    git(directory.path(), &["add", "."]);
    git(directory.path(), &["commit", "-q", "-m", "add tracked"]);
    // Import the outside commit so the recovery view is current.
    assert!(
        git2(directory.path(), &["checkpoint"], None)
            .status
            .success()
    );
    fs::write(sub.join("loose.txt"), b"loose\n").unwrap();
    fs::write(sub.join("deep.txt"), b"deep\n").unwrap();
    fs::write(directory.path().join("root-loose.txt"), b"root loose\n").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_git2"))
        .args(["clean", "-n"])
        .current_dir(&sub)
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "Would remove deep.txt\nWould remove loose.txt\n"
    );
    // A pathspec can reach outside the current directory and is printed with `../`.
    let parent_output = Command::new(env!("CARGO_BIN_EXE_git2"))
        .args(["clean", "-n", ".."])
        .current_dir(&sub)
        .output()
        .unwrap();
    assert!(parent_output.status.success());
    assert!(
        String::from_utf8(parent_output.stdout)
            .unwrap()
            .contains("Would remove ../")
    );
}

#[test]
fn unsupported_flags_are_rejected_without_mutation() {
    let directory = init_adopted();
    fs::write(directory.path().join("loose.txt"), b"loose\n").unwrap();
    for flag in ["-x", "-X"] {
        let output = git2(directory.path(), &["clean", flag], None);
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("unexpected argument"),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert_eq!(
        fs::read(directory.path().join("loose.txt")).unwrap(),
        b"loose\n"
    );
}

#[test]
fn clean_then_undo_restores_bytes_and_modes() {
    let directory = init_adopted();
    fs::write(directory.path().join("plain.txt"), b"plain\n").unwrap();
    fs::write(directory.path().join("exec.sh"), b"#!/bin/sh\n").unwrap();
    fs::set_permissions(
        directory.path().join("exec.sh"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    std::os::unix::fs::symlink("root.txt", directory.path().join("link")).unwrap();
    let weird = OsStr::from_bytes(b"odd_\xff name");
    fs::write(directory.path().join(weird), b"odd\n").unwrap();

    let removed = stdout(&git2(directory.path(), &["clean", "-f"], None));
    assert!(removed.contains("Removing plain.txt\n"));
    assert!(removed.contains("Removing exec.sh\n"));
    assert!(removed.contains("Removing link\n"));
    assert!(removed.contains("Removing \"odd_\\377 name\"\n"));
    assert!(!directory.path().join("plain.txt").exists());

    assert!(stdout(&git2(directory.path(), &["oplog"], None)).contains("git2:clean"));
    assert!(stdout(&git2(directory.path(), &["undo"], None)).starts_with("undid operation "));
    assert_eq!(
        fs::read(directory.path().join("plain.txt")).unwrap(),
        b"plain\n"
    );
    assert_eq!(
        fs::read(directory.path().join("exec.sh")).unwrap(),
        b"#!/bin/sh\n"
    );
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
    assert_eq!(fs::read(directory.path().join(weird)).unwrap(), b"odd\n");
    git(directory.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn child_abort_matrix_recovers_and_rolls_back() {
    let first = init_adopted();
    fs::write(first.path().join("victim.txt"), b"precious\n").unwrap();
    let crashed = git2(first.path(), &["clean", "-f"], Some("abort:after_action:0"));
    assert!(!crashed.status.success());
    assert!(first.path().join(".git/git2/pending/active").is_file());
    assert!(!first.path().join("victim.txt").exists());

    let status = git2(first.path(), &["recover", "--status"], None);
    assert!(status.status.success());
    assert!(String::from_utf8_lossy(&status.stdout).contains("command: clean"));
    let recovered = stdout(&git2(first.path(), &["recover"], None));
    assert!(recovered.contains("recovered operation"));
    assert!(!first.path().join(".git/git2/pending/active").exists());
    assert!(!first.path().join("victim.txt").exists());
    git(first.path(), &["fsck", "--full", "--strict"]);

    let second = init_adopted();
    fs::write(second.path().join("victim.txt"), b"precious\n").unwrap();
    let crashed2 = git2(
        second.path(),
        &["clean", "-f"],
        Some("abort:after_action:0"),
    );
    assert!(!crashed2.status.success());
    let rolled_back = stdout(&git2(second.path(), &["recover", "--rollback"], None));
    assert!(rolled_back.contains("rolled back"));
    assert_eq!(
        fs::read(second.path().join("victim.txt")).unwrap(),
        b"precious\n"
    );
    assert!(!second.path().join(".git/git2/pending/active").exists());
    git(second.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn nested_repository_and_oversized_file_are_refused() {
    let directory = init_adopted();
    fs::write(directory.path().join("loose.txt"), b"loose\n").unwrap();
    let nested = directory.path().join("nested");
    fs::create_dir(&nested).unwrap();
    git(&nested, &["init", "--quiet", "-b", "main"]);
    fs::write(nested.join("inner.txt"), b"inner\n").unwrap();
    let refused = git2(directory.path(), &["clean", "-f"], None);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("cannot be captured faithfully"),
        "stderr: {}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert_eq!(
        fs::read(directory.path().join("loose.txt")).unwrap(),
        b"loose\n"
    );
    assert_eq!(fs::read(nested.join("inner.txt")).unwrap(), b"inner\n");

    let small = tempfile::tempdir().unwrap();
    git(small.path(), &["init", "--quiet", "-b", "main"]);
    fs::write(small.path().join("root.txt"), b"root\n").unwrap();
    git(small.path(), &["add", "."]);
    git(small.path(), &["commit", "-q", "-m", "initial"]);
    assert!(
        git2(small.path(), &["adopt", "--max-file-mib", "1"], None)
            .status
            .success()
    );
    fs::write(small.path().join("small.txt"), b"small\n").unwrap();
    fs::write(small.path().join("big.bin"), vec![9_u8; 2 * 1024 * 1024]).unwrap();
    let refused = git2(small.path(), &["clean", "-f"], None);
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("big.bin") && stderr.contains("safety limit"));
    assert_eq!(
        fs::read(small.path().join("small.txt")).unwrap(),
        b"small\n"
    );
}

#[test]
fn ignored_directories_survive_clean_fd_and_undo() {
    let directory = tempfile::tempdir().unwrap();
    git(directory.path(), &["init", "--quiet", "-b", "main"]);
    fs::write(directory.path().join("root.txt"), b"root\n").unwrap();
    fs::write(
        directory.path().join(".gitignore"),
        b"ignored/\nempty-ignored/\n",
    )
    .unwrap();
    git(directory.path(), &["add", "."]);
    git(directory.path(), &["commit", "-q", "-m", "initial"]);
    assert!(git2(directory.path(), &["adopt"], None).status.success());

    fs::create_dir_all(directory.path().join("ignored/inner")).unwrap();
    fs::write(directory.path().join("ignored/secret"), b"precious\n").unwrap();
    fs::create_dir(directory.path().join("empty-ignored")).unwrap();
    fs::write(directory.path().join("loose.txt"), b"loose\n").unwrap();

    assert_eq!(
        stdout(&git2(directory.path(), &["clean", "-nd"], None)),
        "Would remove loose.txt\n"
    );
    assert_eq!(
        stdout(&git2(directory.path(), &["clean", "-fd"], None)),
        "Removing loose.txt\n"
    );
    assert_eq!(
        fs::read(directory.path().join("ignored/secret")).unwrap(),
        b"precious\n"
    );
    assert!(directory.path().join("ignored/inner").is_dir());
    assert!(directory.path().join("empty-ignored").is_dir());

    let undone = git2(directory.path(), &["undo"], None);
    assert!(
        undone.status.success(),
        "{}",
        String::from_utf8_lossy(&undone.stderr)
    );
    assert_eq!(
        fs::read(directory.path().join("loose.txt")).unwrap(),
        b"loose\n"
    );
    assert_eq!(
        fs::read(directory.path().join("ignored/secret")).unwrap(),
        b"precious\n"
    );
    assert!(directory.path().join("empty-ignored").is_dir());
    git(directory.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn clean_removing_untracked_gitignore_exposes_hidden_files_and_undo_keeps_them() {
    let ours = tempfile::tempdir().unwrap();
    let theirs = tempfile::tempdir().unwrap();
    for directory in [ours.path(), theirs.path()] {
        git(directory, &["init", "--quiet", "-b", "main"]);
        fs::write(directory.join("tracked.txt"), b"tracked\n").unwrap();
        git(directory, &["add", "tracked.txt"]);
        git(directory, &["commit", "-q", "-m", "initial"]);
        fs::create_dir(directory.join("d")).unwrap();
        fs::write(directory.join("d/.gitignore"), b"*.x\n").unwrap();
        fs::write(directory.join("d/a.x"), b"hidden\n").unwrap();
    }
    assert!(git2(ours.path(), &["adopt"], None).status.success());

    let removed = git2(ours.path(), &["clean", "-fd", "d/.gitignore"], None);
    assert!(
        removed.status.success(),
        "{}",
        String::from_utf8_lossy(&removed.stderr)
    );
    assert_eq!(
        stdout(&removed),
        git(theirs.path(), &["clean", "-fd", "d/.gitignore"])
    );
    assert!(!ours.path().join("d/.gitignore").exists());
    assert_eq!(fs::read(ours.path().join("d/a.x")).unwrap(), b"hidden\n");
    assert_eq!(
        git(
            ours.path(),
            &["status", "--porcelain=v1", "-z", "--untracked-files=all"]
        ),
        git(
            theirs.path(),
            &["status", "--porcelain=v1", "-z", "--untracked-files=all"]
        )
    );
    assert!(!ours.path().join(".git/git2/pending/active").exists());

    let undone = git2(ours.path(), &["undo"], None);
    assert!(
        undone.status.success(),
        "{}",
        String::from_utf8_lossy(&undone.stderr)
    );
    assert_eq!(
        fs::read(ours.path().join("d/.gitignore")).unwrap(),
        b"*.x\n"
    );
    assert_eq!(fs::read(ours.path().join("d/a.x")).unwrap(), b"hidden\n");
    git(ours.path(), &["fsck", "--full", "--strict"]);
}
