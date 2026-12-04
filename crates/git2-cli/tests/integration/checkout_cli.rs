//! End-to-end coverage for the strict `git2 checkout` compatibility shim.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn git_env(command: &mut Command) {
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "CLI Test")
        .env("GIT_AUTHOR_EMAIL", "cli@example.invalid")
        .env("GIT_COMMITTER_NAME", "CLI Test")
        .env("GIT_COMMITTER_EMAIL", "cli@example.invalid")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000");
}

fn git2_os(directory: &Path, arguments: &[&OsStr]) -> Output {
    git2_os_env(directory, arguments, &[])
}

fn git2_os_env(directory: &Path, arguments: &[&OsStr], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_git2"));
    command.args(arguments).current_dir(directory);
    git_env(&mut command);
    for &(key, value) in envs {
        command.env(key, value);
    }
    command.output().expect("run git2")
}

fn git2(directory: &Path, arguments: &[&str]) -> Output {
    let arguments: Vec<&OsStr> = arguments
        .iter()
        .map(|argument| OsStr::new(*argument))
        .collect();
    git2_os(directory, &arguments)
}

fn git_os(directory: &Path, arguments: &[&OsStr]) -> Output {
    let mut command = Command::new("git");
    command.args(arguments).current_dir(directory);
    git_env(&mut command);
    command
        .output()
        .expect("Git must be installed for CLI tests")
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let arguments: Vec<&OsStr> = arguments
        .iter()
        .map(|argument| OsStr::new(*argument))
        .collect();
    let output = git_os(directory, &arguments);
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn write(directory: &Path, name: &OsStr, bytes: &[u8]) {
    fs::write(directory.join(name), bytes).unwrap();
}

fn commit_all(directory: &Path, message: &str) {
    git(directory, &["add", "-A"]);
    git(directory, &["commit", "--quiet", "-m", message]);
}

fn init_twin_repo(directory: &Path) {
    git(directory, &["init", "--quiet", "-b", "main"]);
    write(directory, OsStr::new("f.txt"), b"base\n");
    write(directory, OsStr::new("sp ace.txt"), b"space\n");
    write(directory, OsStr::new("tab\tname.txt"), b"tab\n");
    write(directory, OsStr::new("-dash.txt"), b"dash\n");
    write(
        directory,
        OsStr::from_bytes(b"byte-\xff.txt"),
        b"non utf8\n",
    );
    commit_all(directory, "base");

    git(directory, &["checkout", "--quiet", "-b", "feature"]);
    write(directory, OsStr::new("f.txt"), b"feature\n");
    write(directory, OsStr::new("feature.txt"), b"feature file\n");
    commit_all(directory, "feature");

    git(directory, &["checkout", "--quiet", "main"]);
    write(directory, OsStr::new("f.txt"), b"main\n");
    commit_all(directory, "main");
    git(directory, &["tag", "light", "feature"]);
    git(
        directory,
        &["tag", "-a", "annot", "-m", "annotated", "main"],
    );
    git(directory, &["branch", "topic", "main"]);
}

/// Create two identical repositories and adopt only the second one.
fn twin() -> (tempfile::TempDir, tempfile::TempDir) {
    let oracle = tempfile::tempdir().unwrap();
    let candidate = tempfile::tempdir().unwrap();
    init_twin_repo(oracle.path());
    init_twin_repo(candidate.path());
    let adopted = git2(candidate.path(), &["adopt"]);
    assert!(
        adopted.status.success(),
        "adopt: {}",
        String::from_utf8_lossy(&adopted.stderr)
    );
    (oracle, candidate)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SnapshotEntry {
    Directory,
    File(Vec<u8>, u32),
    Symlink(Vec<u8>),
}

fn snapshot(root: &Path, include_git: bool) -> BTreeMap<Vec<u8>, SnapshotEntry> {
    let mut entries = BTreeMap::new();
    let mut stack = vec![PathBuf::new()];
    while let Some(relative) = stack.pop() {
        let directory = root.join(&relative);
        for entry in fs::read_dir(&directory).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            if !include_git && relative.as_os_str().is_empty() && name == OsStr::new(".git") {
                continue;
            }
            let mut child = relative.clone();
            child.push(&name);
            let bytes = child.as_os_str().as_bytes().to_vec();
            let metadata = fs::symlink_metadata(entry.path()).unwrap();
            if metadata.file_type().is_symlink() {
                let target = fs::read_link(entry.path()).unwrap();
                entries.insert(
                    bytes,
                    SnapshotEntry::Symlink(target.as_os_str().as_bytes().to_vec()),
                );
            } else if metadata.is_dir() {
                entries.insert(bytes, SnapshotEntry::Directory);
                stack.push(child);
            } else {
                entries.insert(
                    bytes,
                    SnapshotEntry::File(
                        fs::read(entry.path()).unwrap(),
                        metadata.permissions().mode() & 0o777,
                    ),
                );
            }
        }
    }
    entries
}

fn compare_repos(oracle: &Path, candidate: &Path) {
    for arguments in [
        &["rev-parse", "HEAD"][..],
        &["ls-files", "--stage", "-z"][..],
        &["status", "--porcelain=v1", "-z"][..],
    ] {
        let first = git(oracle, arguments);
        let second = git(candidate, arguments);
        assert_eq!(
            first.stdout, second.stdout,
            "git {arguments:?} differs between the Git and git2 twins"
        );
    }
    let first_head = git_os(
        oracle,
        &[
            OsStr::new("symbolic-ref"),
            OsStr::new("-q"),
            OsStr::new("HEAD"),
        ],
    );
    let second_head = git_os(
        candidate,
        &[
            OsStr::new("symbolic-ref"),
            OsStr::new("-q"),
            OsStr::new("HEAD"),
        ],
    );
    assert_eq!(first_head.status.code(), second_head.status.code());
    assert_eq!(first_head.stdout, second_head.stdout);
    assert_eq!(
        snapshot(oracle, false),
        snapshot(candidate, false),
        "worktree differs between the Git and git2 twins"
    );
}

fn run_forwarded(arguments: &[&str]) {
    let (oracle, candidate) = twin();
    let expected = git(oracle.path(), arguments);
    assert!(
        expected.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&expected.stderr)
    );
    let actual = git2(candidate.path(), arguments);
    assert!(
        actual.status.success(),
        "git2 {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&actual.stderr)
    );
    compare_repos(oracle.path(), candidate.path());
}

#[test]
fn forwards_branch_switch_like_git() {
    run_forwarded(&["checkout", "feature"]);
    run_forwarded(&["checkout", "-q", "feature"]);
}

#[test]
fn forwards_detach_forms_like_git() {
    run_forwarded(&["checkout", "HEAD~1"]);
    run_forwarded(&["checkout", "--detach", "feature"]);
    run_forwarded(&["checkout", "annot"]);
}

#[test]
fn forwards_branch_create_and_force_create_like_git() {
    run_forwarded(&["checkout", "-b", "new-branch", "main"]);
    run_forwarded(&["checkout", "-B", "feature", "main"]);
}

#[test]
fn forwards_previous_branch_like_git() {
    let (oracle, candidate) = twin();
    assert!(
        git(oracle.path(), &["checkout", "feature"])
            .status
            .success()
    );
    assert!(
        git2(candidate.path(), &["checkout", "feature"])
            .status
            .success()
    );
    compare_repos(oracle.path(), candidate.path());

    assert!(git(oracle.path(), &["checkout", "-"]).status.success());
    let actual = git2(candidate.path(), &["checkout", "-"]);
    assert!(
        actual.status.success(),
        "git2 checkout -: {}",
        String::from_utf8_lossy(&actual.stderr)
    );
    compare_repos(oracle.path(), candidate.path());
}

#[test]
fn forwards_worktree_paths_from_the_index_like_git() {
    let (oracle, candidate) = twin();
    fs::write(oracle.path().join("f.txt"), b"dirty\n").unwrap();
    fs::write(candidate.path().join("f.txt"), b"dirty\n").unwrap();

    assert!(
        git(oracle.path(), &["checkout", "--", "f.txt"])
            .status
            .success()
    );
    let actual = git2(candidate.path(), &["checkout", "--", "f.txt"]);
    assert!(
        actual.status.success(),
        "git2 checkout -- f.txt: {}",
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(fs::read(candidate.path().join("f.txt")).unwrap(), b"main\n");
    compare_repos(oracle.path(), candidate.path());
}

#[test]
fn forwards_tree_paths_to_index_and_worktree_like_git() {
    let (oracle, candidate) = twin();
    fs::write(oracle.path().join("f.txt"), b"staged\n").unwrap();
    fs::write(candidate.path().join("f.txt"), b"staged\n").unwrap();
    assert!(git(oracle.path(), &["add", "f.txt"]).status.success());
    assert!(git(candidate.path(), &["add", "f.txt"]).status.success());

    assert!(
        git(oracle.path(), &["checkout", "HEAD", "--", "f.txt"])
            .status
            .success()
    );
    let actual = git2(candidate.path(), &["checkout", "HEAD", "--", "f.txt"]);
    assert!(
        actual.status.success(),
        "git2 checkout HEAD -- f.txt: {}",
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(fs::read(candidate.path().join("f.txt")).unwrap(), b"main\n");
    compare_repos(oracle.path(), candidate.path());
}

#[test]
fn tree_pathspec_does_not_delete_index_only_files() {
    let (oracle, candidate) = twin();
    for root in [oracle.path(), candidate.path()] {
        fs::write(root.join("f.txt"), b"changed\n").unwrap();
        fs::write(root.join("added.txt"), b"never committed\n").unwrap();
        assert!(git(root, &["add", "-A"]).status.success());
    }

    assert!(
        git(oracle.path(), &["checkout", "HEAD", "--", "."])
            .status
            .success()
    );
    let actual = git2(candidate.path(), &["checkout", "HEAD", "--", "."]);
    assert!(
        actual.status.success(),
        "git2 checkout HEAD -- .: {}",
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(fs::read(candidate.path().join("f.txt")).unwrap(), b"main\n");
    assert!(
        candidate.path().join("added.txt").exists(),
        "checkout must leave an index-only path staged on disk"
    );
    assert!(
        git(candidate.path(), &["ls-files"])
            .stdout
            .windows(b"added.txt".len())
            .any(|window| window == b"added.txt"),
        "added.txt must stay in the index"
    );
    compare_repos(oracle.path(), candidate.path());
}

#[test]
fn previous_revision_switches_the_previous_branch() {
    let (oracle, candidate) = twin();
    for root in [oracle.path(), candidate.path()] {
        assert!(
            git(root, &["checkout", "--quiet", "feature"])
                .status
                .success()
        );
        assert!(git(root, &["checkout", "--quiet", "main"]).status.success());
    }
    let expected = git(oracle.path(), &["checkout", "@{-1}"]);
    assert!(
        expected.status.success(),
        "git checkout @{{-1}}: {}",
        String::from_utf8_lossy(&expected.stderr)
    );
    let actual = git2(candidate.path(), &["checkout", "@{-1}"]);
    assert!(
        actual.status.success(),
        "git2 checkout @{{-1}}: {}",
        String::from_utf8_lossy(&actual.stderr)
    );
    compare_repos(oracle.path(), candidate.path());
}

#[test]
fn dash_switches_a_hex_named_previous_branch() {
    let (oracle, candidate) = twin();
    for root in [oracle.path(), candidate.path()] {
        assert!(
            git(root, &["checkout", "--quiet", "-b", "cafe", "main"])
                .status
                .success()
        );
        assert!(git(root, &["checkout", "--quiet", "main"]).status.success());
    }
    let expected = git(oracle.path(), &["checkout", "-"]);
    assert!(
        expected.status.success(),
        "git checkout -: {}",
        String::from_utf8_lossy(&expected.stderr)
    );
    let actual = git2(candidate.path(), &["checkout", "-"]);
    assert!(
        actual.status.success(),
        "git2 checkout -: {}",
        String::from_utf8_lossy(&actual.stderr)
    );
    compare_repos(oracle.path(), candidate.path());
}

#[test]
fn head_named_worktree_file_does_not_hide_the_revision() {
    let (oracle, candidate) = twin();
    for root in [oracle.path(), candidate.path()] {
        fs::write(root.join("HEAD"), b"not a ref\n").unwrap();
    }
    let expected = git(oracle.path(), &["checkout", "HEAD"]);
    assert!(
        expected.status.success(),
        "git checkout HEAD: {}",
        String::from_utf8_lossy(&expected.stderr)
    );
    let actual = git2(candidate.path(), &["checkout", "HEAD"]);
    assert!(
        actual.status.success(),
        "git2 checkout HEAD with a file named HEAD: {}",
        String::from_utf8_lossy(&actual.stderr)
    );
    compare_repos(oracle.path(), candidate.path());
}

#[test]
fn forwards_byte_unsafe_pathspecs_like_git() {
    let (oracle, candidate) = twin();
    let names = [
        OsString::from("sp ace.txt"),
        OsString::from("tab\tname.txt"),
        OsString::from("-dash.txt"),
        OsString::from_vec(b"byte-\xff.txt".to_vec()),
    ];
    for name in &names {
        write(oracle.path(), name, b"dirty\n");
        write(candidate.path(), name, b"dirty\n");
    }

    let mut arguments: Vec<&OsStr> = vec![OsStr::new("checkout"), OsStr::new("--")];
    arguments.extend(names.iter().map(OsString::as_os_str));
    let expected = git_os(oracle.path(), &arguments);
    assert!(
        expected.status.success(),
        "git checkout of byte-unsafe paths failed:\n{}",
        String::from_utf8_lossy(&expected.stderr)
    );
    let actual = git2_os(candidate.path(), &arguments);
    assert!(
        actual.status.success(),
        "git2 checkout of byte-unsafe paths failed:\n{}",
        String::from_utf8_lossy(&actual.stderr)
    );
    for name in &names {
        assert_ne!(
            fs::read(candidate.path().join(name)).unwrap(),
            b"dirty\n",
            "path {name:?} was not restored"
        );
    }
    compare_repos(oracle.path(), candidate.path());
}

#[test]
fn undo_reverts_a_forwarded_checkout() {
    let (_git_repo, candidate) = twin();
    let before = snapshot(candidate.path(), false);
    let before_index = git(candidate.path(), &["ls-files", "--stage", "-z"]).stdout;

    assert!(
        git2(candidate.path(), &["checkout", "feature"])
            .status
            .success()
    );
    assert_ne!(snapshot(candidate.path(), false), before);

    let undo = git2(candidate.path(), &["undo"]);
    assert!(
        undo.status.success(),
        "undo: {}",
        String::from_utf8_lossy(&undo.stderr)
    );
    assert_eq!(snapshot(candidate.path(), false), before);
    assert_eq!(
        git(candidate.path(), &["ls-files", "--stage", "-z"]).stdout,
        before_index
    );
    assert_eq!(
        git(candidate.path(), &["rev-parse", "--abbrev-ref", "HEAD"]).stdout,
        b"main\n"
    );
}

#[cfg(debug_assertions)]
#[test]
fn forwarded_checkout_recovers_from_a_failpoint() {
    let (oracle, candidate) = twin();
    let killed = git2_os_env(
        candidate.path(),
        &[OsStr::new("checkout"), OsStr::new("feature")],
        &[("GIT2_TEST_FAILPOINT", "abort:after_action:1")],
    );
    assert!(
        !killed.status.success(),
        "the failpoint should interrupt the forwarded checkout"
    );
    let recover = git2(candidate.path(), &["recover"]);
    assert!(
        recover.status.success(),
        "recover: {}",
        String::from_utf8_lossy(&recover.stderr)
    );
    assert!(
        git(oracle.path(), &["checkout", "feature"])
            .status
            .success()
    );
    compare_repos(oracle.path(), candidate.path());
}

fn assert_refused(arguments: &[&str], expected: &[&str]) {
    let (oracle, candidate) = twin();
    let before = snapshot(candidate.path(), true);

    let output = git2(candidate.path(), arguments);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(2),
        "git2 {arguments:?} exited with {:?}:\n{stderr}",
        output.status.code()
    );
    for expected in expected {
        assert!(
            stderr.contains(expected),
            "git2 {arguments:?} stderr did not contain {expected:?}:\n{stderr}"
        );
    }
    assert_eq!(
        snapshot(candidate.path(), true),
        before,
        "refused git2 {arguments:?} changed the repository"
    );
    // The Git twin is untouched, proving the refusal was not a delayed real checkout.
    assert_eq!(
        git(oracle.path(), &["status", "--porcelain=v1", "-z"]).stdout,
        git(candidate.path(), &["status", "--porcelain=v1", "-z"]).stdout
    );
}

#[test]
fn refuses_a_single_path_argument_with_a_restore_hint() {
    assert_refused(&["checkout", "f.txt"], &["git2 restore -- f.txt"]);
}

#[test]
fn refuses_a_path_that_is_also_a_branch_with_both_hints() {
    let (_git_repo, candidate) = twin();
    git(candidate.path(), &["branch", "f.txt", "HEAD"]);
    let before = snapshot(candidate.path(), true);
    let output = git2(candidate.path(), &["checkout", "f.txt"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("git2 restore -- f.txt"), "{stderr}");
    assert!(stderr.contains("git2 switch f.txt"), "{stderr}");
    assert_eq!(snapshot(candidate.path(), true), before);
}

#[test]
fn refuses_a_remote_tracking_only_name_with_a_switch_hint() {
    let (_git_repo, candidate) = twin();
    git(
        candidate.path(),
        &["remote", "add", "origin", "https://example.invalid/repo"],
    );
    git(
        candidate.path(),
        &["update-ref", "refs/remotes/origin/remote-only", "HEAD"],
    );
    let before = snapshot(candidate.path(), true);
    let output = git2(candidate.path(), &["checkout", "remote-only"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("git2 switch -c remote-only origin/remote-only"),
        "{stderr}"
    );
    assert!(
        stderr.contains("git2 branch remote-only origin/remote-only"),
        "{stderr}"
    );
    assert_eq!(snapshot(candidate.path(), true), before);
}

#[test]
fn refuses_unsupported_and_ambiguous_forms_without_writing() {
    let (_git_repo, candidate) = twin();
    let before = snapshot(candidate.path(), true);

    for arguments in [
        &["checkout", "-p"][..],
        &["checkout", "-m"][..],
        &["checkout", "--ours"][..],
        &["checkout", "--theirs"][..],
        &["checkout", "--orphan", "orphan"][..],
        &["checkout", "-f"][..],
        &["checkout", "--conflict", "merge"][..],
        &["checkout", "--overlay"][..],
        &["checkout", "feature", "f.txt"][..],
        &["checkout"][..],
    ] {
        let output = git2(candidate.path(), arguments);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(2),
            "git2 {arguments:?} exited with {:?}:\n{stderr}",
            output.status.code()
        );
        assert_eq!(
            snapshot(candidate.path(), true),
            before,
            "refused git2 {arguments:?} changed the repository"
        );
    }
}

#[test]
fn checkout_help_says_it_is_a_strict_shim() {
    let (oracle, _git2_repo) = twin();
    let output = git2(oracle.path(), &["--help"]);
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("checkout"));
    assert!(help.contains("Strict, unambiguous compatibility shim"));
}
